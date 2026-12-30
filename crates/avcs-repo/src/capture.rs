//! Writing what somebody did in a directory as operations.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use avcs_core::bytes::is_binary;
use avcs_objects::{Actor, Intent, Operation, OperationKind, RoleName, Session};
use avcs_reducer::merge3::lcs_line_length;
use avcs_reducer::{Reduction, cmp_utf16};
use avcs_store::lock::LockOptions;
use avcs_store::{ObjectStore, StoreError};

use crate::read::{Source, check_oid, if_present, read};
use crate::shared::{SharedPath, shared_paths};
use crate::worktree::{Id, Record, Tree, UNFINISHED, at, id, is_safe, names};
use crate::write::oids_of_content;
use crate::{CheckoutError, Conversation, RepoError, Trust, WriteError, Writer};

/// How alike two files have to be for one to be the other under a new name.
const ALIKE: f64 = 0.5;
/// From how many files on, and from what part of all files, it takes a word to delete them.
const MANY: usize = 5;
const MOST: f64 = 0.9;

/// Why nothing was committed.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// The content of this file was evicted from the repository, so it must not get back into it.
    #[error("the content of {path} ({oid}) was evicted by {by}, so it cannot be committed")]
    Evicted {
        /// The file.
        path: String,
        /// The blob.
        oid: String,
        /// The redaction or the undo.
        by: String,
    },
    /// It would delete nearly all files and do nothing else.
    #[error("this would delete {gone} of {all} file(s) and change nothing else")]
    AllGone {
        /// How many files it would delete.
        gone: usize,
        /// How many there are.
        all: usize,
    },
    /// This is not an intent that is here.
    #[error("no such intent: {0}")]
    Intent(String),
    /// The directory could not be read.
    #[error(transparent)]
    Read(#[from] CheckoutError),
    /// It would not count, or could not be written.
    #[error(transparent)]
    Write(#[from] WriteError),
}

impl From<RepoError> for CaptureError {
    fn from(e: RepoError) -> Self {
        Self::Write(e.into())
    }
}

impl From<StoreError> for CaptureError {
    fn from(e: StoreError) -> Self {
        Self::Write(e.into())
    }
}

/// What to commit, and as whose.
pub struct Capture<'a> {
    /// What it is for.
    pub message: &'a str,
    /// Who did it.
    pub actor: Actor,
    /// The line it is for, if not `main`.
    pub line: Option<&'a str>,
    /// The workspace it is for.
    pub workspace: Option<&'a str>,
    /// The intent it belongs to. Without it a new one is made of the message.
    pub intent: Option<&'a str>,
    /// The conversation that it was done in, if that is known.
    pub conversation: Option<Conversation>,
    /// Go on although it deletes nearly all files and does nothing else.
    pub all_gone: bool,
    /// Leave out a file with a content that was [evicted](evicted), instead of failing. What the view
    /// has at its path stays.
    pub without_evicted: bool,
    /// Whether to leave out a file, or a directory with all that is in it.
    pub ignored: &'a dyn Fn(&str) -> bool,
    /// Whether to go on without the other changes, which are left for another time. It is asked before
    /// each of them. Those that were taken by then are committed.
    pub stop: &'a dyn Fn() -> bool,
}

/// What was committed, and what was not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Captured {
    /// The operations. If there are none, nothing was written.
    pub operations: Vec<String>,
    /// The session of the operations.
    pub session: Option<String>,
    /// The intent of the operations.
    pub intent: Option<String>,
    /// How many changes were not committed because this had to [stop](Capture::stop). They are in none
    /// of the lists.
    pub remaining: usize,
    /// New files.
    pub added: Vec<String>,
    /// Files with another content.
    pub modified: Vec<String>,
    /// Files that are gone.
    pub removed: Vec<String>,
    /// Files with another name, old and new. They are in none of the other lists.
    pub renamed: Vec<(String, String)>,
    /// Files in the directory that no repository can have with this name. Tell the user.
    pub left_out: Vec<String>,
    /// Files left out because their content was evicted, if that was asked for. Tell the user.
    pub evicted: Vec<String>,
    /// Files of the view that are not in the directory because they could not be written there, or that
    /// are in a shared path. They stay in the view.
    pub kept: Vec<String>,
    /// The last checkout did not come to its end. What it had not written yet was not taken for a
    /// change. Tell the user to do it again.
    pub unfinished: bool,
}

