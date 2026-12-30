//! Writing the files of a view into a directory.
//!
//! Whoever wrote the operations chose the paths, and somebody works in the directory. So nothing is
//! written outside of it, through a symbolic link, or where git and AVCS keep their own, and what
//! is not stored anywhere yet is not overwritten.

use std::collections::{BTreeMap, HashMap, HashSet};

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use avcs_objects::Blob;
use avcs_reducer::{Reduction, SynthBlob, synth_oid};
use avcs_store::lock::LockOptions;
use avcs_store::redaction::purge_tombstone_of;
use avcs_store::{ObjectStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::RepoError;
use crate::read::{Condition, Contents, Inspection, Source, if_present, read, read_typed};
use crate::shared::{Linked, SharedPath, link, shared_paths};
use crate::write::{is_path, oid_of_content, oids_of_content};

/// Which files the last checkout wrote, and what was in them. The reference has the same file.
const RECORD: &str = "projection.json";
/// In a directory that only holds exported files.
const MARKER: &str = ".avcs-workspace";
/// How the name of a file begins that is being written. None of them is ever committed.
pub(crate) const UNFINISHED: &str = ".avcs-tmp-";

/// Why files were not written.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// These files hold something that is not stored. Nothing was changed.
    #[error("{} file(s) have changes that are not committed, such as {}", .0.len(), .0.first().map_or("", |p| p))]
    Changed(Vec<String>),
    /// Something else is where these files belong: a directory with other files, a file in place of
    /// a directory, or a symbolic link in place of one. Nothing was changed.
    #[error("something else is in the way of {} file(s), such as {}", .0.len(), .0.first().map_or("", |p| p))]
    Blocked(Vec<String>),
    /// The content of this file was evicted from this repository by an undo. Nothing was changed.
    #[error(
        "the content of {path} ({oid}) was evicted by {undo}, so there is nothing to write — commit another content, or delete the file"
    )]
    Purged {
        /// The file.
        path: String,
        /// Its blob.
        oid: String,
        /// The undo.
        undo: String,
    },
    /// This directory holds something else than exported files. Nothing was changed.
    #[error("{} is not empty, and was not made by an export", .0.display())]
    NotExported(PathBuf),
    /// A file could not be read or not be written. Some may have been written already.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// Two versions of this file differ in too many lines to tell where each line is from.
    #[error(
        "cannot tell where each line of {path} is from: {operation} changed too much of it at once ({before} lines before, {after} after)"
    )]
    TooManyLines {
        /// The file.
        path: String,
        /// The operation that made the later version.
        operation: String,
        /// How many lines the earlier version has.
        before: usize,
        /// How many lines the later version has.
        after: usize,
    },
    /// The repository could not be read.
    #[error(transparent)]
    Repo(#[from] RepoError),
}

impl CheckoutError {
    /// Whether [`blame_lines_until`](crate::blame_lines_until) was told to stop.
    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::Repo(e) if e.is_stopped())
    }
}

impl From<StoreError> for CheckoutError {
    fn from(e: StoreError) -> Self {
        Self::Repo(e.into())
    }
}

/// What was written, and what was not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Written {
    /// The files of the view that are there now, also those that were there before.
    pub files: Vec<String>,
    /// Files that were not written because no file may have this path here. Tell the user.
    pub unsafe_paths: Vec<String>,
    /// Files that were not written because the file system takes their path for that of another
    /// file, which is there. Tell the user.
    pub same_place: Vec<String>,
    /// Files that the last checkout wrote and are not in this view, but stay because they were
    /// changed since. Tell the user.
    pub kept: Vec<String>,
    /// Files that still hold a content which a redaction evicted from the store since, and were left
    /// as they are. With `force` what is in its place is written instead. Tell the user.
    pub redacted: Vec<String>,
    /// Files of the view that were not written because they are in a shared path. Tell the user.
    pub in_shared: Vec<String>,
    /// The shared paths.
    pub shared: Vec<Linked>,
}

