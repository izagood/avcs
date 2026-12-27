//! Reducing where too many concurrent edits of a file are set aside, instead of an error.
//!
//! The files are taken in groups that renames connect, each by itself:
//!
//! 1. Of the edits of one file that nobody has built on, everybody keeps a few. What is settled,
//!    that is, part of the protected head, stays in any case.
//! 2. What merging a group may take is estimated from the sizes of its contents. The small ones
//!    come first. A group that does not fit is shown as it was settled.
//!
//! Everything follows from the operations alone, so replicas that hold the same agree.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use avcs_objects::{Decision, Oids, OperationKind, OperationStatus};

use crate::aliases::Aliases;
use crate::cmp_utf16;
use crate::graph::{Graph, has, oid};
use crate::limits::{Cost, Limit, Meter, Shape, comparison, lines_times_edits};
use crate::merge3::{MAX_LINES, diff_bytes};
use crate::reducer::{
    AutoDecision, Conflict, ReduceError, ReduceInput, Reduction, Run, SynthBlob, groups,
    path_or_target, verdicts, verdicts_of,
};
use crate::regions::{FileConflict, LOOKUP, file_conflicts_of, replay, settle, synth_oid};

/// How many edits of one file that nobody has built on count of each person.
pub const EDITS_EACH: usize = 8;
/// How often some edits of one person in one file are set aside, and what is left is looked at again.
/// After that it is all of theirs.
const ROUNDS: usize = 8;
/// The same for everybody together. After that the file is not merged.
const ALL_ROUNDS: usize = 64;
/// What edits of one person alone may take together before those of others: one part in this many.
const SHARE: u64 = 8;
/// Contended places in one file that an estimate reckons with.
const PLACES: u64 = 2_000;
/// What a group may take beyond its estimate, if it takes anything. In small files little things make
/// a difference.
const MARGIN: Cost = Cost {
    total_lines: 1 << 10,
    compared_lines: 1 << 14,
    read_bytes: 1 << 14,
    settled_edits: 1 << 10,
    conflict_bytes: 1 << 14,
    held_bytes: 1 << 14,
    merging_bytes: 1 << 14,
    concurrent_edits: 0,
    lines_times_edits: 0,
};
/// What estimates may compare in one reduction, in bytes; see [`to_compare`]. A file is taken to have
/// had this much compared before it is known whether it is merged, so it is far less than merging
/// may take: about 370 edits of 5,000 lines of 40 bytes.
const COMPARED: u64 = 1 << 28;
/// Words of ancestors looked at to follow what somebody built on by way of what is held back.
const FOLLOWED: usize = 1 << 32;

/// What the filter has to know about the operations besides [`ReduceInput`].
#[derive(Debug, Clone, Copy)]
pub struct Filter<'a> {
    /// The operations that are part of the protected head. They have to come with everything they
    /// were built on.
    pub settled: &'a HashSet<String>,
    /// Who answers for each operation, under one name for each person. An operation that is
    /// missing here is its author's. More than one can answer for one, and it is only set aside
    /// if it is too much for all of them.
    pub people: &'a HashMap<String, Vec<String>>,
    /// Operations that are held back, and what they were built on. An edit that was built on
    /// another by way of these follows it when edits are counted, but not when they are merged.
    pub held: &'a HashMap<String, Oids>,
}

/// An operation that is not in the tree although nothing speaks against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    /// The operation. Its status is `needs_decision`.
    pub op: String,
    /// The path that it names.
    pub file: String,
    /// What there would have been too much of.
    pub limit: Limit,
}

/// What [`materialize_filtered`] gives.
#[derive(Debug, Clone, PartialEq)]
pub struct Filtered {
    /// The tree, and how it came about.
    pub reduction: Reduction,
    /// Files with edits that overlap.
    pub file_conflicts: Vec<FileConflict>,
    /// What was set aside, in canonical order.
    pub set_aside: Vec<SetAside>,
    /// The groups of files that are shown as they were settled: the first path of each, and what
    /// there would have been too much of. Nothing in it needs to be in `set_aside`: what waits for
    /// a choice can change which of the settled operations count.
    pub unmerged: Vec<(String, Limit)>,
    /// The operations about each of `unmerged`.
    pub unmerged_ops: Vec<Vec<String>>,
    /// What it took.
    pub used: Cost,
    /// The groups of files that were merged: the first path of each, what was expected and what
    /// it took.
    pub merged: Vec<(String, Cost, Cost)>,
}

impl Filtered {
    /// A result where nothing was left out, and it was not looked at what it took.
    pub fn whole(reduction: Reduction, file_conflicts: Vec<FileConflict>) -> Self {
        Self {
            reduction,
            file_conflicts,
            set_aside: Vec::new(),
            unmerged: Vec::new(),
            unmerged_ops: Vec::new(),
            used: Cost::default(),
            merged: Vec::new(),
        }
    }
}

/// The names of `people` as numbers, in order and each once.
type People = Rc<[u32]>;

/// What was decided about the operations. What is contended goes by its key.
#[derive(Default)]
struct State {
    status: Vec<OperationStatus>,
    conflicts: HashMap<String, Vec<Conflict>>,
    auto_decisions: HashMap<String, Vec<AutoDecision>>,
    blocked: BTreeMap<String, String>,
}

/// One way to see the operations: with all of them, or only those that are settled.
struct Side<'a> {
    /// The renames that reach the tree, and those that are accepted.
    aliases: [Aliases<'a>; 2],
    /// What reaches the tree, in the order in which it is replayed.
    projected: Vec<usize>,
    /// What is accepted, ascending.
    accepted: Vec<usize>,
}

/// Why there is no result.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    /// Why.
    pub source: ReduceError,
    /// If merging what is settled takes too much, about how much of that is in files where each
    /// person has edits, the most first. Files count for everybody who does.
    pub shares: Vec<(String, u64)>,
}

impl From<ReduceError> for Failed {
    fn from(source: ReduceError) -> Self {
        Self {
            source,
            shares: Vec::new(),
        }
    }
}

/// Files that renames connect.
#[derive(Default)]
struct Bundle {
    /// The first of its paths.
    path: String,
    /// The operations about them.
    ops: Vec<usize>,
    /// By [`Side`]: what of it reaches the tree, and what is accepted.
    projected: [Vec<usize>; 2],
    accepted: [Vec<usize>; 2],
    /// Its places among the groups of operations.
    groups: Vec<usize>,
    /// The bundles there are of it when only what is settled counts.
    parts: Vec<usize>,
    /// Not to be merged, for this limit.
    refused: Option<Limit>,
}

const ALL: usize = 0;
const SETTLED: usize = 1;

/// What came out of one bundle.
#[derive(Default)]
struct Folded {
    tree: BTreeMap<String, String>,
    synth: Vec<(String, SynthBlob)>,
    /// Each with the first edit of its file.
    found: Vec<(usize, FileConflict, Vec<usize>)>,
    used: Cost,
    /// The bytes of merged files that are kept, and how many more were held on the way.
    kept: u64,
    slack: u64,
}

struct Work<'a> {
    run: Run<'a>,
    settled: Vec<bool>,
    people: Vec<People>,
    /// Their names, by number.
    names: Vec<&'a str>,
    groups: Vec<(String, Vec<usize>)>,
    /// The group of each operation that is not a rename.
    group_of: Vec<usize>,
    verdicts: HashMap<&'a str, bool>,
    all: State,
    /// Why each operation is set aside.
    aside: Vec<Option<Limit>>,
    /// Whether somebody else built on each operation.
    leaned_on: Option<Vec<bool>>,
    links: Links,
    /// What [`Work::added`] found, by base and content.
    added: RefCell<HashMap<[&'a str; 2], [u64; 2]>>,
    /// What is left of [`COMPARED`].
    left: Cell<u64>,
}

