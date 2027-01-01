//! Merging one change after the other into the folders of a commit.

use std::collections::{BTreeMap, BTreeSet};

use avcs_core::sha256_hex;
use avcs_objects::record::MOST_PARTS;
use avcs_objects::tree::{EntryKind, EntryMode, TreeRef};

use crate::step::Steps;
use crate::text::{MOST_TEXT_BYTES, Region, as_text, merge_lines};
use crate::whole::{Left, Wholes};
use crate::{Fault, File, Folders, LandError, MOST_CONTENT, MOST_MERGED_FOLDERS, Step, build_blob};

/// What is merged.
#[derive(Debug, Clone)]
pub struct Change {
    /// The folder that the change began with.
    pub base: TreeRef,
    /// The one that it ends with.
    pub result: TreeRef,
    /// Which files it moved and deleted between the two.
    pub step: Step,
}

/// The contents that may not be read or that are gone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removed {
    /// The blobs, those of parts as well.
    pub blobs: BTreeSet<String>,
    /// The hashes of the files in them, as far as they are known.
    pub digests: BTreeSet<String>,
}

impl Removed {
    /// Whether `file` is one of them, not looking at its parts.
    pub(crate) fn has_one(&self, file: &File) -> bool {
        self.blobs.contains(&file.oid) || self.digests.contains(&file.digest)
    }

    fn has(&self, file: &File, folders: &Folders) -> Result<bool, LandError> {
        if self.has_one(file) {
            return Ok(true);
        }
        if self.blobs.is_empty() {
            return Ok(false);
        }
        let parts = folders.parts(file)?;
        Ok(parts.iter().any(|part| self.blobs.contains(part)))
    }

    /// Whether `file` could not be read for `why` because it is one of them.
    pub(crate) fn explains(&self, why: &LandError, file: &File) -> bool {
        match why {
            LandError::Missing(oid) => self.has_one(file) || self.blobs.contains(oid),
            _ => false,
        }
    }
}

/// How two versions of a file are in each other's way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictKind {
    /// Both put another file at this path.
    AddAdd,
    /// Both changed a file that has no lines.
    Binary,
    /// One edited the file, and the other deleted it.
    EditDelete,
    /// One has a file at this path, and the other a folder.
    FileDir,
    /// Both changed the same lines.
    Lines,
    /// Both changed a link, or one made the file a link.
    Link,
    /// One moved the file, and the other deleted it.
    MoveDelete,
    /// Both moved the file, to different paths.
    MoveMove,
}

impl ConflictKind {
    /// The wire name. The kinds are in the order of these.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AddAdd => "add_add",
            Self::Binary => "binary",
            Self::EditDelete => "edit_delete",
            Self::FileDir => "file_dir",
            Self::Lines => "lines",
            Self::Link => "link",
            Self::MoveDelete => "move_delete",
            Self::MoveMove => "move_move",
        }
    }
}

/// One file that does not merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// For [`Lines`](ConflictKind::Lines), [`Binary`](ConflictKind::Binary) and
    /// [`Link`](ConflictKind::Link) the path that the file has now; for
    /// [`AddAdd`](ConflictKind::AddAdd) and [`FileDir`](ConflictKind::FileDir) the one that both
    /// use; for the others the one that it had in the base of the change.
    pub path: String,
    /// What is in the way.
    pub kind: ConflictKind,
    /// The lines, if it is those.
    pub regions: Vec<Region>,
}

/// Why a change is not merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Returned {
    /// Files are in the way, in order of path and kind.
    Conflict(Vec<Conflict>),
    /// A content would come back or would have to be read that was removed. These are the paths in
    /// the change.
    ContentRemoved(Vec<String>),
    /// What comes out is no folder that can be written out.
    InvalidTree(String),
}

/// What came of a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// It is in [`Batch::root`].
    Merged,
    /// It is not, and the batch is as it was.
    Returned(Returned),
}

