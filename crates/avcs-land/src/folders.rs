//! Reading folders, comparing them, and building new ones from them.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::Value;
use avcs_objects::tree::{
    EntryKind, EntryMode, TreeEntry, TreeError, TreeRef, build_tree, differing_names, read_folder,
};

use crate::LandError;
use crate::links::Link;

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
    files: u64,
    /// How many folders are in each other below this one.
    depth: usize,
    /// How long the longest path is from here.
    path_bytes: usize,
    pub links: Vec<Link>,
}

type Names = BTreeMap<String, TreeEntry>;
/// The files that two folders do not have alike, by path.
pub(crate) type Differences = BTreeMap<String, (Option<File>, Option<File>)>;

/// The folders of a repository, with what was found out about them. Whoever merges more than once
/// keeps it: then only the folders that changed are looked at again.
pub struct Folders<'r> {
    records: &'r dyn Records,
    /// What was built here and is not stored yet.
    built: RefCell<HashMap<String, Value>>,
    names: RefCell<HashMap<TreeRef, Rc<Names>>>,
    summaries: RefCell<HashMap<TreeRef, Rc<Summary>>>,
}

fn join(folder: &str, name: &str) -> String {
    match folder {
        "" => name.to_owned(),
        _ => format!("{folder}/{name}"),
    }
}

/// What to do in a folder: to the name itself, and to what is below it.
#[derive(Default)]
struct Edit<'e> {
    here: Option<Option<&'e File>>,
    below: Vec<(&'e str, Option<&'e File>)>,
}

impl<'r> Folders<'r> {
    /// The folders that `records` has.
    pub fn new(records: &'r dyn Records) -> Self {
        Self {
            records,
            built: RefCell::default(),
            names: RefCell::default(),
            summaries: RefCell::default(),
        }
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
        let entries = self.reading(|read| read_folder(folder, read))?;
        let names: Names = entries.into_iter().map(|e| (e.name.clone(), e)).collect();
        let names = Rc::new(names);
        self.names
            .borrow_mut()
            .insert(folder.clone(), names.clone());
        Ok(names)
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

    /// The files that differ between `a` and `b`.
    pub(crate) fn differences(&self, a: &TreeRef, b: &TreeRef) -> Result<Differences, LandError> {
        self.differences_of(Some(a), b)
    }

    /// All files in `root`, as if they differed from nothing.
    pub(crate) fn files(&self, root: &TreeRef) -> Result<Differences, LandError> {
        self.differences_of(None, root)
    }

    fn differences_of(&self, a: Option<&TreeRef>, b: &TreeRef) -> Result<Differences, LandError> {
        let mut found = Differences::new();
        let mut left = vec![(String::new(), a.cloned(), Some(b.clone()))];
        while let Some((path, a, b)) = left.pop() {
            let names = self.reading(|read| differing_names(a.as_ref(), b.as_ref(), read))?;
            for (a, b) in names {
                let Some(entry) = a.as_ref().or(b.as_ref()) else {
                    continue;
                };
                let path = join(&path, &entry.name);
                let folders = (
                    a.as_ref().and_then(folder_of),
                    b.as_ref().and_then(folder_of),
                );
                if folders != (None, None) {
                    left.push((path.clone(), folders.0, folders.1));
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
        let too_many_links = || Err(format!("more than {MOST_LINKS} links"));
        if depth > MOST_DEPTH {
            return Ok(too_deep());
        }
        if let Some(known) = self.summaries.borrow().get(folder) {
            return Ok(match depth + known.depth > MOST_DEPTH {
                true => too_deep(),
                false => Ok(known.clone()),
            });
        }
        let mut all = Summary {
            files: 0,
            depth: 0,
            path_bytes: 0,
            links: Vec::new(),
        };
        // Not kept: only a few folders are looked at by name.
        for entry in self.reading(|read| read_folder(folder, read))? {
            let name = entry.name.len();
            let Some(inner) = folder_of(&entry) else {
                all.files += 1;
                all.path_bytes = all.path_bytes.max(name);
                if let (EntryKind::Link, Some(file)) = (entry.kind, file_of(&entry)) {
                    all.links.push(Link {
                        path: entry.name,
                        file,
                    });
                }
                continue;
            };
            let inner = match self.summary_at(&inner, depth + 1)? {
                Ok(inner) => inner,
                Err(why) => return Ok(Err(why)),
            };
            all.files += inner.files;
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
        let all = Rc::new(all);
        let mut summaries = self.summaries.borrow_mut();
        summaries.insert(folder.clone(), all.clone());
        Ok(Ok(all))
    }

    /// The folder `root` with other files at some paths, and the paths at which there would be both
    /// a file and a folder. If there are any, the folder is of no use.
    pub(crate) fn with(
        &self,
        root: &TreeRef,
        edits: &BTreeMap<String, Option<File>>,
    ) -> Result<(TreeRef, Vec<String>), LandError> {
        let edits = edits.iter().map(|(path, file)| (&**path, file.as_ref()));
        let mut both = Vec::new();
        let new = self.with_below(Some(root), "", edits.collect(), &mut both)?;
        let new = match new {
            Some(new) => new,
            None => self.build(Vec::new())?,
        };
        Ok((new, both))
    }

    fn build(&self, entries: Vec<TreeEntry>) -> Result<TreeRef, LandError> {
        let built = build_tree(entries)?;
        self.add(built.records);
        Ok(built.root)
    }

    /// [`with`](Self::with) for one folder at `path`; `None` if nothing is left in it. It calls
    /// itself once for each name in a path.
    fn with_below(
        &self,
        folder: Option<&TreeRef>,
        path: &str,
        edits: Vec<(&str, Option<&File>)>,
        both: &mut Vec<String>,
    ) -> Result<Option<TreeRef>, LandError> {
        let mut names = match folder {
            Some(folder) => (*self.names(folder)?).clone(),
            None => Names::new(),
        };
        let mut by_name: BTreeMap<&str, Edit> = BTreeMap::new();
        for (path, file) in edits {
            match path.split_once('/') {
                Some((name, rest)) => by_name.entry(name).or_default().below.push((rest, file)),
                None => by_name.entry(path).or_default().here = Some(file),
            }
        }
        for (name, edit) in by_name {
            let path = join(path, name);
            let now = names.remove(name);
            let folder = now.as_ref().and_then(folder_of);
            let folder = match edit.below.is_empty() {
                true => folder,
                false => self.with_below(folder.as_ref(), &path, edit.below, both)?,
            };
            let file = match edit.here {
                Some(file) => file.cloned(),
                None => now.as_ref().and_then(file_of),
            };
            let entry = |kind, mode, oid, digest| TreeEntry {
                name: name.to_owned(),
                kind,
                oid,
                mode,
                digest,
            };
            let entry = match (file, folder) {
                (Some(_), Some(_)) => {
                    both.push(path);
                    continue;
                }
                (Some(f), None) => entry(f.kind, f.mode, f.oid, f.digest),
                (None, Some(f)) => entry(EntryKind::Dir, EntryMode::Normal, f.oid, f.digest),
                (None, None) => continue,
            };
            names.insert(name.to_owned(), entry);
        }
        match names.is_empty() {
            true => Ok(None),
            false => Ok(Some(self.build(names.into_values().collect())?)),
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
