//! Deciding which operations count, and projecting them into a tree.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::{CoreError, Value, canonicalize, sha256_hex};
use avcs_objects::{
    ConstraintKind, Decision, Evidence, Intent, Operation, OperationKind, OperationStatus, Policy,
};
use serde::Serialize;

use crate::cmp_utf16;
use crate::graph::{Graph, has, oid};
use crate::limits::{Limit, Meter, Shapes};
use crate::losses::Loss;
use crate::policy::{Evaluation, evaluate, owners_for};
use crate::regions::{Projection, SynthContent, file_conflicts, project};

/// Everything a reduction depends on. The order of the slices does not matter.
#[derive(Debug, Clone, Copy)]
pub struct ReduceInput<'a> {
    /// The operations, each with its oid. Oids must be unique.
    pub ops: &'a [Operation],
    /// Evidence that already passed the signature gate.
    pub evidence: &'a [Evidence],
    /// Decisions that already passed the signature gate.
    pub decisions: &'a [Decision],
    /// Intents by oid.
    pub intents: &'a HashMap<String, Intent>,
    /// The policy in force.
    pub policy: &'a Policy,
    /// Which statuses reach the tree; normally only `accepted`.
    pub project: &'a [OperationStatus],
    /// Content of the blobs that `edit_file` operations name. A missing one reads as empty.
    pub blobs: &'a HashMap<String, Vec<u8>>,
    /// Each actor's standing, from [`compute_reliability`](crate::policy::compute_reliability).
    pub reliability: &'a HashMap<String, i64>,
    /// The weight of each of `decisions`, in their order; one that is missing weighs 0. Between
    /// contradictory decisions the heavier one counts, then the later one.
    pub authority: &'a [i64],
    /// Evidence, by its place in `evidence`, that says something about one more operation, but only
    /// so much: a rule that demands it does not keep the operation out. It adds nothing to the
    /// score, and where changes overlap, line by line, it does not count at all.
    pub lifting: &'a [(usize, String)],
}

/// Why an operation set could not be reduced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReduceError {
    /// The operation has a kind this version does not know. Skipping it would give a tree that
    /// differs from a newer replica's without anybody noticing.
    #[error("operation {oid} has unknown kind {kind}")]
    UnknownKind {
        /// The operation.
        oid: String,
        /// Its kind.
        kind: String,
    },
    /// The input is more than one reduction takes on.
    #[error("too many {}: {actual}, at most {max}", limit.name())]
    LimitExceeded {
        /// What there is too much of.
        limit: Limit,
        /// The most that is allowed.
        max: u64,
        /// How much there is, as far as it was counted.
        actual: u64,
    },
    /// Whoever asked for the reduction did not want to wait any longer; see
    /// [`materialize_until`](crate::materialize_until).
    #[error("stopped before it was done")]
    Stopped,
    /// A value has no canonical form.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// What a conflict needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Concurrent changes that policy could not rank.
    ConcurrentWrite,
    /// Policy reserves the choice for a person.
    NeedsHuman,
}

/// One side of a conflict.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictOption {
    /// The operation.
    pub op_oid: String,
    /// Its author.
    pub actor: String,
    /// What its author said it is for.
    pub purpose: String,
    /// The policy's notes on it.
    pub evidence: Vec<String>,
    /// Its policy score.
    pub score: f64,
    /// It failed an evidence rule.
    pub blocked: bool,
    /// Only a person may accept it.
    pub requires_human: bool,
}

/// Changes a person has to choose between.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    /// Depends only on `key`, so it survives new operations.
    pub id: String,
    /// What is contended, e.g. `file:src/a.ts`.
    pub key: String,
    /// What it needs.
    pub kind: ConflictKind,
    /// The sides.
    pub options: Vec<ConflictOption>,
    /// What policy would pick; absent when a person is required.
    pub recommended_op: Option<String>,
    /// Why it is a conflict.
    pub reason: String,
    /// Who owns the key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required_owners: Vec<String>,
}

/// The base lines `[base_start, base_end)` a decision is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionSpan {
    /// First line.
    pub base_start: usize,
    /// One past the last line.
    pub base_end: usize,
}

