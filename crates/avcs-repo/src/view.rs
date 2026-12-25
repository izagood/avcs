//! Picking the operations of a view and reducing them.

use std::collections::{HashMap, HashSet};

use avcs_core::Value;
use avcs_objects::{
    Checkpoint, Decision, Evidence, EvidenceResult, Intent, Line, Operation, OperationStatus,
    Policy, RoleName, ViewQuery,
};
use avcs_reducer::policy::compute_reliability;
use avcs_reducer::{FileConflict, ReduceInput, Reduction, materialize_until};
use avcs_store::{ObjectStore, StoreError};

use crate::head;
use crate::read::{
    Contents, Reading, Source, active_policy, checkpoint, closure, deps, get_view, if_present,
    is_oid_of, landed, read, read_typed,
};
use crate::trust::Records;
use crate::{Absent, Listed, RepoError, Trust};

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
    /// Operations left out for now because something has not arrived: an operation they were
    /// built on, or a content that they name or that one they were built on does.
    pub pending: Vec<String>,
    /// The operations among `pending` that name a content that has not arrived. Those that are
    /// not here wait for another operation. If one waits for an operation as well, its contents
    /// are not looked at until that has arrived.
    pub missing: Vec<Missing>,
    /// Operations of the protected head that somebody passed whose key was revoked since, if the
    /// files of the head are others without that. Somebody else has to pass them, or a reviewer
    /// has to decide about them, before another checkpoint can become the head. Tell the user.
    pub weakened: Listed<String>,
    /// Whether only members count. If not, there is neither a membership nor a root key, and
    /// everything was taken at its word. Whoever expects members has to check this: the root key
    /// may have been forgotten.
    pub governed: bool,
    /// Operations, evidence, decisions, promotions and intents that would count but do not have
    /// the form their type has. The operations among them are quarantined, and so is one that
    /// breaks the public API for an intent among them. The others are left out. An operation is
    /// also listed and quarantined if a content it names is malformed. Tell the user.
    pub malformed: Listed<String>,
    /// How many pieces of evidence and decisions do not count for lack of a signature.
    pub untrusted: usize,
    /// Memberships and revocations without effect. A revocation among them may still have to be
    /// signed by a root, so tell the user.
    pub unverified_memberships: Vec<String>,
}

/// An operation that waits for a content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// The operation.
    pub operation: String,
    /// The first blob that was looked for in vain: one that the operation names, or a part of it.
    /// Others may be missing too.
    pub blob: String,
}

/// Reduce the view `name`.
///
/// - Evidence, decisions and promotions count if a member signed them that has the role for it:
///   proposer for evidence, reviewer for the others. See [`Trust`] for repositories without
///   members.
/// - Operations that no member with the role of proposer signed are quarantined, unless a
///   reviewer promoted them or they are part of a protected head. The latter keeps the files of
///   somebody whose key was revoked. As nobody has to have signed them, their content has to be
///   the one their oid stands for: otherwise this is [`RepoError::Mismatch`].
/// - A record of these types that is malformed, or that is stored in a form which is not read here
///   (see [`ObjectStore::unread`]), is left out and listed in [`Fold::malformed`], and so is an
///   operation that names a malformed content. An operation in such a form that was promoted or is
///   part of a protected head is an error. So is a policy, view, line or protected head that is
///   malformed, because leaving it out would loosen a rule or change the view.
/// - An operation that names a content that has not arrived is left out for now, together with
///   what was built on it; see [`Fold::missing`]. If it is part of a protected head this is
///   [`RepoError::Content`], so that a file that was settled does not disappear.
/// - For the same reason everything that the protected head of this view was built on has to be
///   here, and so has what any operation of this view was built on that is part of the protected
///   head of another one. If not, this is [`RepoError::Incomplete`].
/// - Evidence that somebody produced for their own operation says nothing, neither about it nor
///   about their standing. Members who share a key are the same person. For an operation that no
///   member signed, the same goes for whoever promoted it, except that a failure counts. Once it
///   is part of the protected head of this view, a pass also does, but only for the rules that
///   demand evidence, so that a file which was finalized stays when a key is revoked. It adds
///   nothing to a score or to anybody's standing, and has no say in which of overlapping lines
///   stay.
/// - Of contradictory decisions the one counts that was signed with the key of the higher role,
///   whatever other keys its author has.
/// - What somebody passed counts no more once their key is revoked, also for the protected head.
///   [`Fold::weakened`] lists the operations whose files are others for that.
/// - Nothing is written, not even what the reference implementation fills in on the way.
///
/// A store that another implementation writes to has to be prepared first; see
/// [`ObjectStore::compare_copies`].
pub fn fold_view(
    store: &ObjectStore,
    name: &str,
    options: &FoldOptions,
) -> Result<Fold, RepoError> {
    fold_view_until(store, name, options, &|| false)
}