/// [`materialize_until`](crate::materialize_until), which sets edits aside instead of failing
/// because of what merging them takes. With what is settled alone it can still fail.
#[doc(hidden)]
pub fn materialize_filtered(
    input: ReduceInput,
    filter: Filter,
    max: &dyn Fn(Limit) -> u64,
    stop: &dyn Fn() -> bool,
) -> Result<Filtered, Failed> {
    let mut work = Work::new(input, filter, max, stop)?;
    let settled = work.only_settled()?;
    let files = work.files();
    let mut refused = Vec::new();
    for (path, writes) in &files {
        work.run.meter.go_on()?;
        if let Some(limit) = work.trim(writes)? {
            refused.push((path.as_str(), limit));
        }
    }
    let sides = work.sides(&settled);
    let parts = work.bundles(&sides[SETTLED..], &[]);
    let mut bundles = work.bundles(&sides, &refused);
    let mut of = vec![0; work.groups.len()];
    for (n, b) in bundles.iter().enumerate() {
        b.groups.iter().for_each(|&at| of[at] = n);
    }
    for (n, part) in parts.iter().enumerate() {
        bundles[of[part.groups[0]]].parts.push(n);
    }
    drop(files);
    work.fold_all(settled, sides, bundles, parts)
}

/// What the settled operations take by themselves, as [`materialize_filtered`] counts it. If this is
/// within the limits, it does not fail.
#[doc(hidden)]
pub fn settled_cost(
    input: ReduceInput,
    filter: Filter,
    max: &dyn Fn(Limit) -> u64,
    stop: &dyn Fn() -> bool,
) -> Result<Cost, Failed> {
    let mut work = Work::new(input, filter, max, stop)?;
    let settled = work.only_settled()?;
    // As if there were nothing else, which could connect more files.
    let sides = work.sides(&settled);
    let bundles = work.bundles(&sides[SETTLED..], &[]);
    let (mut used, mut slack) = (Cost::default(), 0);
    for b in &bundles {
        let folded = work.fold(b, &sides[SETTLED], 0, work.most().less(used));
        let folded = folded.map_err(|e| work.failed(e, &bundles, &sides[SETTLED]))?;
        slack = slack.max(folded.slack);
        used = used.and(folded.spent());
    }
    // In whatever order they are taken.
    used.held_bytes += slack;
    Ok(used)
}

impl Folded {
    /// What it took of the whole: of the merged files only what is kept.
    fn spent(&self) -> Cost {
        Cost {
            held_bytes: self.kept,
            ..self.used
        }
    }

    fn add(&mut self, other: Self) {
        self.used = self.used.and(other.used);
        self.kept += other.kept;
        self.slack = self.slack.max(other.slack);
        self.tree.extend(other.tree);
        self.synth.extend(other.synth);
        self.found.extend(other.found);
    }
}