/// What took the place of `content`, if it was evicted from `store`: the oid of the blob, and of the
/// redaction or the undo. Such a content must not be written again.
///
/// A redaction by an admin counts also if the content is not here, since it would be evicted later.
pub fn evicted(store: &ObjectStore, content: &[u8]) -> Result<Option<(String, String)>, RepoError> {
    Evictions::of(store)?.find(content)
}

struct Evictions<'a> {
    source: Source<'a>,
    /// The redaction of each blob that has one that counts.
    redacted: HashMap<String, String>,
}

impl<'a> Evictions<'a> {
    fn of(store: &'a ObjectStore) -> Result<Self, RepoError> {
        let (source, trust) = (Source::new(store), Trust::load(store)?);
        let mut redacted = HashMap::new();
        for oid in source.oids("redaction")? {
            let obj = match if_present(read(source, &oid)) {
                Err(RepoError::Malformed { .. }) => continue,
                obj => obj?,
            };
            if let Some(obj) = obj.filter(|o| trust.counts(&oid, o, &RoleName::Admin))
                && let Some(blob) = obj.str_field("blobOid")
            {
                redacted.insert(blob.to_owned(), oid);
            }
        }
        Ok(Self { source, redacted })
    }

    fn find(&self, content: &[u8]) -> Result<Option<(String, String)>, RepoError> {
        for oid in oids_of_content(content)? {
            if let Some(by) = self.redacted.get(&oid) {
                return Ok(Some((oid, by.clone())));
            }
            let Some(obj) = if_present(read(self.source, &oid))? else {
                continue;
            };
            if check_oid(&oid, &obj).is_ok() {
                continue;
            }
            let by = ["undoOid", "redactionOid"];
            return match by.into_iter().find_map(|field| obj.str_field(field)) {
                Some(by) => Ok(Some((oid, by.to_owned()))),
                None => Err(RepoError::Mismatch(oid)),
            };
        }
        Ok(None)
    }
}

/// What is in a directory.
#[derive(Default)]
struct Disk {
    files: Vec<String>,
    left_out: Vec<String>,
}

impl Disk {
    /// List the files of `dir`. Symbolic links are neither followed nor listed.
    fn list(dir: &Path, ignored: &dyn Fn(&str) -> bool) -> Result<Self, CheckoutError> {
        let mut found = Self::default();
        let mut left: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = left.pop() {
            for name in names(&dir)? {
                let full = dir.join(&name);
                let path = format!("{prefix}{}", name.to_string_lossy());
                if is_own(&path) || ignored(&path) {
                    continue;
                }
                let kind = fs::symlink_metadata(&full).map_err(at(&full))?;
                if !kind.is_dir() && !kind.is_file() {
                    continue;
                }
                if name.to_str().is_none() || !is_safe(&path) {
                    found.left_out.push(path);
                } else if kind.is_dir() {
                    left.push((full, format!("{path}/")));
                } else {
                    found.files.push(path);
                }
            }
        }
        found.files.sort_by(|a, b| cmp_utf16(a, b));
        found.left_out.sort();
        Ok(found)
    }
}

/// Whether `path` belongs to AVCS or git and not to the user. Nobody has to be told about it.
fn is_own(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with(".avcs") || name == ".git" || name.starts_with(UNFINISHED)
}

/// The rules of the `.avcsignore` in `dir`: a path with all that is below it, a name anywhere, or
/// an ending after `*`.
fn own_rules(dir: &Path) -> Result<impl Fn(&str) -> bool, CheckoutError> {
    let file = dir.join(".avcsignore");
    let text = match fs::read(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        text => text.map_err(at(&file))?,
    };
    let text = String::from_utf8_lossy(&text).into_owned();
    let rules = text.lines().map(str::trim);
    let rules = rules.filter(|l| !l.is_empty() && !l.starts_with('#'));
    let rules: Vec<String> = rules.map(|l| l.trim_matches('/').to_owned()).collect();
    Ok(move |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        rules.iter().any(|rule| match rule.strip_prefix('*') {
            Some(end) => path.ends_with(end),
            None => {
                let below = path.strip_prefix(rule.as_str());
                name == rule || below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }
        })
    })
}

/// A file whose content is not that of the view.
struct Change {
    content: Vec<u8>,
    /// What the view has, unless that is nothing or was evicted.
    base: Option<Vec<u8>>,
}

