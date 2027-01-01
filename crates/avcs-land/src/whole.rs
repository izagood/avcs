//! Merging folders as a whole.
//!
//! The folder that a change began with, the one that it ends with and the one that there is now are
//! gone through together. Where only one side changed a folder it is taken as it is, and the same
//! three folders are merged once, wherever they are. Only in folders on the way to a file that was
//! moved or deleted each file is followed by itself.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_objects::tree::{Differing, EntryKind, MOST_ENTRIES, TreeRef};

use crate::folders::{Differences, Names, file_of, folder_entry, folder_of, join};
use crate::merge::{Batch, Change, ConflictKind, Found};
use crate::{LandError, Step};

/// How many folders a change may have at most that have to be put together anew, because it began
/// with another one than there is now and ends with a third. The same three count once.
pub const MOST_MERGED_FOLDERS: usize = 100_000;

/// Folders with fewer names are read again sooner than they are kept.
const FEWEST_KEPT: usize = 100;

/// A folder in the base of a change, in its result and in the head, as far as there is one.
pub(crate) type Three = [Option<TreeRef>; 3];

/// What there is at the path of a folder.
#[derive(Debug, Clone, Default)]
pub(crate) enum Left {
    #[default]
    Nothing,
    Folder(TreeRef),
    /// Something that was not put together, as the change does not merge.
    Something,
}

impl From<Option<TreeRef>> for Left {
    fn from(folder: Option<TreeRef>) -> Self {
        folder.map_or(Self::Nothing, Self::Folder)
    }
}

/// What came of three folders, wherever they are.
#[derive(Debug, Default)]
pub(crate) struct Part {
    pub left: Left,
    /// By the names of the files.
    found: Vec<(String, Found)>,
    /// The folders in it of which there is something to tell.
    below: Vec<(String, Rc<Part>)>,
}

impl Part {
    fn is_quiet(&self) -> bool {
        self.found.is_empty() && self.below.is_empty()
    }

    /// Tell what was found, with the paths that it has if the folder is at `path`.
    pub(crate) fn tell(&self, path: &mut String, each: &mut impl FnMut(&str, &Found)) {
        let end = path.len();
        let enter = |path: &mut String, name: &str| {
            path.truncate(end);
            if end > 0 {
                path.push('/');
            }
            path.push_str(name);
        };
        for (name, found) in &self.found {
            enter(path, name);
            each(path, found);
        }
        for (name, part) in &self.below {
            enter(path, name);
            part.tell(path, each);
        }
        path.truncate(end);
    }
}

/// Where a change has something to merge.
pub(crate) struct Places {
    /// The files that it has otherwise, in the folders where each is followed by itself.
    pub files: Differences,
    /// The folders to merge as a whole, by path.
    pub folders: BTreeMap<String, Three>,
}

/// The folders of one change while they are merged. Nothing of it is kept for another one: what
/// comes out also depends on what was removed.
pub(crate) struct Wholes<'b, 'f, 'r> {
    batch: &'b Batch<'f, 'r>,
    /// The folders on the way to files that were moved or deleted.
    followed: HashSet<&'b str>,
    known: HashMap<Three, Rc<Part>>,
    /// What is in folders that can be among many different three.
    names: HashMap<TreeRef, Rc<Names>>,
    /// Those that were put together anew.
    anew: HashSet<Three>,
    /// The first new file that could not be read, and why. What is wrong with any other file comes
    /// before it.
    pub late: Option<(String, LandError)>,
}

impl<'b, 'f, 'r> Wholes<'b, 'f, 'r> {
    /// `steps` are all that say where files of the change or of the head came from.
    pub(crate) fn new(batch: &'b Batch<'f, 'r>, steps: impl Iterator<Item = &'b Step>) -> Self {
        let mut followed = HashSet::new();
        for step in steps {
            let moved = step.moves.iter().flat_map(|(from, to)| [from, to]);
            for path in moved.chain(&step.deletes) {
                let mut path = path.as_str();
                while let Some((folder, _)) = path.rsplit_once('/') {
                    // Those around it are there as well.
                    if !followed.insert(folder) {
                        break;
                    }
                    path = folder;
                }
                followed.insert("");
            }
        }
        Self {
            batch,
            followed,
            known: HashMap::new(),
            names: HashMap::new(),
            anew: HashSet::new(),
            late: None,
        }
    }