/// How one option of a region was weighed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionScore {
    /// The strongest operation behind the option.
    pub op_oid: String,
    /// Its score.
    pub score: f64,
    /// The option was out of the running.
    pub excluded: bool,
}

/// A contest policy settled by itself, kept for audit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoDecision {
    /// What was contended.
    pub key: String,
    /// The conflict it would have been.
    pub conflict_id: String,
    /// The winner.
    pub chosen_op: String,
    /// The rest.
    pub rejected_ops: Vec<String>,
    /// Why.
    pub reason: String,
    /// The policy that decided.
    pub policy_version: String,
    /// Set when only part of a file was contended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<RegionSpan>,
    /// Set together with `region`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_scores: Option<Vec<OptionScore>>,
}

/// The content of a file in the tree that no operation names by this oid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynthBlob {
    /// The result of a merge, which no store holds.
    Merged(Vec<u8>),
    /// The content of the blob with this oid, one of [`ReduceInput::blobs`]: there was nothing to
    /// merge.
    Same(String),
}

impl SynthBlob {
    /// The content. `blobs` are those that were reduced.
    pub fn content<'a>(&'a self, blobs: &'a HashMap<String, Vec<u8>>) -> &'a [u8] {
        match self {
            Self::Merged(content) => content,
            Self::Same(blob) => blobs.get(blob).map_or(&[], |b| b),
        }
    }
}

/// The result of a reduction.
#[derive(Debug, Clone, PartialEq)]
pub struct Reduction {
    /// Path to blob oid.
    pub tree: BTreeMap<String, String>,
    /// Address of the tree.
    pub tree_hash: String,
    /// The status of every operation.
    pub statuses: BTreeMap<String, OperationStatus>,
    /// What a person has to settle.
    pub conflicts: Vec<Conflict>,
    /// What policy settled.
    pub auto_decisions: Vec<AutoDecision>,
    /// Accepted operations that no other accepted one was built on, in canonical order.
    pub head_ops: Vec<String>,
    /// Why each blocked operation was rejected.
    pub blocked_reasons: BTreeMap<String, String>,
    /// The blobs in the tree that edits left there. Their oids are made from the content alone, and
    /// are never those of stored blobs.
    pub synth_blobs: BTreeMap<String, SynthBlob>,
}

/// The things an operation contends for: a rename for both of its paths, a note for nothing.
pub fn keys_of(op: &Operation) -> Result<Vec<String>, ReduceError> {
    let file = |p: &Option<String>| format!("file:{}", path_or_target(op, p));
    Ok(match &op.body.kind {
        OperationKind::PutFile | OperationKind::EditFile | OperationKind::DeleteFile => {
            vec![file(&op.body.path)]
        }
        OperationKind::RenameFile => vec![file(&op.body.from_path), file(&op.body.path)],
        OperationKind::Note => vec![],
        OperationKind::Other(kind) => {
            return Err(ReduceError::UnknownKind {
                oid: oid(op).to_owned(),
                kind: kind.clone(),
            });
        }
    })
}

/// A path of the body, or the target when the body leaves it out.
pub(crate) fn path_or_target<'o>(op: &'o Operation, path: &'o Option<String>) -> &'o str {
    path.as_deref().unwrap_or(&op.target.entity_id)
}

/// The id of the conflict over `key`.
pub fn conflict_id_for(key: &str) -> String {
    format!("conflict_{}", &sha256_hex(key)[..24])
}

/// Whether the declared effects respect the intent's constraints.
fn intent_satisfied(op: &Operation, intents: &HashMap<String, Intent>) -> bool {
    let breaks = op.effects.as_ref().and_then(|e| e.breaks_public_api);
    let (Some(true), Some(intent)) = (breaks, intents.get(&op.intent_oid)) else {
        return true;
    };
    let mut declared = intent.constraint_kinds.iter().flatten();
    if declared.any(|k| *k == ConstraintKind::ForbidPublicApiBreak) {
        return false;
    }
    // Free text is a fallback, for intents written without structured constraints.
    let text = intent.constraints.join(" ").to_lowercase();
    let forbids = ["금지", "유지", "no break", "unchanged"];
    !(text.contains("api") && forbids.iter().any(|w| text.contains(w)))
}