/// Bring the files of `reduction` into `dir`, the working directory of `store`, and take away those
/// that the last checkout wrote and this view does not have.
///
/// If this would overwrite a file that is not stored, nothing is changed, unless `force` is set. A
/// file is stored if it is as the last checkout left it, or if an operation has put this very
/// content there. Everything else in the directory is left alone, also what is in a shared path. Each
/// of these is put there if nothing is.
///
/// A file may still hold a content that a redaction evicted. It is only replaced if `force` is set,
/// since it may be the last copy.
pub fn check_out(
    store: &ObjectStore,
    dir: &Path,
    reduction: &Reduction,
    force: bool,
) -> Result<Written, CheckoutError> {
    let _lock = store.lock("checkout", &LockOptions::default())?;
    let record = Record::read(store)?;
    let mut to = Target::new(store, dir, reduction);
    to.shared = shared_paths(store)?;
    let removed = to.plan(&record, force)?;

    // Until all is done a file may hold the one or the other.
    let mut next = Record {
        version: 1,
        files: reduction.tree.clone(),
        before: record.files,
        absent: Vec::new(),
    };
    next.before.extend(record.before);
    next.write(store)?;
    for path in &removed {
        to.remove(path)?;
    }
    to.leaving.clear();
    let shared = std::mem::take(&mut to.shared);
    let mut written = to.write_all()?;
    let there: HashSet<&String> = written.files.iter().chain(&written.redacted).collect();
    next.files.retain(|path, _| there.contains(path));
    next.before.clear();
    let absent = [
        &written.unsafe_paths,
        &written.same_place,
        &written.in_shared,
    ];
    next.absent = absent.into_iter().flatten().cloned().collect();
    next.write(store)?;
    written.shared = link(store, dir, &shared, &reduction.tree)?;
    Ok(written)
}

/// Write the files of `reduction` into `dir`, which is made if needed, next to what is there. Unlike
/// [`check_out`], this takes nothing away and keeps no record, so `dir` can be any directory that
/// somebody builds or works in.
///
/// If this would overwrite a file that is not stored, nothing is changed, unless `force` is set.
pub fn project(
    store: &ObjectStore,
    dir: &Path,
    reduction: &Reduction,
    force: bool,
) -> Result<Written, CheckoutError> {
    let mut to = Target::new(store, dir, reduction);
    to.shared = shared_paths(store)?;
    to.plan(&Record::default(), force)?;
    fs::create_dir_all(dir).map_err(at(dir))?;
    let shared = std::mem::take(&mut to.shared);
    let mut written = to.write_all()?;
    written.shared = link(store, dir, &shared, &reduction.tree)?;
    Ok(written)
}

/// Write the files of `reduction` into `dir`, which is made if needed. It has to be empty or made by
/// this function before, and then everything in it is replaced.
pub fn export(
    store: &ObjectStore,
    dir: &Path,
    reduction: &Reduction,
) -> Result<Written, CheckoutError> {
    let refused = || CheckoutError::NotExported(dir.to_path_buf());
    let mut to = Target::new(store, dir, reduction);
    to.check_contents(reduction.tree.keys())?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(at(dir)(e)),
        Ok(found) if !found.is_dir() => return Err(refused()),
        Ok(_) => {
            let names = names(dir)?;
            let has = |name: &str| names.iter().any(|n| n == name);
            // A repository is never made by this.
            if !names.is_empty() && (!has(MARKER) || has(".avcs") || has(".git")) {
                return Err(refused());
            }
            for name in &names {
                let path = dir.join(name);
                let kind = fs::symlink_metadata(&path).map_err(at(&path))?;
                let gone = match kind.is_dir() {
                    true => fs::remove_dir_all(&path),
                    false => fs::remove_file(&path),
                };
                gone.map_err(at(&path))?;
            }
        }
    }
    fs::create_dir_all(dir).map_err(at(dir))?;
    let marker = dir.join(MARKER);
    let text = format!("materialized {}\n", reduction.tree_hash);
    fs::write(&marker, text).map_err(at(&marker))?;
    to.todo = reduction.tree.keys().map(String::as_str).collect();
    to.write_all()
}