impl<'a> Work<'a> {
    fn new(
        input: ReduceInput<'a>,
        filter: Filter<'a>,
        max: &'a dyn Fn(Limit) -> u64,
        stop: &'a dyn Fn() -> bool,
    ) -> Result<Self, ReduceError> {
        let mut run = Run::new(input, Meter::new(max, stop), false)?;
        let groups = groups(&run.g)?;
        let mut group_of = vec![usize::MAX; run.g.ops.len()];
        for (at, (_, group)) in groups.iter().enumerate() {
            for &i in group {
                group_of[i] = at;
            }
        }
        let mut names: Vec<&'a str> = Vec::new();
        let mut numbers: HashMap<&str, u32> = HashMap::new();
        let mut number = |name: &'a str| {
            *numbers.entry(name).or_insert_with(|| {
                names.push(name);
                names.len() as u32 - 1
            })
        };
        let mut people: Vec<People> = Vec::with_capacity(run.g.ops.len());
        for op in &run.g.ops {
            let mut who: Vec<u32> = match filter.people.get(oid(op)) {
                Some(names) if !names.is_empty() => names.iter().map(|n| number(n)).collect(),
                // Nobody answers for it. All of these are taken for one person.
                Some(_) => vec![number("")],
                None => vec![number(&op.actor.id)],
            };
            who.sort_unstable();
            who.dedup();
            // Neighbours mostly have the same.
            match people.last() {
                Some(last) if **last == *who => people.push(last.clone()),
                _ => people.push(who.into()),
            }
        }
        let ops = run.g.ops.iter();
        let settled = ops.map(|op| filter.settled.contains(oid(op))).collect();
        let links = Links::new(&run.g, filter.held);
        let all = State::take(&mut run);
        Ok(Self {
            settled,
            people,
            names,
            groups,
            group_of,
            verdicts: verdicts(input.decisions, input.authority),
            all,
            aside: vec![None; run.g.ops.len()],
            leaned_on: None,
            links,
            added: RefCell::default(),
            left: Cell::new(COMPARED),
            run,
        })
    }

    fn is_rename(&self, i: usize) -> bool {
        self.run.g.ops[i].body.kind == OperationKind::RenameFile
    }

    fn is_edit(&self, i: usize) -> bool {
        self.run.g.ops[i].body.kind == OperationKind::EditFile
    }

    /// Whether a decision chose operation `i`.
    fn is_chosen(&self, i: usize) -> bool {
        self.verdicts.get(oid(self.run.g.ops[i])) == Some(&true)
    }

    /// Whether operation `i` counts where edits are counted.
    fn stands(&self, i: usize) -> bool {
        use OperationStatus::{Accepted, Superseded};
        self.aside[i].is_none() && matches!(self.all.status[i], Accepted | Superseded)
    }

    /// Decide as if there were only what is settled. A decision that chose something else is left
    /// out as a whole: what it says about the rest was said next to that.
    fn only_settled(&mut self) -> Result<State, ReduceError> {
        let n = self.run.g.ops.len();
        let ops = self.run.g.ops.iter().zip(&self.settled);
        let open: HashSet<&str> = ops.filter(|(_, s)| !**s).map(|(op, _)| oid(op)).collect();
        let input = self.run.input;
        let holds = |d: &Decision| !d.chosen_ops.iter().any(|op| open.contains(op.as_str()));
        let verdicts = verdicts_of(input.decisions, input.authority, holds);
        self.run.status = vec![OperationStatus::Proposed; n];
        for (key, group) in &self.groups {
            let settled = group.iter().copied().filter(|&i| self.settled[i]);
            let settled: Vec<usize> = settled.collect();
            if settled.is_empty() {
                continue;
            }
            self.run.meter.go_on()?;
            self.run.decide(key, &settled, &verdicts)?;
        }
        Ok(State::take(&mut self.run))
    }

    /// Decide again about the groups `again`, without what is set aside. Renames stay as they are.
    fn decide_again(&mut self, again: &BTreeSet<usize>) -> Result<(), ReduceError> {
        for &at in again {
            let (key, group) = &self.groups[at];
            let before: Vec<(usize, OperationStatus)> = group
                .iter()
                .filter(|&&i| self.is_rename(i))
                .map(|&i| (i, self.all.status[i].clone()))
                .collect();
            let left = |i: &usize| self.aside[*i].is_none();
            let left: Vec<usize> = group.iter().copied().filter(left).collect();
            for &i in group {
                self.all.status[i] = match self.aside[i] {
                    Some(_) => OperationStatus::NeedsDecision,
                    None => OperationStatus::Proposed,
                };
                self.all.blocked.remove(oid(self.run.g.ops[i]));
            }
            std::mem::swap(&mut self.run.status, &mut self.all.status);
            let decided = self.run.decide(key, &left, &self.verdicts);
            std::mem::swap(&mut self.run.status, &mut self.all.status);
            decided?;
            let waits = before
                .iter()
                .any(|(_, s)| *s == OperationStatus::NeedsDecision);
            for (i, status) in before {
                self.all.status[i] = status;
            }
            let conflicts = std::mem::take(&mut self.run.conflicts);
            // A rename that waited for a choice still does.
            if !(conflicts.is_empty() && waits) {
                self.all.conflicts.insert(key.clone(), conflicts);
            }
            let decisions = std::mem::take(&mut self.run.auto_decisions);
            self.all.auto_decisions.insert(key.clone(), decisions);
            self.all.blocked.append(&mut self.run.blocked);
        }
        Ok(())
    }

    /// The writes to each file that is edited, whatever they call it, ascending.
    fn files(&self) -> Vec<(String, Vec<usize>)> {
        let g = &self.run.g;
        let accepted = self.all.with(&[OperationStatus::Accepted]);
        let aliases = Aliases::new(g, &accepted);
        let mut files: Vec<(String, Vec<usize>)> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for (i, op) in g.ops.iter().enumerate() {
            let writes = self.group_of[i] != usize::MAX
                && !self.is_rename(i)
                && op.body.kind != OperationKind::Note;
            if !writes || !self.stands(i) {
                continue;
            }
            let file = aliases.resolve(g, path_or_target(op, &op.body.path), i);
            let at = *index.entry(file).or_insert(files.len());
            if at == files.len() {
                files.push((file.to_owned(), Vec::new()));
            }
            files[at].1.push(i);
        }
        files.retain(|(_, writes)| writes.iter().any(|&i| self.is_edit(i)));
        files
    }

    /// The edits among `writes` that no other one was built on.
    fn heads(&self, writes: &[usize]) -> Vec<usize> {
        let edits = writes.iter().copied();
        let edits = edits.filter(|&i| self.is_edit(i) && self.aside[i].is_none());
        let edits = edits.filter(|&i| self.all.status[i] == OperationStatus::Accepted);
        self.run.g.heads(&edits.collect::<Vec<_>>())
    }

    /// Set edits of one file aside until everybody has few enough, and the file too. `writes` are
    /// all writes to it. If that cannot be done, returns the limit.
    fn trim(&mut self, writes: &[usize]) -> Result<Option<Limit>, ReduceError> {
        let edits = writes.iter().filter(|&&i| self.is_edit(i)).count();
        if edits > EDITS_EACH {
            let limit = Limit::ConcurrentEdits;
            let mut rounds: BTreeMap<u32, usize> = BTreeMap::new();
            let mut left = ALL_ROUNDS;
            loop {
                self.run.meter.go_on()?;
                let heads = self.heads(writes);
                let counted = self.links.not_followed(&self.run.g, &heads);
                let whose = match self.set_aside(writes, &heads, &counted, EDITS_EACH, limit)? {
                    Trimmed::Fits => break,
                    Trimmed::Chosen => return Ok(Some(limit)),
                    Trimmed::Less(whose) => whose,
                };
                left -= 1;
                if left == 0 {
                    return Ok(Some(limit));
                }
                for who in whose {
                    *rounds.entry(who).or_default() += 1;
                }
                if rounds.values().any(|&n| n >= ROUNDS) {
                    self.set_all_aside(writes, |who| rounds.get(who) >= Some(&ROUNDS), limit)?;
                }
            }
        }
        let mut each = EDITS_EACH;
        for _ in 0..EDITS_EACH + ROUNDS {
            let heads = self.heads(writes);
            let Some(limit) = self.too_many(&heads) else {
                return Ok(None);
            };
            self.run.meter.go_on()?;
            match self.set_aside(writes, &heads, &heads, each, limit)? {
                Trimmed::Chosen => return Ok(Some(limit)),
                Trimmed::Fits if each == 1 => return Ok(Some(limit)),
                _ => each = (each - 1).max(1),
            }
        }
        Ok(self.too_many(&self.heads(writes)))
    }

    /// The limit that the concurrent edits `heads` of one file exceed.
    fn too_many(&self, heads: &[usize]) -> Option<Limit> {
        let Run {
            meter, shapes, g, ..
        } = &self.run;
        if heads.len() as u64 > meter.most(Limit::ConcurrentEdits) {
            return Some(Limit::ConcurrentEdits);
        }
        let lines = lines_times_edits(shapes, g, heads);
        (lines > meter.most(Limit::LinesTimesEdits)).then_some(Limit::LinesTimesEdits)
    }

    /// Set aside what somebody has among `counted`, some of the `heads` of a file, beyond `each`.
    fn set_aside(
        &mut self,
        writes: &[usize],
        heads: &[usize],
        counted: &[usize],
        each: usize,
        limit: Limit,
    ) -> Result<Trimmed, ReduceError> {
        let mut of: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for &i in counted {
            for &who in self.people[i].iter() {
                of.entry(who).or_default().push(i);
            }
        }
        of.retain(|_, edits| edits.len() > each);
        if of.is_empty() {
            return Ok(Trimmed::Fits);
        }
        let leaned_on = self.leaned_on();
        // For how many of those who answer for it each is too much.
        let mut excess: BTreeMap<usize, usize> = BTreeMap::new();
        for edits in of.values_mut() {
            edits.sort_by_key(|&i| (!self.settled[i], !self.is_chosen(i), !leaned_on[i], i));
            for &i in edits[each..].iter().filter(|&&i| !self.settled[i]) {
                *excess.entry(i).or_default() += 1;
            }
        }
        let gone = excess.into_iter();
        let gone = gone.filter(|&(i, n)| n == self.people[i].len());
        let gone: Vec<usize> = gone.map(|(i, _)| i).collect();
        if gone.is_empty() {
            self.leaned_on = Some(leaned_on);
            return Ok(Trimmed::Fits);
        }
        if gone.iter().any(|&i| self.is_chosen(i)) {
            self.leaned_on = Some(leaned_on);
            return Ok(Trimmed::Chosen);
        }

        // Whoever wrote these wrote what they were built on for them.
        let g = &self.run.g;
        let mut below: HashMap<&People, Vec<usize>> = HashMap::new();
        for &i in &gone {
            below.entry(&self.people[i]).or_default().push(i);
        }
        let below = below.into_iter();
        let below: HashMap<&People, Vec<u64>> =
            below.map(|(who, ops)| (who, g.covered(ops))).collect();
        let kept: HashSet<usize> = heads.iter().copied().collect();
        let built_on = |&i: &usize| {
            let own = below.get(&self.people[i]).is_some_and(|b| has(b, i));
            own && !self.settled[i] && !self.is_chosen(i) && !leaned_on[i] && !kept.contains(&i)
        };
        let gone_now: HashSet<usize> = gone.iter().copied().collect();
        let left = writes.iter().copied();
        let left = left.filter(|&i| self.stands(i) && !gone_now.contains(&i));
        let (before, left): (Vec<usize>, Vec<usize>) = left.partition(built_on);
        let mut covered = g.covered(left);
        let mut more = Vec::new();
        for i in g.by_rank(before).into_iter().rev() {
            if has(&covered, i) {
                for (c, a) in covered.iter_mut().zip(g.ancestors(i)) {
                    *c |= a;
                }
            } else {
                more.push(i);
            }
        }
        let whose = gone.iter().flat_map(|&i| self.people[i].iter().copied());
        let whose = whose.collect();
        self.leaned_on = Some(leaned_on);
        self.put_aside(gone.into_iter().chain(more), limit)?;
        Ok(Trimmed::Less(whose))
    }

    /// Set aside all among `writes` that nobody answers for but `those`, unless a decision chose it.
    fn set_all_aside(
        &mut self,
        writes: &[usize],
        those: impl Fn(&u32) -> bool,
        limit: Limit,
    ) -> Result<(), ReduceError> {
        let left = writes.iter().copied();
        let left = left.filter(|&i| self.stands(i) && !self.settled[i] && !self.is_chosen(i));
        let gone: Vec<usize> = left
            .filter(|&i| self.people[i].iter().all(&those))
            .collect();
        self.put_aside(gone, limit)
    }

    fn put_aside(
        &mut self,
        ops: impl IntoIterator<Item = usize>,
        limit: Limit,
    ) -> Result<(), ReduceError> {
        let mut again = BTreeSet::new();
        for i in ops {
            self.aside[i] = Some(limit);
            again.insert(self.group_of[i]);
        }
        self.decide_again(&again)
    }

    fn leaned_on(&mut self) -> Vec<bool> {
        let known = self.leaned_on.take();
        known.unwrap_or_else(|| self.run.g.used_by_others(&self.people))
    }

    fn sides(&self, settled: &State) -> [Side<'a>; 2] {
        let g = &self.run.g;
        let accepted = [OperationStatus::Accepted];
        let left = |i: &usize| self.aside[*i].is_none();
        // What is set aside keeps its place, so that it does not matter for others that it is.
        let aside = (0..g.ops.len()).filter(|i| !left(i));
        let mut order = self.all.with(self.run.input.project);
        order.extend(aside);
        order.sort_unstable();
        order.dedup();
        let mut projected = g.topological(&order);
        projected.retain(left);
        let side = |projected: Vec<usize>, accepted: Vec<usize>| {
            let mut ascending = projected.clone();
            ascending.sort_unstable();
            Side {
                aliases: [Aliases::new(g, &ascending), Aliases::new(g, &accepted)],
                projected,
                accepted,
            }
        };
        let alone = g.topological(&settled.with(self.run.input.project));
        [
            side(projected, self.all.with(&accepted)),
            side(alone, settled.with(&accepted)),
        ]
    }

    /// The files by what renames connect them.
    /// `sides` are told apart by their place.
    fn bundles(&self, sides: &[Side], refused: &[(&str, Limit)]) -> Vec<Bundle> {
        let g = &self.run.g;
        let mut paths: Vec<&str> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for (key, _) in &self.groups {
            if let Some(path) = key.strip_prefix("file:") {
                index.insert(path, paths.len());
                paths.push(path);
            }
        }
        let mut up: Vec<usize> = (0..paths.len()).collect();
        fn top(up: &mut [usize], mut at: usize) -> usize {
            while up[at] != at {
                up[at] = up[up[at]];
                at = up[at];
            }
            at
        }
        let mut joins: HashSet<usize> = HashSet::new();
        for side in sides {
            for &i in side.projected.iter().chain(&side.accepted) {
                if !self.is_rename(i) {
                    continue;
                }
                joins.insert(i);
                let (op, body) = (g.ops[i], &g.ops[i].body);
                let ends = [&body.from_path, &body.path].map(|p| index[path_or_target(op, p)]);
                let [a, b] = ends.map(|end| top(&mut up, end));
                up[a.max(b)] = a.min(b);
            }
        }
        let mut place: HashMap<usize, usize> = HashMap::new();
        let mut out: Vec<Bundle> = Vec::new();
        let mut bundle_of = vec![usize::MAX; g.ops.len()];
        for (at, (key, group)) in self.groups.iter().enumerate() {
            let Some(path) = key.strip_prefix("file:") else {
                continue;
            };
            let root = top(&mut up, index[path]);
            let n = *place.entry(root).or_insert(out.len());
            if n == out.len() {
                out.push(Bundle {
                    path: path.to_owned(),
                    ..Bundle::default()
                });
            }
            let b = &mut out[n];
            if cmp_utf16(path, &b.path).is_lt() {
                b.path = path.to_owned();
            }
            b.groups.push(at);
            for &i in group {
                // A rename that does not count can lie between two. It is of neither.
                let counts = !self.is_rename(i) || joins.contains(&i) || self.settled[i];
                if counts && bundle_of[i] == usize::MAX {
                    bundle_of[i] = n;
                    b.ops.push(i);
                }
            }
        }
        for (n, side) in sides.iter().enumerate() {
            for &i in side
                .projected
                .iter()
                .filter(|&&i| bundle_of[i] != usize::MAX)
            {
                out[bundle_of[i]].projected[n].push(i);
            }
            for &i in side
                .accepted
                .iter()
                .filter(|&&i| bundle_of[i] != usize::MAX)
            {
                out[bundle_of[i]].accepted[n].push(i);
            }
        }
        for (path, limit) in refused {
            let root = top(&mut up, index[path]);
            out[place[&root]].refused = Some(*limit);
        }
        out
    }

    /// The most that is allowed in all.
    fn most(&self) -> Cost {
        let mut most = Cost::default();
        for limit in Cost::SUMS {
            *most.sum(limit) = self.run.meter.most(limit);
        }
        most
    }

    /// Fold what `side` has of `b`, with at most `share`.
    fn fold(
        &self,
        b: &Bundle,
        side: &Side<'a>,
        n: usize,
        share: Cost,
    ) -> Result<Folded, ReduceError> {
        let run = &self.run;
        run.meter.begin(share);
        let mut found = Vec::new();
        let [projected, accepted] = &side.aliases;
        file_conflicts_of(run, &b.accepted[n], accepted, |fc, ops| {
            found.push((0, fc, ops))
        })?;
        if !found.is_empty() {
            let mut first: HashMap<&str, usize> = HashMap::new();
            for &i in b.accepted[n].iter().filter(|&&i| self.is_edit(i)) {
                let op = run.g.ops[i];
                let path = path_or_target(op, &op.body.path);
                first.entry(accepted.resolve(&run.g, path, i)).or_insert(i);
            }
            for (at, fc, _) in &mut found {
                *at = first[fc.file.as_str()];
            }
        }
        let mut p = replay(run, &b.projected[n], projected)?;
        let mut kept = 0;
        let mut synth = Vec::new();
        for o in p.tree.values() {
            if let Some((oid, s)) = p.synth.remove_entry(o) {
                let blob = s.content.into();
                if let SynthBlob::Merged(content) = &blob {
                    kept += content.len() as u64;
                }
                synth.push((oid, blob));
            }
        }
        Ok(Folded {
            tree: p.tree,
            synth,
            found,
            slack: run.meter.used().held_bytes - kept,
            used: run.meter.used(),
            kept,
        })
    }

    /// Fold what is settled of `b`, as if there were nothing else.
    fn fold_settled(
        &self,
        b: &Bundle,
        parts: &[Bundle],
        side: &Side<'a>,
        share: Cost,
    ) -> Result<Folded, ReduceError> {
        let mut all = Folded::default();
        for &part in &b.parts {
            let share = share.less(all.spent());
            all.add(self.fold(&parts[part], side, 0, share)?);
        }
        Ok(all)
    }

    fn fold_all(
        mut self,
        settled: State,
        sides: [Side<'a>; 2],
        bundles: Vec<Bundle>,
        parts: Vec<Bundle>,
    ) -> Result<Filtered, Failed> {
        let most = self.most();
        let mut used = Cost::default();
        let mut out = Output::default();
        // First what is settled: it is never left out, so there has to be room for it.
        let mut open: Vec<Open> = Vec::new();
        let mut reserved = Cost::default();
        for (n, b) in bundles.iter().enumerate() {
            let as_settled =
                |&i: &usize| self.settled[i] && self.all.status[i] == settled.status[i];
            let same = b.refused.is_none()
                && b.projected[ALL] == b.projected[SETTLED]
                && b.accepted[ALL] == b.accepted[SETTLED]
                && b.projected[ALL]
                    .iter()
                    .chain(&b.accepted[ALL])
                    .all(as_settled);
            let share = most.less(used).less(reserved);
            let folded = self.fold_settled(b, &parts, &sides[SETTLED], share);
            let folded = folded.map_err(|e| self.failed(e, &parts, &sides[SETTLED]))?;
            if same {
                used = used.and(folded.spent());
                out.add(folded);
                continue;
            }
            reserved = reserved.and(folded.spent());
            open.push(Open {
                bundle: n,
                settled: folded,
                size: 0,
                estimate: Cost::default(),
                alone: self.alone(b, &sides[ALL]),
            });
        }
        // What may be compared goes to those with the least to compare first.
        open.sort_by_cached_key(|o| self.to_compare(&bundles[o.bundle]));
        for o in &mut open {
            self.run.meter.go_on()?;
            o.estimate = self.estimate(&bundles[o.bundle], &sides[ALL]);
            o.size = size(o.estimate, most);
        }
        open.sort_by(|a, b| {
            let paths = [a, b].map(|o| &bundles[o.bundle].path);
            a.size
                .cmp(&b.size)
                .then_with(|| cmp_utf16(paths[0], paths[1]))
        });

        let mut share = most;
        for limit in Cost::SUMS {
            *share.sum(limit) /= SHARE;
        }
        let mut each: HashMap<u32, Cost> = HashMap::new();
        let mut merged = Vec::new();
        let count = open.len();
        let mut queue: VecDeque<Open> = open.into();
        let mut turn = 0;
        while let Some(o) = queue.pop_front() {
            turn += 1;
            let first = turn <= count;
            let b = &bundles[o.bundle];
            let taken = |who: &u32| each.get(who).copied().unwrap_or_default();
            let too_much = |who: &u32| taken(who).and(o.estimate).exceeds(share).is_some();
            if first && !o.alone.is_empty() && o.alone.iter().all(too_much) {
                // After all others, in the same order.
                queue.push_back(o);
                continue;
            }
            let left = most.less(used).less(reserved);
            let refused = b.refused.or_else(|| {
                let merging = o.estimate.merging_bytes > most.held_bytes;
                let merging = merging.then_some(Limit::MergedBytes);
                o.estimate.exceeds(left).or(merging)
            });
            // Something that takes nothing by its estimate gets nothing.
            let margin = match o.estimate == Cost::default() {
                true => Cost::default(),
                false => MARGIN,
            };
            let own = o.estimate.and(margin).at_most(left);
            // Whether it is merged or not, whoever it is for had this of their share.
            let mut spend = |spent: Cost| {
                used = used.and(spent);
                for who in &o.alone {
                    let sum = each.entry(*who).or_default();
                    *sum = sum.and(spent);
                }
            };
            let refused = match refused {
                Some(limit) => limit,
                None => match self.fold(b, &sides[ALL], ALL, own) {
                    Ok(folded) => {
                        spend(folded.spent());
                        reserved = reserved.less(o.settled.spent());
                        merged.push((b.path.clone(), o.estimate, folded.used));
                        out.add(folded);
                        continue;
                    }
                    Err(ReduceError::LimitExceeded { limit, .. }) => {
                        // What was done was done. The last step was refused, so it was not.
                        let mut done = self.run.meter.used();
                        for limit in Cost::SUMS {
                            let sum = done.sum(limit);
                            *sum = (*sum).min(own.get(limit));
                        }
                        done.held_bytes = 0;
                        spend(done);
                        limit
                    }
                    Err(e) => return Err(e.into()),
                },
            };
            // That was reserved, and is not done again.
            let spent = o.settled.spent();
            reserved = reserved.less(spent);
            used = used.and(spent);
            out.add(o.settled);
            out.unmerged.push((b.path.clone(), refused));
            let ops = b.ops.iter().map(|&i| self.run.oid(i));
            out.unmerged_ops.push(ops.collect());
            self.fall_back(b, &settled, &sides[ALL], refused, &mut out);
        }
        Ok(self.finish(out, used, merged)?)
    }

    /// `source`, the error that `side` was not merged for, with whoever has edits in the files that
    /// take the most of it. `bundles` are all of them.
    fn failed(&self, source: ReduceError, bundles: &[Bundle], side: &Side<'a>) -> Failed {
        let ReduceError::LimitExceeded { limit, .. } = source else {
            return source.into();
        };
        let mut shares: BTreeMap<u32, u64> = BTreeMap::new();
        let mut one_file = |heads: &[usize]| {
            let mut count: HashMap<u32, usize> = HashMap::new();
            let whose = heads.iter().flat_map(|&i| self.people[i].iter());
            whose.for_each(|&who| *count.entry(who).or_default() += 1);
            let all = match limit {
                Limit::ConcurrentEdits => heads.len() as u64,
                _ => lines_times_edits(&self.run.shapes, &self.run.g, heads),
            };
            for (who, n) in count {
                let part = all * n as u64 / heads.len() as u64;
                let most = shares.entry(who).or_default();
                *most = part.max(*most);
            }
        };
        if matches!(limit, Limit::ConcurrentEdits | Limit::LinesTimesEdits) {
            for b in bundles {
                let files = self.contended(b, side);
                files.iter().for_each(|(_, heads)| one_file(heads));
            }
        } else {
            for b in bundles {
                let cost = self.estimate(b, side);
                let part = match limit {
                    Limit::MergedBytes => cost.held_bytes.max(cost.merging_bytes),
                    limit => cost.get(limit),
                };
                let edits = b.projected[ALL].iter().filter(|&&i| self.is_edit(i));
                let whose = edits.flat_map(|&i| self.people[i].iter());
                for who in whose.collect::<BTreeSet<_>>() {
                    let sum = shares.entry(*who).or_default();
                    *sum = sum.saturating_add(part);
                }
            }
        }
        let name = |who: u32| self.names[who as usize].to_owned();
        let shares = shares.into_iter().filter(|(_, n)| *n > 0);
        let mut shares: Vec<(String, u64)> = shares.map(|(who, n)| (name(who), n)).collect();
        shares.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_utf16(&a.0, &b.0)));
        Failed { source, shares }
    }

    /// Whoever answers for all that overlaps in `b` and is not settled.
    fn alone(&self, b: &Bundle, side: &Side) -> Vec<u32> {
        let open = |i: &usize| !self.settled[*i] && self.is_edit(*i);
        let mut edits: Vec<usize> = Vec::new();
        for (_, heads) in self.contended(b, side) {
            edits.extend(heads.into_iter().filter(open));
        }
        if edits.is_empty() {
            edits.extend(b.projected[ALL].iter().copied().filter(open));
        }
        let mut edits = edits.into_iter();
        let Some(first) = edits.next() else {
            return Vec::new();
        };
        let mut who = self.people[first].to_vec();
        for i in edits {
            who.retain(|w| self.people[i].contains(w));
        }
        who
    }

    /// The files of `b` with concurrent edits, and these.
    fn contended<'s>(&'s self, b: &'s Bundle, side: &'s Side) -> Vec<(&'s str, Vec<usize>)> {
        let g = &self.run.g;
        let mut files: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for &i in b.accepted[ALL].iter().filter(|&&i| self.is_edit(i)) {
            let op = g.ops[i];
            let file = side.aliases[1].resolve(g, path_or_target(op, &op.body.path), i);
            files.entry(file).or_default().push(i);
        }
        let files = files.into_iter().filter(|(_, edits)| edits.len() > 1);
        let files = files.map(|(file, edits)| (file, g.heads(&edits)));
        files.filter(|(_, heads)| heads.len() > 1).collect()
    }

    /// Show `b` as it was settled, or the first edit of each file if none of it ever was.
    fn fall_back(
        &mut self,
        b: &Bundle,
        settled: &State,
        side: &Side,
        limit: Limit,
        out: &mut Output,
    ) {
        use OperationStatus::{Accepted, NeedsDecision, Superseded};
        let mut shown: Vec<usize> = Vec::new();
        let writes = |i: &usize| !self.is_rename(*i);
        if !b.ops.iter().any(|i| self.settled[*i] && writes(i)) {
            let g = &self.run.g;
            let writes: Vec<usize> = b.accepted[ALL].iter().copied().filter(writes).collect();
            let mut files: HashSet<&str> = HashSet::new();
            for i in g.heads(&writes) {
                let (op, body) = (g.ops[i], &g.ops[i].body);
                let path = path_or_target(op, &body.path);
                let blob = body.blob_oid.as_deref().filter(|b| !b.is_empty());
                let file = side.aliases[1].resolve(g, path, i);
                let Some(blob) = blob.filter(|_| !path.is_empty()) else {
                    continue;
                };
                if out.tree.contains_key(path) || !files.insert(file) {
                    continue;
                }
                shown.push(i);
                let put = body.kind == OperationKind::PutFile;
                out.show(path, blob, put, self.run.input.blobs);
            }
        }
        for &i in &b.ops {
            if self.settled[i] {
                self.all.status[i] = settled.status[i].clone();
                let name = oid(self.run.g.ops[i]);
                self.all.blocked.remove(name);
                if let Some(why) = settled.blocked.get(name) {
                    self.all.blocked.insert(name.to_owned(), why.clone());
                }
                continue;
            }
            let status = &self.all.status[i];
            let covered = *status == Superseded && shown.iter().any(|&s| self.run.g.descends(s, i));
            // What waits for a choice is among the conflicts already.
            let there = matches!(status, Accepted | Superseded);
            if there && !covered && !shown.contains(&i) {
                self.all.status[i] = NeedsDecision;
                self.aside[i] = Some(limit);
            }
        }
        for &at in &b.groups {
            let key = &self.groups[at].0;
            // Where something waits for a choice, it still does.
            if self.all.conflicts.get(key).is_none_or(Vec::is_empty)
                && let Some(conflicts) = settled.conflicts.get(key)
            {
                self.all.conflicts.insert(key.clone(), conflicts.clone());
            }
            let decisions = settled.auto_decisions.get(key).cloned();
            self.all
                .auto_decisions
                .insert(key.clone(), decisions.unwrap_or_default());
        }
    }

    fn finish(
        mut self,
        mut out: Output,
        used: Cost,
        merged: Vec<(String, Cost, Cost)>,
    ) -> Result<Filtered, ReduceError> {
        let mut run = self.run;
        run.status = self.all.status;
        run.blocked = self.all.blocked;
        for (key, _) in &self.groups {
            let conflicts = self.all.conflicts.remove(key);
            run.conflicts.extend(conflicts.into_iter().flatten());
            let decisions = self.all.auto_decisions.remove(key);
            run.auto_decisions.extend(decisions.into_iter().flatten());
        }
        run.name_owners();
        // As when all files are looked at together.
        out.found.sort_by_key(|(first, ..)| *first);
        let found = out.found.into_iter().map(|(_, fc, ops)| (fc, ops));
        let file_conflicts = settle(&mut run, found.collect())?;
        let aside = self.aside.iter().enumerate();
        let set_aside = aside.filter_map(|(i, limit)| {
            let op = run.g.ops[i];
            Some(SetAside {
                op: run.oid(i),
                file: path_or_target(op, &op.body.path).to_owned(),
                limit: (*limit)?,
            })
        });
        let set_aside = set_aside.collect();
        Ok(Filtered {
            reduction: run.finish_with(out.tree, out.synth)?,
            file_conflicts,
            set_aside,
            unmerged: out.unmerged,
            unmerged_ops: out.unmerged_ops,
            used,
            merged,
        })
    }
}

