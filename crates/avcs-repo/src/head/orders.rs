//! Whether what somebody said can matter for a file that is edited, whatever part of it is left out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use avcs_objects::{ActorKind, Evidence, EvidenceResult, OperationStatus};
use avcs_reducer::Reduction;
use avcs_reducer::policy::RELIABILITY_CAP;

use super::{Index, Trials, Verdict, Votes, Words};
use crate::RepoError;
use crate::view::{Gathered, Heard};

/// How many values a standing can have.
const STANDINGS: usize = 2 * RELIABILITY_CAP as usize + 1;

/// How many results that count can be left out about one operation, at most, before that is too much
/// to look at.
const RESULTS: usize = 8;

/// The files that are edited and that more than one operation counts for, and what was reported about
/// these.
#[derive(Default)]
pub(super) struct Edited {
    files: Vec<Vec<usize>>,
    /// By operation, the places of the evidence, and whether that only
    /// [satisfies a rule](avcs_reducer::ReduceInput::lifting).
    reports: HashMap<usize, Vec<(usize, bool)>>,
}

impl Edited {
    pub fn of(now: &Reduction, heard: &Heard, index: &Index) -> Self {
        let mut files: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (op, oid) in index.oids.iter().enumerate() {
            // What others were built on counts only as long as it is part of the file by itself.
            let stays = || now.statuses.get(*oid) == Some(&OperationStatus::Accepted);
            if !index.of[op].is_empty() || stays() {
                files.entry(index.files[op]).or_default().push(op);
            }
        }
        files.retain(|_, ops| ops.len() > 1 && ops.iter().any(|op| index.edits[*op]));
        let files: Vec<Vec<usize>> = files.into_values().collect();
        let ops: HashSet<usize> = files.iter().flatten().copied().collect();
        let mut reports: HashMap<usize, Vec<(usize, bool)>> = HashMap::new();
        let mut add = |op: usize, i: usize, lifts: bool| {
            if ops.contains(&op) && index.exact[i].is_some() {
                reports.entry(op).or_default().push((i, lifts));
            }
        };
        for (i, e) in heard.evidence.iter().enumerate() {
            index.places(&e.for_ops).for_each(|op| add(op, i, false));
        }
        for (i, op) in &heard.lifting {
            if let Some(op) = index.ops.get(op.as_str()) {
                add(*op, *i, true);
            }
        }
        Self { files, reports }
    }
}

/// What an operation can come to when some of what somebody says about it is left out.
struct State {
    /// What the decisions about it come down to.
    verdict: Option<bool>,
    /// Whether a rule keeps it from being accepted, alone or among others, or from being chosen where
    /// lines overlap.
    blocked: [bool; 3],
    /// By the standing of its author.
    scores: [f64; STANDINGS],
    /// What is left out.
    words: Words,
    /// How many of their rejections, and of their reports that it passed, are left out with that at
    /// least and at most.
    rejections: [i64; 2],
    passes: [i64; 2],
}

/// How an operation counts among the others of its file: the decisions, the rules, and its place by
/// score if that can matter.
type Place = (Option<bool>, [bool; 3], Option<usize>);

/// What is to be looked at together: operations of different files, which do not depend on each other
/// where the authors stand like that.
#[derive(Default)]
struct Look {
    /// The files, by their place in [`Edited`].
    files: HashSet<usize>,
    words: Words,
    standing: BTreeMap<usize, i64>,
}

/// What somebody says about the operations of files that are edited and about their authors.
struct Said<'a> {
    who: usize,
    found: &'a Gathered<'a>,
    index: &'a Index<'a>,
    votes: Votes,
    /// By author, how often that rejects something of theirs, and says that it passed.
    counts: HashMap<usize, [i64; 2]>,
    /// What it reports anything about.
    reported: HashSet<usize>,
}

