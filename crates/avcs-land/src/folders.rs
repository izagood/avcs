//! Reading folders, comparing them, and building new ones from them.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::Value;
use avcs_objects::tree::{
    Differing, EntryKind, EntryMode, TreeEntry, TreeError, TreeRef, build_tree, differing_names,
    read_folder,
};

use crate::content::Known;
use crate::links::{Link, Targets};
use crate::whole::Left;
use crate::{Batch, Change, LandError, Outcome, Removed};

/// How many files a repository has at most. Folders can have the same folder in them many times,
/// so that few records make more files than can be gone through.
pub const MOST_FILES: u64 = 1_000_000;
/// How many folders are in each other at most.
pub const MOST_DEPTH: usize = 128;
/// How long the path of a file is at most, in bytes.
pub const MOST_PATH_BYTES: usize = 1024;
/// How many of the files are links at most.
pub const MOST_LINKS: usize = 10_000;

/// Where records are read from.
pub trait Records {
    /// The record at `oid`, a tree or a blob, or `None` if it is not there or was evicted.
    fn record(&self, oid: &str) -> Result<Option<Value>, LandError>;
}

/// A file or a link, without its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// What it is; never a folder.
    pub kind: EntryKind,
    /// Whether it is executable.
    pub mode: EntryMode,
    /// The blob with the content or the target.
    pub oid: String,
    /// The SHA-256 of that.
    pub digest: String,
}

impl File {
    /// Whether both have the same content, however executable they are.
    pub(crate) fn has_content_of(&self, other: &Self) -> bool {
        (self.kind, &self.oid, &self.digest) == (other.kind, &other.oid, &other.digest)
    }

    pub(crate) fn entry(self, name: &str) -> TreeEntry {
        TreeEntry {
            name: name.to_owned(),
            kind: self.kind,
            oid: self.oid,
            mode: self.mode,
            digest: self.digest,
        }
    }
}

pub(crate) fn folder_entry(name: &str, folder: TreeRef) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: EntryKind::Dir,
        oid: folder.oid,
        mode: EntryMode::Normal,
        digest: folder.digest,
    }
}

pub(crate) fn file_of(entry: &TreeEntry) -> Option<File> {
    (entry.kind != EntryKind::Dir).then(|| File {
        kind: entry.kind,
        mode: entry.mode,
        oid: entry.oid.clone(),
        digest: entry.digest.clone(),
    })
}

pub(crate) fn folder_of(entry: &TreeEntry) -> Option<TreeRef> {
    (entry.kind == EntryKind::Dir).then(|| TreeRef {
        oid: entry.oid.clone(),
        digest: entry.digest.clone(),
    })
}

/// What is known of a folder with all that is in it.
#[derive(Debug)]
pub(crate) struct Summary {
    /// How many names there are in the folder itself.
    names: usize,
    files: u64,
    /// How many folders are in each other below this one.
    depth: usize,
    /// How long the longest path is from here.
    path_bytes: usize,
    pub links: Vec<Link>,
    /// Whether a file in it stands for a content that could not be told.
    has_unread: bool,
}

pub(crate) type Names = BTreeMap<String, TreeEntry>;
/// The files that two folders do not have alike, by path.
pub(crate) type Differences = BTreeMap<String, (Option<File>, Option<File>)>;

/// The folders that a change began and ended with of which all new files were looked at, and what was
/// removed then: with anything else removed they have to be looked at again.
#[derive(Default)]
struct LookedAt {
    removed: Removed,
    folders: HashSet<[Option<TreeRef>; 2]>,
}

/// The folders of a repository, with what was found out about them. Whoever merges more than once
/// keeps it: then only the folders that changed are looked at again.
pub struct Folders<'r> {
    records: &'r dyn Records,
    /// What was built here and is not stored yet.
    built: RefCell<HashMap<String, Value>>,
    /// The oids that stand for contents that could not be told. They are not stored.
    unread: RefCell<HashSet<String>>,
    names: RefCell<HashMap<TreeRef, Rc<Names>>>,
    summaries: RefCell<HashMap<TreeRef, Rc<Summary>>>,
    looked_at: RefCell<LookedAt>,
    /// The contents that were read as a whole.
    pub(crate) contents: RefCell<Known>,
    pub(crate) targets: RefCell<Targets>,
}