/// What became of the edits of one file.
enum Trimmed {
    /// Nothing more has to go, or can.
    Fits,
    /// Something would have to go that a decision chose.
    Chosen,
    /// Some were set aside, which these answer for.
    Less(BTreeSet<u32>),
}

/// A bundle with something that is not settled.
struct Open {
    bundle: usize,
    /// How it was settled. There is room for that in any case.
    settled: Folded,
    estimate: Cost,
    /// The largest part of a limit that the estimate is, in billionths.
    size: u128,
    /// Whoever answers for all of it.
    alone: Vec<u32>,
}

fn size(estimate: Cost, most: Cost) -> u128 {
    let part = |l: Limit| {
        let most = u128::from(most.get(l).max(1));
        u128::from(estimate.get(l)) * 1_000_000_000 / most
    };
    Cost::SUMS.into_iter().map(part).max().unwrap_or(0)
}

#[derive(Default)]
struct Output {
    tree: BTreeMap<String, String>,
    synth: BTreeMap<String, SynthBlob>,
    found: Vec<(usize, FileConflict, Vec<usize>)>,
    unmerged: Vec<(String, Limit)>,
    unmerged_ops: Vec<Vec<String>>,
}

impl Output {
    fn add(&mut self, folded: Folded) {
        self.tree.extend(folded.tree);
        self.found.extend(folded.found);
        for (oid, blob) in folded.synth {
            self.add_synth(oid, blob);
        }
    }

