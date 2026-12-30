//! Who else works on something: leases, and operations that somebody has not built on.
//!
//! Neither keeps anybody from anything. They tell early what would be a conflict later.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use avcs_core::Value;
use avcs_objects::{Decision, Lease, Operation, RoleName};
use avcs_reducer::{cmp_utf16, keys_of};
use avcs_store::ObjectStore;
use avcs_store::lock::LockOptions;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::conversation::{Conversations, may_be_same};
use crate::read::{Source, as_typed, closure, if_present, is_oid_of, read, read_typed};
use crate::write::{WriteError, Writer, iso};
use crate::{RepoError, Trust};

/// A lease that is in the way of another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseConflict {
    /// What was asked for.
    pub scope: String,
    /// Who has it.
    pub held_by: String,
    /// It is held under the same name, but in another conversation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub other_conversation: bool,
    /// The lease.
    pub lease_oid: String,
}

/// Whether what is done in one scope can be in the way of the other: they are the same, one is a
/// directory (`file:src/*`) that the other is in, or one is a symbol of the file that the other is.
pub fn scopes_overlap(a: &str, b: &str) -> bool {
    let is_in = |dir: &str, other: &str| {
        let dir = dir.trim_end_matches('*');
        dir.ends_with('/') && other.starts_with(dir)
    };
    let is_symbol_of = |symbol: &str, file: &str| {
        let path = symbol.strip_prefix("symbol:");
        let path = path.and_then(|s| s.split('#').next());
        path.is_some() && path == file.strip_prefix("file:")
    };
    a == b || is_in(a, b) || is_in(b, a) || is_symbol_of(a, b) || is_symbol_of(b, a)
}

/// The leases in force at `now`, by oid.
fn in_force(store: Source, now: &str) -> Result<Vec<(String, Lease)>, RepoError> {
    let mut found = Vec::new();
    for oid in store.oids("lease")? {
        if let Some(lease) = readable::<Lease>(store, &oid, "lease")?
            && lease.released_at.as_ref().is_none_or(String::is_empty)
            && *lease.expires_at > *now
        {
            found.push((oid, lease));
        }
    }
    Ok(found)
}

/// The leases in force, by oid. Nobody signs a lease, so whoever it names may not know of it.
pub fn active_leases(store: &ObjectStore) -> Result<Vec<(String, Lease)>, RepoError> {
    in_force(Source::new(store), &iso(std::time::SystemTime::now()))
}

/// The object `oid` of type `kind`, unless it is not here or does not have the form of one.
fn readable<T: DeserializeOwned>(
    store: Source,
    oid: &str,
    kind: &str,
) -> Result<Option<T>, RepoError> {
    match if_present(read_typed(store, oid, kind)) {
        Err(RepoError::Malformed { .. }) => Ok(None),
        found => found,
    }
}

impl Writer<'_> {
    /// How long a lease is in force, unless something else is said.
    pub const LEASE: Duration = Duration::from_secs(30 * 60);

    /// Write `lease`, to be in force for `ttl` from now on, unless somebody else has one that is
    /// in the way. Then nothing is written, and those are returned. Two leases can be in force for
    /// the same if both are `shared`.
    ///
    /// Somebody else is also who has the same name, if the sessions of the two leases are known to be
    /// of different conversations.
    ///
    /// What was put here before is [flushed](Self::flush) first, and so is the lease.
    pub fn lease(
        &mut self,
        mut lease: Lease,
        ttl: Duration,
    ) -> Result<Result<String, Vec<LeaseConflict>>, WriteError> {
        self.flush()?;
        // Of two who ask at the same time one has to see the lease of the other.
        let guard = self.store.lock("leases", &LockOptions::default())?;
        lease.acquired_at = self.now();
        lease.expires_at = iso(self.time() + ttl);
        let mut conflicts = Vec::new();
        let mut conversations = Conversations::new(Source::new(self.store));
        let conversation = conversations.of(&lease.session_oid)?;
        for (oid, held) in in_force(Source::new(self.store), &lease.acquired_at)? {
            let is_exclusive = lease.mode == "exclusive" || held.mode == "exclusive";
            let is_namesake = held.actor.id == lease.actor.id;
            if !is_exclusive
                || (is_namesake
                    && may_be_same(
                        conversation.as_deref(),
                        conversations.of(&held.session_oid)?.as_deref(),
                    ))
            {
                continue;
            }
            for scope in &lease.write_scopes {
                for theirs in &held.write_scopes {
                    if scopes_overlap(scope, theirs) {
                        conflicts.push(LeaseConflict {
                            scope: scope.clone(),
                            held_by: held.actor.id.clone(),
                            other_conversation: is_namesake,
                            lease_oid: oid.clone(),
                        });
                    }
                }
            }
        }
        if !conflicts.is_empty() {
            return Ok(Err(conflicts));
        }
        if !guard.is_held() {
            return Err(RepoError::LockLost("leases".into()).into());
        }
        let oid = self.put(lease)?;
        self.flush()?;
        Ok(Ok(oid))
    }
}