/// [`fold_view`], which gives up soon after `stop` returns true; [`RepoError::is_stopped`] tells
/// that this is why there is no answer.
///
/// `stop` can look at the time or at a flag that somebody sets. It is asked again and again, before
/// each object that is read and each piece of the reduction, so it has to be quick, and must not
/// change its mind. It is not asked while the members are checked and the objects are listed.
pub fn fold_view_until(
    store: &ObjectStore,
    name: &str,
    options: &FoldOptions,
    stop: &dyn Fn() -> bool,
) -> Result<Fold, RepoError> {
    let source = Source::until(store, stop);
    source.go_on()?;
    let trust = Trust::load(store)?;
    let mut fold = fold(source, &trust, name, options, Scope::default())?;
    let passes = head::revoked_passes(source, &trust)?;
    if !passes.is_empty()
        && let Some(oid) = store.get_ref(&format!("head:{name}"))?
    {
        let heads = checkpoint(source, &oid)?.head_ops;
        let head = closure(source, heads, false, &HashSet::new())?;
        fold.weakened = head::review(source, &trust, name, &head, passes, None)?.weakened;
    }
    Ok(fold)
}

/// What to take for given in a [`fold`].
#[derive(Clone, Copy, Default)]
pub(crate) struct Scope<'a> {
    /// There are no operations but these.
    pub within: Option<&'a HashSet<String>>,
    /// These are the operations that the protected head of the view was built on, and its own.
    pub head: Option<&'a HashSet<String>>,
    /// Do not mind if what a protected head was built on has not all arrived: whoever asks looks at
    /// that.
    pub gaps: bool,
}

/// [`fold_view`], by the word of `trust`.
pub(crate) fn fold(
    store: Source,
    trust: &Trust,
    name: &str,
    options: &FoldOptions,
    scope: Scope,
) -> Result<Fold, RepoError> {
    let mut found = gather(store, trust, name, options, scope)?;
    let heard = hear(&mut found)?;
    let (reduction, file_conflicts) = found.reduce(&heard)?;
    let mut fold = Fold {
        reduction,
        file_conflicts,
        pending: found.pending,
        missing: found.missing,
        weakened: Listed::default(),
        governed: trust.is_governed(),
        malformed: found.records.malformed,
        untrusted: heard.untrusted,
        unverified_memberships: trust.unverified().to_vec(),
    };
    let held = found.quarantined.into_iter();
    let held = held.map(|oid| (oid, OperationStatus::Quarantined));
    fold.reduction.statuses.extend(held);
    Ok(fold)
}

/// The operations of a view that are reduced, and what they name.
pub(crate) struct Gathered<'a> {
    pub records: Records<'a>,
    pub ops: Vec<Operation>,
    intents: HashMap<String, Intent>,
    contents: Contents,
    /// Which statuses reach the tree.
    project: Vec<OperationStatus>,
    quarantined: Vec<String>,
    pending: Vec<String>,
    missing: Vec<Missing>,
}

/// Pick what the view `name` holds.
pub(crate) fn gather<'a>(
    store: Source<'a>,
    trust: &'a Trust,
    name: &'a str,
    options: &FoldOptions,
    scope: Scope<'a>,
) -> Result<Gathered<'a>, RepoError> {
    let query = get_view(&store, name)?.query;
    let mut records = Records::new(store, trust, name);
    records.head = scope.head;
    let workspace = options.workspace.as_deref();
    let mut found = select(&mut records, &query, workspace, scope.within)?;
    let mut pending = Vec::new();
    let waiting = not_arrived(store, &found)?;
    if !scope.gaps {
        check_settled(store, name, &found, &waiting)?;
    }
    hold_back(&mut found, &waiting, &mut pending);
    let intents = intents(&mut records, found.iter().filter_map(|f| f.op.as_ref()))?;
    for f in &mut found {
        f.op.take_if(|op| is_unclear(op, &intents));
    }
    let intents = intents.into_iter();
    let intents = intents.filter_map(|(oid, i)| Some((oid, i?))).collect();
    let (contents, waiting, missing) = contents(&mut records, &mut found)?;
    hold_back(&mut found, &waiting, &mut pending);
    pending.sort();
    let (mut ops, mut quarantined) = (Vec::new(), Vec::new());
    for found in found {
        match found.op {
            Some(op) => ops.push(op),
            None => quarantined.push(found.oid),
        }
    }

    let statuses = options.include_statuses.clone();
    Ok(Gathered {
        records,
        ops,
        intents,
        contents,
        project: statuses.unwrap_or(query.include_statuses),
        quarantined,
        pending,
        missing,
    })
}