impl Writer<'_> {
    /// Write what makes the files of `reduction`, the state of the view that `what` is for, into
    /// those of `dir`. What was put here before is [flushed](Self::flush) with it. What is in a shared
    /// path is no work of anybody.
    ///
    /// A file with a content that was [evicted](evicted) is an error, unless `what` leaves it out, and
    /// so is an operation that would not count. Then nothing is written.
    pub fn capture(
        &mut self,
        dir: &Path,
        reduction: &Reduction,
        what: Capture,
    ) -> Result<Captured, CaptureError> {
        let store = self.store;
        // Only while the files are read. Writing takes long, and others that work on the same store
        // in directories of their own must not wait for that.
        let lock = store.lock("checkout", &LockOptions::default())?;
        // Files are only checked out next to a store, or to what leads to one.
        let record = match dir.join(".avcs").exists() {
            true => Record::read(store)?,
            false => Record::default(),
        };
        let tree = Tree { store, reduction };
        let (own, shared) = (own_rules(dir)?, shared_paths(store)?);
        let is_shared = |path: &str| shared.iter().any(|one| one.has(path));
        let disk = Disk::list(dir, &|path| {
            own(path) || is_shared(path) || (what.ignored)(path)
        })?;
        let mut done = Captured {
            left_out: disk.left_out,
            unfinished: !record.before.is_empty(),
            ..Captured::default()
        };
        let mut changes = BTreeMap::new();
        let evictions = Evictions::of(store)?;
        for path in &disk.files {
            let full = dir.join(path);
            let content = fs::read(&full).map_err(at(&full))?;
            if let Some((oid, by)) = evictions.find(&content)? {
                let path = path.clone();
                if what.without_evicted {
                    done.evicted.push(path);
                    continue;
                }
                return Err(CaptureError::Evicted { path, oid, by });
            }
            // An unfinished checkout has not come to this one yet.
            if let Some(before) = record.before.get(path)
                && tree.is_content(path, before, &content)
            {
                continue;
            }
            let base = match reduction.tree.contains_key(path) {
                false => {
                    done.added.push(path.clone());
                    None
                }
                true if tree.is_wanted(path, &content)? => continue,
                true => {
                    done.modified.push(path.clone());
                    present(tree.content(path))?
                }
            };
            changes.insert(path.clone(), Change { content, base });
        }
        (done.removed, done.kept) = gone(dir, &tree, &record, &shared, &disk.files);
        drop(lock);
        self.find_renames(&tree, &mut changes, &mut done)?;
        let is_only_less =
            done.added.is_empty() && done.modified.is_empty() && done.renamed.is_empty();
        let (gone, all) = (done.removed.len(), reduction.tree.len());
        if is_only_less && gone == 0 {
            return Ok(done);
        }
        if is_only_less && !what.all_gone && gone >= MANY && gone as f64 >= all as f64 * MOST {
            return Err(CaptureError::AllGone { gone, all });
        }
        if let Some(intent) = what.intent {
            let found = if_present(read(Source::new(store), intent))?;
            if found.is_none_or(|o| o.str_field("type") != Some("intent")) {
                return Err(CaptureError::Intent(intent.to_owned()));
            }
        }
        self.put_changes(reduction, &what, &changes, &evictions, &mut done)?;
        self.flush()?;
        Ok(done)
    }

    /// Take a file that is gone and a new one for the same if they are alike, and neither is like
    /// any other.
    fn find_renames(
        &self,
        tree: &Tree,
        changes: &mut BTreeMap<String, Change>,
        done: &mut Captured,
    ) -> Result<(), CaptureError> {
        if done.added.is_empty() || done.removed.is_empty() {
            return Ok(());
        }
        let mut old: Vec<(&String, Vec<u8>)> = Vec::new();
        for path in &done.removed {
            if let Some(content) = present(tree.content(path))? {
                old.push((path, content));
            }
        }
        let new: Vec<(&String, &[u8])> = done
            .added
            .iter()
            .map(|path| (path, changes[path].content.as_slice()))
            .collect();

        let mut same: HashMap<&[u8], Vec<usize>> = HashMap::new();
        for (to, (_, content)) in new.iter().enumerate() {
            same.entry(content).or_default().push(to);
        }
        let equal = old.iter().enumerate().flat_map(|(from, (_, content))| {
            let all = same.get(content.as_slice()).into_iter().flatten();
            all.map(move |to| (from, *to))
        });
        let mut pairs = only_ones(&equal.collect::<Vec<_>>());

        let is_left = |pairs: &[(usize, usize)], from: Option<usize>, to: Option<usize>| {
            !pairs.iter().any(|p| Some(p.0) == from || Some(p.1) == to)
        };
        let old_lines = old.iter().map(|(_, content)| lines(content));
        let old_lines: Vec<_> = old_lines.collect();
        let new_lines: Vec<_> = new.iter().map(|(_, content)| lines(content)).collect();
        let mut alike = Vec::new();
        for (from, a) in old_lines.iter().enumerate() {
            let Some(a) = a.as_ref().filter(|_| is_left(&pairs, Some(from), None)) else {
                continue;
            };
            for (to, b) in new_lines.iter().enumerate() {
                let Some(b) = b.as_ref().filter(|_| is_left(&pairs, None, Some(to))) else {
                    continue;
                };
                let part = |common: usize| (2 * common) as f64 / (a.len() + b.len()) as f64;
                // Comparing takes long, and cannot find more than this.
                if part(a.len().min(b.len())) >= ALIKE && part(lcs_line_length(a, b)) >= ALIKE {
                    alike.push((from, to));
                }
            }
        }
        pairs.extend(only_ones(&alike));

        let mut renamed: Vec<(String, String, Vec<u8>)> = Vec::new();
        for (from, to) in pairs {
            let base = std::mem::take(&mut old[from].1);
            renamed.push((old[from].0.clone(), new[to].0.clone(), base));
        }
        renamed.sort_by(|a, b| cmp_utf16(&a.0, &b.0));
        for (from, to, base) in renamed {
            done.removed.retain(|path| *path != from);
            done.added.retain(|path| *path != to);
            changes.get_mut(&to).expect("it was added").base = Some(base);
            done.renamed.push((from, to));
        }
        Ok(())
    }

    /// Put the operations for `done`, which are not written yet.
    fn put_changes(
        &mut self,
        reduction: &Reduction,
        what: &Capture,
        changes: &BTreeMap<String, Change>,
        evictions: &Evictions,
        done: &mut Captured,
    ) -> Result<(), CaptureError> {
        let deps = reduction.head_ops.clone();
        let new = |kind: OperationKind, path: &str, purpose: String| {
            let mut op = Operation::on_file("", "", what.actor.clone(), kind, path);
            op.declared_purpose = purpose;
            op.causal_deps = deps.clone().into();
            op.line = what.line.map(str::to_owned);
            op.workspace = what.workspace.map(str::to_owned);
            op
        };
        // The files would be as before for everybody, and nobody would know why.
        let probe = new(OperationKind::DeleteFile, "a", String::new());
        if let Some(needs) = self.missing_role(probe)? {
            let actor = what.actor.id.clone();
            return Err(WriteError::Role { actor, needs }.into());
        }
        let intent = match what.intent {
            Some(intent) => intent.to_owned(),
            None => self.intent(Intent::new(what.message, &what.actor.id))?,
        };
        let mut session = Session::new(&intent, what.actor.clone());
        if let Some(conversation) = &what.conversation {
            let conversation = conversation.to_value();
            session.extra.insert("conversation".into(), conversation);
        }
        let session = self.session(session)?;
        let (mut operations, mut remaining) = (Vec::new(), 0);
        let mut put = |to: &mut Self, mut op: Operation| -> Result<String, CaptureError> {
            (op.session_oid, op.intent_oid) = (session.clone(), intent.clone());
            let oid = to.operation(op)?;
            operations.push(oid.clone());
            Ok(oid)
        };
        let write = |to: &mut Self, path: &str| -> Result<Operation, CaptureError> {
            let Change { content, base } = &changes[path];
            // An edit can be merged with those of others, but only if both are text.
            let mut base = base.as_ref().filter(|b| is_text(b) && is_text(content));
            if let Some(content) = base
                && evictions.find(content)?.is_some()
            {
                base = None;
            }
            let kind = match base {
                Some(_) => OperationKind::EditFile,
                None => OperationKind::PutFile,
            };
            let mut op = new(kind, path, what.message.to_owned());
            op.body.blob_oid = Some(to.blob(content)?);
            op.body.base_blob_oid = base.map(|base| to.blob(base)).transpose()?;
            Ok(op)
        };
        let (mut renamed, mut skipped) = (Vec::new(), HashSet::new());
        for (from, path) in &done.renamed {
            if (what.stop)() {
                remaining += 1;
                continue;
            }
            renamed.push((from.clone(), path.clone()));
            let purpose = format!("move {from} → {path}");
            let mut op = new(OperationKind::RenameFile, path, purpose);
            op.target.entity_id = from.clone();
            op.body.from_path = Some(from.clone());
            let moved = put(self, op)?;
            let Change { content, base } = &changes[path];
            if base.as_ref() != Some(content) {
                let mut op = write(self, path)?;
                // It is about the file where it is now.
                op.causal_deps = [&deps[..], &[moved]].concat().into();
                put(self, op)?;
            }
        }
        let mut written: Vec<&String> = done.added.iter().chain(&done.modified).collect();
        written.sort_by(|a, b| cmp_utf16(a, b));
        for path in written {
            if (what.stop)() {
                skipped.insert(path.clone());
                continue;
            }
            let op = write(self, path)?;
            put(self, op)?;
        }
        for path in &done.removed {
            if (what.stop)() {
                skipped.insert(path.clone());
                continue;
            }
            let purpose = format!("delete {path}");
            put(self, new(OperationKind::DeleteFile, path, purpose))?;
        }
        done.operations = operations;
        done.renamed = renamed;
        done.remaining = remaining + skipped.len();
        for paths in [&mut done.added, &mut done.modified, &mut done.removed] {
            paths.retain(|path| !skipped.contains(path));
        }
        done.session = Some(session);
        done.intent = Some(intent);
        Ok(())
    }
}