    fn add_synth(&mut self, oid: String, blob: SynthBlob) {
        // No copy is needed where a blob has the same content.
        if matches!(blob, SynthBlob::Same(_)) || !self.synth.contains_key(&oid) {
            self.synth.insert(oid, blob);
        }
    }

    /// Set `path` to the content of `blob`, as `put_file` or as an edit does.
    fn show(&mut self, path: &str, blob: &str, put: bool, blobs: &HashMap<String, Vec<u8>>) {
        let mut oid = blob.to_owned();
        if !put {
            let content = blobs.get(blob);
            oid = synth_oid(content.map_or(&[], |c| c));
            let same = content.map(|_| SynthBlob::Same(blob.to_owned()));
            self.add_synth(oid.clone(), same.unwrap_or(SynthBlob::Merged(Vec::new())));
        }
        self.tree.insert(path.to_owned(), oid);
    }
}

impl State {
    /// What `run` decided. It is left without.
    fn take(run: &mut Run) -> Self {
        let mut state = Self {
            status: std::mem::take(&mut run.status),
            blocked: std::mem::take(&mut run.blocked),
            ..Self::default()
        };
        for c in run.conflicts.drain(..) {
            state.conflicts.entry(c.key.clone()).or_default().push(c);
        }
        for d in run.auto_decisions.drain(..) {
            let of = state.auto_decisions.entry(d.key.clone());
            of.or_default().push(d);
        }
        state
    }

