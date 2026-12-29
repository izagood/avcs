//! The chain of the commits of a repository, one after the other.
//!
//! This looks at what only the chain can tell: that each commit follows the one before, that it is
//! signed by the key that the server has then, and that the records that it refers to are those of
//! this repository. It does not look at what comes out of the changes, at who may make them, or at
//! how long a computer has to wait before it follows a new key or a new list of owners.

use std::collections::{HashMap, HashSet};
use std::mem::take;
use std::rc::Rc;

use avcs_core::value::Map;
use avcs_core::{Value, compute_digest, compute_oid};

use crate::record::RecordError;
use crate::relations::{check_relations, release_fits};
use crate::verify::{
    Find, Record, check_signed, fields, is_null, items, look_up, oid_in, text, verify_record,
};

/// What a computer has of the repository from before it had commits. It has to be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Older {
    /// Nothing.
    None,
    /// Something, and nobody confirmed who made the first commit.
    Some,
    /// Something, and somebody confirmed this very first commit.
    Confirmed {
        /// The repository.
        repo_id: String,
        /// The whole hash of the first commit.
        digest: String,
        /// The key in its `root.founder`.
        founder: String,
    },
}

/// What a computer knows before it looks at a chain. Keys are as in the records.
#[derive(Debug, Clone)]
pub struct Known {
    /// The roots that it trusts for this repository.
    pub roots: Vec<String>,
    /// Its own public key, if it has one.
    pub own_key: Option<String>,
    /// What it has from before.
    pub older: Older,
}

/// Why a chain does not go on. What came before stays right.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Stop {
    /// The commit is refused.
    #[error("not a valid commit: {0}")]
    Wrong(String),
    /// This copy of a record is not right. Another can be, so nothing is known about the commit.
    #[error("the copy of {oid} is not right: {why}")]
    Copy {
        /// The record.
        oid: String,
        /// What is wrong.
        why: String,
    },
    /// This record is not here yet.
    #[error("{0} is not here")]
    Missing(String),
    /// A newer version of avcs is needed from this commit on.
    #[error("a newer avcs is needed for {}", .0.join(", "))]
    Newer(Vec<String>),
    /// The roots that this computer trusts did not vouch for the server.
    #[error("no root that is trusted here signed the key of the server")]
    OtherRoot,
    /// Somebody has to confirm that this key made the first commit.
    #[error("it has to be confirmed who made the first commit")]
    ConfirmFounder(String),
}

type Checked = Result<(), Stop>;

fn wrong<T>(why: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Wrong(why.into()))
}

/// What is wrong with what a commit itself says.
fn its_own(e: RecordError) -> Stop {
    match e {
        RecordError::Missing(oid) => Stop::Missing(oid),
        RecordError::Newer(names) => Stop::Newer(names),
        e => Stop::Wrong(e.to_string()),
    }
}

fn oid_of(record: &Value) -> Result<String, Stop> {
    let map = fields(record).map_err(its_own)?;
    let kind = text(map, "type").unwrap_or_default();
    compute_oid(kind, map).map_err(|e| Stop::Wrong(e.to_string()))
}

/// Look at the signature of `record` and at the ones of the records with its key.
fn check_copy(record: &Value, find: Find) -> Checked {
    let map = fields(record).map_err(its_own)?;
    match check_signed(record, find) {
        Ok(_) => Ok(()),
        Err(RecordError::Missing(oid)) => Err(Stop::Missing(oid)),
        // The record with the key needs a newer version. If it is signed right itself, so does this.
        Err(RecordError::Newer(names)) => {
            let (name, kind) = match text(map, "type") {
                Some("owner_recovery") => ("listOid", "owner_list"),
                _ => ("serverKeyOid", "server_key"),
            };
            let oid = oid_in(map, name, kind).map_err(its_own)?;
            let found = look_up(map, oid, kind, find).map_err(its_own)?;
            check_copy(&found, find)?;
            Err(Stop::Newer(names))
        }
        Err(e) => Err(Stop::Copy {
            oid: oid_of(record)?,
            why: e.to_string(),
        }),
    }
}