pub(crate) fn join(folder: &str, name: &str) -> String {
    match folder {
        "" => name.to_owned(),
        _ => format!("{folder}/{name}"),
    }
}

/// What to put at a path, whatever else is there.
#[derive(Clone, Copy)]
enum Put<'e> {
    File(Option<&'e File>),
    Folder(&'e Left),
}

/// What to do in a folder: to the name itself, and to what is below it.
#[derive(Default)]
struct Edit<'e> {
    file: Option<Option<&'e File>>,
    folder: Option<&'e Left>,
    below: Vec<(&'e str, Put<'e>)>,
}

/// What is known of a folder with these `entries`, given what is known of those in it and the blobs
/// that are `unread`.
fn summarize(
    entries: &[TreeEntry],
    unread: &HashSet<String>,
    inner_of: impl Fn(&TreeRef) -> Result<Result<Rc<Summary>, String>, LandError>,
) -> Result<Result<Summary, String>, LandError> {
    let too_many_links = || Err(format!("more than {MOST_LINKS} links"));
    let mut all = Summary {
        names: entries.len(),
        files: 0,
        depth: 0,
        path_bytes: 0,
        links: Vec::new(),
        has_unread: false,
    };
    for entry in entries {
        let name = entry.name.len();
        let Some(inner) = folder_of(entry) else {
            all.files += 1;
            all.has_unread |= unread.contains(&entry.oid);
            all.path_bytes = all.path_bytes.max(name);
            if let (EntryKind::Link, Some(file)) = (entry.kind, file_of(entry)) {
                all.links.push(Link {
                    path: entry.name.clone(),
                    file,
                });
            }
            continue;
        };
        let inner = match inner_of(&inner)? {
            Ok(inner) => inner,
            Err(why) => return Ok(Err(why)),
        };
        // Only the topmost folder may be.
        if inner.files == 0 {
            return Ok(Err("a folder in it is empty".into()));
        }
        all.files += inner.files;
        all.has_unread |= inner.has_unread;
        // Before the links of all of them are put together.
        if all.files > MOST_FILES {
            break;
        }
        if all.links.len() + inner.links.len() > MOST_LINKS {
            return Ok(too_many_links());
        }
        all.depth = all.depth.max(inner.depth + 1);
        all.path_bytes = all.path_bytes.max(name + 1 + inner.path_bytes);
        all.links.extend(inner.links.iter().map(|link| Link {
            path: join(&entry.name, &link.path),
            file: link.file.clone(),
        }));
    }
    if all.files > MOST_FILES {
        return Ok(Err(format!("more than {MOST_FILES} files")));
    }
    if all.links.len() > MOST_LINKS {
        return Ok(too_many_links());
    }
    if all.path_bytes > MOST_PATH_BYTES {
        return Ok(Err(format!(
            "a path is longer than {MOST_PATH_BYTES} bytes"
        )));
    }
    Ok(Ok(all))
}

impl<'r> Folders<'r> {
    /// The folders that `records` has.
    pub fn new(records: &'r dyn Records) -> Self {
        Self {
            records,
            built: RefCell::default(),
            unread: RefCell::default(),
            names: RefCell::default(),
            summaries: RefCell::default(),
            looked_at: RefCell::default(),
            contents: RefCell::default(),
            targets: RefCell::default(),
        }
    }

    /// Merge `change` into the folder that it began with. What is read for this is kept, so that
    /// merging it into another one does not have to do it again. This can be done while the change
    /// waits for others; whether it merges, [`Batch::add`] tells.
    pub fn prepare(&self, change: &Change, removed: &Removed) -> Result<Outcome, LandError> {
        Batch::new(self, &change.base, removed).add(change, &[])
    }