    fn with(&self, statuses: &[OperationStatus]) -> Vec<usize> {
        let ops = 0..self.status.len();
        ops.filter(|&i| statuses.contains(&self.status[i]))
            .collect()
    }
}

/// Who was built on whom by way of operations that are held back.
struct Links {
    /// The operations that name some that are held back, and these.
    from: Vec<(usize, Rc<[usize]>)>,
    /// What each of those names: operations, and others that are held back.
    held: Vec<[Vec<usize>; 2]>,
    /// The words of ancestors that may still be looked at.
    left: Cell<usize>,
}

impl Links {
    fn new(g: &Graph, held: &HashMap<String, Oids>) -> Self {
        let mut links = Self {
            from: Vec::new(),
            held: Vec::new(),
            left: Cell::new(FOLLOWED),
        };
        if held.is_empty() {
            return links;
        }
        let mut names: Vec<&String> = held.keys().collect();
        names.sort_unstable();
        let numbers = names.iter().enumerate();
        let numbers: HashMap<&str, usize> = numbers.map(|(n, o)| (o.as_str(), n)).collect();
        let ops = g.ops.iter().enumerate();
        let ops: HashMap<&str, usize> = ops.map(|(i, op)| (oid(op), i)).collect();
        let among = |deps: &Oids, of: &HashMap<&str, usize>| -> Vec<usize> {
            let known = deps.iter().filter_map(|d| of.get(d.as_str()));
            known.copied().collect()
        };
        for name in names {
            let deps = &held[name];
            links.held.push([among(deps, &ops), among(deps, &numbers)]);
        }
        // Many share one list.
        let mut lists: HashMap<(*const String, usize), Rc<[usize]>> = HashMap::new();
        for (i, op) in g.ops.iter().enumerate() {
            let deps = &op.causal_deps;
            let list = lists.entry((deps.as_ptr(), deps.len()));
            let list = list.or_insert_with(|| among(deps, &numbers).into());
            if !list.is_empty() {
                links.from.push((i, list.clone()));
            }
        }
        links
    }

    /// Those of `heads`, which were not built on each other, that no other was built on by way of
    /// what is held back either.
    fn not_followed(&self, g: &Graph, heads: &[usize]) -> Vec<usize> {
        if self.from.is_empty() || heads.len() <= EDITS_EACH {
            return heads.to_vec();
        }
        let words = g.ops.len().div_ceil(64);
        let pay = |n: usize| {
            let left = self.left.get().checked_sub(n);
            self.left.set(left.unwrap_or(0));
            left.is_some()
        };
        if !pay(words * heads.len() + self.from.len()) {
            return heads.to_vec();
        }
        let mut covered = g.covered(heads.iter().copied());
        let own = g.bits(heads.iter().copied());
        let mut waiting: Vec<&(usize, Rc<[usize]>)> = self.from.iter().collect();
        let mut seen = vec![false; self.held.len()];
        loop {
            let reached = |(i, _): &&(usize, Rc<[usize]>)| has(&own, *i) || has(&covered, *i);
            let (now, rest): (Vec<_>, Vec<_>) = waiting.into_iter().partition(reached);
            waiting = rest;
            if now.is_empty() {
                break;
            }
            let mut next: Vec<usize> = now.iter().flat_map(|(_, held)| &**held).copied().collect();
            while let Some(h) = next.pop() {
                if std::mem::replace(&mut seen[h], true) {
                    continue;
                }
                let [ops, held] = &self.held[h];
                next.extend(held);
                for &d in ops
                    .iter()
                    .filter(|d| !has(&covered, **d))
                    .collect::<Vec<_>>()
                {
                    if !pay(words) {
                        return heads.to_vec();
                    }
                    covered[d / 64] |= 1 << (d % 64);
                    for (c, a) in covered.iter_mut().zip(g.ancestors(d)) {
                        *c |= a;
                    }
                }
            }
            if !pay(waiting.len()) {
                return heads.to_vec();
            }
        }
        let left = heads.iter().copied().filter(|&i| !has(&covered, i));
        left.collect()
    }
}