/// Whether the tree would be another one without some of what `who` says, for the files that are
/// `edited`. Nothing if that takes `more` trials or too much work.
///
/// What a file holds depends on what is decided about its operations, on which of them a rule keeps
/// out, and on the order of the others by score. So it is enough to look once at each order that
/// there can be, whatever is left out. Everything that is said about other files can be left out as
/// well, which only matters for the standing of the authors.
pub(super) fn orders_matter(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    more: &mut usize,
) -> Result<Option<bool>, RepoError> {
    let (index, edited) = (trials.index, trials.edited);
    let store = trials.found.records.store;
    if edited.files.is_empty() {
        return Ok(Some(false));
    }
    store.go_on()?;
    if !trials.spend(trials.looking) {
        return Ok(None);
    }
    let said = Said::of(who, heard, trials.found, index);
    let mut looks: Vec<Look> = Vec::new();
    for (file, ops) in edited.files.iter().enumerate() {
        if !said.is_about(ops) {
            continue;
        }
        store.go_on()?;
        let mut states = Vec::new();
        for op in ops {
            let reports = edited.reports.get(op).map_or(&[][..], |all| all);
            if !trials.spend(1 + reports.len() as u64) {
                return Ok(None);
            }
            let Some(all) = said.states(*op, heard, reports) else {
                return Ok(None);
            };
            states.push(all);
        }
        // As it is now, the first of each.
        let now: Vec<&State> = states.iter().map(|all| &all[0]).collect();
        let standing = |op: usize| said.now(index.authors[op]);
        let mut seen = HashSet::from([places(&now, ops, standing)]);
        for look in &mut looks {
            // Where they stand is settled for all of them, so this file is looked at as well.
            let settled = |op: &usize| look.standing.contains_key(&index.authors[*op]);
            if !trials.spend(ops.len() as u64) {
                return Ok(None);
            }
            if ops.iter().all(settled) {
                let at = |op: usize| look.standing[&index.authors[op]];
                if seen.insert(places(&now, ops, at)) {
                    // Only as long as nothing else is left out about it there.
                    look.files.insert(file);
                }
            }
        }

        let mut at = vec![0; ops.len()];
        loop {
            store.go_on()?;
            let some: Vec<&State> = states.iter().zip(&at).map(|(all, n)| &all[*n]).collect();
            let bounds = said.bounds(ops, &some);
            let ways = bounds
                .values()
                .try_fold(ops.len() as u64, |n, [low, high]| {
                    n.checked_mul((high - low + 1) as u64)
                });
            if !ways.is_some_and(|ways| trials.spend(ways)) {
                return Ok(None);
            }
            let mut standing: BTreeMap<usize, i64> = bounds
                .iter()
                .map(|(author, [low, _])| (*author, *low))
                .collect();
            for n in 1_usize.. {
                if n.is_multiple_of(4096) {
                    store.go_on()?;
                }
                if seen.insert(places(&some, ops, |op| standing[&index.authors[op]])) {
                    let mut words = Words::default();
                    some.iter().for_each(|state| words.add(&state.words));
                    let fits = |look: &Look| {
                        let mut all = standing.iter();
                        all.all(|(author, n)| look.standing.get(author).is_none_or(|m| m == n))
                            && !look.files.contains(&file)
                    };
                    // One look is one trial, so there are not many.
                    let place = looks.iter().position(fits).unwrap_or(looks.len());
                    if place == *more {
                        return Ok(None);
                    }
                    if place == looks.len() {
                        looks.push(Look::default());
                    }
                    let look = &mut looks[place];
                    look.files.insert(file);
                    look.words.add(&words);
                    look.standing.extend(&standing);
                }
                let goes_on = bounds.iter().any(|(author, [low, high])| {
                    let n = standing.entry(*author).or_default();
                    let is_last = n == high;
                    *n = if is_last { *low } else { *n + 1 };
                    !is_last
                });
                if !goes_on {
                    break;
                }
            }
            let goes_on = at.iter_mut().zip(&states).any(|(n, all)| {
                *n = (*n + 1) % all.len();
                *n > 0
            });
            if !goes_on {
                break;
            }
        }
    }

    let nothing = Words::default();
    for look in looks {
        *more -= 1;
        let mut standing = HashMap::clone(&trials.standing);
        for (author, n) in look.standing {
            standing.insert(index.names[author].to_owned(), n);
        }
        let own = Some(&look.words);
        match trials.trial(heard, who, own, &nothing, Some(&standing), None)? {
            Some(trial) if !trial.differs => {}
            found => return Ok(found.map(|_| true)),
        }
    }
    Ok(Some(false))
}