/// What policy says about `op`, given the evidence that counts for everything and what only satisfies
/// a rule, see [`ReduceInput::lifting`]; for whoever has to know what a reduction would make of it.
#[doc(hidden)]
pub fn weigh(
    policy: &Policy,
    intents: &HashMap<String, Intent>,
    op: &Operation,
    evidence: [&[&Evidence]; 2],
    in_conflict: bool,
    reliability: i64,
) -> Evaluation {
    let satisfied = intent_satisfied(op, intents);
    evaluate(policy, op, evidence, in_conflict, satisfied, reliability)
}

/// Memoized policy evaluation of the operations of one reduction.
pub(crate) struct Evaluator<'a> {
    input: ReduceInput<'a>,
    evidence: HashMap<&'a str, Vec<&'a Evidence>>,
    /// See [`ReduceInput::lifting`].
    lifting: HashMap<&'a str, Vec<&'a Evidence>>,
    memo: RefCell<HashMap<(usize, bool), Rc<Evaluation>>>,
}

impl<'a> Evaluator<'a> {
    fn new(input: ReduceInput<'a>) -> Self {
        let mut evidence: HashMap<&str, Vec<&Evidence>> = HashMap::new();
        for e in input.evidence {
            for op in &e.for_ops {
                evidence.entry(op).or_default().push(e);
            }
        }
        let mut lifting: HashMap<&str, Vec<&Evidence>> = HashMap::new();
        for (e, op) in input.lifting {
            lifting
                .entry(op)
                .or_default()
                .extend(input.evidence.get(*e));
        }
        Self {
            input,
            evidence,
            lifting,
            memo: Default::default(),
        }
    }

    /// What policy says about the file that operation `i` changes.
    pub fn eval(&self, g: &Graph, i: usize, in_conflict: bool) -> Rc<Evaluation> {
        let mut memo = self.memo.borrow_mut();
        let entry = memo.entry((i, in_conflict)).or_insert_with(|| {
            let lifting = self.lifting.get(oid(g.ops[i]));
            Rc::new(self.evaluate(g.ops[i], lifting.map_or(&[], |v| v), in_conflict))
        });
        entry.clone()
    }

    /// What policy says about operation `i` where its lines overlap with others.
    fn eval_lines(&self, g: &Graph, i: usize) -> Rc<Evaluation> {
        if !self.lifting.contains_key(oid(g.ops[i])) {
            return self.eval(g, i, true);
        }
        Rc::new(self.evaluate(g.ops[i], &[], true))
    }

    fn evaluate(&self, op: &Operation, lifting: &[&Evidence], in_conflict: bool) -> Evaluation {
        let reliability = self.input.reliability.get(&op.actor.id);
        evaluate(
            self.input.policy,
            op,
            [self.evidence.get(oid(op)).map_or(&[], |v| v), lifting],
            in_conflict,
            intent_satisfied(op, self.input.intents),
            reliability.copied().unwrap_or(0),
        )
    }
}

/// What `decisions` come down to, by operation: `true` accepts. See [`ReduceInput::authority`].
pub fn verdicts<'a>(decisions: &'a [Decision], authority: &[i64]) -> HashMap<&'a str, bool> {
    verdicts_of(decisions, authority, |_| true)
}

/// [`verdicts`] of those that are to `count`.
pub(crate) fn verdicts_of<'a>(
    decisions: &'a [Decision],
    authority: &[i64],
    count: impl Fn(&Decision) -> bool,
) -> HashMap<&'a str, bool> {
    let weights = authority.iter().copied().chain(std::iter::repeat(0));
    let decisions = weights.zip(decisions).filter(|(_, d)| count(d));
    let mut decisions: Vec<(i64, &Decision)> = decisions.collect();
    // The strongest claim comes last and overwrites the others: weight, then time, then
    // accepting over rejecting. Equal claims say the same thing.
    decisions.sort_by(|(v, a), (w, b)| {
        v.cmp(w)
            .then_with(|| cmp_utf16(&a.created_at, &b.created_at))
    });
    let same_rank = |(v, a): &(i64, &Decision), (w, b): &(i64, &Decision)| {
        v == w && a.created_at == b.created_at
    };
    let mut out = HashMap::new();
    for rank in decisions.chunk_by(same_rank) {
        for op in rank.iter().flat_map(|(_, d)| &d.rejected_ops) {
            out.insert(op.as_str(), false);
        }
        for op in rank.iter().flat_map(|(_, d)| &d.chosen_ops) {
            out.insert(op.as_str(), true);
        }
    }
    out
}