/// An operation of a view.
struct Found {
    oid: String,
    /// What it was built on.
    deps: Vec<String>,
    /// `None` if it is held back.
    op: Option<Operation>,
}

/// The operations that `query` asks for. They are looked at one by one, so that no more than what
/// is needed of each is held at a time.
fn select(
    records: &mut Records,
    query: &ViewQuery,
    workspace: Option<&str>,
    within: Option<&HashSet<String>>,
) -> Result<Vec<Found>, RepoError> {
    let store = records.store;
    let line = query.line.as_deref().unwrap_or("main");
    let landed = landed(store)?;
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
        let outside = within.is_some_and(|w| !w.contains(&oid));
        if skip || outside || excluded.contains(&oid) {
            continue;
        }
        let op = match if_present(read(store, &oid)) {
            // Left out like any other malformed one, unless it counts: then the tree would not be
            // the right one without it.
            Err(e @ RepoError::Malformed { .. }) => {
                if records.is_accepted(&oid)? {
                    return Err(e);
                }
                records.malformed.push(oid);
                continue;
            }
            op => op?,
        };
        let Some(op) = op else {
            continue;
        };
        let on = op.str_field("line").unwrap_or("main");
        if visible(&oid, on, op.str_field("workspace"))
            && asked(&intents, &op, "intentOid")
            && asked(&sessions, &op, "sessionOid")
        {
            let deps: Vec<String> = deps(&op).map(str::to_owned).collect();
            let op = records.operation(&oid, &op)?;
            let held = deps.iter().map(|d| (size_of::<String>() + d.len()) as u64);
            records.held.add(held.sum::<u64>() + 128)?;
            found.push(Found { oid, deps, op });
        }
    }
    Ok(found)
}

/// What the line `name` had when it was forked.
fn inherited(store: Source, name: &str) -> Result<HashSet<String>, RepoError> {
    let Some(oid) = store.get_ref(&format!("line:{name}"))? else {
        return Ok(HashSet::new());
    };
    let line: Line = read_typed(store, &oid, "line")?;
    let Some(fork) = line.fork_checkpoint_oid else {
        return Ok(HashSet::new());
    };
    let fork: Checkpoint = read_typed(store, &fork, "checkpoint")?;
    closure(store, fork.head_ops, false, &HashSet::new())
}

/// Which of `found` were built on an operation that has not arrived. One that is stored but not
/// among `found`, such as an operation of another line, has arrived.
fn not_arrived(store: Source, found: &[Found]) -> Result<Vec<usize>, RepoError> {
    let mut arrived: HashMap<&str, bool> = found.iter().map(|f| (f.oid.as_str(), true)).collect();
    let mut waiting = Vec::new();
    for (i, f) in found.iter().enumerate() {
        for dep in f.deps.iter().map(String::as_str) {
            let here = match arrived.get(dep) {
                Some(here) => *here,
                None => {
                    let here = store.has(dep)?;
                    arrived.insert(dep, here);
                    here
                }
            };
            if !here {
                waiting.push(i);
                break;
            }
        }
    }
    Ok(waiting)
}

