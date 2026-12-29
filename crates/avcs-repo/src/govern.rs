//! What reviewers and admins say about a repository: whose work counts after all, by which rules a
//! head moves, and which contents have to go.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use avcs_core::{Value, base64, canonical::sha256_hex};
use avcs_objects::{
    AnyObject, EvidenceKind, Operation, Promotion, Protection, Redaction, RoleName,
};
use avcs_store::lock::LockOptions;
use avcs_store::redaction::apply_redactions;
use avcs_store::{ObjectStore, StoreError};

use crate::RepoError;
use crate::gc::name_all;
use crate::read::{Source, deps, if_present, is_oid_of, read, read_typed};
use crate::trust::{Records, Trust};
use crate::undo::{is_evicted, parts_of, scrub};
use crate::write::{WriteError, Writer};

/// Those of `operations`, and of what they were built on, that do not count: no member vouches for
/// them, nobody promoted them, and they are part of no protected head. What an operation that counts
/// was built on is not looked at. Those that are not here are left out.
pub fn set_aside(store: &ObjectStore, operations: &[String]) -> Result<Vec<String>, RepoError> {
    let trust = Trust::load(store)?;
    let source = Source::new(store);
    let mut records = Records::new(source, &trust, "main");
    records.lenient = true;
    let mut seen: HashSet<String> = operations.iter().cloned().collect();
    let mut todo: Vec<String> = operations.to_vec();
    let mut found = Vec::new();
    while let Some(oid) = todo.pop() {
        let Some(op) = if_present(read(source, &oid))? else {
            continue;
        };
        if op.str_field("type") != Some("operation")
            || trust.counts(&oid, &op, &RoleName::Proposer)
            || records.is_accepted(&oid)?
        {
            continue;
        }
        for dep in deps(&op) {
            if seen.insert(dep.to_owned()) {
                todo.push(dep.to_owned());
            }
        }
        found.push(oid);
    }
    found.sort();
    Ok(found)
}

/// A content that is to be evicted for good, and what else that is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eviction {
    /// The blob that was asked about.
    pub blob: String,
    /// The blobs that go: the parts of the content, if it has any, and `blob`.
    pub blobs: Vec<String>,
    /// How many other parts of it are gone already.
    pub gone: usize,
    /// How long that is which goes, in bytes. What stands in for a part that is gone is not counted.
    pub length: usize,
    /// The operations that name any of it, by the file they are about.
    pub operations: BTreeMap<String, BTreeSet<String>>,
    /// Other contents that share a part with it. They cannot be read any more afterwards.
    pub broken: BTreeSet<String>,
    /// How many other objects name any of it.
    pub others: usize,
    /// The other contents that the same files had, which stay and may hold the same text.
    pub staying: BTreeMap<String, BTreeSet<String>>,
}

