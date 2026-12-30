//! The chain of the commits of a repository, one after the other.
//!
//! This looks at what only the chain can tell: that each commit follows the one before, that it is
//! signed by the key that the server has then, and that the records that it refers to are those of
//! this repository, and that the computers that signed the changes and what was said about them may
//! write then, as those that signed the operations in the changes. It does not look at what comes out
//! of the changes, or at how long a computer has to wait before it follows a new key or a new list of
//! owners.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::mem::take;
use std::rc::Rc;

use avcs_core::value::Map;
use avcs_core::{Value, compute_digest, compute_oid};

use crate::grants::{By, Grants};
use crate::record::{RecordError, Rule, check_for_change, not_here, ops_digest};
use crate::relations::{accepted_commit, check_relations, release_fits};
use crate::signature::check_older_signature;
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
    /// The rules that it follows itself. For others that a commit names, it needs a newer version.
    pub rules: Vec<Rule>,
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
    /// These records, at least one, are not here yet.
    #[error("{}", not_here(.0))]
    Missing(Vec<String>),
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
        RecordError::Missing(oids) => Stop::Missing(oids),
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
        Err(RecordError::Missing(oids)) => Err(Stop::Missing(oids)),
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
fn check(record: &Value, find: Find, rules: &[Rule]) -> Checked {
    check_copy(record, find)?;
    verify_record(record, find, rules).map_err(its_own)
}

/// Whether `map` has the hash `digest` for `oid` in its `refs`.
fn refers_to(map: &Map, oid: &str, digest: Option<&str>) -> bool {
    let refs = map.get("refs").and_then(Value::as_obj);
    digest.is_some() && refs.and_then(|refs| text(refs, oid)) == digest
}

/// A commit of the chain.
#[derive(Debug, Clone)]
struct Place {
    seq: i64,
    digest: String,
    /// The record with the key that the server signed it with.
    server_key: String,
}

/// The computers that came in or were ended with the `auth` of one commit, by their public keys.
#[derive(Debug, Clone)]
struct Turnover {
    seq: i64,
    came: Vec<String>,
    ended: Vec<String>,
}

/// The first commits of a repository up to one of them, which all are right.
#[derive(Debug, Clone)]
pub struct Chain {
    repo_id: String,
    view: String,
    founder: String,
    /// As in [`Known`].
    rules: Vec<Rule>,
    commits: HashMap<String, Place>,
    head: String,
    head_digest: String,
    /// The record with the key that the server signs with.
    server_key: String,
    /// The last record about such a key, which can be one that only announces another.
    last_key: String,
    owner_keys: Option<String>,
    /// The account of the owner, if it has one.
    owner_account: Option<String>,
    /// The computers that are in, and what they may do.
    grants: Rc<Grants>,
    /// How that came to be, for whoever asks which were in at a commit. In the order of these.
    turnovers: Vec<Turnover>,
    /// What was in the `auth` of any of them.
    auth: HashSet<String>,
    /// What was in the `changes` of any of them.
    changes: HashSet<String>,
}