/// The content of the file at `path` of a view, or `None` if the view has no such file. What an undo
/// evicted is an error, as [`export`] has it.
pub fn file_content(
    store: &ObjectStore,
    reduction: &Reduction,
    path: &str,
) -> Result<Option<Vec<u8>>, CheckoutError> {
    if !reduction.tree.contains_key(path) {
        return Ok(None);
    }
    Tree { store, reduction }.content(path).map(Some)
}

/// See [`RECORD`].
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(default)]
    version: u32,
    /// Path to blob oid.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// What the files held before a checkout that did not come to its end.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub before: BTreeMap<String, String>,
    /// The files of the view that could not be there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
}

impl Record {
    /// One that cannot be read is as good as none: every file is taken for the user's.
    pub fn read(store: &ObjectStore) -> Result<Self, CheckoutError> {
        let raw = store.read_aux(RECORD)?;
        Ok(raw
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default())
    }

    fn write(&self, store: &ObjectStore) -> Result<(), CheckoutError> {
        let raw = serde_json::to_vec(self).expect("text can be written as JSON");
        Ok(store.write_aux(RECORD, &raw)?)
    }

    /// What this file may have been left with.
    fn of(&self, path: &str) -> impl Iterator<Item = &String> {
        self.files
            .get(path)
            .into_iter()
            .chain(self.before.get(path))
    }
}

/// Which file it is, however it is called.
#[cfg(unix)]
pub(crate) type Id = (u64, u64);
#[cfg(not(unix))]
pub(crate) type Id = String;

#[cfg(unix)]
pub(crate) fn id(_: &Path, found: &Metadata) -> Id {
    use std::os::unix::fs::MetadataExt;
    (found.dev(), found.ino())
}

#[cfg(not(unix))]
pub(crate) fn id(path: &Path, _: &Metadata) -> Id {
    path.to_string_lossy().to_lowercase()
}

/// What is at a path.
enum Place {
    /// Nothing, or only what is going to be removed.
    Free,
    /// A file, or a symbolic link, which is not followed.
    File(Metadata),
    /// Something that is not a file, or a file or a symbolic link where a directory has to be. With
    /// the file that it is.
    Blocked(Option<Id>),
    /// No file of this file system can have this path.
    Impossible,
}

/// The files of a view.
#[derive(Clone, Copy)]
pub(crate) struct Tree<'a> {
    pub store: &'a ObjectStore,
    pub reduction: &'a Reduction,
}

impl<'a> Tree<'a> {
    /// Whether `content` is what the view has at `path`.
    pub fn is_wanted(&self, path: &str, content: &[u8]) -> Result<bool, CheckoutError> {
        let oid = match self.merged(path) {
            Some(SynthBlob::Merged(merged)) => return Ok(merged == content),
            Some(SynthBlob::Same(oid)) => oid,
            None => self.oid(path),
        };
        if oid_of_content(content)? == oid {
            return Ok(true);
        }
        match self.stored(path, oid) {
            Err(CheckoutError::Purged { .. }) => Ok(false),
            stored => Ok(stored? == content),
        }
    }

    /// Whether a redaction put something else in place of `content`, which [is
    /// wanted](Self::is_wanted) at `path`. `named` has the blobs that [redactions name](named).
    pub fn is_redacted(
        &self,
        path: &str,
        content: &[u8],
        named: &HashSet<String>,
    ) -> Result<bool, CheckoutError> {
        let oid = match self.merged(path) {
            Some(SynthBlob::Merged(_)) => return Ok(false),
            Some(SynthBlob::Same(oid)) => oid,
            None => self.oid(path),
        };
        // Nothing has to be read again for the other files.
        if named.is_empty() || !oids_of_content(content)?.iter().any(|o| named.contains(o)) {
            return Ok(false);
        }
        // What is damaged, missing or evicted by an undo cannot be written in place of the file.
        Ok(self.stored(path, oid).is_ok_and(|there| there != content))
    }