/// What an estimate takes a path to hold.
#[derive(Clone, Copy, PartialEq)]
enum Holds<'a> {
    Blob(&'a str),
    /// What a merge left: lines of a blob, if of any, and up to this many other lines and bytes.
    Merged(Option<&'a str>, [u64; 2]),
}

/// What an estimate knows about a path.
#[derive(Default)]
struct Path<'a> {
    holds: Option<Holds<'a>>,
    /// How many edits it is made of.
    edits: u64,
    /// The contents that were written there, and what they are together.
    applied: HashSet<&'a str>,
    all: Texts,
    /// The most lines, and bytes, of those of them that are too long to be merged by line.
    long: Option<[u64; 2]>,
    /// By base, what `all` was when an edit of it was compared with them last.
    seen: HashMap<Option<&'a str>, Texts>,
    /// The most bytes that a merge may have left.
    merged: u64,
}

/// How many contents, and their lines and bytes.
#[derive(Default, Clone, Copy)]
struct Texts {
    count: u64,
    lines: u64,
    bytes: u64,
}

impl<'a> Path<'a> {
    /// Account for the content `blob`, of this many `lines` and `bytes`, that is written there.
    fn apply(&mut self, blob: &'a str, [lines, bytes]: [u64; 2]) {
        self.edits += 1;
        if !self.applied.insert(blob) {
            return;
        }
        self.all.count += 1;
        self.all.lines += lines;
        self.all.bytes += bytes;
        if lines > MAX_LINES as u64 {
            let long = self.long.unwrap_or_default();
            self.long = Some([long[0].max(lines), long[1].max(bytes)]);
        }
    }

    /// A merge may leave `bytes` bytes. Returns how many more that is than before.
    fn grow(&mut self, bytes: u64) -> u64 {
        let more = bytes.saturating_sub(self.merged);
        self.merged += more;
        more
    }

    /// Those of the contents that an edit of `base` was not compared with yet. Now it is.
    fn unseen(&mut self, base: Option<&'a str>) -> Texts {
        let seen = self.seen.insert(base, self.all).unwrap_or_default();
        Texts {
            count: self.all.count - seen.count,
            lines: self.all.lines - seen.lines,
            bytes: self.all.bytes - seen.bytes,
        }
    }
}

/// What a content counts for when [`added`] goes through it: its bytes, and 32 for each line.
fn to_compare(shape: &Shape) -> u64 {
    shape.text.bytes + 32 * shape.lines as u64
}

/// At most how many lines, and bytes with their ends, of `new` a comparison with `base` finds to be
/// added. Any lines that both have in the same order will do to tell how many, so it takes no table.
/// Which ones are found can differ, so the bytes are those of the longest.
fn added(base: &[u8], new: &[u8]) -> [u64; 2] {
    let split = |text| <[u8]>::split(text, |b| *b == b'\n').collect::<Vec<_>>();
    let (x, y) = (split(base), split(new));
    // Lines that are there once in each, in the longest run that has the same order.
    let mut once: HashMap<&[u8], (usize, u32, u32)> = HashMap::with_capacity(x.len());
    for (at, line) in x.iter().enumerate() {
        let seen = once.entry(line).or_default();
        *seen = (at, seen.1 + 1, 0);
    }
    for line in &y {
        once.entry(line).or_default().2 += 1;
    }
    let mut pairs: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    for (j, line) in y.iter().enumerate() {
        if let (i, 1, 1) = once[line] {
            let len = ends.partition_point(|&p| pairs[p].0 < i);
            let before = len.checked_sub(1).map(|l| ends[l]);
            match ends.get_mut(len) {
                Some(end) => *end = pairs.len(),
                None => ends.push(pairs.len()),
            }
            pairs.push((i, j, before));
        }
    }
    let mut run = Vec::new();
    let mut at = ends.last().copied();
    while let Some((i, j, before)) = at.map(|p| pairs[p]) {
        run.push((i, j));
        at = before;
    }
    run.reverse();
    run.push((x.len(), y.len()));

    let mut count = 0;
    let (mut i, mut j) = (0, 0);
    for (next_i, next_j) in run {
        let (mut x, mut y) = (&x[i..next_i], &y[j..next_j]);
        while let ([a, x_rest @ ..], [b, y_rest @ ..]) = (x, y)
            && a == b
        {
            (x, y) = (x_rest, y_rest);
        }
        while let ([x_rest @ .., a], [y_rest @ .., b]) = (x, y)
            && a == b
        {
            (x, y) = (x_rest, y_rest);
        }
        count += match x.len() == y.len() {
            // Each may have been changed where it is.
            true => x.iter().zip(y).filter(|(a, b)| a != b).count(),
            false => y.len(),
        };
        (i, j) = (next_i + 1, next_j + 1);
    }
    let mut sizes: Vec<u64> = y.iter().map(|line| line.len() as u64 + 1).collect();
    if (1..sizes.len()).contains(&count) {
        sizes.select_nth_unstable_by(count - 1, |a, b| b.cmp(a));
    }
    [count as u64, sizes[..count].iter().sum()]
}

impl<'a> Work<'a> {
    /// About what [`Work::estimate`] compares for `b`.
    fn to_compare(&self, b: &Bundle) -> u64 {
        let edits = b.projected[ALL].iter().filter(|&&i| self.is_edit(i));
        let blobs = edits.flat_map(|&i| {
            let body = &self.run.g.ops[i].body;
            [&body.blob_oid, &body.base_blob_oid]
        });
        blobs
            .map(|o| to_compare(&self.run.shapes.get(o.as_deref())))
            .sum()
    }

    /// [`added`] between two blobs. It is all of `new` for what is not merged by line, and where
    /// there is too much to compare.
    fn added(&self, base: Option<&'a str>, new: Option<&'a str>) -> [u64; 2] {
        let Some(new) = new.filter(|_| base != new) else {
            return [0, 0];
        };
        let shape = self.run.shapes.get(Some(new));
        let all = [shape.lines as u64, shape.text.bytes + 1];
        let Some(base) = base.filter(|_| shape.mergeable && shape.text.utf8) else {
            return all;
        };
        let base_shape = self.run.shapes.get(Some(base));
        if !base_shape.mergeable {
            return all;
        }
        let content = |oid: &str| self.run.input.blobs.get(oid).map_or(&[][..], |b| &b[..]);
        let mut known = self.added.borrow_mut();
        *known.entry([base, new]).or_insert_with(|| {
            let work = to_compare(&base_shape) + to_compare(&shape);
            let Some(left) = self.left.get().checked_sub(work) else {
                return all;
            };
            self.left.set(left);
            added(content(base), content(new))
        })
    }

    /// What it takes to merge `b`, about, by the sizes of what it names. It goes the way that
    /// [`replay`] goes. Of the contents it only finds out once what each edit added,
    /// as far as [`COMPARED`] allows.
    fn estimate(&self, b: &Bundle, side: &Side<'a>) -> Cost {
        let (g, blobs) = (&self.run.g, self.run.input.blobs);
        let mut cost = Cost::default();
        let shape = |oid: Option<&str>| self.run.shapes.get(oid);
        let sizes = |s: &Shape| [s.lines as u64, s.text.bytes];
        let named = |o: &'a Option<String>| o.as_deref().filter(|o| !o.is_empty());
        let mut counted: HashSet<&str> = HashSet::new();
        let mut split = |cost: &mut Cost, oid: Option<&'a str>| {
            if let Some(oid) = oid.filter(|o| blobs.contains_key(*o))
                && counted.insert(oid)
            {
                cost.total_lines += shape(Some(oid)).lines as u64;
            }
        };
        let places = |base: u64, new: u64| (base.min(new) + 1).min(PLACES);

