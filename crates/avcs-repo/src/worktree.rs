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
use crate::write::{is_path, oid_of_content};

/// Which files the last checkout wrote, and what was in them. The reference has the same file.
const RECORD: &str = "projection.json";
/// In a directory that only holds exported files.
const MARKER: &str = ".avcs-workspace";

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
    /// The repository could not be read.
    #[error(transparent)]
    Repo(#[from] RepoError),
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
}

/// Bring the files of `reduction` into `dir`, the working directory of `store`, and take away those
/// that the last checkout wrote and this view does not have.
///
/// If this would overwrite a file that is not stored, nothing is changed, unless `force` is set. A
/// file is stored if it is as the last checkout left it, or if an operation has put this very
/// content there. Everything else in the directory is left alone.
pub fn check_out(
    store: &ObjectStore,
    dir: &Path,
    reduction: &Reduction,
    force: bool,
) -> Result<Written, CheckoutError> {
    let _lock = store.lock("checkout", &LockOptions::default())?;
    let record = Record::read(store)?;
    let mut to = Target::new(store, dir, reduction);
    let removed = to.plan(&record, force)?;

    // Until all is done a file may hold the one or the other.
    let mut next = Record {
        version: 1,
        files: reduction.tree.clone(),
        before: record.files,
    };
    next.before.extend(record.before);
    next.write(store)?;
    for path in &removed {
        to.remove(path)?;
    }
    to.leaving.clear();
    let written = to.write_all()?;
    let there: HashSet<&String> = written.files.iter().collect();
    next.files.retain(|path, _| there.contains(path));
    next.before.clear();
    next.write(store)?;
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

/// See [`RECORD`].
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    version: u32,
    /// Path to blob oid.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// What the files held before a checkout that did not come to its end.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    before: BTreeMap<String, String>,
}

impl Record {
    /// One that cannot be read is as good as none: every file is taken for the user's.
    fn read(store: &ObjectStore) -> Result<Self, CheckoutError> {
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
type Id = (u64, u64);
#[cfg(not(unix))]
type Id = String;

#[cfg(unix)]
fn id(_: &Path, found: &Metadata) -> Id {
    use std::os::unix::fs::MetadataExt;
    (found.dev(), found.ino())
}

#[cfg(not(unix))]
fn id(path: &Path, _: &Metadata) -> Id {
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

struct Target<'a> {
    store: &'a ObjectStore,
    dir: &'a Path,
    reduction: &'a Reduction,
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
            store,
            dir,
            reduction,
            leaving: HashSet::new(),
            taken: HashMap::new(),
            todo: Vec::new(),
            written: Written::default(),
        }
    }

    /// Look at every file and change none. Returns those to remove.
    fn plan(&mut self, record: &Record, force: bool) -> Result<Vec<String>, CheckoutError> {
        let tree = &self.reduction.tree;
        let known: Vec<&String> = record.files.keys().chain(record.before.keys()).collect();
        let mut removed = Vec::new();
        for path in known.iter().filter(|p| !tree.contains_key(**p)) {
            let full = self.dir.join(path);
            if !is_safe(path) || removed.contains(*path) {
                continue;
            }
            let Place::File(found) = self.look(path)? else {
                continue;
            };
            if found.is_file()
                && self.is_left(record, path, &fs::read(&full).map_err(at(&full))?)?
            {
                self.leaving.insert(id(&full, &found));
                removed.push((*path).clone());
            } else {
                self.written.kept.push((*path).clone());
            }
        }

        // Where two paths are one, the file that is there belongs to the one it was written for.
        let is_known: HashSet<&String> = known.into_iter().collect();
        let (first, then): (Vec<&String>, _) = tree.keys().partition(|p| is_known.contains(p));
        let (mut changed, mut blocked) = (Vec::new(), Vec::new());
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
                if self.is_wanted(path, &content)? {
                    self.written.files.push(path.clone());
                    continue;
                }
                if !force
                    && !self.is_left(record, path, &content)?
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

    /// Whether `content` is what the view has at `path`.
    fn is_wanted(&self, path: &str, content: &[u8]) -> Result<bool, CheckoutError> {
        if let Some(SynthBlob::Merged(merged)) = self.merged(path) {
            return Ok(merged == content);
        }
        let oid = self.oid(path);
        Ok(oid_of_content(content)? == oid || self.stored(path, oid)? == content)
    }

    /// Whether the last checkout left `content` at `path`.
    fn is_left(&self, record: &Record, path: &str, content: &[u8]) -> Result<bool, CheckoutError> {
        let (stored, merged) = (oid_of_content(content)?, synth_oid(content));
        for oid in record.of(path) {
            // What is not the content of its oid was put in place of it, or cannot be told.
            if *oid == stored
                || *oid == merged
                || self.stored(path, oid).is_ok_and(|was| was == content)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether some operation has put `content` at `path`, so that it can be found again.
    fn is_stored(&self, path: &str, content: &[u8]) -> Result<bool, CheckoutError> {
        let source = Source::new(self.store);
        let blob = oid_of_content(content)?;
        if !source.has(&blob)? {
            return Ok(false);
        }
        // An undo may have evicted it, and then the file is the last copy.
        if !self.stored(path, &blob).is_ok_and(|there| there == content) {
            return Ok(false);
        }
        for oid in self.store.read_entity_index(&format!("file:{path}"))? {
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

    fn oid(&self, path: &str) -> &'a str {
        &self.reduction.tree[path]
    }

    /// The content that a merge left at `path`.
    fn merged(&self, path: &str) -> Option<&'a SynthBlob> {
        self.reduction.synth_blobs.get(self.oid(path))
    }

    /// The content of the view at `path`.
    fn content(&self, path: &str) -> Result<Vec<u8>, CheckoutError> {
        match self.merged(path) {
            Some(SynthBlob::Merged(content)) => Ok(content.clone()),
            Some(SynthBlob::Same(oid)) => self.stored(path, oid),
            None => self.stored(path, self.oid(path)),
        }
    }

    /// The content `oid`, which belongs at `path`.
    fn stored(&self, path: &str, oid: &str) -> Result<Vec<u8>, CheckoutError> {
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

    /// Fail before anything is changed if one of `paths` has no content that can be written.
    fn check_contents(
        &self,
        paths: impl Iterator<Item = impl AsRef<str>>,
    ) -> Result<(), CheckoutError> {
        for path in paths.filter(|p| is_safe(p.as_ref())) {
            if !matches!(self.merged(path.as_ref()), Some(SynthBlob::Merged(_))) {
                self.content(path.as_ref())?;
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
            let content = self.content(path)?;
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
    // Nothing that begins like this is ever committed.
    let new = parent.join(format!(".avcs-tmp-{}-{n}", std::process::id()));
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
fn is_safe(path: &str) -> bool {
    let is_ignored = |c: &char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let is_own = |name: &str| {
        let name: String = name.chars().filter(|c| !is_ignored(c)).collect();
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

fn names(dir: &Path) -> Result<Vec<std::ffi::OsString>, CheckoutError> {
    let entries = fs::read_dir(dir).map_err(at(dir))?;
    entries
        .map(|e| e.map(|e| e.file_name()).map_err(at(dir)))
        .collect()
}

fn at(path: &Path) -> impl Fn(io::Error) -> CheckoutError {
    move |source| CheckoutError::Io {
        path: path.to_path_buf(),
        source,
    }
}