    /// Whether `content` is what `oid` stands for, or was put in place of it, at `path`.
    pub fn is_content(&self, path: &str, oid: &str, content: &[u8]) -> bool {
        // What is not the content of its oid was put in place of it, or cannot be told.
        oid_of_content(content).is_ok_and(|stored| stored == oid)
            || synth_oid(content) == oid
            || self.stored(path, oid).is_ok_and(|was| was == content)
    }

    pub fn oid(&self, path: &str) -> &'a str {
        &self.reduction.tree[path]
    }

    /// The content that a merge left at `path`.
    pub fn merged(&self, path: &str) -> Option<&'a SynthBlob> {
        self.reduction.synth_blobs.get(self.oid(path))
    }

    /// The content of the view at `path`.
    pub fn content(&self, path: &str) -> Result<Vec<u8>, CheckoutError> {
        match self.merged(path) {
            Some(SynthBlob::Merged(content)) => Ok(content.clone()),
            Some(SynthBlob::Same(oid)) => self.stored(path, oid),
            None => self.stored(path, self.oid(path)),
        }
    }

    /// The content `oid`, which belongs at `path`.
    pub fn stored(&self, path: &str, oid: &str) -> Result<Vec<u8>, CheckoutError> {
        let source = Source::new(self.store);
        // Reading it does not tell whether it is the right one.
        if Inspection::default().content(source, oid)? == Condition::Damaged {
            // An undo puts something else in its place, which must not get into a file.
            let blob: Blob = read_typed(source, oid, "blob")?;
            let mut all = vec![blob];
            for part in all[0].chunks.clone().unwrap_or_default() {
                all.push(read_typed(source, &part, "blob")?);
            }
            return Err(match all.iter().find_map(purge_tombstone_of) {
                Some(undo) => CheckoutError::Purged {
                    path: path.to_owned(),
                    oid: oid.to_owned(),
                    undo: undo.to_owned(),
                },
                None => RepoError::Mismatch(oid.to_owned()).into(),
            });
        }
        Ok(Contents::default().content(source, oid)?)
    }
}

/// The blobs that a redaction in `store` names, whether it counts or not.
fn named(store: &ObjectStore) -> Result<HashSet<String>, CheckoutError> {
    let source = Source::new(store);
    let mut named = HashSet::new();
    for oid in source.oids("redaction")? {
        // What cannot be read has evicted nothing that could be told from damage.
        if let Ok(Some(redaction)) = if_present(read(source, &oid))
            && let Some(blob) = redaction.str_field("blobOid")
        {
            named.insert(blob.to_owned());
        }
    }
    Ok(named)
}

struct Target<'a> {
    dir: &'a Path,
    tree: Tree<'a>,
    /// What is in these is neither written nor removed.
    shared: Vec<SharedPath>,
    /// The files that go away.
    leaving: HashSet<Id>,
    /// The files that stay or were written, by what they are.
    taken: HashMap<Id, String>,
    /// The paths that have to be written.
    todo: Vec<&'a str>,
    written: Written,
}

impl<'a> Target<'a> {
    fn new(store: &'a ObjectStore, dir: &'a Path, reduction: &'a Reduction) -> Self {
        Self {
            dir,
            tree: Tree { store, reduction },
            shared: Vec::new(),
            leaving: HashSet::new(),
            taken: HashMap::new(),
            todo: Vec::new(),
            written: Written::default(),
        }
    }