/// Fail if something that was settled would be left out because not all of it has arrived: something
/// that the protected head of the view `name` was built on, or that an operation of `found` was
/// which is part of another protected head. `waiting` is what [`not_arrived`] says about `found`.
fn check_settled(
    store: Source,
    name: &str,
    found: &[Found],
    waiting: &[usize],
) -> Result<(), RepoError> {
    // What is in the view does not have to be read again.
    let known: HashMap<&str, &Found> = found.iter().map(|f| (f.oid.as_str(), f)).collect();
    let own = format!("head:{name}");
    let mut absent = Vec::new();
    if let Some(head) = store.get_ref(&own)? {
        absent = absent_below(store, [head], &known)?.0;
    }
    if absent.is_empty() && !waiting.is_empty() {
        let heads = store.list_refs()?.into_iter();
        let others = heads.filter(|(of, _)| of.starts_with("head:") && *of != own);
        let (_, settled) = absent_below(store, others.map(|(_, oid)| oid), &known)?;
        // Whether anything else that is absent belongs to this view cannot be told.
        for f in waiting.iter().map(|&i| &found[i]) {
            if !settled.contains(&f.oid) {
                continue;
            }
            for dep in &f.deps {
                if !known.contains_key(dep.as_str()) && !store.has(dep)? {
                    absent.push(Absent {
                        named_by: f.oid.clone(),
                        oid: dep.clone(),
                    });
                }
            }
        }
    }
    if absent.is_empty() {
        return Ok(());
    }
    absent.sort();
    Err(RepoError::Incomplete(absent.into_iter().collect()))
}

/// What the checkpoints `heads` were built on, however indirectly, and is not stored. Only
/// operations are followed, and those in `known` are not read. Also everything they were built on.
fn absent_below(
    store: Source,
    heads: impl IntoIterator<Item = String>,
    known: &HashMap<&str, &Found>,
) -> Result<(Vec<Absent>, HashSet<String>), RepoError> {
    let mut absent = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut todo: Vec<String> = Vec::new();
    let mut look = |named_by: &str, named: &[String], todo: &mut Vec<String>| {
        for oid in named {
            if seen.contains(oid) {
                continue;
            }
            seen.insert(oid.clone());
            if !known.contains_key(oid.as_str()) && !store.has(oid)? {
                absent.push(Absent {
                    named_by: named_by.to_owned(),
                    oid: oid.clone(),
                });
            } else if is_oid_of("operation", oid) {
                todo.push(oid.clone());
            }
        }
        Ok::<_, RepoError>(())
    };
    for head in heads {
        look(&head, &checkpoint(store, &head)?.head_ops, &mut todo)?;
    }
    while let Some(oid) = todo.pop() {
        store.go_on()?;
        match known.get(oid.as_str()) {
            Some(f) => look(&oid, &f.deps, &mut todo)?,
            None => {
                let op = read(store, &oid)?;
                let deps: Vec<String> = deps(&op).map(str::to_owned).collect();
                look(&oid, &deps, &mut todo)?;
            }
        }
    }
    Ok((absent, seen))
}

/// Move `waiting`, which are places in `found`, to `pending`, and with them everything that was
/// built on them, however indirectly. Applied without them, it would give a tree that never was.
fn hold_back(found: &mut Vec<Found>, waiting: &[usize], pending: &mut Vec<String>) {
    if waiting.is_empty() {
        return;
    }
    let places = found.iter().enumerate();
    let index: HashMap<&str, usize> = places.map(|(i, f)| (f.oid.as_str(), i)).collect();
    let mut built_on: Vec<Vec<usize>> = vec![Vec::new(); found.len()];
    for (i, f) in found.iter().enumerate() {
        for dep in &f.deps {
            if let Some(&d) = index.get(dep.as_str()) {
                built_on[d].push(i);
            }
        }
    }
    let mut waits = vec![false; found.len()];
    let mut todo = waiting.to_vec();
    while let Some(i) = todo.pop() {
        if !std::mem::replace(&mut waits[i], true) {
            todo.append(&mut built_on[i]);
        }
    }
    let mut waits = waits.into_iter();
    found.retain_mut(|f| {
        let waits = waits.next() == Some(true);
        if waits {
            pending.push(std::mem::take(&mut f.oid));
        }
        !waits
    });
}

/// The intents of `ops`, as far as they are stored, with `None` in place of a malformed one.
pub(crate) type Intents = HashMap<String, Option<Intent>>;

/// Read the intents of `ops`.
pub(crate) fn intents<'a>(
    records: &mut Records,
    ops: impl IntoIterator<Item = &'a Operation>,
) -> Result<Intents, RepoError> {
    let mut intents = Intents::new();
    for op in ops {
        let oid = &op.intent_oid;
        if intents.contains_key(oid) {
            continue;
        }
        let intent = match if_present(read(records.store, oid)) {
            Err(RepoError::Malformed { .. }) => {
                records.malformed.push(oid.clone());
                intents.insert(oid.clone(), None);
                continue;
            }
            intent => intent?,
        };
        if let Some(intent) = intent
            && intent.str_field("type") == Some("intent")
        {
            let intent = records.keep(oid, &intent)?;
            intents.insert(oid.clone(), intent);
        }
    }
    Ok(intents)
}