/// What was merged for one commit: the folder, and how it follows from that of the commit before.
pub struct Batch<'f, 'r> {
    pub(crate) folders: &'f Folders<'r>,
    removed: &'f Removed,
    /// Whether what comes in is new here. Otherwise it was let in already.
    pub(crate) is_new: bool,
    before: TreeRef,
    root: TreeRef,
    /// What each change did to the folder that it found.
    steps: Vec<Step>,
    merged: BTreeSet<String>,
    /// The oids that stand for contents that could not be told.
    unread: BTreeSet<String>,
    /// Where files are gone or replaced that had such a content.
    unsure: BTreeSet<String>,
}

/// A change that is being merged.
#[derive(Default)]
struct Work {
    conflicts: Vec<Conflict>,
    removed: BTreeSet<String>,
    /// The paths in the head of the files that do not merge. Nothing else is said about these.
    contested: BTreeSet<String>,
    /// The paths in the head from which files were taken, to be put back or not.
    taken: BTreeSet<String>,
    /// What is put where, and whether it is a new file.
    placed: BTreeMap<String, (File, bool)>,
    step: Step,
    merged: BTreeSet<String>,
    unread: BTreeSet<String>,
    unsure: BTreeSet<String>,
}

impl Work {
    fn conflict(&mut self, path: &str, kind: ConflictKind, regions: Vec<Region>) {
        self.conflicts.push(Conflict {
            path: path.to_owned(),
            kind,
            regions,
        });
    }

    fn place(&mut self, path: String, file: File, is_new: bool) {
        if self.placed.contains_key(&path) {
            return self.conflict(&path, ConflictKind::AddAdd, Vec::new());
        }
        self.placed.insert(path, (file, is_new));
    }

    /// Note what was found at `path`.
    fn note(&mut self, path: &str, found: Found) {
        match found {
            Found::Conflict(kind, regions) => self.conflict(path, kind, regions),
            Found::Removed => drop(self.removed.insert(path.to_owned())),
            Found::Merged => drop(self.merged.insert(path.to_owned())),
            Found::Unread(oid) => {
                self.merged.insert(path.to_owned());
                self.unread.insert(oid);
            }
            Found::Unsure => drop(self.unsure.insert(path.to_owned())),
        }
    }
}

/// What there is to tell of a file, besides what it is then.
#[derive(Debug, Clone)]
pub(crate) enum Found {
    Conflict(ConflictKind, Vec<Region>),
    /// Its content was removed, or another one that has to be read for it.
    Removed,
    /// Its lines were merged.
    Merged,
    /// The lines were merged before, and what came out cannot be told any more. The blob with this
    /// oid stands for it.
    Unread(String),
    /// It is this one if the commit is right, but that it did not clash cannot be told any more.
    Unsure,
}

/// What reading gave. If it is not `of_change`, but was let in before, what is wrong with it is not
/// the fault of the change.
fn blamed<T>(of_change: bool, read: Result<T, LandError>) -> Result<T, LandError> {
    read.map_err(|e| match e.fault() {
        Fault::Change if !of_change => LandError::Stored(e.to_string()),
        _ => e,
    })
}

/// A file that stands for what comes out if the lines of these are merged.
fn unread(files: [&File; 3]) -> File {
    let from = files.map(|file| format!("{} {}", file.oid, file.digest));
    let digest = sha256_hex(from.join("\n"));
    File {
        kind: EntryKind::File,
        mode: EntryMode::Normal,
        oid: format!("blob_{}", &digest[..32]),
        digest,
    }
}

impl<'f, 'r> Batch<'f, 'r> {
    /// Begin with the folder of the last commit. The changes are new: they are held to all that a
    /// change has to be.
    pub fn new(folders: &'f Folders<'r>, head: &TreeRef, removed: &'f Removed) -> Self {
        Self {
            folders,
            removed,
            is_new: true,
            before: head.clone(),
            root: head.clone(),
            steps: Vec::new(),
            merged: BTreeSet::new(),
            unread: BTreeSet::new(),
            unsure: BTreeSet::new(),
        }
    }