    /// Look at every file and change none. Returns those to remove.
    fn plan(&mut self, record: &Record, force: bool) -> Result<Vec<String>, CheckoutError> {
        let tree = &self.tree.reduction.tree;
        let known: Vec<&String> = record.files.keys().chain(record.before.keys()).collect();
        let mut removed = Vec::new();
        let is_shared = |path: &str| self.shared.iter().any(|one| one.has(path));
        let (shared, own): (Vec<&String>, Vec<_>) = tree.keys().partition(|p| is_shared(p));
        self.written.in_shared = shared.into_iter().cloned().collect();
        let gone = known.iter().filter(|p| !tree.contains_key(**p));
        let gone: Vec<_> = gone.filter(|p| !is_shared(p)).collect();
        for path in gone {
            let full = self.dir.join(path);
            if !is_safe(path) || removed.contains(*path) {
                continue;
            }
            let Place::File(found) = self.look(path)? else {
                continue;
            };
            if found.is_file() && self.is_left(record, path, &fs::read(&full).map_err(at(&full))?) {
                self.leaving.insert(id(&full, &found));
                removed.push((*path).clone());
            } else {
                self.written.kept.push((*path).clone());
            }
        }

        // Where two paths are one, the file that is there belongs to the one it was written for.
        let is_known: HashSet<&String> = known.into_iter().collect();
        let (first, then): (Vec<&String>, _) = own.into_iter().partition(|p| is_known.contains(p));
        let (mut changed, mut blocked) = (Vec::new(), Vec::new());
        let named = named(self.tree.store)?;
        for path in first.into_iter().chain(then) {
            if !is_safe(path) {
                self.written.unsafe_paths.push(path.clone());
                continue;
            }
            let full = self.dir.join(path);
            let found = match self.look(path)? {
                Place::Free => {
                    self.todo.push(path);
                    continue;
                }
                Place::Impossible => {
                    self.written.unsafe_paths.push(path.clone());
                    continue;
                }
                Place::Blocked(by) => {
                    match by.is_some_and(|by| self.taken.contains_key(&by)) {
                        true => self.written.same_place.push(path.clone()),
                        false => blocked.push(path.clone()),
                    }
                    continue;
                }
                Place::File(found) => found,
            };
            let id = id(&full, &found);
            if self.is_other(&full, &id)? {
                self.written.same_place.push(path.clone());
                continue;
            }
            self.taken.insert(id, path.clone());
            if found.is_file() {
                let content = fs::read(&full).map_err(at(&full))?;
                if self.tree.is_wanted(path, &content)? {
                    let is_redacted = self.tree.is_redacted(path, &content, &named)?;
                    if !is_redacted || !force {
                        let to = match is_redacted {
                            true => &mut self.written.redacted,
                            false => &mut self.written.files,
                        };
                        to.push(path.clone());
                        continue;
                    }
                } else if !force
                    && !self.is_left(record, path, &content)
                    && !self.is_stored(path, &content)?
                {
                    changed.push(path.clone());
                    continue;
                }
            } else if !force {
                changed.push(path.clone());
                continue;
            }
            self.todo.push(path);
        }
        if !blocked.is_empty() {
            return Err(CheckoutError::Blocked(blocked));
        }
        if !changed.is_empty() {
            return Err(CheckoutError::Changed(changed));
        }
        self.check_contents(self.todo.iter().copied())?;
        Ok(removed)
    }