/// The operations by what they contend for, see [`keys_of`], in order of the first of each group:
/// that is the order conflicts come out in.
pub(crate) fn groups(g: &Graph) -> Result<Vec<(String, Vec<usize>)>, ReduceError> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, op) in g.ops.iter().enumerate() {
        let mut keys = keys_of(op)?;
        if keys.is_empty() {
            keys.push(format!("op:{}", oid(op)));
        }
        for key in keys {
            let at = *index.entry(key.clone()).or_insert(groups.len());
            if at == groups.len() {
                groups.push((key, Vec::new()));
            }
            groups[at].1.push(i);
        }
    }
    Ok(groups)
}

/// The operations among `ops` that a decision can matter for, those together that contend for the
/// same thing: what others were built on is history, whatever is decided about it.
pub fn contenders(
    ops: &[Operation],
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Vec<String>>, ReduceError> {
    let meter = Meter::new(&Limit::max, stop);
    let g = Graph::new(ops, &meter)?;
    let mut all = Vec::new();
    for (_, group) in groups(&g)? {
        meter.go_on()?;
        let heads = g.heads(&group).into_iter();
        all.push(heads.map(|i| oid(g.ops[i]).to_owned()).collect());
    }
    Ok(all)
}

/// An operation can belong to two groups; the strictest status counts.
fn strictness(s: &OperationStatus) -> u8 {
    match s {
        OperationStatus::Accepted => 1,
        OperationStatus::Superseded => 2,
        OperationStatus::NeedsDecision => 3,
        OperationStatus::Rejected | OperationStatus::Quarantined => 4,
        _ => 0,
    }
}

/// A reduction in progress. Operations are indices into `g`.
pub(crate) struct Run<'a> {
    pub input: ReduceInput<'a>,
    pub g: Graph<'a>,
    pub evaluator: Evaluator<'a>,
    pub meter: Meter<'a>,
    pub shapes: Shapes<'a>,
    pub status: Vec<OperationStatus>,
    pub conflicts: Vec<Conflict>,
    pub auto_decisions: Vec<AutoDecision>,
    pub blocked: BTreeMap<String, String>,
}

impl<'a> Run<'a> {
    /// `whole`: too many concurrent edits of one file are an error.
    pub fn new(input: ReduceInput<'a>, meter: Meter<'a>, whole: bool) -> Result<Self, ReduceError> {
        meter.check(Limit::Operations, input.ops.len() as u64)?;
        let named = input.ops.iter().map(|op| op.causal_deps.len() as u64);
        meter.check(Limit::CausalDeps, named.sum())?;
        let shapes = Shapes::new(&input, &meter)?;
        let g = Graph::new(input.ops, &meter)?;
        if whole {
            meter.check_edits(&shapes, &g)?;
        }
        let mut run = Run {
            input,
            evaluator: Evaluator::new(input),
            meter,
            shapes,
            status: vec![OperationStatus::Proposed; g.ops.len()],
            conflicts: Vec::new(),
            auto_decisions: Vec::new(),
            blocked: BTreeMap::new(),
            g,
        };
        let groups = groups(&run.g)?;
        let verdicts = verdicts(input.decisions, input.authority);
        for (key, group) in &groups {
            run.meter.go_on()?;
            run.decide(key, group, &verdicts)?;
        }
        run.name_owners();
        Ok(run)
    }

    /// Fill in who owns what is contended.
    pub fn name_owners(&mut self) {
        let owners = self.input.policy.owners.as_deref().unwrap_or(&[]);
        for c in &mut self.conflicts {
            c.required_owners = owners_for(&c.key, owners);
        }
    }

