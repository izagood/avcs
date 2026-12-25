//! Picking the operations of a view and reducing them.

use std::collections::{BTreeSet, HashMap, HashSet};

use avcs_core::Value;
use avcs_objects::{
    Checkpoint, Decision, Evidence, Intent, Line, Operation, OperationStatus, Policy, Promotion,
    RoleName, ViewQuery,
};
use avcs_reducer::policy::compute_reliability;
use avcs_reducer::{FileConflict, Limit, ReduceInput, Reduction, materialize};
use avcs_store::ObjectStore;

use crate::read::{
    Contents, active_policy, check, closure, get_view, if_present, landed_workspaces, read_typed,
    typed,
};
use crate::{RepoError, Trust};

/// How to look at a view.
#[derive(Debug, Clone, Default)]
pub struct FoldOptions {
    /// Include the operations of this workspace although it has not landed.
    pub workspace: Option<String>,
    /// Project operations with these statuses instead of those the view names.
    pub include_statuses: Option<Vec<OperationStatus>>,
}

/// The state of a view.
#[derive(Debug, Clone)]
pub struct Fold {
    /// The tree, and how it came about. Operations that are held back because no member vouches
    /// for them are in `statuses` as `quarantined`.
    pub reduction: Reduction,
    /// Files with edits that overlap.
    pub file_conflicts: Vec<FileConflict>,
    /// Operations left out because something they were built on has not arrived.
    pub pending: Vec<String>,
    /// How many pieces of evidence and decisions do not count for lack of a signature.
    pub untrusted: usize,
    /// Memberships and revocations without effect. A revocation among them may still have to be
    /// signed by a root, so tell the user.
    pub unverified_memberships: Vec<String>,
}

/// Reduce the view `name`.
///
/// - Evidence, decisions and promotions count if a member signed them that has the role for it:
///   proposer for evidence, reviewer for the others. See [`Trust`] for repositories without
///   members.
/// - Operations that no member with the role of proposer signed are quarantined, unless a
///   reviewer promoted them or they are part of a protected head. The latter keeps the files of
///   somebody whose key was revoked.
/// - Passing evidence says nothing about the standing of somebody who produced it for their own
///   operation.
/// - Nothing is written, not even what the reference implementation fills in on the way.
///
/// A store that another implementation writes to has to be prepared first; see
/// [`ObjectStore::compare_copies`].
pub fn fold_view(
    store: &ObjectStore,
    name: &str,
    options: &FoldOptions,
) -> Result<Fold, RepoError> {
    let trust = Trust::load(store)?;
    let query = get_view(store, name)?.query;
    let found = select(store, &query, options.workspace.as_deref())?;
    let (found, pending) = causally_complete(store, found)?;
    let (ops, quarantined) = quarantine(store, &trust, found)?;

    let statuses = options.include_statuses.as_ref();
    let project = statuses.unwrap_or(&query.include_statuses);
    let mut fold = reduce_ops(store, &trust, &ops, project)?;
    fold.pending = pending;
    let held = quarantined.into_iter();
    let held = held.map(|oid| (oid, OperationStatus::Quarantined));
    fold.reduction.statuses.extend(held);
    Ok(fold)
}

/// An operation as it is stored.
type Stored = (String, Value);

/// The operations it was built on.
fn deps(op: &Value) -> impl Iterator<Item = &str> {
    let deps = match op.get("causalDeps") {
        Some(Value::Arr(deps)) => deps.as_slice(),
        _ => &[],
    };
    deps.iter().filter_map(Value::as_str)
}