    /// Keep only what holds if these are the contents that were removed.
    pub(crate) fn hold_to(&self, removed: &Removed) {
        let mut looked_at = self.looked_at.borrow_mut();
        if looked_at.removed != *removed {
            *looked_at = LookedAt {
                removed: removed.clone(),
                folders: HashSet::new(),
            };
        }
    }

    /// Whether the files in `to` that are not in `from` are known to be there, not to be removed,
    /// and to replace none that is gone.
    pub(crate) fn is_looked_at(&self, from: &Option<TreeRef>, to: &Option<TreeRef>) -> bool {
        let looked_at = self.looked_at.borrow();
        looked_at.folders.contains(&[from.clone(), to.clone()])
    }

    pub(crate) fn set_looked_at(&self, from: &Option<TreeRef>, to: &Option<TreeRef>) {
        let mut looked_at = self.looked_at.borrow_mut();
        looked_at.folders.insert([from.clone(), to.clone()]);
    }

    pub(crate) fn record(&self, oid: &str) -> Result<Option<Value>, LandError> {
        if let Some(record) = self.built.borrow().get(oid) {
            return Ok(Some(record.clone()));
        }
        self.records.record(oid)
    }

    pub(crate) fn add(&self, records: impl IntoIterator<Item = (String, Value)>) {
        self.built.borrow_mut().extend(records);
    }

    /// Note that the blob at `oid` stands for a content that could not be told. This has to be done
    /// before a folder is built with it.
    pub(crate) fn set_unread(&self, oid: &str) {
        self.unread.borrow_mut().insert(oid.to_owned());
    }

    /// Whether there is such a file anywhere in `folder`, which was looked at before.
    pub(crate) fn has_unread(&self, folder: &TreeRef) -> bool {
        let summaries = self.summaries.borrow();
        summaries.get(folder).is_some_and(|all| all.has_unread)
    }

    /// Read trees with `read`, which can only fail as a tree does.
    fn reading<T>(
        &self,
        read: impl FnOnce(
            &mut dyn FnMut(&str) -> Result<Option<Value>, TreeError>,
        ) -> Result<T, TreeError>,
    ) -> Result<T, LandError> {
        let mut failed = None;
        let done = read(&mut |oid| {
            self.record(oid).or_else(|e| {
                failed = Some(e);
                Ok(None)
            })
        });
        match failed {
            Some(e) => Err(e),
            None => Ok(done?),
        }
    }

    fn names(&self, folder: &TreeRef) -> Result<Rc<Names>, LandError> {
        if let Some(names) = self.names.borrow().get(folder) {
            return Ok(names.clone());
        }
        let names = Rc::new(self.names_once(folder)?);
        self.names
            .borrow_mut()
            .insert(folder.clone(), names.clone());
        Ok(names)
    }

    /// How many names there are in `folder`, if it was looked at before.
    pub(crate) fn count(&self, folder: &TreeRef) -> Option<usize> {
        self.summaries.borrow().get(folder).map(|all| all.names)
    }

    /// What is in `folder`, for who does not need it again.
    pub(crate) fn names_once(&self, folder: &TreeRef) -> Result<Names, LandError> {
        if let Some(names) = self.names.borrow().get(folder) {
            return Ok((**names).clone());
        }
        let entries = self.reading(|read| read_folder(folder, read))?;
        Ok(entries.into_iter().map(|e| (e.name.clone(), e)).collect())
    }

    /// The names that two folders do not have alike.
    pub(crate) fn differing(
        &self,
        a: Option<&TreeRef>,
        b: Option<&TreeRef>,
    ) -> Result<Vec<Differing>, LandError> {
        self.reading(|read| differing_names(a, b, read))
    }

    /// What has this name in `folder`; nothing if that is no folder.
    pub(crate) fn entry_in(
        &self,
        folder: Option<&TreeRef>,
        name: &str,
    ) -> Result<Option<TreeEntry>, LandError> {
        match folder {
            Some(folder) => Ok(self.names(folder)?.get(name).cloned()),
            None => Ok(None),
        }
    }