/// How the operations `ops` of a file count in these states, where their authors stand like that.
fn places(states: &[&State], ops: &[usize], standing: impl Fn(usize) -> i64) -> Vec<Place> {
    let score = |(state, op): (&&State, &usize)| {
        let is_out = state.verdict == Some(false) || state.blocked == [true; 3];
        let score = state.scores[(standing(*op) + RELIABILITY_CAP) as usize];
        (!is_out).then_some(score)
    };
    let scores: Vec<Option<f64>> = states.iter().zip(ops).map(score).collect();
    let mut order: Vec<f64> = scores.iter().flatten().copied().collect();
    order.sort_by(f64::total_cmp);
    order.dedup();
    let place = |score: f64| order.partition_point(|other| *other < score);
    let all = states.iter().zip(scores);
    all.map(|(state, score)| (state.verdict, state.blocked, score.map(place)))
        .collect()
}

fn capped(n: i64) -> i64 {
    n.clamp(-RELIABILITY_CAP, RELIABILITY_CAP)
}

impl<'a> Said<'a> {
    fn of(who: usize, heard: &Heard, found: &'a Gathered, index: &'a Index) -> Self {
        let [decisions, evidence] = &index.said[who];
        let (decisions, evidence) = (decisions.iter().copied(), evidence.iter().copied());
        let votes = Votes::of(heard, index, decisions, evidence);
        let mut counts: HashMap<usize, [i64; 2]> = HashMap::new();
        for (n, said) in [&votes.rejected, &votes.passed_any].into_iter().enumerate() {
            for (op, times) in said {
                counts.entry(index.authors[*op]).or_default()[n] += times;
            }
        }
        let lifted = heard.lifting.iter();
        let lifted = lifted.filter(|(i, _)| index.evidence[*i] == who);
        let lifted = lifted.filter_map(|(_, op)| index.ops.get(op.as_str()).copied());
        let reported = index.said_by(who, heard).1;
        let reported = reported.flat_map(|(_, e)| index.places(&e.for_ops));
        Self {
            reported: reported.chain(lifted).collect(),
            who,
            found,
            index,
            votes,
            counts,
        }
    }

    fn now(&self, author: usize) -> i64 {
        match self.index.names[author] {
            // Nobody keeps count of those.
            "" => 0,
            _ => capped(self.index.standing[author]),
        }
    }

    /// Whether it can matter for the file with these operations.
    fn is_about(&self, ops: &[usize]) -> bool {
        let moves = |author: usize| {
            let [rejected, passed] = self.counts.get(&author).copied().unwrap_or_default();
            let now = self.index.standing[author];
            capped(now - passed) != capped(now + rejected)
        };
        ops.iter().any(|op| {
            let decided = self.index.verdicts.get(op).into_iter().flatten();
            moves(self.index.authors[*op])
                || decided.into_iter().any(|v| v.who == self.who)
                || self.reported.contains(op)
        })
    }

    /// What `op` can come to, first what it is now. Nothing if that is too much to look at.
    fn states(&self, op: usize, heard: &Heard, reports: &[(usize, bool)]) -> Option<Vec<State>> {
        let index = self.index;
        let it = &self.found.ops[op];
        let own = |i: usize| index.evidence[i] == self.who;
        // An author does not speak for what they wrote.
        let counts = |i: &usize| heard.evidence[*i].produced_by.id != it.actor.id;
        let reports: Vec<(usize, bool)> =
            reports.iter().copied().filter(|r| counts(&r.0)).collect();
        let mut kinds: BTreeMap<usize, i64> = BTreeMap::new();
        for (i, lifts) in &reports {
            let kind = index.exact[*i]?;
            let is_alike = |r: &&(usize, bool)| index.exact[r.0] == Some(kind) && r.1 == *lifts;
            if own(*i) && reports.iter().filter(is_alike).all(|r| own(r.0)) {
                let e = &heard.evidence[*i];
                let passed = e.result == EvidenceResult::Pass && !lifts;
                let adds = passed && e.produced_by.kind != ActorKind::AiAgent;
                *kinds.entry(kind).or_default() += i64::from(adds);
            }
        }
        if kinds.len() > RESULTS {
            return None;
        }
        let passed = self.votes.passed_any.get(&op).copied().unwrap_or(0);
        let mut states = Vec::new();
        for (verdict, words, rejections) in self.verdicts(op) {
            for out in 0..1_usize << kinds.len() {
                let is_out = |kind: usize| {
                    let n = kinds.keys().position(|k| *k == kind);
                    n.is_some_and(|n| out & (1 << n) != 0)
                };
                let left = reports
                    .iter()
                    .filter(|(i, _)| !own(*i) || !index.exact[*i].is_some_and(is_out));
                let of = |lifts: bool| -> Vec<&Evidence> {
                    let left = left.clone().filter(|r| r.1 == lifts);
                    left.map(|r| &heard.evidence[r.0]).collect()
                };
                let (plain, lifting) = (of(false), of(true));
                let weigh = |lifting: &[&Evidence], in_conflict: bool, standing: i64| {
                    let policy = &heard.policy;
                    self.found
                        .weigh(policy, it, [&plain, lifting], in_conflict, standing)
                };
                let is_blocked = |lifting, among| weigh(lifting, among, 0).blocked.is_some();
                let mut words = words.clone();
                let mut passes = [0, passed];
                for (kind, times) in &kinds {
                    match is_out(*kind) {
                        true => {
                            words.exactly.insert((op, *kind));
                            passes[0] += times;
                        }
                        // Once is enough.
                        false => passes[1] -= times.min(&1),
                    }
                }
                states.push(State {
                    verdict,
                    blocked: [
                        is_blocked(&lifting, false),
                        is_blocked(&lifting, true),
                        is_blocked(&[], true),
                    ],
                    scores: std::array::from_fn(|n| {
                        weigh(&[], true, n as i64 - RELIABILITY_CAP).score
                    }),
                    words,
                    rejections,
                    passes,
                });
            }
        }
        Some(states)
    }