    /// Note that `three` are put together, and tell whether those are too many.
    fn is_too_many(&mut self, three: &Three) -> bool {
        // With files that stand for others, folders differ that did not when the change came in. All
        // others are the same as they were then.
        let [_, _, theirs] = three;
        if theirs
            .as_ref()
            .is_some_and(|theirs| self.batch.folders.has_unread(theirs))
        {
            return false;
        }
        self.anew.insert(three.clone());
        self.anew.len() > MOST_MERGED_FOLDERS
    }

    /// Whether to keep what is in `folder`. One that is split is better compared part by part.
    fn is_kept(&self, folder: &TreeRef) -> bool {
        let count = self.batch.folders.count(folder);
        count.is_some_and(|count| (FEWEST_KEPT..=MOST_ENTRIES).contains(&count))
    }

    fn names(&mut self, folder: &TreeRef) -> Result<Rc<Names>, LandError> {
        if let Some(names) = self.names.get(folder) {
            return Ok(names.clone());
        }
        let names = Rc::new(self.batch.folders.names_once(folder)?);
        if self.is_kept(folder) {
            self.names.insert(folder.clone(), names.clone());
        }
        Ok(names)
    }

    /// The names that two folders do not have alike.
    fn differing(
        &mut self,
        a: Option<&TreeRef>,
        b: Option<&TreeRef>,
    ) -> Result<Vec<Differing>, LandError> {
        let (Some(a), Some(b)) = (a, b) else {
            return self.batch.folders.differing(a, b);
        };
        if !self.is_kept(a) || !self.is_kept(b) {
            return self.batch.folders.differing(Some(a), Some(b));
        }
        let (a, b) = (self.names(a)?, self.names(b)?);
        let old = a.iter().map(|(name, entry)| (Some(entry), b.get(name)));
        let new = b.iter().filter(|(name, _)| !a.contains_key(*name));
        let all = old.chain(new.map(|(_, entry)| (None, Some(entry))));
        let differing = all.filter(|(a, b)| a != b);
        Ok(differing.map(|(a, b)| (a.cloned(), b.cloned())).collect())
    }

    /// Find what `change` has to merge; `None` if it is too much.
    pub(crate) fn places(&mut self, change: &Change) -> Result<Option<Places>, LandError> {
        let folders = self.batch.folders;
        let mut places = Places {
            files: Differences::new(),
            folders: BTreeMap::new(),
        };
        let roots = [&change.base, &change.result, self.batch.root()];
        let mut left = vec![(String::new(), roots.map(|root| Some(root.clone())))];
        while let Some((path, three)) = left.pop() {
            let [base, ours, theirs] = &three;
            if base == ours {
                continue;
            }
            if !self.followed.contains(path.as_str()) {
                places.folders.insert(path, three);
                continue;
            }
            if theirs != base && theirs != ours && self.is_too_many(&three) {
                return Ok(None);
            }
            for (base, ours) in folders.differing(base.as_ref(), ours.as_ref())? {
                let Some(entry) = base.as_ref().or(ours.as_ref()) else {
                    continue;
                };
                let (name, path) = (&entry.name, join(&path, &entry.name));
                let inner = [&base, &ours].map(|entry| entry.as_ref().and_then(folder_of));
                if inner != [None, None] {
                    let [base, ours] = inner;
                    let theirs = folders.entry_in(theirs.as_ref(), name)?;
                    let theirs = theirs.as_ref().and_then(folder_of);
                    left.push((path.clone(), [base, ours, theirs]));
                }
                let files = [&base, &ours].map(|entry| entry.as_ref().and_then(file_of));
                if files != [None, None] {
                    let [base, ours] = files;
                    places.files.insert(path, (base, ours));
                }
            }
        }
        Ok(Some(places))
    }