    pub fn oid(&self, i: usize) -> String {
        oid(self.g.ops[i]).to_owned()
    }

    /// How much operation `i` counts for where its lines overlap with others, and whether policy
    /// keeps it from being chosen.
    pub fn weigh(&self, i: usize) -> (f64, bool) {
        let e = self.evaluator.eval_lines(&self.g, i);
        (e.score, e.blocked.is_some() || e.requires_human)
    }

    fn oids(&self, set: &[usize]) -> Vec<String> {
        set.iter().map(|&i| self.oid(i)).collect()
    }

    fn set(&mut self, i: usize, to: OperationStatus) {
        if strictness(&to) > strictness(&self.status[i]) {
            self.status[i] = to;
        }
    }

    /// The operations with one of `statuses`, in canonical order.
    pub fn with_status(&self, statuses: &[OperationStatus]) -> Vec<usize> {
        (0..self.status.len())
            .filter(|&i| statuses.contains(&self.status[i]))
            .collect()
    }

    /// Settle who of `group` gets `key`.
    pub fn decide(
        &mut self,
        key: &str,
        group: &[usize],
        verdicts: &HashMap<&str, bool>,
    ) -> Result<(), ReduceError> {
        use OperationStatus::{Accepted, NeedsDecision, Rejected, Superseded};
        // Only heads contend; the rest is history. History still has to be replayed unless a
        // later operation carries its whole effect.
        let heads = self.g.heads(group);
        let is_head: HashSet<usize> = heads.iter().copied().collect();
        let history = || group.iter().copied().filter(|i| !is_head.contains(i));
        let subsumed = self.subsumed(history(), group)?;
        for (i, covered) in history().zip(subsumed) {
            self.set(i, if covered { Superseded } else { Accepted });
        }

        let verdict = |i: &usize| verdicts.get(oid(self.g.ops[*i])).copied();
        let said: Vec<Option<bool>> = heads.iter().map(verdict).collect();
        if said.contains(&Some(true)) {
            for (&i, said) in heads.iter().zip(said) {
                self.set(
                    i,
                    if said == Some(true) {
                        Accepted
                    } else {
                        Rejected
                    },
                );
            }
            return Ok(());
        }
        let mut remaining = Vec::new();
        for (&i, said) in heads.iter().zip(said) {
            match said {
                None => remaining.push(i),
                Some(_) => self.set(i, Rejected),
            }
        }

        let in_conflict = remaining.len() > 1;
        let mut viable = Vec::new();
        for &i in &remaining {
            match &self.evaluator.eval(&self.g, i, in_conflict).blocked {
                Some(why) => {
                    self.set(i, Rejected);
                    self.blocked.insert(self.oid(i), why.clone());
                }
                None => viable.push(i),
            }
        }
        let eval = |i: usize| self.evaluator.eval(&self.g, i, in_conflict);
        let needs_human = viable.iter().any(|&i| eval(i).requires_human);

        if !in_conflict {
            let Some(&only) = viable.first() else {
                return Ok(());
            };
            if needs_human {
                let why = eval(only).notes.join("; ");
                self.conflict(
                    key,
                    ConflictKind::NeedsHuman,
                    &viable,
                    in_conflict,
                    None,
                    &why,
                );
            }
            self.set(only, if needs_human { NeedsDecision } else { Accepted });
            return Ok(());
        }
        if viable.len() > 1 && !needs_human && self.composes(key, &viable)? {
            for i in viable {
                self.set(i, Accepted);
            }
            return Ok(());
        }

        // The highest score wins. Equal scores are a tie however old the operations are.
        let mut ranked = viable.clone();
        ranked.sort_by(|&a, &b| eval(b).score.total_cmp(&eval(a).score).then(a.cmp(&b)));
        let score = |n: usize| ranked.get(n).map(|&i| eval(i).score);
        let tie = score(1).is_some() && score(0) == score(1);
        let top = ranked.first().copied();
        match top {
            Some(top) if !needs_human && !tie => {
                let losers: Vec<usize> = viable.into_iter().filter(|&i| i != top).collect();
                let notes = eval(top).notes.join("; ");
                self.auto_decisions.push(AutoDecision {
                    key: key.to_owned(),
                    conflict_id: conflict_id_for(key),
                    chosen_op: self.oid(top),
                    rejected_ops: self.oids(&losers),
                    reason: if notes.is_empty() {
                        "highest policy score".into()
                    } else {
                        notes
                    },
                    policy_version: self.input.policy.version.clone(),
                    region: None,
                    option_scores: None,
                });
                self.set(top, Accepted);
                for i in losers {
                    self.set(i, Rejected);
                }
            }
            _ => {
                let (kind, recommended, why) = if needs_human {
                    let why = "requires human decision per policy";
                    (ConflictKind::NeedsHuman, None, why)
                } else if tie {
                    let why = "score tie — needs a human";
                    (ConflictKind::ConcurrentWrite, top, why)
                } else {
                    (ConflictKind::ConcurrentWrite, None, "no viable op")
                };
                self.conflict(key, kind, &viable, in_conflict, recommended, why);
                for i in viable {
                    self.set(i, NeedsDecision);
                }
            }
        }
        Ok(())
    }