        for (_, heads) in self.contended(b, side) {
            let bodies: Vec<_> = heads.iter().map(|&i| &g.ops[i].body).collect();
            let text = |o: &'a Option<String>| o.as_deref().unwrap_or_default();
            let bases = bodies.iter().map(|b| text(&b.base_blob_oid));
            let base = bases.min_by(|a, b| cmp_utf16(a, b));
            let base_shape = shape(base);
            split(&mut cost, base);
            cost.conflict_bytes += base_shape.text.bytes;
            let mut variants: HashSet<Option<&str>> = HashSet::new();
            let mut longest = 0;
            for body in bodies {
                let blob = body.blob_oid.as_deref();
                let new = shape(blob);
                longest = longest.max(new.lines as u64);
                if variants.insert(blob) {
                    split(&mut cost, blob);
                    cost.conflict_bytes += new.text.bytes;
                }
                if blob != base && base_shape.mergeable && new.mergeable {
                    cost.compared_lines += comparison(base_shape.lines as u64, new.lines as u64);
                }
            }
            let listed = 128 + 264 * heads.len() as u64;
            cost.conflict_bytes += places(base_shape.lines as u64, longest) * listed;
        }

        let mut paths: HashMap<&str, Path> = HashMap::new();
        // The bytes of the merged files that are there, and the most that were at one time. What
        // goes makes room, but it was held until then.
        let (mut held, mut most_held) = (0u64, 0u64);
        let size = |gone: Option<Path>| gone.map_or(0, |p| p.merged);
        // Results of merges that are named are kept although they left the tree.
        let missing = b.projected[ALL].iter().flat_map(|&i| {
            let body = &g.ops[i].body;
            [named(&body.blob_oid), named(&body.base_blob_oid)]
        });
        let missing = missing.flatten().filter(|o| !blobs.contains_key(*o));
        let missing = missing.collect::<HashSet<&str>>().len() as u64;
        let most = self.most();

        for &i in &b.projected[ALL] {
            if cost.exceeds(most).is_some() {
                return cost;
            }
            let (op, body) = (g.ops[i], &g.ops[i].body);
            let at = |path: &'a str| side.aliases[0].resolve(g, path, i);
            let path = named(&body.path);
            match body.kind {
                OperationKind::PutFile => {
                    if let (Some(path), Some(blob)) = (path, named(&body.blob_oid)) {
                        let new = sizes(&shape(Some(blob)));
                        let mut put = Path {
                            holds: Some(Holds::Blob(blob)),
                            ..Path::default()
                        };
                        put.apply(blob, new);
                        held -= size(paths.insert(at(path), put));
                    }
                }
                OperationKind::DeleteFile => {
                    held -= size(paths.remove(at(path_or_target(op, &body.path))));
                }
                OperationKind::RenameFile => {
                    if let (Some(from), Some(to)) = (named(&body.from_path), path)
                        && !side.aliases[0].moves(from)
                        && let Some(moved) = paths.remove(from)
                    {
                        held -= size(paths.insert(to, moved));
                    }
                }
                OperationKind::EditFile => {
                    let (Some(path), Some(blob)) = (path, named(&body.blob_oid)) else {
                        continue;
                    };
                    let path = paths.entry(at(path)).or_default();
                    let name = named(&body.base_blob_oid);
                    let known = name.filter(|o| blobs.contains_key(*o));
                    let (base, new) = (shape(known), shape(Some(blob)));
                    let there = blobs.contains_key(blob);
                    let [n_lines, n_bytes] = sizes(&new);
                    // What is there: lines of a blob, and others.
                    let (root, more) = match path.holds {
                        None => (known, [0, 0]),
                        Some(Holds::Blob(o)) => (Some(o), [0, 0]),
                        Some(Holds::Merged(root, more)) => (root, more),
                    };
                    let current = root.map(|o| shape(Some(o)));
                    let c_binary = current.as_ref().is_some_and(|c| c.binary);
                    let whole = current.as_ref().map_or([0, 0], sizes);
                    let whole = [0, 1].map(|n| whole[n] + more[n]);
                    let [c_lines, c_bytes] = whole;
                    // A base that is not here can be the result of a merge.
                    let [b_lines, b_bytes] = match name == known {
                        true => sizes(&base),
                        false => [c_lines.max(n_lines), c_bytes.max(n_bytes)],
                    };
                    let same = path.holds.is_none_or(|h| known.map(Holds::Blob) == Some(h));
                    let binary = base.binary || new.binary || c_binary;
                    if same && !binary && new.text.utf8 {
                        path.holds = Some(match there {
                            true => Holds::Blob(blob),
                            false => Holds::Merged(None, [1, 0]),
                        });
                        path.apply(blob, [n_lines, n_bytes]);
                        continue;
                    }
                    cost.read_bytes += b_bytes + n_bytes + c_bytes;
                    if binary {
                        if path.holds.is_none() {
                            cost.merging_bytes = cost.merging_bytes.max(n_bytes);
                            path.holds = Some(Holds::Merged(Some(blob), [0, 0]));
                            held += path.grow(n_bytes);
                            most_held = most_held.max(held);
                            path.apply(blob, [n_lines, n_bytes]);
                        }
                        continue;
                    }
                    split(&mut cost, known);
                    split(&mut cost, Some(blob));
                    if let Some(Holds::Blob(o)) = path.holds {
                        split(&mut cost, Some(o));
                    }
                    let texts = b_bytes + n_bytes + c_bytes;
                    cost.merging_bytes = cost.merging_bytes.max(texts);
                    let most = MAX_LINES as u64;
                    // Of a merged file only the most that it can have is known.
                    let long = b_lines.max(n_lines) > most || (more == [0, 0] && c_lines > most);
                    if !long {
                        let c_lines = c_lines.min(most);
                        cost.compared_lines += comparison(b_lines, c_lines);
                        cost.compared_lines += comparison(b_lines, n_lines);
                        let each = places(b_lines, n_lines) + LOOKUP as u64;
                        cost.settled_edits += each * path.edits;
                        // Each is compared with a base once.
                        let new = path.unseen(name);
                        cost.read_bytes += new.count * b_bytes + new.bytes;
                        cost.compared_lines += b_lines.saturating_mul(new.lines) / 256;
                        cost.compared_lines += new.count * (b_lines + 16) + new.lines;
                        if let Some([lines, bytes]) = path.long.filter(|_| new.count > 0) {
                            let diff = diff_bytes(b_lines as usize, lines as usize);
                            cost.merging_bytes = cost.merging_bytes.max(texts + bytes + diff);
                        }
                    }
                    let (root, more) = if long {
                        // One of them, as it is.
                        let sizes = [sizes(&base), sizes(&new), whole];
                        (
                            None,
                            [0, 1].map(|n| sizes.map(|s| s[n]).into_iter().max().unwrap_or(0)),
                        )
                    } else if name == known {
                        // Where edits contend, lines that one leaves out can stay, and so can all
                        // that any of them added.
                        let others = self.added(known, root);
                        let own = self.added(known, Some(blob));
                        (known, [0, 1].map(|n| more[n] + others[n] + own[n] + 1))
                    } else {
                        (root, [more[0] + n_lines, more[1] + n_bytes + 1])
                    };
                    let whole = root.map_or([0, 0], |o| sizes(&shape(Some(o))));
                    held += path.grow(whole[1] + more[1]);
                    most_held = most_held.max(held);
                    path.holds = Some(Holds::Merged(root, more));
                    path.apply(blob, [n_lines, n_bytes]);
                }
                OperationKind::Note | OperationKind::Other(_) => {}
            }
        }
        cost.held_bytes = most_held.saturating_mul(1 + missing);
        cost
    }
}