    /// Merge the folder at `path`, in which nothing was moved or deleted; `None` if that are too
    /// many.
    ///
    /// The files are gone through in the order of their paths, so that of several errors it is
    /// always the first.
    pub(crate) fn merge(
        &mut self,
        path: &str,
        three: Three,
    ) -> Result<Option<Rc<Part>>, LandError> {
        let batch = self.batch;
        let folders = batch.folders;
        let [base, ours, theirs] = three;
        let only = |left: Option<TreeRef>| {
            let left = left.into();
            Ok(Some(Rc::new(Part {
                left,
                ..Part::default()
            })))
        };
        if base == ours {
            return only(theirs);
        }
        // Then it comes out as the change has it, and is only looked at.
        let is_taken = theirs == base || theirs == ours;
        let theirs = if is_taken { base.clone() } else { theirs };
        let three = [base, ours, theirs];
        if let Some(known) = self.known.get(&three) {
            return Ok(Some(known.clone()));
        }
        let [base, ours, theirs] = &three;
        if is_taken && folders.is_looked_at(base, ours) {
            return only(ours.clone());
        }
        if !is_taken && self.is_too_many(&three) {
            return Ok(None);
        }

        let differing = self.differing(base.as_ref(), ours.as_ref())?;
        let mut names = match theirs {
            Some(theirs) if !is_taken => (*self.names(theirs)?).clone(),
            _ => Names::new(),
        };
        // The files and the folders at each name, first as they are now.
        let mut now = Vec::with_capacity(differing.len());
        let mut order = Vec::with_capacity(differing.len());
        for (n, (base, ours)) in differing.iter().enumerate() {
            let Some(name) = base.as_ref().or(ours.as_ref()).map(|entry| &entry.name) else {
                continue;
            };
            let both = [base, ours].map(Option::as_ref).into_iter().flatten();
            for entry in both {
                let is_folder = entry.kind == EntryKind::Dir;
                let key = if is_folder {
                    format!("{name}/")
                } else {
                    name.clone()
                };
                order.push((key, n, is_folder));
            }
            let theirs = match is_taken {
                true => base.as_ref(),
                false => names.get(name),
            };
            let folder = Left::from(theirs.and_then(folder_of));
            now.push((name, theirs.and_then(file_of), folder));
        }
        order.sort();
        order.dedup();

        let mut part = Part::default();
        for (_, n, is_folder) in order {
            let (base, ours) = &differing[n];
            let (name, file, folder) = &mut now[n];
            let path = join(path, name);
            if is_folder {
                let theirs = match folder {
                    Left::Folder(folder) => Some(folder.clone()),
                    _ => None,
                };
                let [base, ours] = [base, ours].map(|entry| entry.as_ref().and_then(folder_of));
                let Some(inner) = self.merge(&path, [base, ours, theirs])? else {
                    return Ok(None);
                };
                *folder = inner.left.clone();
                if !inner.is_quiet() {
                    part.below.push((name.clone(), inner));
                }
                continue;
            }
            let mut found = |found| part.found.push((name.clone(), found));
            let [base, ours] = [base, ours].map(|entry| entry.as_ref().and_then(file_of));
            match (base, ours) {
                (Some(_), None) => return Err(LandError::gone(&path)),
                (Some(base), Some(ours)) => {
                    let theirs = file.take().ok_or(LandError::History(path))?;
                    if !ours.has_content_of(&base) && batch.is_removed(&ours)? {
                        found(Found::Removed);
                    }
                    let (merged, what) = batch.merge_both(&base, &theirs, &ours)?;
                    *file = merged;
                    what.into_iter().for_each(found);
                }
                (None, Some(ours)) => {
                    // After one that cannot be read the others do not matter.
                    if self.late.is_none() {
                        match batch.is_removed(&ours) {
                            Ok(true) => found(Found::Removed),
                            Ok(false) => {}
                            Err(e) => self.late = Some((path, e)),
                        }
                    }
                    match file {
                        None => *file = Some(ours),
                        Some(there) if batch.is_same(there, &ours) => {}
                        Some(_) => found(Found::Conflict(ConflictKind::AddAdd, Vec::new())),
                    }
                }
                (None, None) => {}
            }
        }

        if is_taken {
            part.left = ours.clone().into();
            if batch.is_new && part.is_quiet() && self.late.is_none() {
                folders.set_looked_at(base, ours);
            }
        } else {
            let mut is_whole = true;
            for (name, file, folder) in now {
                names.remove(name);
                let entry = match (file, folder) {
                    (Some(_), Left::Folder(_) | Left::Something) => {
                        let clash = Found::Conflict(ConflictKind::FileDir, Vec::new());
                        part.found.push((name.clone(), clash));
                        continue;
                    }
                    (Some(file), Left::Nothing) => file.entry(name),
                    (None, Left::Folder(folder)) => folder_entry(name, folder),
                    (None, Left::Something) => {
                        is_whole = false;
                        continue;
                    }
                    (None, Left::Nothing) => continue,
                };
                names.insert(name.clone(), entry);
            }
            let is_empty = is_whole && names.is_empty();
            let stops =
                |(_, found): &(_, Found)| matches!(found, Found::Conflict(..) | Found::Removed);
            part.left = match is_whole && !part.found.iter().any(stops) {
                _ if is_empty => Left::Nothing,
                true => Left::Folder(folders.build(names.into_values().collect())?),
                false => Left::Something,
            };
        }
        let part = Rc::new(part);
        self.known.insert(three, part.clone());
        Ok(Some(part))
    }
}