    /// What is at `path`, which is [safe](is_safe). No symbolic link is followed below the directory.
    fn look(&self, path: &str) -> Result<Place, CheckoutError> {
        let mut full = self.dir.to_path_buf();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            full.push(part);
            let found = match fs::symlink_metadata(&full) {
                Ok(found) => found,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Place::Free),
                Err(e) if is_impossible(&e) => return Ok(Place::Impossible),
                Err(e) => return Err(at(&full)(e)),
            };
            let id = id(&full, &found);
            if self.leaving.contains(&id) {
                return Ok(Place::Free);
            }
            let is_last = parts.peek().is_none();
            if found.is_dir() {
                if is_last && !self.gets_empty(&full)? {
                    return Ok(Place::Blocked(None));
                }
            } else if !is_last || !(found.is_file() || found.is_symlink()) {
                return Ok(Place::Blocked(Some(id)));
            } else {
                return Ok(Place::File(found));
            }
        }
        Ok(Place::Free)
    }

    /// Whether nothing stays in the directory `dir`. An empty one that somebody made is no loss.
    fn gets_empty(&self, dir: &Path) -> Result<bool, CheckoutError> {
        for name in names(dir)? {
            let path = dir.join(name);
            let found = fs::symlink_metadata(&path).map_err(at(&path))?;
            let goes = match found.is_dir() {
                true => self.gets_empty(&path)?,
                false => self.leaving.contains(&id(&path, &found)),
            };
            if !goes {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the file `id`, found at `full`, is that of another path of the view. Two names of one
    /// file that are both in the directory are different files to whoever wrote them.
    fn is_other(&self, full: &Path, id: &Id) -> Result<bool, CheckoutError> {
        if !self.taken.contains_key(id) {
            return Ok(false);
        }
        let dir = full.parent().unwrap_or(self.dir);
        let is_listed = names(dir)?
            .iter()
            .any(|n| Some(n.as_os_str()) == full.file_name());
        Ok(!is_listed)
    }

    /// Whether the last checkout left `content` at `path`.
    fn is_left(&self, record: &Record, path: &str, content: &[u8]) -> bool {
        record
            .of(path)
            .any(|oid| self.tree.is_content(path, oid, content))
    }

    /// Whether some operation has put `content` at `path`, so that it can be found again.
    fn is_stored(&self, path: &str, content: &[u8]) -> Result<bool, CheckoutError> {
        let source = Source::new(self.tree.store);
        let blob = oid_of_content(content)?;
        if !source.has(&blob)? {
            return Ok(false);
        }
        // An undo may have evicted it, and then the file is the last copy.
        if !self
            .tree
            .stored(path, &blob)
            .is_ok_and(|there| there == content)
        {
            return Ok(false);
        }
        for oid in self.tree.store.read_entity_index(&format!("file:{path}"))? {
            let Ok(Some(op)) = if_present(read(source, &oid)) else {
                continue;
            };
            let body = op.get("body");
            if body.and_then(|b| b.str_field("blobOid")) == Some(&blob) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fail before anything is changed if one of `paths` has no content that can be written.
    fn check_contents(
        &self,
        paths: impl Iterator<Item = impl AsRef<str>>,
    ) -> Result<(), CheckoutError> {
        for path in paths.filter(|p| is_safe(p.as_ref())) {
            if !matches!(self.tree.merged(path.as_ref()), Some(SynthBlob::Merged(_))) {
                self.tree.content(path.as_ref())?;
            }
        }
        Ok(())
    }

    /// Remove the file at `path`, and the directories that this leaves empty.
    fn remove(&self, path: &str) -> Result<(), CheckoutError> {
        let full = self.dir.join(path);
        match fs::remove_file(&full) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(at(&full)(e)),
            _ => (),
        }
        let above = full.ancestors().skip(1);
        for dir in above.take_while(|d| *d != self.dir) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
        Ok(())
    }

    fn write_all(mut self) -> Result<Written, CheckoutError> {
        for path in std::mem::take(&mut self.todo) {
            if !is_safe(path) {
                self.written.unsafe_paths.push(path.to_owned());
                continue;
            }
            let full = self.dir.join(path);
            // The file systems tells which paths are one only once the files are there.
            let old = match self.look(path)? {
                Place::Free => None,
                Place::File(found) => {
                    let id = id(&full, &found);
                    let is_own = self.taken.get(&id).is_some_and(|p| p == path);
                    if !is_own && self.is_other(&full, &id)? {
                        self.written.same_place.push(path.to_owned());
                        continue;
                    }
                    Some((id, found))
                }
                Place::Impossible => {
                    self.written.unsafe_paths.push(path.to_owned());
                    continue;
                }
                Place::Blocked(Some(by)) if self.taken.contains_key(&by) => {
                    self.written.same_place.push(path.to_owned());
                    continue;
                }
                Place::Blocked(_) => return Err(CheckoutError::Blocked(vec![path.to_owned()])),
            };
            let content = self.tree.content(path)?;
            match put(self.dir, path, &content, old.as_ref().map(|o| &o.1)) {
                Ok(()) => (),
                Err(e) if is_impossible(&e.1) => {
                    self.written.unsafe_paths.push(path.to_owned());
                    continue;
                }
                Err((at, source)) => return Err(CheckoutError::Io { path: at, source }),
            }
            // The next file may get the number that this one had.
            if let Some((id, _)) = old {
                self.taken.remove(&id);
            }
            let found = fs::symlink_metadata(&full).map_err(at(&full))?;
            self.taken.insert(id(&full, &found), path.to_owned());
            self.written.files.push(path.to_owned());
        }
        let all = &mut self.written;
        for paths in [
            &mut all.files,
            &mut all.unsafe_paths,
            &mut all.same_place,
            &mut all.kept,
            &mut all.redacted,
        ] {
            paths.sort();
        }
        Ok(self.written)
    }
}

/// Write `content` to `path` below `dir`, in place of `old`, whose permissions it gets. The file
/// is never there in part, and a symbolic link is replaced instead of being followed.
fn put(
    dir: &Path,
    path: &str,
    content: &[u8],
    old: Option<&Metadata>,
) -> Result<(), (PathBuf, io::Error)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let fail = |at: &Path| {
        let at = at.to_path_buf();
        move |e| (at, e)
    };
    let full = dir.join(path);
    let (above, _) = path.rsplit_once('/').unwrap_or(("", path));
    let mut parent = dir.to_path_buf();
    for part in above.split('/').filter(|p| !p.is_empty()) {
        parent.push(part);
        match fs::create_dir(&parent) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(fail(&parent)(e)),
            _ => (),
        }
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let new = parent.join(format!("{UNFINISHED}{}-{n}", std::process::id()));
    let write = || {
        let mut file: File = OpenOptions::new().write(true).create_new(true).open(&new)?;
        file.write_all(content)?;
        if let Some(old) = old.filter(|o| o.is_file()) {
            file.set_permissions(old.permissions())?;
        }
        drop(file);
        fs::rename(&new, &full)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&new);
        fail(&full)(e)
    })
}