/// Check a record that the chain leads to. Only if its signature is right it says anything about
/// the commit.
fn check(record: &Value, find: Find) -> Checked {
    check_copy(record, find)?;
    verify_record(record, find).map_err(its_own)
}

/// The first commits of a repository up to one of them, which all are right.
#[derive(Debug, Clone)]
pub struct Chain {
    repo_id: String,
    view: String,
    founder: String,
    /// Each commit, and where it is.
    commits: HashMap<String, i64>,
    head: String,
    head_digest: String,
    /// The record with the key that the server signs with.
    server_key: String,
    /// The last record about such a key, which can be one that only announces another.
    last_key: String,
    owner_keys: Option<String>,
    auth: HashSet<String>,
}

impl Chain {
    /// Begin with the first commit, which came from a server.
    pub fn begin(commit: &Value, find: Find, known: &Known) -> Result<Self, Stop> {
        check(commit, find)?;
        let map = fields(commit).map_err(its_own)?;
        let Some(root) = map.get("root").and_then(Value::as_obj) else {
            return wrong("not the first commit");
        };
        if is_null(root, "serverKeyOid") {
            return wrong("no server signed the first commit");
        }
        let key_oid = oid_in(root, "serverKeyOid", "server_key").map_err(its_own)?;
        let of = |name: &str| text(map, name).unwrap_or_default().to_owned();
        let digest = compute_digest("commit", map).map_err(|e| Stop::Wrong(e.to_string()))?;
        let mut chain = Self {
            repo_id: of("repoId"),
            view: of("view"),
            founder: text(root, "founder").unwrap_or_default().to_owned(),
            commits: HashMap::new(),
            head: String::new(),
            head_digest: String::new(),
            server_key: key_oid.to_owned(),
            last_key: key_oid.to_owned(),
            owner_keys: None,
            auth: HashSet::new(),
        };
        let key = chain.record(map, key_oid, "server_key", find)?;
        if key.str_field("step") != Some("first") {
            return wrong("root.serverKeyOid is not a first key");
        }
        let signed = key
            .get("legacyRootSig")
            .and_then(|sig| sig.str_field("key"));
        let mut roots = items(root, "legacyRoots").iter().filter_map(Value::as_str);
        let is_right = match signed {
            Some(signed) => roots.any(|root| root == signed),
            None => roots.next().is_none(),
        };
        if !is_right {
            return wrong("not one of legacyRoots signed the first key, or there are none");
        }
        chain.check_known(signed, &digest, known)?;
        chain.follow(commit, map, digest, find)?;
        Ok(chain)
    }

    /// Whether what the computer knows lets it begin with this first commit. `root` is the one that
    /// signed the first key.
    fn check_known(&self, root: Option<&str>, digest: &str, known: &Known) -> Checked {
        if !known.roots.is_empty() {
            return match known.roots.iter().any(|known| Some(known.as_str()) == root) {
                true => Ok(()),
                false => Err(Stop::OtherRoot),
            };
        }
        let is_confirmed = match &known.older {
            Older::None => true,
            Older::Some => false,
            Older::Confirmed {
                repo_id,
                digest: its,
                founder,
            } => (repo_id, its.as_str(), founder) == (&self.repo_id, digest, &self.founder),
        };
        match is_confirmed || known.own_key.as_ref() == Some(&self.founder) {
            true => Ok(()),
            false => Err(Stop::ConfirmFounder(self.founder.clone())),
        }
    }