impl Chain {
    /// Begin with the first commit, which came from a server.
    pub fn begin(commit: &Value, find: Find, known: &Known) -> Result<Self, Stop> {
        check(commit, find, &known.rules)?;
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
            rules: known.rules.clone(),
            commits: HashMap::new(),
            head: String::new(),
            head_digest: String::new(),
            server_key: key_oid.to_owned(),
            last_key: key_oid.to_owned(),
            owner_keys: None,
            owner_account: None,
            grants: Rc::new(Grants::of_founder(
                text(root, "founder").unwrap_or_default(),
                text(root, "founderAccount"),
            )),
            turnovers: Vec::new(),
            auth: HashSet::new(),
            changes: HashSet::new(),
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
        check(commit, find, &self.rules)?;
        let map = fields(commit).map_err(its_own)?;
        if text(map, "repoId") != Some(&self.repo_id) || text(map, "view") != Some(&self.view) {
            return wrong("it is of another repository or view");
        }
        if text(map, "prev") != Some(&self.head)
            || !refers_to(map, &self.head, Some(&self.head_digest))
        {
            return wrong("prev is not the last commit");
        }
        if map.get("seq").and_then(Value::as_int) != self.commits[&self.head].seq.checked_add(1) {
            return wrong("seq is not one more than that of prev");
        }
        let digest = compute_digest("commit", map).map_err(|e| Stop::Wrong(e.to_string()))?;
        // Not copied for each commit: they become large.
        let commits = take(&mut self.commits);
        let (auth, changes) = (take(&mut self.auth), take(&mut self.changes));
        let turnovers = take(&mut self.turnovers);
        let mut next = Self {
            commits,
            turnovers,
            auth,
            changes,
            ..self.clone()
        };
        let done = next.follow(commit, map, digest, find);
        match &done {
            Ok(()) => *self = next,
            // These change only at the end of a commit that is right.
            Err(_) => {
                self.commits = next.commits;
                self.turnovers = next.turnovers;
                (self.auth, self.changes) = (next.auth, next.changes);
            }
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
        check(&found, find, &self.rules)?;
        match found.str_field("repoId") == Some(&self.repo_id) {
            true => Ok(found),
            false => wrong(format!("{oid} is of another repository")),
        }
    }

    fn follow(&mut self, commit: &Value, map: &Map, digest: String, find: Find) -> Checked {
        let mut new = HashSet::new();
        let before = Rc::clone(&self.grants);
        let time = text(map, "createdAt").unwrap_or_default();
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
                "server_key" => self.follow_key(oid, its, time, find)?,
                "owner_keys" => self.follow_owner(oid, its, find)?,
                _ => {
                    // One that a computer signed has none.
                    if !is_null(its, "serverKeyOid") {
                        self.check_signer(oid, its)?;
                    }
                    check_relations(&found, find).map_err(its_own)?;
                    self.follow_grant(oid, kind, its, map)?;
                }
            }
        }
        // After auth: the first commit by a new key has that in its own.
        if text(map, "serverKeyOid") != Some(&self.server_key) {
            return wrong("another key than that of the server signed it");
        }
        self.check_use(map, "commit", find)?;
        let changes = self.check_changes(map, time, find)?;
        let seq = map.get("seq").and_then(Value::as_int).unwrap_or_default();
        self.head = oid_of(commit)?;
        self.head_digest.clone_from(&digest);
        let server_key = self.server_key.clone();
        self.commits.insert(
            self.head.clone(),
            Place {
                seq,
                digest,
                server_key,
            },
        );
        self.auth.extend(new);
        self.changes.extend(changes);
        // The founder comes in with the first one.
        let old = match self.turnovers.is_empty() {
            true => BTreeSet::new(),
            false => before.keys(),
        };
        let now = self.grants.keys();
        let only = |of: &BTreeSet<&str>, not: &BTreeSet<&str>| -> Vec<String> {
            of.difference(not).map(|key| (*key).to_owned()).collect()
        };
        if self.turnovers.is_empty() || !Rc::ptr_eq(&before, &self.grants) {
            let (came, ended) = (only(&now, &old), only(&old, &now));
            self.turnovers.push(Turnover { seq, came, ended });
        }
        Ok(())
    }

    /// The public keys of the computers that were in at the commit with this `seq`, also of those
    /// whose time was over.
    fn computers_at(&self, seq: i64) -> BTreeSet<&str> {
        let mut are_in = BTreeSet::new();
        for turnover in self.turnovers.iter().take_while(|its| its.seq <= seq) {
            for key in &turnover.ended {
                are_in.remove(key.as_str());
            }
            are_in.extend(turnover.came.iter().map(String::as_str));
        }
        are_in
    }

    /// A `grant` or a `revoke`, which fits what it refers to, in the `auth` of `commit`.
    fn follow_grant(&mut self, oid: &str, kind: &str, its: &Map, commit: &Map) -> Checked {
        if !is_null(its, "approvals") {
            // More has to be looked at than whether the owner approved it.
            return Err(Stop::Newer(vec!["approvals".to_owned()]));
        }
        let time = text(commit, "createdAt").unwrap_or_default();
        let root = commit.get("root").and_then(Value::as_obj);
        let older = root.map_or(&[][..], |root| items(root, "legacyRoots"));
        let by = match text(its, "by") {
            Some(by) if !older.iter().any(|root| root.as_str() == Some(by)) => By::Computer(by),
            None if root.is_none() => {
                return wrong(format!("{oid} is by the server, and no owner approved it"));
            }
            _ => By::Before,
        };
        let grants = Rc::make_mut(&mut self.grants);
        match (kind, by) {
            ("grant", by) => grants.grant(oid, its, by, time),
            (_, By::Computer(by)) => {
                grants.revoke(oid, its, by, self.owner_account.as_deref(), time)
            }
            (_, By::Before) => Err(format!("{oid} ends a computer before there are any")),
        }
        .map_err(Stop::Wrong)
    }

    /// Whether the computer that signed `found` may do `what` in a commit that was made at `time`.
    fn check_may(&self, oid: &str, found: &Map, what: &str, time: &str) -> Checked {
        match self
            .grants
            .may(text(found, "by").unwrap_or_default(), what, time)
        {
            true => Ok(()),
            false => wrong(format!("{oid} is by a computer that may not {what} then")),
        }
    }

    /// Whether the key of the server, which `map` is signed with, is for a `what`.
    fn check_use(&self, map: &Map, what: &str, find: Find) -> Checked {
        let key = look_up(map, &self.server_key, "server_key", find).map_err(its_own)?;
        let mut uses = items(fields(&key).map_err(its_own)?, "uses").iter();
        match uses.any(|is| is.as_str() == Some(what)) {
            true => Ok(()),
            false => wrong(format!("the key of the server is not for a {what}")),
        }
    }

    /// Whether `map` has the hash of the commit `oid`, which is one of these.
    fn refers_to_commit(&self, map: &Map, oid: &str) -> bool {
        let place = self.commits.get(oid);
        refers_to(map, oid, place.map(|place| place.digest.as_str()))
    }

    fn follow_key(&mut self, oid: &str, key: &Map, time: &str, find: Find) -> Checked {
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
        // Of these only a withdraw can be by a computer.
        if !is_null(key, "by") {
            self.check_may(oid, key, "invite", time)?;
        }
        // The last key if that was only announced.
        let announced = || {
            let last = look_up(key, &self.last_key, "server_key", find).map_err(its_own)?;
            let is_it = last.str_field("step") == Some("announce");
            Ok(is_it.then_some(last))
        };
        match step {
            "announce" => {}
            "withdraw" => {
                if announced()?.is_none() {
                    return wrong(format!("{oid} withdraws nothing that was announced"));
                }
            }
            "switch" => {
                let last = announced()?;
                let same = |name| {
                    last.as_ref()
                        .is_some_and(|last| last.get(name) == key.get(name))
                };
                if !same("publicKey") || !same("uses") {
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
        if self.owner_keys.is_none() {
            // Later ones follow these, and what they were approved for says no commit.
            let accepted = accepted_commit(keys, find).map_err(its_own)?;
            let request = fields(&accepted.request).map_err(its_own)?;
            let place = self.commits.get(&accepted.commit);
            let Some(place) = place.filter(|_| self.refers_to_commit(request, &accepted.commit))
            else {
                return wrong(format!(
                    "{oid} was accepted at a commit that is not before this"
                ));
            };
            // The server can have another key since then.
            if place.server_key != accepted.server_key {
                return wrong(format!(
                    "{oid} was accepted with another key than that of the server at that commit"
                ));
            }
            // Those that came since then do not matter: the owner sees them as they come.
            let its: BTreeSet<&str> = accepted.computers.iter().map(String::as_str).collect();
            if its != self.computers_at(place.seq) {
                return wrong(format!(
                    "{oid} was accepted with other computers than were in at that commit"
                ));
            }
        }
        let list_oid = oid_in(keys, "listOid", "owner_list").map_err(its_own)?;
        let list = look_up(keys, list_oid, "owner_list", find).map_err(its_own)?;
        let account = list
            .get("scope")
            .and_then(|scope| scope.str_field("account"));
        self.owner_account = account.map(str::to_owned);
        self.owner_keys = Some(oid.to_owned());
        Ok(())
    }

    /// The changes, what was said about them, and that they were tested together. Gives the oids of
    /// the changes.
    fn check_changes(&self, map: &Map, time: &str, find: Find) -> Result<HashSet<String>, Stop> {
        let oids = |name| items(map, name).iter().filter_map(Value::as_str);
        let refs = map.get("refs").and_then(Value::as_obj);
        // Whether `of` and the commit mean the same record.
        let is_same = |of: &Map, oid: &str| {
            let digest = refs.and_then(|refs| text(refs, oid));
            refers_to(of, oid, digest)
        };
        let mut changes = HashSet::new();
        for oid in oids("changes") {
            if self.changes.contains(oid) || !changes.insert(oid.to_owned()) {
                return wrong(format!("{oid} was in changes before"));
            }
            let found = self.record(map, oid, "change", find)?;
            let change = fields(&found).map_err(its_own)?;
            self.check_may(oid, change, "write", time)?;
            if text(change, "view") != Some(&self.view) {
                return wrong(format!("{oid} is for another view"));
            }
            let base = text(change, "baseCommit").unwrap_or_default();
            if !self.refers_to_commit(change, base) {
                return wrong(format!("{oid} began with a commit that is not before this"));
            }
            self.check_ops(oid, change, time, find)?;
        }
        // The change that a record is about, which has to be one of these.
        let about = |oid: &str, found: &Map| match text(found, "changeOid") {
            Some(of) if changes.contains(of) && is_same(found, of) => Ok(of.to_owned()),
            _ => wrong(format!(
                "{oid} is about a change that is not of this commit"
            )),
        };
        let mut verified = HashSet::new();
        for oid in oids("verifications") {
            let found = self.record(map, oid, "verification", find)?;
            let found = fields(&found).map_err(its_own)?;
            self.check_may(oid, found, "write", time)?;
            let of = about(oid, found)?;
            if text(found, "verdict") == Some("ok") {
                verified.insert(of);
            }
        }
        if let Some(oid) = oids("changes").find(|oid| !verified.contains(*oid)) {
            return wrong(format!("nobody verified {oid}"));
        }
        for oid in oids("testChanges") {
            let found = self.record(map, oid, "test_change", find)?;
            let found = fields(&found).map_err(its_own)?;
            self.check_signer(oid, found)?;
            about(oid, found)?;
        }
        if is_null(map, "testRun") {
            return Ok(changes);
        }
        let oid = oid_in(map, "testRun", "test_run").map_err(its_own)?;
        let found = self.record(map, oid, "test_run", find)?;
        let run = fields(&found).map_err(its_own)?;
        self.check_signer(oid, run)?;
        self.check_use(map, "test", find)?;
        check_relations(&found, find).map_err(its_own)?;
        let is_of_this = text(run, "baseCommit") == Some(&self.head)
            && self.refers_to_commit(run, &self.head)
            && ["changes", "treeOid", "treeDigest"]
                .iter()
                .all(|name| run.get(*name) == map.get(*name))
            && oids("changes").all(|oid| is_same(run, oid));
        let wanted = [("scope", "all"), ("purpose", "land"), ("result", "pass")];
        let has_passed = wanted.iter().all(|(name, is)| text(run, name) == Some(is));
        match is_of_this && has_passed {
            true => Ok(changes),
            false => wrong("testRun is not a test of all of this that passed"),
        }
    }

    /// The operations of the change `of`: that they are those that it means, and that computers that
    /// may write signed them.
    ///
    /// The oid of an operation says nothing about who signed it. So a copy with a signature that does
    /// not count is only that: another copy can have one that does.
    fn check_ops(&self, of: &str, change: &Map, time: &str, find: Find) -> Checked {
        let oids = items(change, "ops").iter().filter_map(Value::as_str);
        let found: Vec<_> = oids.map(|oid| (oid, find(oid))).collect();
        let missing = found.iter().filter(|(_, found)| found.is_none());
        let missing: Vec<String> = missing.map(|(oid, _)| (*oid).to_owned()).collect();
        if !missing.is_empty() {
            return Err(Stop::Missing(missing));
        }
        let mut digests = Vec::new();
        for (oid, found) in &found {
            let Some(found) = found else { continue };
            let copy = |why: String| Stop::Copy {
                oid: (*oid).to_owned(),
                why,
            };
            let map = fields(found).map_err(|e| copy(e.to_string()))?;
            let digest = found.digest("operation").map_err(|e| copy(e.to_string()))?;
            let digits = oid.strip_prefix("operation_");
            let is_it = digits.is_some_and(|digits| digest.starts_with(digits))
                && map.get("oid").is_none_or(|its| its.as_str() == Some(oid));
            if !is_it {
                return Err(copy("it is another object".to_owned()));
            }
            let key = check_older_signature(map, oid).map_err(|e| copy(e.to_string()))?;
            if !self.grants.may(key, "write", time) {
                return Err(match is_null(change, "proposalOid") {
                    true => copy("its key may not write".to_owned()),
                    // Those of a proposal may be signed by who made that.
                    false => Stop::Newer(vec!["proposalOid".to_owned()]),
                });
            }
            check_for_change(found).map_err(|e| match its_own(e) {
                Stop::Wrong(why) => Stop::Wrong(format!("{oid} in {of}: {why}")),
                stop => stop,
            })?;
            digests.push(digest);
        }
        match text(change, "opsDigest") == Some(&ops_digest(digests.iter().map(String::as_str))) {
            true => Ok(()),
            false => wrong(format!("opsDigest of {of} is not that of its operations")),
        }
    }

    /// Whether the key that the server has now signed `found`, and no computer.
    fn check_signer(&self, oid: &str, found: &Map) -> Checked {
        match text(found, "serverKeyOid") == Some(&self.server_key) {
            true => Ok(()),
            false => wrong(format!("another key than that of the server signed {oid}")),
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