impl Eviction {
    /// Look at what evicting the content `blob` is about. Nothing is changed.
    pub fn of(store: &ObjectStore, blob: &str) -> Result<Self, WriteError> {
        let stored = store.get(blob)?;
        if stored.str_field("type") != Some("blob") {
            return Err(invalid(format!("{blob} is not a content")));
        }
        if is_evicted(&stored) {
            return Err(WriteError::Evicted(blob.to_owned()));
        }
        let (mut blobs, mut gone, mut length) = (Vec::new(), 0, 0);
        for part in pieces(store, blob)? {
            match is_evicted(&store.get(&part)?) {
                true => gone += 1,
                false => blobs.push(part),
            }
        }
        for part in in_order(&stored).unwrap_or_else(|| vec![blob.to_owned()]) {
            let of_part = store.get(&part)?;
            if !is_evicted(&of_part) {
                length += bytes_of(&of_part).len();
            }
        }

        let mut all: HashSet<String> = blobs.iter().cloned().collect();
        let mut broken = BTreeSet::new();
        let oids = store.list_oids(None)?;
        for oid in oids.iter().filter(|oid| oid.starts_with("blob_")) {
            if *oid != blob && parts_of(store, oid)?.iter().any(|p| all.contains(p)) {
                broken.insert(oid.clone());
            }
        }
        all.extend(broken.iter().cloned());

        let mut found = Self {
            blob: blob.to_owned(),
            blobs,
            gone,
            length,
            operations: BTreeMap::new(),
            broken,
            others: 0,
            staying: BTreeMap::new(),
        };
        let mut contents: HashMap<String, BTreeSet<String>> = HashMap::new();
        for oid in &oids {
            let kind = oid.split('_').next().unwrap_or_default();
            if matches!(kind, "blob" | "undo" | "redaction") {
                continue;
            }
            let object = store.get(oid)?;
            let mut named = HashSet::new();
            name_all(&object, &mut named);
            let is_named = named.iter().any(|name| all.contains(name));
            if kind != "operation" {
                found.others += usize::from(is_named);
                continue;
            }
            let body = object.get("body");
            let path = body
                .and_then(|b| b.str_field("path"))
                .or_else(|| object.get("target").and_then(|t| t.str_field("entityId")))
                .unwrap_or_default();
            if is_named {
                let of_path = found.operations.entry(path.to_owned()).or_default();
                of_path.insert(oid.clone());
            }
            if let Some(content) = body.and_then(|b| b.str_field("blobOid")) {
                let of_path = contents.entry(path.to_owned()).or_default();
                of_path.insert(content.to_owned());
            }
        }
        for path in found.operations.keys() {
            let mut left = contents.remove(path).unwrap_or_default();
            left.retain(|oid| !all.contains(oid));
            let mut staying = BTreeSet::new();
            for oid in left {
                if store.has(&oid)? && !is_evicted(&store.get(&oid)?) {
                    staying.insert(oid);
                }
            }
            if !staying.is_empty() {
                found.staying.insert(path.clone(), staying);
            }
        }
        Ok(found)
    }

    /// A short name for all that is told here. It is another one as soon as any of that is.
    pub fn digest(&self) -> String {
        sha256_hex(format!("{self:?}"))[..16].to_owned()
    }
}

/// The blobs that the content `blob` is stored in: its parts, if it has any, and then `blob`, which
/// alone tells what they are.
pub fn pieces(store: &ObjectStore, blob: &str) -> Result<Vec<String>, WriteError> {
    let mut pieces = parts_of(store, blob)?;
    pieces.sort();
    pieces.push(blob.to_owned());
    Ok(pieces)
}

/// How many of `blobs` are evicted here.
pub fn count_evicted(store: &ObjectStore, blobs: &[String]) -> Result<usize, WriteError> {
    let mut count = 0;
    for blob in blobs {
        count += usize::from(store.has(blob)? && is_evicted(&store.get(blob)?));
    }
    Ok(count)
}

/// The parts of a content, as they follow each other.
fn in_order(blob: &Value) -> Option<Vec<String>> {
    let Some(Value::Arr(parts)) = blob.get("chunks") else {
        return None;
    };
    let parts = parts.iter().filter_map(Value::as_str);
    Some(parts.map(str::to_owned).collect())
}

fn bytes_of(blob: &Value) -> Vec<u8> {
    base64::decode_lenient(blob.str_field("data").unwrap_or_default())
}

fn invalid(why: String) -> WriteError {
    StoreError::Invalid(why).into()
}