    /// What the decisions about `op` can come down to, first what they do now, without which words,
    /// and how many of the rejections among these are left out at least and at most.
    fn verdicts(&self, op: usize) -> Vec<(Option<bool>, Words, [i64; 2])> {
        let times = self.votes.rejected.get(&op).copied().unwrap_or(0);
        let Some(all) = self.index.verdicts.get(&op) else {
            return vec![(None, Words::default(), [0, times])];
        };
        let most = |is: &dyn Fn(&&Verdict) -> bool| all.iter().filter(is).max();
        let others = most(&|v| v.who != self.who);
        let chosen = most(&|v| v.who == self.who && v.chosen);
        let rejected = most(&|v| v.who == self.who && !v.chosen);
        let now = self.index.now.get(&op).copied();
        let set = |is: bool| -> HashSet<usize> { is.then_some(op).into_iter().collect() };
        let words = |chosen: bool, rejected: bool| Words {
            chosen: set(chosen),
            rejected: set(rejected),
            ..Words::default()
        };
        let mut ways = Vec::new();
        if let Some(top) = others.max(chosen).filter(|v| v.chosen) {
            let above = all.iter().filter(|v| v.who == self.who && *v > top);
            let without = words(false, now != Some(true));
            ways.push((Some(true), without, [above.count() as i64, times]));
        }
        let without = words(now != Some(false), false);
        if others.is_some_and(|v| !v.chosen) {
            ways.push((Some(false), without, [0, times]));
        } else if rejected.is_some() && rejected > others {
            ways.push((Some(false), without, [0, times - 1]));
        }
        if others.is_none() {
            ways.push((None, words(true, true), [times; 2]));
        }
        ways.sort_by_key(|way| way.0 != now);
        ways
    }

    /// How low and how high the authors of `ops` can stand where these come to `states`.
    fn bounds(&self, ops: &[usize], states: &[&State]) -> BTreeMap<usize, [i64; 2]> {
        let index = self.index;
        let mut bounds: BTreeMap<usize, [i64; 2]> = BTreeMap::new();
        let authors: BTreeSet<usize> = ops.iter().map(|op| index.authors[*op]).collect();
        for author in authors {
            let [rejected, passed] = self.counts.get(&author).copied().unwrap_or_default();
            let now = index.standing[author];
            bounds.insert(author, [now - passed, now + rejected]);
        }
        for (op, state) in ops.iter().zip(states) {
            let [low, high] = bounds.entry(index.authors[*op]).or_default();
            let times = |of: &HashMap<usize, i64>| of.get(op).copied().unwrap_or(0);
            // What can be left out besides was counted above.
            *low += state.rejections[0] + times(&self.votes.passed_any) - state.passes[1];
            *high -= times(&self.votes.rejected) - state.rejections[1] + state.passes[0];
        }
        for (author, both) in &mut bounds {
            *both = match index.names[*author] {
                "" => [0; 2],
                _ => both.map(capped),
            };
        }
        bounds
    }
}