    /// Go on with the next commit. If it stops, the chain is as it was.
    pub fn next(&mut self, commit: &Value, find: Find) -> Checked {
        check(commit, find)?;
        let map = fields(commit).map_err(its_own)?;
        if text(map, "repoId") != Some(&self.repo_id) || text(map, "view") != Some(&self.view) {
            return wrong("it is of another repository or view");
        }
        let refs = map.get("refs").and_then(Value::as_obj);
        if text(map, "prev") != Some(&self.head)
            || refs.and_then(|refs| text(refs, &self.head)) != Some(&self.head_digest)
        {
            return wrong("prev is not the last commit");
        }
        if map.get("seq").and_then(Value::as_int) != self.commits[&self.head].checked_add(1) {
            return wrong("seq is not one more than that of prev");
        }
        let digest = compute_digest("commit", map).map_err(|e| Stop::Wrong(e.to_string()))?;
        // Not copied for each commit: they become large.
        let all = (take(&mut self.commits), take(&mut self.auth));
        let mut next = self.clone();
        (next.commits, next.auth) = (all.0, all.1);
        let done = next.follow(commit, map, digest, find);
        match &done {
            Ok(()) => *self = next,
            // These two change only at the end of a commit that is right.
            Err(_) => (self.commits, self.auth) = (next.commits, next.auth),
        }
        done
    }

    /// The record `oid` that `map` refers to, which is right and of this repository.
    fn record(&self, map: &Map, oid: &str, kind: &str, find: Find) -> Result<Rc<Record>, Stop> {
        let found = match look_up(map, oid, kind, find) {
            // `refs` is signed, so it is the copy that is another record.
            Err(RecordError::Invalid(why)) if find(oid).is_some() => {
                return Err(Stop::Copy {
                    oid: oid.to_owned(),
                    why,
                });
            }
            found => found.map_err(its_own)?,
        };
        check(&found, find)?;
        match found.str_field("repoId") == Some(&self.repo_id) {
            true => Ok(found),
            false => wrong(format!("{oid} is of another repository")),
        }
    }

    fn follow(&mut self, commit: &Value, map: &Map, digest: String, find: Find) -> Checked {
        let mut new = HashSet::new();
        for auth in items(map, "auth") {
            let (oid, kind) = (auth.str_field("oid"), auth.str_field("kind"));
            let (Some(oid), Some(kind)) = (oid, kind) else {
                return wrong("auth has something without an oid");
            };
            if self.auth.contains(oid) || !new.insert(oid.to_owned()) {
                return wrong(format!("{oid} was in auth before"));
            }
            let found = self.record(map, oid, kind, find)?;
            let its = fields(&found).map_err(its_own)?;
            match kind {
                "server_key" => self.follow_key(oid, its, find)?,
                "owner_keys" => self.follow_owner(oid, its, find)?,
                _ => check_relations(&found, find).map_err(its_own)?,
            }
        }
        // After auth: the first commit by a new key has that in its own.
        if text(map, "serverKeyOid") != Some(&self.server_key) {
            return wrong("another key than that of the server signed it");
        }
        self.check_changes(map, find)?;
        let seq = map.get("seq").and_then(Value::as_int).unwrap_or_default();
        self.head = oid_of(commit)?;
        self.head_digest = digest;
        self.commits.insert(self.head.clone(), seq);
        self.auth.extend(new);
        Ok(())
    }