/// The files of the view that somebody deleted, and those that are only not there because they
/// could not be written. `files` are those that are there.
fn gone(
    dir: &Path,
    tree: &Tree,
    record: &Record,
    shared: &[SharedPath],
    files: &[String],
) -> (Vec<String>, Vec<String>) {
    let there: HashSet<&String> = files.iter().collect();
    let all = &tree.reduction.tree;
    let missing = all.keys().filter(|path| !there.contains(path));
    let mut missing: Vec<&String> = missing.collect();
    missing.sort_by(|a, b| cmp_utf16(a, b));
    let id_of = |path: &String| -> Option<Id> {
        let full = dir.join(path);
        Some(id(&full, &fs::symlink_metadata(&full).ok()?))
    };
    // The file system may take another file of the view for this one.
    let mut others: Option<HashSet<Id>> = None;
    let mut is_other = |path: &String| {
        let Some(id) = id_of(path) else {
            return false;
        };
        let known = || files.iter().filter(|f| all.contains_key(*f));
        let others = others.get_or_insert_with(|| known().filter_map(id_of).collect());
        others.contains(&id)
    };
    let absent: BTreeSet<&String> = record.absent.iter().collect();
    let (kept, removed) = missing.into_iter().partition::<Vec<_>, _>(|path| {
        !is_safe(path)
            || is_own(path)
            || shared.iter().any(|one| one.has(path))
            || absent.contains(path)
            // An unfinished checkout has not come to this one yet.
            || !record.before.is_empty()
            || is_other(path)
    });
    let owned = |paths: Vec<&String>| paths.into_iter().cloned().collect();
    (owned(removed), owned(kept))
}

/// `content`, or nothing if it was evicted.
fn present(content: Result<Vec<u8>, CheckoutError>) -> Result<Option<Vec<u8>>, CheckoutError> {
    match content {
        Err(CheckoutError::Purged { .. }) => Ok(None),
        content => content.map(Some),
    }
}

fn is_text(content: &[u8]) -> bool {
    !is_binary(content) && std::str::from_utf8(content).is_ok()
}

/// The lines of a file, unless it is binary.
fn lines(content: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(content).ok()?;
    (!is_binary(content)).then(|| text.split('\n').collect())
}

/// The pairs of which neither side is in another one.
fn only_ones(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let (mut from, mut to) = (HashMap::new(), HashMap::new());
    for (a, b) in pairs {
        *from.entry(a).or_insert(0) += 1;
        *to.entry(b).or_insert(0) += 1;
    }
    let is_only = |(a, b): &&(usize, usize)| from[a] == 1 && to[b] == 1;
    pairs.iter().filter(is_only).copied().collect()
}