    /// The file or link at `path` in `root`.
    pub fn file(&self, root: &TreeRef, path: &str) -> Result<Option<File>, LandError> {
        let mut folder = Some(root.clone());
        let mut names = path.split('/').peekable();
        while let Some(name) = names.next() {
            let entry = self.entry_in(folder.as_ref(), name)?;
            if names.peek().is_none() {
                return Ok(entry.as_ref().and_then(file_of));
            }
            folder = entry.as_ref().and_then(folder_of);
        }
        Ok(None)
    }

    /// The files that differ between `a` and `b`; all files in `b` if there is no `a`.
    pub(crate) fn differences(
        &self,
        a: Option<&TreeRef>,
        b: &TreeRef,
    ) -> Result<Differences, LandError> {
        self.differences_of(a, b, false)
    }

    /// As [`differences`](Self::differences), but where the same two folders are at several paths,
    /// only those at the first.
    pub(crate) fn first_differences(
        &self,
        a: Option<&TreeRef>,
        b: &TreeRef,
    ) -> Result<Differences, LandError> {
        self.differences_of(a, b, true)
    }

    fn differences_of(
        &self,
        a: Option<&TreeRef>,
        b: &TreeRef,
        is_once: bool,
    ) -> Result<Differences, LandError> {
        let mut found = Differences::new();
        let mut seen = HashSet::new();
        // By what the paths in them begin with: the first two are at the first path.
        let mut left = BTreeMap::from([(String::new(), (a.cloned(), Some(b.clone())))]);
        while let Some((path, (a, b))) = left.pop_first() {
            if is_once && !seen.insert((a.clone(), b.clone())) {
                continue;
            }
            for (a, b) in self.differing(a.as_ref(), b.as_ref())? {
                let Some(entry) = a.as_ref().or(b.as_ref()) else {
                    continue;
                };
                let path = format!("{path}{}", entry.name);
                let folders = (
                    a.as_ref().and_then(folder_of),
                    b.as_ref().and_then(folder_of),
                );
                if folders != (None, None) {
                    left.insert(format!("{path}/"), folders);
                }
                let files = (a.as_ref().and_then(file_of), b.as_ref().and_then(file_of));
                if files != (None, None) {
                    found.insert(path, files);
                }
            }
        }
        Ok(found)
    }

    /// Look at all that is in `root`, unless that was done before. `Err` within is why it is not a
    /// folder that can be merged or written out.
    pub(crate) fn summary(&self, root: &TreeRef) -> Result<Result<Rc<Summary>, String>, LandError> {
        self.summary_at(root, 0)
    }

    fn summary_at(
        &self,
        folder: &TreeRef,
        depth: usize,
    ) -> Result<Result<Rc<Summary>, String>, LandError> {
        let too_deep = || Err(format!("more than {MOST_DEPTH} folders are in each other"));
        if depth > MOST_DEPTH {
            return Ok(too_deep());
        }
        if let Some(known) = self.summaries.borrow().get(folder) {
            return Ok(match depth + known.depth > MOST_DEPTH {
                true => too_deep(),
                false => Ok(known.clone()),
            });
        }
        // Not kept: only a few folders are looked at by name.
        let entries = self.reading(|read| read_folder(folder, read))?;
        let all = match summarize(&entries, &self.unread.borrow(), |inner| {
            self.summary_at(inner, depth + 1)
        })? {
            Ok(all) => Rc::new(all),
            Err(why) => return Ok(Err(why)),
        };
        let mut summaries = self.summaries.borrow_mut();
        summaries.insert(folder.clone(), all.clone());
        Ok(Ok(all))
    }