    fn follow_key(&mut self, oid: &str, key: &Map, find: Find) -> Checked {
        let step = text(key, "step").unwrap_or_default();
        if step == "first" {
            return match oid == self.server_key && self.commits.is_empty() {
                true => Ok(()),
                false => wrong("another first key"),
            };
        }
        if text(key, "prev") != Some(&self.last_key) {
            return wrong(format!("{oid} does not follow the last key"));
        }
        if !is_null(key, "serverKeyOid") && text(key, "serverKeyOid") != Some(&self.server_key) {
            return wrong(format!("{oid} is not signed by the key of the server"));
        }
        match step {
            "announce" | "withdraw" => {}
            "switch" => {
                let last = look_up(key, &self.last_key, "server_key", find).map_err(its_own)?;
                let last = fields(&last).map_err(its_own)?;
                let same = |name| last.get(name) == key.get(name);
                if text(last, "step") != Some("announce") || !same("publicKey") || !same("uses") {
                    return wrong(format!("{oid} is not what was announced"));
                }
                let through = key.get("throughCommit");
                let of = |name| through.and_then(|through| through.str_field(name));
                if (of("oid"), of("digest")) != (Some(&self.head), Some(&self.head_digest)) {
                    return wrong(format!("{oid} does not come after the last commit"));
                }
                self.server_key = oid.to_owned();
            }
            // A cut is newer already.
            _ => return Err(Stop::Newer(vec![format!("step={step}")])),
        }
        self.last_key = oid.to_owned();
        Ok(())
    }

    fn follow_owner(&mut self, oid: &str, keys: &Map, find: Find) -> Checked {
        if text(keys, "prev") != self.owner_keys.as_deref() {
            return wrong(format!("{oid} does not follow the last keys of the owner"));
        }
        if text(keys, "serverKeyOid") != Some(&self.server_key) {
            return wrong(format!("{oid} is not signed by the key of the server"));
        }
        let fits = match check_relations(&Value::Obj(keys.clone()), find) {
            // That it follows the last keys was all that was left to the chain.
            Err(RecordError::Newer(names)) if names == ["releaseOid"] => {
                let release = release_fits(keys, find).map_err(its_own)?;
                if release.str_field("returnOid") != Some(&self.server_key) {
                    return wrong(format!(
                        "the key of the server did not go back before {oid}"
                    ));
                }
                Ok(())
            }
            fits => fits,
        };
        fits.map_err(its_own)?;
        self.owner_keys = Some(oid.to_owned());
        Ok(())
    }

    /// The changes, what was said about them, and that they were tested together.
    fn check_changes(&self, map: &Map, find: Find) -> Checked {
        let oids = |name| items(map, name).iter().filter_map(Value::as_str);
        for oid in oids("changes") {
            let change = self.record(map, oid, "change", find)?;
            let base = change.str_field("baseCommit").unwrap_or_default();
            if !self.commits.contains_key(base) {
                return wrong(format!("{oid} began with a commit that is not before this"));
            }
        }
        let mut verified = HashSet::new();
        for oid in oids("verifications") {
            let found = self.record(map, oid, "verification", find)?;
            verified.extend(found.str_field("changeOid").map(str::to_owned));
        }
        if let Some(oid) = oids("changes").find(|oid| !verified.contains(*oid)) {
            return wrong(format!("nobody verified {oid}"));
        }
        for oid in oids("testChanges") {
            self.record(map, oid, "test_change", find)?;
        }
        if is_null(map, "testRun") {
            return Ok(());
        }
        let oid = oid_in(map, "testRun", "test_run").map_err(its_own)?;
        let found = self.record(map, oid, "test_run", find)?;
        check_relations(&found, find).map_err(its_own)?;
        let run = fields(&found).map_err(its_own)?;
        let is_of_this = text(run, "baseCommit") == Some(&self.head)
            && ["changes", "treeOid"]
                .iter()
                .all(|name| run.get(*name) == map.get(*name));
        let wanted = [("scope", "all"), ("purpose", "land"), ("result", "pass")];
        let has_passed = wanted.iter().all(|(name, is)| text(run, name) == Some(is));
        match is_of_this && has_passed {
            true => Ok(()),
            false => wrong("testRun is not a test of all of this that passed"),
        }
    }

    /// The oid of the last commit.
    pub fn head(&self) -> &str {
        &self.head
    }

    /// The repository.
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// The key that made the first commit.
    pub fn founder(&self) -> &str {
        &self.founder
    }

    /// Whether the commit `oid` is one of these.
    pub fn has(&self, oid: &str) -> bool {
        self.commits.contains_key(oid)
    }
}