impl Writer<'_> {
    /// Fails if `obj`, which is by `actor`, would not count if this writer signed it.
    fn has_to_count(&self, actor: &str, obj: impl Into<AnyObject>) -> Result<(), WriteError> {
        match self.missing_role(obj)? {
            Some(needs) => Err(WriteError::Role {
                actor: actor.to_owned(),
                needs,
            }),
            None => Ok(()),
        }
    }

    /// Let `operations` count although no member vouches for them. From then on `by`, who has to
    /// sign this as a reviewer or with a higher role, answers for them. It cannot be taken back.
    ///
    /// Show the person what they are first: the author that an operation names proves nothing.
    pub fn promote(
        &mut self,
        operations: Vec<String>,
        by: &str,
        reason: Option<&str>,
    ) -> Result<String, WriteError> {
        if operations.is_empty() {
            return Err(invalid("there is no operation to promote".into()));
        }
        for oid in &operations {
            read_typed::<Operation>(Source::new(self.store), oid, "operation")?;
        }
        let promotion = Promotion {
            ops: operations,
            by: by.to_owned(),
            created_at: self.now(),
            reason: reason.map(str::to_owned),
            oid: None,
            sig: None,
            extra: Default::default(),
        };
        self.has_to_count(by, promotion.clone())?;
        self.put_signed(promotion)
    }

    /// Change the rules by which the head of `view` moves: `change` gets those that there are, or
    /// strict ones if there are none. Returns those from before, if any, and the new ones. What was
    /// put here before is [flushed](Self::flush) with it.
    ///
    /// `by` signs all of the rules, also those that are kept. So rules that no admin has signed are
    /// not kept: that is [`WriteError::Unconfirmed`], unless `is_all` says that `change` sets every
    /// rule. It gets strict ones then.
    ///
    /// Where there are members, `by` has to sign the rules with the key of an admin. Where there
    /// are none, nobody could give an approval, so the rules must not ask for any.
    pub fn protect(
        &mut self,
        view: &str,
        by: &str,
        is_all: bool,
        change: impl FnOnce(&mut Protection),
    ) -> Result<(Option<Protection>, Protection), WriteError> {
        let name = format!("protection:{view}");
        // Two at once must not lose what the other has changed.
        let _alone = self.store.lock(&name, &LockOptions::default())?;
        if view != "main" && self.store.get_ref(&format!("view:{view}"))?.is_none() {
            return Err(invalid(format!("there is no view {view}")));
        }
        let trust = Trust::load(self.store)?;
        let before = rules_of(self.store, view)?;
        let mut after = match &before {
            Some(before) if before.is_confirmed => before.rules.clone(),
            Some(before) if !is_all => {
                return Err(WriteError::Unconfirmed(before.rules.clone().into()));
            }
            _ => strict(view),
        };
        change(&mut after);
        after.view = view.to_owned();
        after.oid = None;
        after.sig = None;
        let known = |k: &EvidenceKind| {
            EvidenceKind::KNOWN.contains(k)
                || k.as_str()
                    .strip_prefix("custom:")
                    .is_some_and(|n| !n.is_empty())
        };
        if let Some(kind) = after.required_checks.iter().find(|k| !known(k)) {
            return Err(invalid(format!("unknown kind of check: {kind}")));
        }
        if !matches!(after.finalize_role, RoleName::Maintainer | RoleName::Admin) {
            let role = &after.finalize_role;
            return Err(invalid(format!(
                "only a maintainer or an admin can move a head, not a {role}"
            )));
        }
        if after.required_approvals < 0 {
            return Err(invalid("there cannot be less than 0 approvals".into()));
        }
        if !trust.is_governed() && (after.required_approvals > 0 || after.require_owner_approval) {
            return Err(invalid(
                "this repo has no members, so nobody could give an approval".into(),
            ));
        }
        after.created_at = self.now();
        let (oid, value) = self.sign(after.clone().into())?;
        let sig = value.get("sig").and_then(|s| s.str_field("sig"));
        if trust.is_governed()
            && !sig.is_some_and(|sig| trust.signed(by, &oid, sig, &RoleName::Admin))
        {
            return Err(WriteError::Role {
                actor: by.to_owned(),
                needs: RoleName::Admin,
            });
        }
        let same = before.as_ref().is_some_and(|before| {
            let was = Protection {
                created_at: after.created_at.clone(),
                oid: None,
                sig: None,
                ..before.rules.clone()
            };
            before.is_confirmed && was == after
        });
        if !same {
            self.put_value(&value)?;
            self.set_ref(name, &oid);
        }
        self.flush()?;
        Ok((before.map(|before| before.rules), after))
    }

    /// Evict the content that `what` is about from this repository, and from every other one that
    /// gets the redactions written here. `by` has to sign them with the key of an admin. It cannot be
    /// taken back. Returns the redactions. What was put here before is [flushed](Self::flush) with
    /// it.
    ///
    /// `reason` stays for everybody to read. Fails, and changes nothing, if the repository is not as
    /// `what` tells any more. If it does not come to its end, [`finish_redactions`] does the
    /// rest.
    pub fn redact(
        &mut self,
        what: &Eviction,
        by: &str,
        reason: &str,
    ) -> Result<Vec<String>, WriteError> {
        if Eviction::of(self.store, &what.blob)? != *what {
            return Err(WriteError::Changed);
        }
        let mut redactions = Vec::new();
        let blobs = what.blobs.iter().map(|blob| self.store.get(blob));
        let blobs = blobs.collect::<Result<Vec<_>, _>>()?;
        // A text with a salt is one that could be guessed: its hash must not stay. Nor must that of
        // a part, which has a salt of its own. If that is missing, the text that it is of tells.
        let mut has_salt = blobs.iter().any(|blob| blob.get("salt").is_some());
        for whole in &what.broken {
            has_salt = has_salt || self.store.get(whole)?.get("salt").is_some();
        }
        for (blob, content) in what.blobs.iter().zip(&blobs) {
            let bytes = bytes_of(content);
            let length = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
            let redaction = Redaction {
                blob_oid: blob.clone(),
                sha256: (!has_salt).then(|| sha256_hex(&bytes)),
                length,
                reason: reason.to_owned(),
                by: by.to_owned(),
                created_at: self.now(),
                oid: None,
                sig: None,
                extra: Default::default(),
            };
            // They all count or none does, so that is asked once.
            if redactions.is_empty() {
                self.has_to_count(by, redaction.clone())?;
            }
            redactions.push(redaction);
        }
        let mut oids = Vec::new();
        for redaction in redactions {
            oids.push(self.put_signed(redaction)?);
        }
        // All of them are there before the first content goes: then nothing has to be told again.
        self.flush()?;
        finish_redactions(self.store)?;
        for blob in &what.blobs {
            if !is_evicted(&self.store.get(blob)?) {
                return Err(invalid(format!("{blob} is still there")));
            }
        }
        Ok(oids)
    }
}