/// The operations that `query` asks for.
fn select(
    store: &ObjectStore,
    query: &ViewQuery,
    workspace: Option<&str>,
) -> Result<Vec<Stored>, RepoError> {
    let line = query.line.as_deref().unwrap_or("main");
    let landed = landed_workspaces(store)?;
    let inherited = inherited(store, line)?;
    let visible = |oid: &str, on: &str, ws: Option<&str>| {
        (on == line || inherited.contains(oid))
            && ws.is_none_or(|w| w.is_empty() || Some(w) == workspace || landed.contains(w))
    };
    let none_of = |list: &Option<Vec<String>>| -> HashSet<String> {
        list.iter().flatten().cloned().collect()
    };
    let excluded = none_of(&query.exclude_ops);
    let (intents, sessions) = (none_of(&query.intent_oids), none_of(&query.session_oids));
    let asked = |only: &HashSet<String>, op: &Value, field| {
        only.is_empty() || op.str_field(field).is_some_and(|v| only.contains(v))
    };

    // The log saves reading what cannot be in the view. It does not tell what there is: a line
    // may be missing from it.
    let logged = store.read_op_log()?.into_iter();
    let logged: HashMap<String, _> = logged.filter_map(|e| Some((e.oid, e.meta?))).collect();
    let mut found = Vec::new();
    for oid in store.list_oids(Some("operation"))? {
        let skip = logged
            .get(&oid)
            .is_some_and(|m| !visible(&oid, &m.line, m.workspace.as_deref()));
        if skip || excluded.contains(&oid) {
            continue;
        }
        let Some(op) = if_present(store.get(&oid))? else {
            continue;
        };
        let on = op.str_field("line").unwrap_or("main");
        if visible(&oid, on, op.str_field("workspace"))
            && asked(&intents, &op, "intentOid")
            && asked(&sessions, &op, "sessionOid")
        {
            found.push((oid, op));
        }
    }
    Ok(found)
}

/// What the line `name` had when it was forked.
fn inherited(store: &ObjectStore, name: &str) -> Result<HashSet<String>, RepoError> {
    let Some(oid) = store.get_ref(&format!("line:{name}"))? else {
        return Ok(HashSet::new());
    };
    let line: Line = read_typed(store, &oid, "line")?;
    let Some(fork) = line.fork_checkpoint_oid else {
        return Ok(HashSet::new());
    };
    let fork: Checkpoint = read_typed(store, &fork, "checkpoint")?;
    closure(store, fork.head_ops)
}

/// Split off the operations that were built, however indirectly, on one that has not arrived.
/// Applied without it, they would give a tree that never was. One that is stored but not among
/// `found`, such as an operation of another line, has arrived.
fn causally_complete(
    store: &ObjectStore,
    found: Vec<Stored>,
) -> Result<(Vec<Stored>, Vec<String>), RepoError> {
    let index: HashMap<&str, usize> = found
        .iter()
        .enumerate()
        .map(|(i, (oid, _))| (oid.as_str(), i))
        .collect();
    let mut arrived: HashMap<&str, bool> = HashMap::new();
    let mut built_on: Vec<Vec<usize>> = vec![Vec::new(); found.len()];
    let mut waiting = vec![false; found.len()];
    let mut todo = Vec::new();
    for (i, (_, op)) in found.iter().enumerate() {
        for dep in deps(op) {
            if let Some(&d) = index.get(dep) {
                built_on[d].push(i);
                continue;
            }
            let here = match arrived.get(dep) {
                Some(here) => *here,
                None => {
                    let here = if_present(store.has(dep))?.unwrap_or(false);
                    arrived.insert(dep, here);
                    here
                }
            };
            if !here && !waiting[i] {
                waiting[i] = true;
                todo.push(i);
            }
        }
    }
    while let Some(i) = todo.pop() {
        for &later in &built_on[i] {
            if !waiting[later] {
                waiting[later] = true;
                todo.push(later);
            }
        }
    }
    let (mut complete, mut pending) = (Vec::new(), Vec::new());
    for (op, waits) in found.into_iter().zip(waiting) {
        match waits {
            true => pending.push(op.0),
            false => complete.push(op),
        }
    }
    pending.sort();
    Ok((complete, pending))
}