    /// As [`new`](Self::new), for the changes of a commit that is there already. What was removed
    /// since then does not speak against them, and only the contents are read whose lines are
    /// merged. Whether the others are there and are what their hashes say is not looked at:
    /// [`check_commit`](Folders::check_commit) does both.
    ///
    /// If one that is needed was removed, another file stands for what came out, so that
    /// [`root`](Self::root) is not the folder of the commit.
    pub fn again(folders: &'f Folders<'r>, head: &TreeRef, removed: &'f Removed) -> Self {
        Self {
            is_new: false,
            ..Self::new(folders, head, removed)
        }
    }

    /// The folder with all that was merged.
    pub fn root(&self) -> &TreeRef {
        &self.root
    }

    /// Whether `file` stands for a content that could not be told.
    pub(crate) fn is_unread(&self, file: &File) -> bool {
        self.unread.contains(&file.oid)
    }

    pub(crate) fn has_unread(&self) -> bool {
        !self.unread.is_empty()
    }

    /// Whether both sides put the same file somewhere, as far as that can be told.
    pub(crate) fn is_same(&self, there: &File, file: &File) -> bool {
        let is_unread = self.is_unread(there) && (there.kind, there.mode) == (file.kind, file.mode);
        there == file || is_unread
    }

    /// Where files are gone or replaced whose content could not be told.
    pub(crate) fn unsure(&self) -> &BTreeSet<String> {
        &self.unsure
    }

    /// The files whose lines were merged.
    pub fn merged(&self) -> &BTreeSet<String> {
        &self.merged
    }

    /// Which files of the last commit are elsewhere or gone in [`root`](Self::root).
    pub fn step(&self) -> Result<Step, LandError> {
        let all = Steps::new(&self.steps);
        let mut whole = Step::default();
        // A file that is touched for the first time is where the commit had it, if it had it.
        for (n, step) in self.steps.iter().enumerate() {
            let earlier = Steps::new(&self.steps[..n]);
            for path in step.moves.keys().chain(&step.deletes) {
                let Some(path) = earlier.origin(path) else {
                    continue;
                };
                if self.folders.file(&self.before, &path)?.is_none() {
                    continue;
                }
                match all.follow(&path) {
                    None => drop(whole.deletes.insert(path)),
                    Some(to) if to != path => drop(whole.moves.insert(path, to)),
                    Some(_) => {}
                }
            }
        }
        Ok(whole)
    }

    /// Merge one more change. `since` is what the commits after the one that it began with did, up
    /// to the last.
    pub fn add(&mut self, change: &Change, since: &[Step]) -> Result<Outcome, LandError> {
        match self.try_add(change, since) {
            Err(LandError::TooLarge(oid)) => {
                let why = format!("{oid} has more than {MOST_CONTENT} bytes or {MOST_PARTS} parts");
                Ok(Outcome::Returned(Returned::InvalidTree(why)))
            }
            done => done,
        }
    }