/// Whose work to compare with that of others, and where.
#[derive(Debug, Clone, Default)]
pub struct Concern<'a> {
    /// What to look at, e.g. `file:src/a.ts`; besides what the session worked on. If there is
    /// neither this nor a session, everything that the actor worked on.
    pub keys: Vec<String>,
    /// A session whose operations are not those of others.
    pub session: Option<&'a str>,
    /// Who is not somebody else; the actor of the session if it is left out. If there is no
    /// session either, everybody is somebody else.
    pub actor: Option<&'a str>,
    /// The id of the conversation that the actor works in; that of the session if it is left out. What
    /// is known to be of another one is of somebody else, whatever its actor is called.
    pub conversation: Option<&'a str>,
    /// The line to look at, `main` if it is left out.
    pub line: Option<&'a str>,
    /// Look at every line.
    pub across_lines: bool,
}

/// What others do with something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    /// What it is about, e.g. `file:src/a.ts`.
    pub key: String,
    /// Operations of others that nobody has built on or rejected yet, oldest first.
    pub theirs: Vec<Rival>,
    /// Leases of others.
    pub lease_holders: Vec<LeaseHolder>,
}

/// An operation of somebody else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rival {
    /// The operation.
    pub op: String,
    /// Who it says it is by. It may not be signed.
    pub actor: String,
    /// It is by the same name, but from another conversation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub other_conversation: bool,
    /// Its place in the order of operations.
    pub lamport: i64,
    /// What it says it is for.
    pub purpose: String,
    /// When it says it was written.
    pub created_at: String,
    /// The line it is on, if every line was looked at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

/// A lease of somebody else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseHolder {
    /// Who has it.
    pub actor: String,
    /// It is held under the same name, but in another conversation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub other_conversation: bool,
    /// The lease.
    pub lease_oid: String,
    /// The first of its scopes that overlaps.
    pub scope: String,
    /// Until when it is in force.
    pub expires_at: String,
}

