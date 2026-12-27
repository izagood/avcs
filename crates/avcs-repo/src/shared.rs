//! Directories that are not part of any view but that every working directory has, like what an
//! installer fills. Each has caches in the store, one for each state of the files that decide what
//! belongs in it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use avcs_core::{Value, canonicalize, sha256_hex};
use avcs_reducer::cmp_utf16;
use avcs_store::lock::LockOptions;
use avcs_store::{ObjectStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::read::workspace_names;
use crate::view::{FoldOptions, fold_view};
use crate::worktree::{UNFINISHED, at, is_safe};
use crate::write::{WriteError, is_path};
use crate::{CheckoutError, RepoError};

const CONFIG: &str = "shared-paths.json";
/// Where the caches are, in the store.
const CACHES: &str = "shared";
/// The cache of what no file decides on.
const UNKEYED: &str = "unkeyed";

/// How a working directory gets a shared path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedMode {
    /// As a symbolic link to the cache.
    #[default]
    Symlink,
    /// As a copy of its own.
    Copy,
}

/// A directory that is shared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedPath {
    /// Where it is in a working directory.
    pub path: String,
    /// The files of the view that decide what belongs in it. If there are none, all have one cache.
    #[serde(default)]
    pub key_from: Vec<String>,
    /// How a working directory gets it.
    #[serde(default)]
    pub mode: SharedMode,
}

impl SharedPath {
    /// Fails unless `path` is that of a directory that a working directory can have.
    pub fn new(path: &str, key_from: Vec<String>, mode: SharedMode) -> Result<Self, WriteError> {
        let path = plain(path);
        if !is_path(&path) || path.starts_with(".avcs") || path != path.trim() {
            return Err(WriteError::Path(path));
        }
        Ok(Self {
            path,
            key_from,
            mode,
        })
    }

    /// Whether the file `path` is in this directory, or in its place.
    pub(crate) fn has(&self, path: &str) -> bool {
        let below = path.strip_prefix(self.path.as_str());
        below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// The name of the cache that goes with these files.
    fn key(&self, tree: &BTreeMap<String, String>) -> Result<String, RepoError> {
        let mut files: Vec<&String> = self.key_from.iter().collect();
        if files.is_empty() {
            return Ok(UNKEYED.to_owned());
        }
        files.sort_by(|a, b| cmp_utf16(a, b));
        files.dedup();
        // One that is not there counts as empty.
        let content = |path: &String| tree.get(path).cloned().unwrap_or_default();
        let named = files.into_iter().map(|p| vec![p.clone(), content(p)]);
        let named: Vec<Vec<String>> = named.collect();
        let text =
            canonicalize(&Value::from(serde_json::json!(named))).map_err(StoreError::from)?;
        Ok(sha256_hex(text)[..32].to_owned())
    }
}

fn plain(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_owned()
}

#[derive(Serialize, Deserialize)]
struct Config {
    version: u32,
    shared: Vec<SharedPath>,
}

/// The shared paths of a repository. Fails if what is stored does not tell them, since a cache that
/// is in use would seem to be left over.
pub fn shared_paths(store: &ObjectStore) -> Result<Vec<SharedPath>, RepoError> {
    let Some(raw) = store.read_aux(CONFIG)? else {
        return Ok(Vec::new());
    };
    let config: Config =
        serde_json::from_slice(&raw).map_err(|e| RepoError::malformed(CONFIG, e))?;
    let checked = config.shared.into_iter().map(|one| {
        SharedPath::new(&one.path, one.key_from, one.mode)
            .map_err(|e| RepoError::malformed(CONFIG, e))
    });
    checked.collect()
}

/// Share a path from now on, instead of one that has the same `path`.
pub fn share(store: &ObjectStore, new: SharedPath) -> Result<(), RepoError> {
    change(store, |all| {
        all.retain(|one| one.path != new.path);
        all.push(new);
    })
}

/// Do not share `path` any more. Returns whether it was shared. Its caches stay.
pub fn unshare(store: &ObjectStore, path: &str) -> Result<bool, RepoError> {
    let path = plain(path);
    let mut found = false;
    change(store, |all| {
        found = all.iter().any(|one| one.path == path);
        all.retain(|one| one.path != path);
    })?;
    Ok(found)
}

fn change(store: &ObjectStore, change: impl FnOnce(&mut Vec<SharedPath>)) -> Result<(), RepoError> {
    // Two at once must not lose what the other did.
    let _alone = store.lock("shared-paths", &LockOptions::default())?;
    let mut shared = shared_paths(store)?;
    let before = shared.clone();
    change(&mut shared);
    if shared == before {
        return Ok(());
    }
    let config = Config { version: 1, shared };
    let mut text =
        serde_json::to_string_pretty(&config).map_err(|e| RepoError::malformed(CONFIG, e))?;
    text.push('\n');
    Ok(store.write_aux(CONFIG, text.as_bytes())?)
}

/// What became of a shared path in a working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    /// Where it is in the working directory.
    pub path: String,
    /// Its cache for the files of this view.
    pub cache: PathBuf,
    /// Whether something is in the cache. If not, somebody has to fill it.
    pub populated: bool,
    /// Whether there is one cache for all, as no file decides what belongs in it.
    pub unkeyed: bool,
    /// The files that decide what belongs in it and are not in the view. They count as empty.
    pub missing: Vec<String>,
    /// What is there instead and was left alone, if the working directory did not get it.
    pub instead: Option<Instead>,
}