/// Whether `op` has to be held back for its intent. An intent can forbid to break the public API.
/// If it is malformed nobody can tell, so an operation that does break it does not count. It says
/// nothing about the others.
pub(crate) fn is_unclear(op: &Operation, intents: &Intents) -> bool {
    let breaks = op.effects.as_ref().and_then(|e| e.breaks_public_api);
    breaks == Some(true) && matches!(intents.get(&op.intent_oid), Some(None))
}

/// The contents that `found` name. An operation that names a malformed one is held back. One that
/// names one that has not arrived is returned, by its place in `found` and with what is missing,
/// unless it is part of a protected head: then this is an error.
fn contents(
    records: &mut Records,
    found: &mut [Found],
) -> Result<(Contents, Vec<usize>, Vec<Missing>), RepoError> {
    let mut contents = Contents::default();
    let (mut waiting, mut missing) = (Vec::new(), Vec::new());
    for (i, f) in found.iter_mut().enumerate() {
        let Some(op) = &f.op else {
            continue;
        };
        match contents.add(records.store, op)? {
            Reading::Read => {}
            Reading::Malformed => {
                f.op = None;
                records.malformed.push(f.oid.clone());
            }
            Reading::Missing(blob) => {
                let operation = f.oid.clone();
                if records.is_settled(&operation)? {
                    let source = Box::new(StoreError::NotFound(blob).into());
                    return Err(RepoError::Content { operation, source });
                }
                waiting.push(i);
                missing.push(Missing { operation, blob });
            }
        }
    }
    missing.sort_by(|a, b| a.operation.cmp(&b.operation));
    Ok((contents, waiting, missing))
}

/// What counts of everything that was said about the operations of a view.
pub(crate) struct Heard {
    policy: Policy,
    pub evidence: Vec<Evidence>,
    pub decisions: Vec<Decision>,
    /// See [`ReduceInput::authority`].
    authority: Vec<i64>,
    pub lifting: Lifting,
    /// How much does not count for lack of a signature.
    untrusted: usize,
}

/// Read what the store has to say about the operations in `found`.
pub(crate) fn hear(found: &mut Gathered) -> Result<Heard, RepoError> {
    let (records, ops) = (&mut found.records, &found.ops);
    let policy: Policy = active_policy(&records.store)?;
    let signed = policy.require_signed_evidence == Some(true);
    let (evidence, no_evidence) =
        records.read::<Evidence>("evidence", &RoleName::Proposer, signed)?;
    let signed = policy.require_signed_decisions == Some(true);
    let (decisions, no_decisions) =
        records.read::<Decision>("decision", &RoleName::Reviewer, signed)?;

    let authority: Vec<i64> = decisions.iter().map(|d| d.weight).collect();
    let decisions: Vec<Decision> = decisions.into_iter().map(|d| d.what).collect();
    let evidence: Vec<Evidence> = evidence.into_iter().map(|e| e.what).collect();
    let (evidence, lifting) = by_others(records, ops, evidence)?;
    Ok(Heard {
        policy,
        evidence,
        decisions,
        authority,
        lifting,
        untrusted: no_evidence + no_decisions,
    })
}

impl Gathered<'_> {
    /// Reduce the operations by what was `heard` about them.
    pub fn reduce(&self, heard: &Heard) -> Result<(Reduction, Vec<FileConflict>), RepoError> {
        let reliability = compute_reliability(&self.ops, &heard.evidence, &heard.decisions);
        let input = ReduceInput {
            ops: &self.ops,
            evidence: &heard.evidence,
            decisions: &heard.decisions,
            intents: &self.intents,
            policy: &heard.policy,
            project: &self.project,
            blobs: &self.contents.blobs,
            reliability: &reliability,
            authority: &heard.authority,
            lifting: &heard.lifting,
        };
        Ok(materialize_until(input, self.records.store.stop())?)
    }
}

/// See [`ReduceInput::lifting`].
pub(crate) type Lifting = Vec<(usize, String)>;