/// What others do with the same things without the one that `asked` is about having built on it.
/// Nothing is folded.
///
/// If the repository has members, only what a reviewer rejected is left out for that.
pub fn contention(store: &ObjectStore, asked: &Concern) -> Result<Vec<Warning>, RepoError> {
    let store = Source::new(store);
    let mut me = Me {
        actor: asked.actor.map(str::to_owned),
        conversation: asked.conversation.map(str::to_owned),
        all: Conversations::new(store),
    };
    let mut keys: BTreeSet<String> = asked.keys.iter().cloned().collect();
    let mut mine: Vec<String> = Vec::new();
    if let Some(session) = asked.session {
        let read: avcs_objects::Session = read_typed(store, session, "session")?;
        me.actor = me.actor.or(Some(read.actor.id));
        if me.conversation.is_none() {
            me.conversation = me.all.of(session)?;
        }
    }
    let mut known: HashMap<String, Option<Operation>> = HashMap::new();
    match (asked.session, me.actor.is_some()) {
        (None, true) if !keys.is_empty() => {
            for key in &keys {
                for (oid, op) in on_key(store, key, &mut known)? {
                    if me.is(&op.actor.id, &op.session_oid)? {
                        mine.push(oid);
                    }
                }
            }
        }
        (None, false) => (),
        (session, _) => {
            for oid in store.oids("operation")? {
                let Some(op) = readable::<Operation>(store, &oid, "operation")? else {
                    continue;
                };
                let is_mine = match session {
                    Some(session) => op.session_oid == session,
                    None => me.is(&op.actor.id, &op.session_oid)?,
                };
                if is_mine {
                    keys.extend(keys_of(&op).unwrap_or_default());
                    mine.push(oid);
                }
            }
        }
    }
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys: Vec<String> = keys.into_iter().collect();
    keys.sort_by(|a, b| cmp_utf16(a, b));

    let rejected = rejected(store)?;
    let line = asked.line.unwrap_or("main");
    let mut found = Vec::new();
    for key in keys {
        let mut ops = on_key(store, &key, &mut known)?;
        ops.retain(|(_, op)| {
            let on = op.line.as_deref().unwrap_or("main");
            op.private != Some(true) && (asked.across_lines || on == line)
        });
        let mut theirs = HashSet::new();
        for (oid, op) in &ops {
            if !me.is(&op.actor.id, &op.session_oid)? {
                theirs.insert(oid.clone());
            }
        }
        found.push((key, ops, theirs));
    }
    // Looking at what everything was built on takes long, so it is done once, and only if somebody
    // else is there at all.
    let all = || found.iter().flat_map(|(_, ops, _)| ops);
    let mut others = found.iter().flat_map(|(_, _, theirs)| theirs);
    let mut seen = HashSet::new();
    if others.any(|oid| !rejected.contains(oid)) {
        let built_on = all().flat_map(|(_, op)| op.causal_deps.iter().cloned());
        seen = closure(
            store,
            mine.into_iter().chain(built_on),
            false,
            &HashSet::new(),
        )?;
    }
    let mut leases = Vec::new();
    for (oid, lease) in in_force(store, &iso(std::time::SystemTime::now()))? {
        if !me.is(&lease.actor.id, &lease.session_oid)? {
            leases.push((oid, lease));
        }
    }
    let is_namesake = |actor: &String| Some(actor) == me.actor.as_ref();

    let mut warnings = Vec::new();
    for (key, mut ops, theirs) in found {
        ops.retain(|(oid, _)| {
            theirs.contains(oid) && !seen.contains(oid) && !rejected.contains(oid)
        });
        ops.sort_by(|(a, x), (b, y)| (x.lamport, a).cmp(&(y.lamport, b)));
        let theirs = ops.into_iter().map(|(oid, op)| Rival {
            op: oid,
            other_conversation: is_namesake(&op.actor.id),
            actor: op.actor.id,
            lamport: op.lamport,
            purpose: op.declared_purpose,
            created_at: op.created_at,
            line: asked
                .across_lines
                .then(|| op.line.unwrap_or_else(|| "main".into())),
        });
        let holders = leases.iter().filter_map(|(oid, lease)| {
            let scope = lease
                .write_scopes
                .iter()
                .find(|s| scopes_overlap(&key, s))?;
            Some(LeaseHolder {
                actor: lease.actor.id.clone(),
                other_conversation: is_namesake(&lease.actor.id),
                lease_oid: oid.clone(),
                scope: scope.clone(),
                expires_at: lease.expires_at.clone(),
            })
        });
        let (theirs, lease_holders): (Vec<_>, Vec<_>) = (theirs.collect(), holders.collect());
        if !theirs.is_empty() || !lease_holders.is_empty() {
            warnings.push(Warning {
                key,
                theirs,
                lease_holders,
            });
        }
    }
    Ok(warnings)
}

/// Whoever asks what others do.
struct Me<'s> {
    actor: Option<String>,
    conversation: Option<String>,
    all: Conversations<'s>,
}

impl Me<'_> {
    /// Whether what `actor` did in `session` is mine: the name is the same, and the conversation too
    /// unless it is not known of one of the two.
    fn is(&mut self, actor: &str, session: &str) -> Result<bool, RepoError> {
        if self.actor.as_deref() != Some(actor) {
            return Ok(false);
        }
        // Without one there is nothing to compare, so no session has to be read.
        if self.conversation.is_none() {
            return Ok(true);
        }
        let theirs = self.all.of(session)?;
        Ok(may_be_same(self.conversation.as_deref(), theirs.as_deref()))
    }
}

/// The operations that the index has for `key`, with their oids. `known` are those read before.
fn on_key(
    store: Source,
    key: &str,
    known: &mut HashMap<String, Option<Operation>>,
) -> Result<Vec<(String, Operation)>, RepoError> {
    let mut found = Vec::new();
    for oid in store.read_entity_index(key)? {
        if !is_oid_of("operation", &oid) {
            continue;
        }
        if !known.contains_key(&oid) {
            let op = readable(store, &oid, "operation")?;
            known.insert(oid.clone(), op);
        }
        if let Some(op) = &known[&oid] {
            found.push((oid, op.clone()));
        }
    }
    Ok(found)
}

/// The operations that somebody whose decisions count rejected.
fn rejected(store: Source) -> Result<HashSet<String>, RepoError> {
    let trust = Trust::load(&store)?;
    let mut rejected = HashSet::new();
    for oid in store.oids("decision")? {
        let obj: Option<Value> = match if_present(read(store, &oid)) {
            Err(RepoError::Malformed { .. }) => None,
            obj => obj?,
        };
        if let Some(obj) = obj
            && trust.counts(&oid, &obj, &RoleName::Reviewer)
            && let Ok(decision) = as_typed::<Decision>(&oid, &obj, "decision")
        {
            rejected.extend(decision.rejected_ops);
        }
    }
    Ok(rejected)
}