    fn conflict(
        &mut self,
        key: &str,
        kind: ConflictKind,
        ops: &[usize],
        in_conflict: bool,
        recommended: Option<usize>,
        reason: &str,
    ) {
        let option = |&i: &usize| {
            let (op, ev) = (self.g.ops[i], self.evaluator.eval(&self.g, i, in_conflict));
            ConflictOption {
                op_oid: self.oid(i),
                actor: op.actor.id.clone(),
                purpose: op.declared_purpose.clone(),
                evidence: ev.notes.clone(),
                score: ev.score,
                blocked: ev.blocked.is_some(),
                requires_human: ev.requires_human,
            }
        };
        self.conflicts.push(Conflict {
            id: conflict_id_for(key),
            key: key.to_owned(),
            kind,
            options: ops.iter().map(option).collect(),
            recommended_op: recommended.map(|i| self.oid(i)),
            reason: reason.to_owned(),
            required_owners: Vec::new(),
        });
    }

    /// For each `i` of `history`, whether some later operation in the group states the whole
    /// content of the file `i` wrote. Not so when a rename came between them: the later one is
    /// then a new file under the old name.
    fn subsumed(
        &self,
        history: impl Iterator<Item = usize>,
        group: &[usize],
    ) -> Result<Vec<bool>, ReduceError> {
        let g = &self.g;
        let writes = |i: &usize| {
            use OperationKind::{DeleteFile, EditFile, PutFile};
            matches!(g.ops[*i].body.kind, PutFile | EditFile | DeleteFile)
        };
        let renames = |i: &usize| g.ops[*i].body.kind == OperationKind::RenameFile;
        let of = |kind: &dyn Fn(&usize) -> bool| group.iter().copied().filter(kind).collect();
        let (writes, renames): (Vec<usize>, Vec<usize>) = (of(&writes), of(&renames));
        let (written, overwritten) = (
            g.bits(writes.iter().copied()),
            g.covered(writes.iter().copied()),
        );
        let moved = g.covered(renames.iter().copied());
        let history: Vec<usize> = history.collect();
        let rewritten = |i: usize| has(&written, i) && has(&overwritten, i);
        let in_doubt = |i: &usize| rewritten(*i) && has(&moved, *i);
        let doubtful: Vec<usize> = history.iter().copied().filter(in_doubt).collect();
        let mut settled = g.reached_directly(&doubtful, &renames, &writes, &self.meter)?;
        let mut settled = settled.drain(..);
        let subsumed = history.iter().map(|i| match in_doubt(i) {
            true => settled.next() == Some(true),
            false => rewritten(*i),
        });
        Ok(subsumed.collect())
    }