    /// The folder `root` with other files and folders at some paths, and the paths at which there
    /// would be both a file and a folder. If there are any, the folder is of no use.
    pub(crate) fn with(
        &self,
        root: &TreeRef,
        files: &BTreeMap<String, Option<File>>,
        folders: &BTreeMap<String, Left>,
    ) -> Result<(TreeRef, Vec<String>), LandError> {
        let files = files.iter();
        let files = files.map(|(path, file)| (&**path, Put::File(file.as_ref())));
        let folders = folders.iter();
        let folders = folders.map(|(path, folder)| (&**path, Put::Folder(folder)));
        let mut both = Vec::new();
        let new = match folders.clone().next() {
            Some(("", Put::Folder(new))) => new.clone(),
            _ => self.with_below(Some(root), "", files.chain(folders).collect(), &mut both)?,
        };
        let new = match new {
            Left::Folder(new) => new,
            Left::Nothing => self.build(Vec::new())?,
            // It does not merge.
            Left::Something => root.clone(),
        };
        Ok((new, both))
    }

    pub(crate) fn build(&self, entries: Vec<TreeEntry>) -> Result<TreeRef, LandError> {
        // It does not have to be read again to be looked at, if all in it was. If something is wrong
        // with it, `summary` tells in its own order.
        let known = |inner: &TreeRef| {
            let known = self.summaries.borrow().get(inner).cloned();
            Ok(known.ok_or_else(String::new))
        };
        let all = summarize(&entries, &self.unread.borrow(), known)?;
        let built = build_tree(entries)?;
        self.add(built.records);
        if let Ok(all) = all {
            let mut summaries = self.summaries.borrow_mut();
            summaries.insert(built.root.clone(), Rc::new(all));
        }
        Ok(built.root)
    }

    /// [`with`](Self::with) for one folder at `path`. It calls itself once for each name in a path.
    fn with_below(
        &self,
        folder: Option<&TreeRef>,
        path: &str,
        edits: Vec<(&str, Put)>,
        both: &mut Vec<String>,
    ) -> Result<Left, LandError> {
        let mut names = match folder {
            Some(folder) => (*self.names(folder)?).clone(),
            None => Names::new(),
        };
        let mut by_name: BTreeMap<&str, Edit> = BTreeMap::new();
        for (path, put) in edits {
            match path.split_once('/') {
                Some((name, rest)) => by_name.entry(name).or_default().below.push((rest, put)),
                None => {
                    let edit = by_name.entry(path).or_default();
                    match put {
                        Put::File(file) => edit.file = Some(file),
                        Put::Folder(folder) => edit.folder = Some(folder),
                    }
                }
            }
        }
        let mut is_whole = true;
        for (name, edit) in by_name {
            let path = join(path, name);
            let now = names.remove(name);
            let folder = now.as_ref().and_then(folder_of);
            let folder = match edit.folder {
                Some(folder) => folder.clone(),
                None if edit.below.is_empty() => folder.into(),
                None => self.with_below(folder.as_ref(), &path, edit.below, both)?,
            };
            let file = match edit.file {
                Some(file) => file.cloned(),
                None => now.as_ref().and_then(file_of),
            };
            let entry = match (file, folder) {
                (Some(_), Left::Folder(_) | Left::Something) => {
                    both.push(path);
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
            names.insert(name.to_owned(), entry);
        }
        match (is_whole, names.is_empty()) {
            (false, _) => Ok(Left::Something),
            (true, true) => Ok(Left::Nothing),
            (true, false) => Ok(Left::Folder(self.build(names.into_values().collect())?)),
        }
    }

    /// The records that were built here and that `root` needs: those to store before it is used.
    pub fn built(&self, root: &TreeRef) -> BTreeMap<String, Value> {
        let built = self.built.borrow();
        let mut needed = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut left = vec![root.oid.as_str()];
        while let Some(oid) = left.pop() {
            // What was not built here refers to nothing that was.
            let Some((oid, record)) = built.get_key_value(oid) else {
                continue;
            };
            if !seen.insert(oid) {
                continue;
            }
            needed.insert(oid.clone(), record.clone());
            for list in ["entries", "parts", "chunks"] {
                let Some(Value::Arr(items)) = record.get(list) else {
                    continue;
                };
                left.extend(
                    items
                        .iter()
                        .filter_map(|i| i.as_str().or(i.str_field("oid"))),
                );
            }
        }
        needed
    }
}