/// Split off the operations that nobody vouches for.
fn quarantine(
    store: &ObjectStore,
    trust: &Trust,
    found: Vec<Stored>,
) -> Result<(Vec<Operation>, BTreeSet<String>), RepoError> {
    let (own, others): (Vec<Stored>, Vec<Stored>) = found
        .into_iter()
        .partition(|(oid, op)| trust.counts(oid, op, &RoleName::Proposer));
    let mut kept = own;
    let mut held = BTreeSet::new();
    if !others.is_empty() {
        let (promotions, _) =
            trust.read::<Promotion>(store, "promotion", &RoleName::Reviewer, false)?;
        let mut taken: HashSet<String> = promotions.into_iter().flat_map(|p| p.ops).collect();
        taken.extend(protected(store)?);
        for (oid, op) in others {
            match taken.contains(&oid) {
                true => kept.push((oid, op)),
                false => _ = held.insert(oid),
            }
        }
    }
    let ops = kept.iter().map(|(oid, op)| {
        let mut op: Operation = typed(oid, op)?;
        op.oid = Some(oid.clone());
        Ok(op)
    });
    Ok((ops.collect::<Result<_, RepoError>>()?, held))
}

/// Every operation that is part of a protected head.
fn protected(store: &ObjectStore) -> Result<HashSet<String>, RepoError> {
    let mut heads = Vec::new();
    for (name, oid) in store.list_refs()? {
        if name.starts_with("head:") {
            heads.extend(read_typed::<Checkpoint>(store, &oid, "checkpoint")?.head_ops);
        }
    }
    closure(store, heads)
}

/// Reduce `ops` with everything the store has to say about them.
fn reduce_ops(
    store: &ObjectStore,
    trust: &Trust,
    ops: &[Operation],
    project: &[OperationStatus],
) -> Result<Fold, RepoError> {
    // Before reading their contents. The rest is checked by the reduction.
    check(Limit::Operations, ops.len() as u64, Limit::Operations.max())?;
    let policy: Policy = active_policy(store)?;
    let signed = policy.require_signed_evidence == Some(true);
    let (evidence, no_evidence) =
        trust.read::<Evidence>(store, "evidence", &RoleName::Proposer, signed)?;
    let signed = policy.require_signed_decisions == Some(true);
    let (decisions, no_decisions) =
        trust.read::<Decision>(store, "decision", &RoleName::Reviewer, signed)?;

    let mut intents: HashMap<String, Intent> = HashMap::new();
    for op in ops {
        let oid = &op.intent_oid;
        if intents.contains_key(oid) {
            continue;
        }
        if let Some(intent) = if_present(store.get(oid))?
            && intent.str_field("type") == Some("intent")
        {
            intents.insert(oid.clone(), typed(oid, &intent)?);
        }
    }

    let contents = Contents::of(store, ops)?;
    let reliability = compute_reliability(ops, &by_others(ops, &evidence), &decisions);
    let (reduction, file_conflicts) = materialize(ReduceInput {
        ops,
        evidence: &evidence,
        decisions: &decisions,
        intents: &intents,
        policy: &policy,
        project,
        blobs: &contents.blobs,
        reliability: &reliability,
        authority: &trust.weights(),
    })?;
    Ok(Fold {
        reduction,
        file_conflicts,
        pending: Vec::new(),
        untrusted: no_evidence + no_decisions,
        unverified_memberships: trust.unverified().to_vec(),
    })
}

/// `evidence` without what its producers say about their own operations.
fn by_others(ops: &[Operation], evidence: &[Evidence]) -> Vec<Evidence> {
    let authors = ops.iter().filter_map(|op| Some((op.oid.as_deref()?, op)));
    let authors: HashMap<&str, &str> = authors.map(|(oid, op)| (oid, &*op.actor.id)).collect();
    let mut evidence = evidence.to_vec();
    for e in &mut evidence {
        let producer = &e.produced_by.id;
        e.for_ops
            .retain(|op| authors.get(op.as_str()) != Some(&producer.as_str()));
    }
    evidence
}