/// What is in the place of a shared path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instead {
    /// A symbolic link that does not lead to a cache of this store, but here.
    Link(PathBuf),
    /// Something else that somebody made.
    Other,
}

/// Give the working directory `dir`, which has the files of `tree`, each of the shared paths. Only a
/// link to another cache of this store is replaced. Everything else that is there stays.
pub(crate) fn link(
    store: &ObjectStore,
    dir: &Path,
    shared: &[SharedPath],
    tree: &BTreeMap<String, String>,
) -> Result<Vec<Linked>, CheckoutError> {
    let mut done = Vec::new();
    for one in shared {
        let caches = store.root().join(CACHES);
        let cache = caches
            .join(one.key(tree)?)
            .join(one.path.replace('/', "__"));
        fs::create_dir_all(&cache).map_err(at(&cache))?;
        let populated = fs::read_dir(&cache).map_err(at(&cache))?.next().is_some();
        let mut missing: Vec<String> = one.key_from.clone();
        missing.retain(|path| !tree.contains_key(path));
        missing.sort_by(|a, b| cmp_utf16(a, b));
        missing.dedup();
        done.push(Linked {
            path: one.path.clone(),
            populated,
            unkeyed: one.key_from.is_empty(),
            missing,
            instead: put(dir, one, &caches, &cache)?,
            cache,
        });
    }
    Ok(done)
}

/// Put `one` into `dir`, unless something else is there, which is returned.
fn put(
    dir: &Path,
    one: &SharedPath,
    caches: &Path,
    cache: &Path,
) -> Result<Option<Instead>, CheckoutError> {
    if !is_safe(&one.path) {
        return Ok(Some(Instead::Other));
    }
    let full = dir.join(&one.path);
    // Nothing is made through a symbolic link, as it may lead anywhere.
    let mut above = dir.to_path_buf();
    let (parents, _) = one.path.rsplit_once('/').unwrap_or(("", &one.path));
    for part in parents.split('/').filter(|p| !p.is_empty()) {
        above.push(part);
        match fs::symlink_metadata(&above) {
            Ok(found) if found.is_dir() => (),
            Ok(_) => return Ok(Some(Instead::Other)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir(&above).map_err(at(&above))?;
            }
            Err(e) => return Err(at(&above)(e)),
        }
    }
    match fs::symlink_metadata(&full) {
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(at(&full)(e)),
        Ok(found) if found.is_symlink() => {
            let to = above.join(fs::read_link(&full).map_err(at(&full))?);
            // One path can be spelled in many ways.
            let real = |path: &Path| fs::canonicalize(path).ok();
            if real(&to).is_some_and(|to| Some(to) == real(cache)) {
                return Ok(None);
            }
            // The cache itself may be gone.
            let is_cache = to.ancestors().nth(2).and_then(real);
            if is_cache.is_none_or(|of| Some(of) != real(caches)) {
                return Ok(Some(Instead::Link(to)));
            }
            remove_link(&full).map_err(at(&full))?;
        }
        // What was copied is changed by those who work there.
        Ok(found) if found.is_dir() && one.mode == SharedMode::Copy => return Ok(None),
        Ok(_) => return Ok(Some(Instead::Other)),
    }
    match one.mode {
        SharedMode::Symlink => make_link(cache, &full).map_err(at(&full))?,
        SharedMode::Copy => {
            // If this is cut off, a part of it must not be taken for all.
            let new = above.join(format!("{UNFINISHED}{}-shared", std::process::id()));
            let copied = copy(cache, &new);
            let copied = copied.and_then(|()| fs::rename(&new, &full).map_err(at(&full)));
            if copied.is_err() {
                let _ = fs::remove_dir_all(&new);
            }
            copied?;
        }
    }
    Ok(None)
}