    /// Whether concurrent heads can all be accepted: text edits merge line by line, an edit
    /// follows the file somebody else moved, and identical effects are agreement.
    fn composes(&self, key: &str, heads: &[usize]) -> Result<bool, ReduceError> {
        let op = |i: &usize| self.g.ops[*i];
        let edit = |i: &usize| op(i).body.kind == OperationKind::EditFile;
        if heads.iter().all(edit) {
            return Ok(true);
        }
        // `key` must be the source of the move: at its destination the two are fighting over
        // who gets the path.
        let path = key.strip_prefix("file:");
        let (edits, others): (Vec<usize>, Vec<usize>) = heads.iter().partition(|i| edit(i));
        let one_move = others.iter().all(|i| {
            op(i).body.kind == OperationKind::RenameFile
                && Some(path_or_target(op(i), &op(i).body.from_path)) == path
                && op(i).body.path == op(&others[0]).body.path
        });
        let same_file = |i: &usize| Some(path_or_target(op(i), &op(i).body.path)) == path;
        if one_move && edits.iter().all(same_file) {
            return Ok(true);
        }
        let body = |i: &usize| canonicalize(&Value::from_serialize(&op(i).body)?);
        let first = body(&heads[0])?;
        for i in &heads[1..] {
            if body(i)? != first {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn finish(self) -> Result<Reduction, ReduceError> {
        Ok(self.finish_losing(None)?.0)
    }

    /// Also tells what is lost of the operations `of`.
    pub fn finish_losing(
        self,
        of: Option<&'a HashSet<String>>,
    ) -> Result<(Reduction, Vec<Loss>), ReduceError> {
        let (projection, losses) = project(&self, &self.with_status(self.input.project), of)?;
        let Projection {
            tree, mut synth, ..
        } = projection;
        let synth_blobs = tree
            .values()
            .filter_map(|o| synth.remove_entry(o))
            .map(|(oid, synth)| (oid, synth.content.into()))
            .collect();
        Ok((self.finish_with(tree, synth_blobs)?, losses))
    }

    /// The result, with the tree `tree`.
    pub fn finish_with(
        self,
        tree: BTreeMap<String, String>,
        synth_blobs: BTreeMap<String, SynthBlob>,
    ) -> Result<Reduction, ReduceError> {
        let accepted = self.with_status(&[OperationStatus::Accepted]);
        let head_ops = self.oids(&self.g.heads(&accepted));
        let oids = (0..self.status.len()).map(|i| self.oid(i));
        Ok(Reduction {
            tree_hash: tree_hash(&tree)?,
            synth_blobs,
            tree,
            head_ops,
            statuses: oids.zip(self.status.iter().cloned()).collect(),
            conflicts: self.conflicts,
            auto_decisions: self.auto_decisions,
            blocked_reasons: self.blocked,
        })
    }
}

impl From<SynthContent<'_>> for SynthBlob {
    fn from(content: SynthContent) -> Self {
        match content {
            SynthContent::Merged(content) => Self::Merged(content),
            SynthContent::Edit(blob, _) => Self::Same(blob.to_owned()),
        }
    }
}

/// The hash of the canonical JSON of the tree. Paths are keys here and may contain characters
/// outside the BMP, which object keys may not, so their order is spelled out.
fn tree_hash(tree: &BTreeMap<String, String>) -> Result<String, CoreError> {
    let mut entries: Vec<(&String, &String)> = tree.iter().collect();
    entries.sort_by(|a, b| cmp_utf16(a.0, b.0));
    let text = |s: &String| canonicalize(&Value::from(s.as_str()));
    let pairs = entries
        .into_iter()
        .map(|(k, v)| Ok(format!("{}:{}", text(k)?, text(v)?)))
        .collect::<Result<Vec<_>, CoreError>>()?;
    Ok(sha256_hex(format!("{{{}}}", pairs.join(","))))
}

/// Reduce operations to a tree.
///
/// Overlapping concurrent edits are settled in the tree but not reported; use
/// [`materialize`](crate::materialize) for a complete list of conflicts.
pub fn reduce(input: ReduceInput) -> Result<Reduction, ReduceError> {
    reduce_within(input, &Limit::max, &|| false)
}

pub(crate) fn reduce_within(
    input: ReduceInput,
    max: &dyn Fn(Limit) -> u64,
    stop: &dyn Fn() -> bool,
) -> Result<Reduction, ReduceError> {
    let run = Run::new(input, Meter::new(max, stop), true)?;
    // Not needed here, but whether a set of operations is too large must not depend on which
    // function is asked.
    file_conflicts(&run, |_, _| ())?;
    run.finish()
}