/// What [`finish_redactions`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// How many blobs lost their content.
    pub evicted: usize,
    /// The blobs that still have theirs although a redaction names them, as the admin it names did
    /// not sign it, or not with a key that counts now.
    pub left: BTreeSet<String>,
}

/// Evict what the redactions in `store` name and what is still there, with all that was derived from
/// it. Only those count that an admin signed, by the members there are now. Nothing is signed.
pub fn finish_redactions(store: &ObjectStore) -> Result<Finished, WriteError> {
    let done = apply_redactions(store)?;
    scrub(store)?;
    let mut left = BTreeSet::new();
    for oid in done.refused {
        let redaction = store.get(&oid)?;
        let blob = redaction.str_field("blobOid").unwrap_or_default();
        if is_oid_of("blob", blob) && store.has(blob)? && !is_evicted(&store.get(blob)?) {
            left.insert(blob.to_owned());
        }
    }
    Ok(Finished {
        evicted: done.evicted,
        left,
    })
}

/// The rules of a view as they are stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    /// The rules.
    pub rules: Protection,
    /// Whether an admin has signed them for this view, or there are no members, so that nobody has
    /// to. `false` as well if nobody can tell who is an admin, for want of a root key.
    pub is_confirmed: bool,
}

/// The rules by which the head of `view` moves, if it has any.
pub fn rules_of(store: &ObjectStore, view: &str) -> Result<Option<Rules>, RepoError> {
    let Some(oid) = store.get_ref(&format!("protection:{view}"))? else {
        return Ok(None);
    };
    let rules: Protection = read_typed(Source::new(store), &oid, "protection")?;
    let is_confirmed = match Trust::load(store) {
        Ok(trust) => {
            !trust.is_governed() || (rules.view == view && trust.confirms(&store.get(&oid)?))
        }
        Err(RepoError::NoRoot) => false,
        Err(e) => return Err(e),
    };
    Ok(Some(Rules {
        rules,
        is_confirmed,
    }))
}

/// The rules of a view that has none yet, before anything about them is chosen.
fn strict(view: &str) -> Protection {
    Protection {
        view: view.to_owned(),
        required_approvals: 1,
        require_owner_approval: false,
        required_checks: Vec::new(),
        finalize_role: RoleName::Maintainer,
        require_signed_ops: true,
        require_up_to_date: true,
        allow_force_push: false,
        created_at: String::new(),
        require_bound_evidence: None,
        integration: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    }
}