/// Copy the directory `from`. Symbolic links in it stay what they are.
fn copy(from: &Path, to: &Path) -> Result<(), CheckoutError> {
    fs::create_dir(to).map_err(at(to))?;
    for entry in fs::read_dir(from).map_err(at(from))? {
        let entry = entry.map_err(at(from))?;
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().map_err(at(&from))?;
        if kind.is_dir() {
            copy(&from, &to)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&from).map_err(at(&from))?;
            make_link(&target, &to).map_err(at(&to))?;
        } else if kind.is_file() {
            fs::copy(&from, &to).map_err(at(&from))?;
        } else {
            // Reading a pipe would not end.
            return Err(at(&from)(ErrorKind::Unsupported.into()));
        }
    }
    let same = fs::metadata(from).map_err(at(from))?.permissions();
    fs::set_permissions(to, same).map_err(at(to))
}

#[cfg(unix)]
fn make_link(to: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, path)
}

#[cfg(not(unix))]
fn make_link(to: &Path, path: &Path) -> std::io::Result<()> {
    let found = path.parent().unwrap_or(path).join(to);
    match found.is_dir() {
        true => std::os::windows::fs::symlink_dir(to, path),
        false => std::os::windows::fs::symlink_file(to, path),
    }
}

/// Remove a link to a directory, and not what it leads to.
fn remove_link(path: &Path) -> std::io::Result<()> {
    match cfg!(windows) {
        true => fs::remove_dir(path),
        false => fs::remove_file(path),
    }
}

/// Remove the cache `key`. Returns whether there was one, or `None` if none can have this name.
pub fn drop_cache(store: &ObjectStore, key: &str) -> Result<Option<bool>, RepoError> {
    let is_key = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if key.is_empty() || key.len() > 64 || !key.chars().all(is_key) {
        return Ok(None);
    }
    let dir = store.root().join(CACHES).join(key);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(Some(true)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(false)),
        Err(e) => Err(failed(dir, e)),
    }
}

/// Remove the caches that go with no view, nor with any workspace over one, or only find them if
/// `dry_run`. Returns their names.
///
/// Every view is folded for that. If one cannot be, nothing is removed. A directory with the files of
/// an earlier state may still lead to one that is.
pub fn remove_unused_caches(store: &ObjectStore, dry_run: bool) -> Result<Vec<String>, RepoError> {
    let mut found = caches(store)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    for key in keys(store)? {
        found.remove(&key);
    }
    let found: Vec<String> = found.into_iter().collect();
    for key in found.iter().filter(|_| !dry_run) {
        let dir = store.root().join(CACHES).join(key);
        fs::remove_dir_all(&dir).map_err(|e| failed(dir, e))?;
    }
    Ok(found)
}

/// The names of the caches that are there.
fn caches(store: &ObjectStore) -> Result<BTreeSet<String>, RepoError> {
    let dir = store.root().join(CACHES);
    let entries = match fs::read_dir(&dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        found => found.map_err(|e| failed(dir.clone(), e))?,
    };
    let mut found = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| failed(dir.clone(), e))?;
        // Of the entry itself, not of what a link leads to.
        let kind = entry.file_type().map_err(|e| failed(entry.path(), e))?;
        if let (true, Ok(name)) = (kind.is_dir(), entry.file_name().into_string()) {
            found.insert(name);
        }
    }
    Ok(found)
}

/// The names of the caches that go with a view, or with a workspace over one.
fn keys(store: &ObjectStore) -> Result<BTreeSet<String>, RepoError> {
    let shared = shared_paths(store)?;
    let mut keys = BTreeSet::new();
    if shared.iter().all(|one| one.key_from.is_empty()) {
        keys.extend(shared.first().map(|_| UNKEYED.to_owned()));
        return Ok(keys);
    }
    let mut views: BTreeSet<String> = BTreeSet::from(["main".to_owned()]);
    let refs = store.list_refs()?;
    views.extend(
        refs.keys()
            .filter_map(|r| r.strip_prefix("view:").map(str::to_owned)),
    );
    let workspaces = workspace_names(store)?.into_iter().map(Some);
    let workspaces: Vec<Option<String>> = [None].into_iter().chain(workspaces).collect();
    for view in &views {
        for workspace in &workspaces {
            let options = FoldOptions {
                workspace: workspace.clone(),
                include_statuses: None,
            };
            let tree = fold_view(store, view, &options)?.reduction.tree;
            for one in &shared {
                keys.insert(one.key(&tree)?);
            }
        }
    }
    Ok(keys)
}

fn failed(path: PathBuf, source: std::io::Error) -> RepoError {
    StoreError::Io { path, source }.into()
}