    fn try_add(&mut self, change: &Change, since: &[Step]) -> Result<Outcome, LandError> {
        let folders = self.folders;
        folders.hold_to(self.removed);
        for (root, is_of_change) in [
            (&change.base, true),
            (&change.result, true),
            (&self.root, false),
        ] {
            let look = || match folders.summary(root)? {
                Err(why) => Ok(Some(why)),
                Ok(all) if is_of_change => folders.wrong_link(root, &all.links, self.removed, true),
                Ok(_) => Ok(None),
            };
            let why = blamed(root == &change.result, look())?;
            if let Some(why) = why {
                return Ok(Outcome::Returned(Returned::InvalidTree(why)));
            }
        }
        let too_many = || {
            let why = format!("more than {MOST_MERGED_FOLDERS} folders have to be merged");
            Ok(Outcome::Returned(Returned::InvalidTree(why)))
        };
        let steps = since.iter().chain(&self.steps).chain([&change.step]);
        let mut wholes = Wholes::new(self, steps);
        let Some(places) = wholes.places(change)? else {
            return too_many();
        };
        let differing = places.files;
        let mut touched: BTreeSet<&str> = BTreeSet::new();
        touched.extend(change.step.moves.keys().map(String::as_str));
        touched.extend(change.step.deletes.iter().map(String::as_str));
        let old = differing.iter().filter(|(_, (before, _))| before.is_some());
        touched.extend(old.map(|(path, _)| path.as_str()));

        let history = Steps::new(since.iter().chain(&self.steps));
        let own = Steps::new([&change.step]);
        let moved_to: BTreeSet<&str> = change.step.moves.values().map(String::as_str).collect();
        if moved_to.len() != change.step.moves.len() {
            return Err(LandError::Change("two files are moved to one path".into()));
        }

        let mut work = Work::default();
        let mut parts = Vec::new();
        // All in the order of the paths of the files, those in folders as well.
        let mut order: Vec<_> = touched
            .iter()
            .map(|path| ((*path).to_owned(), *path, None))
            .collect();
        order.extend(places.folders.iter().map(|(path, three)| {
            let begin = match path.as_str() {
                "" => String::new(),
                _ => format!("{path}/"),
            };
            (begin, path.as_str(), Some(three))
        }));
        order.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, path, three) in order {
            let Some(three) = three else {
                self.merge_file(change, path, &history, &mut work)?;
                continue;
            };
            match wholes.merge(path, three.clone())? {
                Some(part) => parts.push((path, part)),
                None => return too_many(),
            }
        }
        // At a path that a file was touched at there may be a new one that is just the same.
        let paths: BTreeSet<&str> = differing.keys().map(String::as_str).collect();
        let late = wholes.late.take();
        for path in paths.union(&touched) {
            if late
                .as_ref()
                .is_some_and(|(first, _)| first.as_str() < *path)
            {
                break;
            }
            let is_new = match own.origin(path) {
                None => true,
                Some(from) => folders.file(&change.base, &from)?.is_none(),
            };
            let Some(file) = folders.file(&change.result, path)?.filter(|_| is_new) else {
                continue;
            };
            if self.is_removed(&file)? {
                work.note(path, Found::Removed);
            }
            work.place((*path).to_owned(), file, true);
        }
        if let Some((_, why)) = late {
            return Err(why);
        }
        let mut lefts = BTreeMap::new();
        for (path, part) in parts {
            let mut at = path.to_owned();
            part.tell(&mut at, &mut |path, found| work.note(path, found.clone()));
            lefts.insert(at, part.left.clone());
        }
        self.finish(change, since, work, &lefts)
    }

    /// Whether `file`, which the change brings, was removed. If not, it has to be there, down to the
    /// last part.
    pub(crate) fn is_removed(&self, file: &File) -> Result<bool, LandError> {
        if !self.is_new {
            return Ok(false);
        }
        let is_removed = self.removed.has(file, self.folders)?;
        if !is_removed {
            self.folders.look_at(file)?;
        }
        Ok(is_removed)
    }

    /// Merge the file that was at `path` when the change began.
    fn merge_file(
        &self,
        change: &Change,
        path: &str,
        history: &Steps,
        work: &mut Work,
    ) -> Result<(), LandError> {
        let folders = self.folders;
        let wrong = |why: &str| LandError::Change(format!("{path:?} {why}"));
        let (moves, deletes) = (&change.step.moves, &change.step.deletes);
        if moves.contains_key(path) && (deletes.contains(path) || moves[path] == path) {
            return Err(wrong("is moved, but not to elsewhere"));
        }
        let base = folders.file(&change.base, path)?;
        let base = base.ok_or_else(|| wrong("was not there"))?;
        let ours = match change.step.follow(path) {
            None => None,
            Some(at) => {
                let file = folders.file(&change.result, at)?;
                Some((at, file.ok_or_else(|| LandError::gone(path))?))
            }
        };
        let theirs = match history.follow(path) {
            None => None,
            Some(at) => {
                let file = folders.file(&self.root, &at)?;
                let file = file.ok_or_else(|| LandError::History(at.clone()))?;
                Some((at, file))
            }
        };
        if let Some((at, file)) = &ours
            && !file.has_content_of(&base)
            && self.is_removed(file)?
        {
            work.note(at, Found::Removed);
        }
        let (at, theirs, to, ours) = match (theirs, ours) {
            (None, None) => return Ok(()),
            (Some((at, theirs)), None) => {
                let is_unsure = self.is_unread(&theirs) && theirs.mode == base.mode;
                let kind = match (at != path, theirs == base || is_unsure) {
                    (true, _) => ConflictKind::MoveDelete,
                    (false, false) => ConflictKind::EditDelete,
                    (false, true) => {
                        if is_unsure {
                            work.unsure.insert(at.clone());
                        }
                        work.taken.insert(at.clone());
                        work.step.deletes.insert(at);
                        return Ok(());
                    }
                };
                work.contested.insert(at);
                work.conflict(path, kind, Vec::new());
                return Ok(());
            }
            (None, Some((to, _))) => {
                let kind = match to != path {
                    true => ConflictKind::MoveDelete,
                    false => ConflictKind::EditDelete,
                };
                work.conflict(path, kind, Vec::new());
                return Ok(());
            }
            (Some((at, theirs)), Some((to, ours))) => (at, theirs, to, ours),
        };
        let to = match (at == path, to == path) {
            (true, _) => to.to_owned(),
            (false, true) => at.clone(),
            (false, false) if at == to => at.clone(),
            (false, false) => {
                work.contested.insert(at);
                work.conflict(path, ConflictKind::MoveMove, Vec::new());
                return Ok(());
            }
        };
        let (file, found) = self.merge_both(&base, &theirs, &ours)?;
        if let Some(found) = found {
            let path = match (&file, &found) {
                (Some(_), _) => &to,
                (None, Found::Removed) => change.step.follow(path).unwrap_or(path),
                (None, _) => &at,
            };
            work.note(path, found);
        }
        let Some(file) = file else {
            work.contested.insert(at);
            return Ok(());
        };
        if at != to {
            work.step.moves.insert(at.clone(), to.clone());
        }
        work.taken.insert(at);
        work.place(to, file, false);
        Ok(())
    }

    /// Merge a file that is `theirs` now and `ours` in the change. There is none if it does not
    /// merge.
    pub(crate) fn merge_both(
        &self,
        base: &File,
        theirs: &File,
        ours: &File,
    ) -> Result<(Option<File>, Option<Found>), LandError> {
        let (mut file, found) = self.merge_content(base, theirs, ours)?;
        if let Some(file) = &mut file {
            // There are two modes: if both sides changed it, they agree. A link has none.
            file.mode = match ours.mode == base.mode {
                _ if file.kind == EntryKind::Link => EntryMode::Normal,
                true => theirs.mode,
                false => ours.mode,
            };
        }
        Ok((file, found))
    }

    /// [`merge_both`](Self::merge_both), but for the mode.
    fn merge_content(
        &self,
        base: &File,
        theirs: &File,
        ours: &File,
    ) -> Result<(Option<File>, Option<Found>), LandError> {
        let clash = |kind, regions| Ok((None, Some(Found::Conflict(kind, regions))));
        let stands_for = |file: File| {
            let found = Found::Unread(file.oid.clone());
            Ok((Some(file), Some(found)))
        };
        if ours.has_content_of(base) || ours.has_content_of(theirs) {
            return Ok((Some(theirs.clone()), None));
        }
        if theirs.has_content_of(base) {
            return Ok((Some(ours.clone()), None));
        }
        let is_link = |file: &File| file.kind == EntryKind::Link;
        if self.is_unread(theirs) && is_link(ours) && !is_link(base) {
            return Ok((Some(ours.clone()), Some(Found::Unsure)));
        }
        let all = [base, theirs, ours];
        if all.into_iter().any(is_link) {
            return clash(ConflictKind::Link, Vec::new());
        }
        let mut contents = [None, None, None];
        for (content, file) in contents.iter_mut().zip(all) {
            if self.is_unread(file) {
                return stands_for(unread(all));
            }
            if self.is_new && blamed(file == ours, self.removed.has(file, self.folders))? {
                return Ok((None, Some(Found::Removed)));
            }
            *content = match self.folders.content_up_to(file, MOST_TEXT_BYTES) {
                Err(e) if !self.is_new && self.removed.explains(&e, file) => {
                    return stands_for(unread(all));
                }
                read => blamed(file == ours, read)?,
            };
        }
        let texts = contents
            .each_ref()
            .map(|content| as_text(content.as_ref()?));
        let [Some(base), Some(theirs_text), Some(ours_text)] = texts else {
            return clash(ConflictKind::Binary, Vec::new());
        };
        let merged = match merge_lines(base, theirs_text, ours_text) {
            Ok(merged) => merged,
            Err(regions) => return clash(ConflictKind::Lines, regions),
        };
        let blob = build_blob(merged.as_bytes())?;
        let file = File {
            oid: blob.oid,
            digest: blob.digest,
            ..theirs.clone()
        };
        self.folders.add(blob.records);
        match self.is_new && self.removed.has(&file, self.folders)? {
            true => Ok((None, Some(Found::Removed))),
            false => Ok((Some(file), Some(Found::Merged))),
        }
    }

    /// Put the files where they belong, and look at the folder that comes out.
    fn finish(
        &mut self,
        change: &Change,
        since: &[Step],
        mut work: Work,
        lefts: &BTreeMap<String, Left>,
    ) -> Result<Outcome, LandError> {
        let folders = self.folders;
        let history = Steps::new(since.iter().chain(&self.steps));
        let mut edits: BTreeMap<String, Option<File>> = BTreeMap::new();
        // What does not merge is in the way of nothing else.
        let gone = work.taken.iter().chain(&work.contested);
        edits.extend(gone.map(|path| (path.clone(), None)));
        for (path, (file, is_new)) in std::mem::take(&mut work.placed) {
            let there = match work.taken.contains(&path) {
                true => None,
                false => folders.file(&self.root, &path)?,
            };
            if let Some(there) = there {
                if work.contested.contains(&path) {
                    continue;
                }
                let is_there_new = match history.origin(&path) {
                    None => true,
                    Some(from) => folders.file(&change.base, &from)?.is_none(),
                };
                if !(is_new && is_there_new && self.is_same(&there, &file)) {
                    work.conflict(&path, ConflictKind::AddAdd, Vec::new());
                }
                continue;
            }
            edits.insert(path, Some(file));
        }
        let (root, both) = folders.with(&self.root, &edits, lefts)?;
        for path in both {
            work.conflict(&path, ConflictKind::FileDir, Vec::new());
        }
        if !work.removed.is_empty() {
            let paths = work.removed.into_iter().collect();
            return Ok(Outcome::Returned(Returned::ContentRemoved(paths)));
        }
        if !work.conflicts.is_empty() {
            let mut conflicts = work.conflicts;
            conflicts.sort_by(|a, b| (&a.path, a.kind).cmp(&(&b.path, b.kind)));
            conflicts.dedup();
            return Ok(Outcome::Returned(Returned::Conflict(conflicts)));
        }
        let why = match folders.summary(&root)? {
            Err(why) => Some(why),
            // Those of the change were read before.
            Ok(all) => {
                let why = folders.wrong_link(&root, &all.links, self.removed, false);
                blamed(false, why)?
            }
        };
        if let Some(why) = why {
            return Ok(Outcome::Returned(Returned::InvalidTree(why)));
        }
        let merged = std::mem::take(&mut self.merged);
        self.merged = merged
            .iter()
            .filter_map(|path| work.step.follow(path).map(str::to_owned))
            .chain(work.merged)
            .collect();
        self.unread.extend(work.unread);
        self.unsure.extend(work.unsure);
        self.steps.push(work.step);
        self.root = root;
        Ok(Outcome::Merged)
    }
}