/// Whether a file of a view may be written to `path`: as when an operation is written, and in a way
/// that means the same on every system. `\` separates names on some, `C:` leads elsewhere, and
/// some leave out characters or endings, so that another name is `.git`.
pub(crate) fn is_safe(path: &str) -> bool {
    let is_ignored = |c: &char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    // Where case does not matter, these are the letters outside of ASCII that equal one of it.
    let folded = |c: char| match c {
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        c => c,
    };
    let is_own = |name: &str| {
        let name = name.chars().filter(|c| !is_ignored(c));
        let name: String = name.map(folded).collect();
        let name = name.split(':').next().unwrap_or_default();
        let name = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        [".git", ".avcs", "git~1", "avcs~1", MARKER].contains(&name.as_str())
    };
    let is_drive = |name: &str| {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.next() == Some(':')
    };
    is_path(path)
        && !path.contains('\\')
        && !(cfg!(windows) && path.contains(':'))
        && !path.split('/').any(|name| is_own(name) || is_drive(name))
}

/// Whether the file system has no such names: they are too long, or have characters it refuses.
fn is_impossible(e: &io::Error) -> bool {
    // EILSEQ on macOS has no kind of its own.
    e.kind() == ErrorKind::InvalidFilename
        || (cfg!(target_os = "macos") && e.raw_os_error() == Some(92))
}

pub(crate) fn names(dir: &Path) -> Result<Vec<std::ffi::OsString>, CheckoutError> {
    let entries = fs::read_dir(dir).map_err(at(dir))?;
    entries
        .map(|e| e.map(|e| e.file_name()).map_err(at(dir)))
        .collect()
}

pub(crate) fn at(path: &Path) -> impl Fn(io::Error) -> CheckoutError {
    move |source| CheckoutError::Io {
        path: path.to_path_buf(),
        source,
    }
}