/// `evidence` without what its producers say about their own operations, under whatever name, and
/// without what they say for those that they promoted and no member signed. That such an operation
/// failed counts whoever says it.
///
/// Also returns what was taken out although it still satisfies a rule that demands evidence, see
/// [`ReduceInput::lifting`]: that an operation passed which is part of the protected head.
pub(crate) fn by_others(
    records: &Records,
    ops: &[Operation],
    mut evidence: Vec<Evidence>,
) -> Result<(Vec<Evidence>, Lifting), RepoError> {
    let mut lifting = Vec::new();
    let trust = records.trust;
    let authors = ops.iter().filter_map(|op| Some((op.oid.as_deref()?, op)));
    let authors: HashMap<&str, &str> = authors.map(|(oid, op)| (oid, &*op.actor.id)).collect();
    for (i, e) in evidence.iter_mut().enumerate() {
        records.store.go_on()?;
        let producer = &e.produced_by.id;
        let own = |op: &str| {
            let author = authors.get(op);
            author.is_some_and(|a| trust.same_person(a, producer))
        };
        let failed = e.result == EvidenceResult::Fail;
        let passed = e.result == EvidenceResult::Pass;
        let promoted = |op: &str| {
            let mut promoters = records.promoters(op).unwrap_or_default().iter();
            promoters.any(|p| trust.same_person(p, producer))
        };
        e.for_ops.retain(|op| {
            if own(op) {
                return false;
            }
            let counts = failed || !promoted(op);
            if !counts && passed && records.in_head(op) {
                lifting.push((i, op.clone()));
            }
            counts
        });
    }
    Ok((evidence, lifting))
}

#[cfg(test)]
mod tests {
    use avcs_reducer::Limit;
    use serde_json::json;

    use super::*;

    #[test]
    fn selecting_stops_at_the_limits() {
        let dir = std::env::temp_dir().join(format!("avcs-repo-select-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        for n in [1, 2] {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "a" },
                "target": { "entityKind": "file", "entityId": "f" }, "body": { "kind": "note" },
                "causalDeps": [], "declaredPurpose": "p", "lamport": n, "createdAt": "t" });
            store.put(&op.into()).unwrap();
        }
        let trust = Trust::load(&store).unwrap();
        let query = get_view(&store, "main").unwrap().query;
        let run = |operations, bytes| {
            let mut records = Records::new(Source::new(&store), &trust, "main");
            (records.operations.max, records.held.max) = (operations, bytes);
            let found = select(&mut records, &query, None, None);
            found.map(|f| f.len()).map_err(|e| e.limit())
        };
        assert_eq!(run(2, 1 << 20), Ok(2));
        assert_eq!(run(1, 1 << 20), Err(Some(Limit::Operations)));
        assert_eq!(run(2, 1 << 10), Err(Some(Limit::ObjectBytes)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folding_stops_wherever_it_is_told_to() {
        use std::cell::Cell;

        use crate::finalize::common::{Repo, keypair};

        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let reviewer = r.member("human:r", "reviewer");
        let parts = r.in_parts(&[&r.blob("one"), &r.blob("two")]);
        let below = r.write_blob("a", &parts, &[], &ai);
        let head = r.risky("b", "ai:a", Some(&ai));
        r.passes(&head, "ci:x", Some(&ci));
        r.protect(&[&below, &head]);
        let outside = r.write_blob("c", &r.blob("c"), &[&below], &keypair());
        r.promote(&outside, "human:r", &reviewer);
        // Without a content, and without what it was built on.
        let gone = r.blob("gone");
        r.write_blob("d", &gone, &[], &ai);
        r.store.delete_object(&gone).unwrap();
        r.write_blob("e", &parts, &[&gone], &ai);

        let asked = Cell::new(0);
        let fold = |times: usize| {
            asked.set(0);
            let stop = || asked.replace(asked.get() + 1) >= times;
            fold_view_until(&r.store, "main", &FoldOptions::default(), &stop)
        };
        let whole = fold(usize::MAX).unwrap();
        assert_eq!(whole.reduction.tree.len(), 3);
        assert_eq!((whole.pending.len(), whole.missing.len()), (2, 1));
        let all = asked.get();
        // For every object that it reads or looks for, and in every step.
        assert_eq!(all, 39);
        for times in 0..all {
            let e = fold(times).unwrap_err();
            assert!(e.is_stopped(), "{times}: {e}");
            assert_eq!(asked.get(), times + 1);
        }
        fold(all).unwrap();
    }
}
