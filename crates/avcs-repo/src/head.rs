//! What has changed about a protected head since it was finalized.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use avcs_objects::{
    ActorKind, Decision, Evidence, EvidenceResult, Operation, Policy, PolicyEffect, RoleName,
};
use avcs_reducer::policy::RELIABILITY_CAP;
use avcs_reducer::{cmp_utf16, contenders, keys_of};

use crate::read::{Source, active_policy, if_present, read, typed};
use crate::trust::Records;
use crate::view::{FoldOptions, Gathered, Heard, Lifting, Scope, by_others, cut, gather, hear};
use crate::{Listed, RepoError, Trust};

/// What there is to say about a protected head.
#[derive(Default)]
pub(crate) struct Review {
    /// See [`Fold::weakened`](crate::Fold::weakened).
    pub weakened: Listed<String>,
    /// If its operations no longer give the tree it was finalized with, everybody who may have
    /// brought that about: whose decisions matter for the tree they give now, see [`answerable`], and
    /// who promoted those that count only because the promoter passed them.
    pub changed_by: BTreeSet<String>,
    /// The same for those who only reported that some of them pass.
    pub passed_by: BTreeSet<String>,
}

/// What a passing piece of evidence counts for, by its kind.
struct Kinds<'a> {
    /// Those that a rule of the policy demands, with the result.
    asked: HashSet<(&'a str, &'a str)>,
    /// Stands for the other tests.
    any_test: String,
    /// Stands for all the rest, which only adds to the standing of authors.
    other: String,
}

impl<'a> Kinds<'a> {
    fn new(policy: &'a Policy) -> Self {
        let rules = policy.rules.iter().filter_map(|r| match &r.effect {
            PolicyEffect::RequireEvidence { evidence, result } => {
                Some((evidence.as_str(), result.as_str()))
            }
            _ => None,
        });
        let asked: HashSet<(&str, &str)> = rules.collect();
        let unasked = |name: &str| {
            let mut name = name.to_owned();
            while asked.iter().any(|(kind, _)| *kind == name) {
                name.insert(0, '_');
            }
            name
        };
        Self {
            any_test: unasked("test"),
            other: unasked("other"),
            asked,
        }
    }

    fn asks_for(&self, e: &Evidence) -> bool {
        self.asked.contains(&(e.kind.as_str(), e.result.as_str()))
    }

    /// Whether anything can depend on evidence with this result.
    fn reads(&self, result: &str) -> bool {
        result == EvidenceResult::Pass.as_str() || self.asked.iter().any(|(_, r)| *r == result)
    }

    /// The kind of `e`, or what stands for it. Results other than a pass count for nothing unless a
    /// rule demands them.
    fn of<'s>(&'s self, e: &'s Evidence) -> &'s str {
        match e.kind.as_str() {
            _ if e.from_untrusted_runner == Some(true) => &self.other,
            kind if self.asks_for(e) => kind,
            kind if e.result == EvidenceResult::Pass && kind.ends_with("test") => &self.any_test,
            _ => &self.other,
        }
    }
}

/// What the members reported whose keys were revoked since: what passed, and other results that a
/// rule demands.
#[derive(Default)]
struct Revoked {
    /// One for each member, [kind](Kinds::of) and result.
    results: Vec<Evidence>,
    /// How often each of them said it of each operation.
    times: Vec<HashMap<String, i64>>,
}

/// What members reported about the operations `head` and signed with a key that was revoked since, as
/// far as a reduction needs it. `records` counts how much memory that takes up. It is no
/// more for somebody who reported the same again and again: nobody can take that back.
fn revoked_results(
    records: &mut Records,
    head: &HashSet<String>,
    kinds: &Kinds,
) -> Result<Revoked, RepoError> {
    let (store, trust) = (records.store, records.trust);
    let mut revoked = Revoked::default();
    if !trust.has_revoked() {
        return Ok(revoked);
    }
    let mut known: HashMap<(String, bool, String, String), usize> = HashMap::new();
    for oid in store.oids("evidence")? {
        let obj = match if_present(read(store, &oid)) {
            // It would not have counted before either.
            Err(RepoError::Malformed { .. }) => continue,
            obj => obj?,
        };
        if let Some(obj) = obj
            && obj.str_field("result").is_some_and(|r| kinds.reads(r))
            && trust.counted(&oid, &obj, &RoleName::Proposer)
            && let Ok(mut said) = typed::<Evidence>(&oid, &obj)
        {
            let kind = kinds.of(&said);
            if said.result != EvidenceResult::Pass && kind == kinds.other {
                continue;
            }
            said.kind = kind.into();
            if cut(&mut said, |op| head.contains(op)).is_none() {
                continue;
            }
            let ops = std::mem::take(&mut said.for_ops);
            // An AI agent adds nothing to the standing of anybody.
            let is_agent = said.produced_by.kind == ActorKind::AiAgent;
            let (by, kind) = (said.produced_by.id.clone(), said.kind.to_string());
            let mut more = 0;
            let who = (by, is_agent, kind, said.result.to_string());
            let i = *known.entry(who).or_insert_with(|| {
                more += 2 * size_of::<Evidence>()
                    + 4 * (said.produced_by.id.len() + said.kind.as_str().len());
                revoked.results.push(said);
                revoked.times.push(HashMap::new());
                revoked.results.len() - 1
            });
            for op in ops {
                if let Some(times) = revoked.times[i].get_mut(&op) {
                    *times += 1;
                    continue;
                }
                // Once here and once in the evidence.
                more += 3 * size_of::<String>() + 2 * op.len();
                revoked.times[i].insert(op, 1);
            }
            if more > 0 {
                records.hold_revoked(more as u64, &oid, &obj)?;
            }
        }
    }
    for (said, times) in revoked.results.iter_mut().zip(&revoked.times) {
        said.for_ops = times.keys().cloned().collect();
        said.for_ops.sort();
    }
    Ok(revoked)
}

/// Look at the protected head of `view`, which was built on `head`, its own operations included, by
/// itself: whatever is not part of it makes no difference. With `tree`, the one it was finalized
/// with, also tells who changed it. For `lenient` see [`Records::lenient`].
pub(crate) fn review(
    store: Source,
    trust: &Trust,
    view: &str,
    head: &HashSet<String>,
    tree: Option<&str>,
    lenient: bool,
) -> Result<Review, RepoError> {
    let mut held = Records::new(store, trust, view);
    let policy = active_policy(&store)?;
    let kinds = Kinds::new(&policy);
    let Revoked { results, times } = revoked_results(&mut held, head, &kinds)?;
    let mut review = Review::default();
    if results.is_empty() && tree.is_none() {
        return Ok(review);
    }
    let scope = Scope {
        within: Some(head),
        head: Some(head),
        // Whoever asks looks at that.
        gaps: true,
        lenient,
    };
    let mut found = gather(store, trust, view, &FoldOptions::default(), scope)?;
    found.records.hold_with(held)?;
    let mut heard = hear(&mut found)?;
    if tree.is_some() {
        for (_, op) in &heard.lifting {
            let promoters = found.records.promoters(op).unwrap_or_default();
            let promoters = promoters.iter().map(|p| p.to_string());
            review.changed_by.extend(promoters);
        }
    }

    let (results, lifting) = by_others(&found.records, &found.ops, results)?;
    let extra = not_replaced(&found.ops, &mut heard, &kinds, (results, times), lifting);
    let decided = |d: &Decision| named_in(d).any(|op| head.contains(op));
    let may_differ = !review.changed_by.is_empty()
        || heard.decisions.iter().any(decided)
        || heard.evidence.iter().any(|e| !e.for_ops.is_empty());
    if !(tree.is_some() && may_differ) && extra.is_none() {
        return Ok(review);
    }
    let (mut now, _) = found.reduce(&heard)?;
    // Only the oids are compared, and more is reduced below.
    now.synth_blobs.clear();
    if tree == Some(now.tree_hash.as_str()) {
        review.changed_by.clear();
    } else if tree.is_some() {
        let [decided, passed] = answerable(&found, &mut heard, &now.tree_hash)?;
        review.changed_by.extend(decided);
        review.passed_by = passed;
    }
    let Some((results, lifting, more)) = extra else {
        return Ok(review);
    };
    let reported: HashSet<String> = {
        let ops = results.iter().flat_map(|e| &e.for_ops);
        ops.chain(lifting.iter().map(|(_, op)| op))
            .cloned()
            .collect()
    };
    let offset = heard.evidence.len();
    heard.evidence.extend(results);
    heard.more = more;
    let lifting = lifting.into_iter().map(|(i, op)| (offset + i, op));
    heard.lifting.extend(lifting);
    let (before, _) = found.reduce(&heard)?;
    if before.tree_hash == now.tree_hash {
        return Ok(review);
    }
    // Those that count for something else now, or are about a file that is another one.
    let mut weakened = Vec::new();
    for op in &found.ops {
        let oid = op.oid.as_deref().unwrap_or_default();
        let is_other = |key: &String| {
            let path = key.strip_prefix("file:").unwrap_or(key);
            before.tree.get(path) != now.tree.get(path)
        };
        if before.statuses.get(oid) != now.statuses.get(oid)
            || (reported.contains(oid) && keys_of(op)?.iter().any(is_other))
        {
            weakened.push(oid.to_owned());
        }
    }
    if weakened.is_empty() {
        weakened.extend(reported);
    }
    weakened.sort();
    review.weakened = weakened.into_iter().collect();
    Ok(review)
}

/// What somebody decided about an operation. The greatest counts: see [`avcs_reducer::verdicts`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Verdict {
    weight: i64,
    /// The place of its time among those of all decisions.
    at: usize,
    chosen: bool,
    who: usize,
}

/// Operations by their place in [`Gathered::ops`], and who says what about them.
struct Index<'a> {
    ops: HashMap<&'a str, usize>,
    /// What was decided about each operation that contends with others or could, and so has one of
    /// `groups`. About the others it makes no difference: what others were built on is history.
    verdicts: HashMap<usize, Vec<Verdict>>,
    /// The groups of [`contenders`], and which of them each operation is part of.
    groups: Vec<Vec<usize>>,
    of: Vec<Vec<usize>>,
    /// The same number for all that are in one group, or are so by way of others.
    parts: Vec<usize>,
    /// Everybody once, under all their names.
    people: Vec<Vec<String>>,
    /// Who made each decision and each piece of evidence.
    decisions: Vec<usize>,
    evidence: Vec<usize>,
    /// Of each piece of evidence that can matter for a status or a score, its kind and result. Those
    /// that count the same for a score are one.
    kinds: Vec<Option<usize>>,
    /// The same, but those that differ for a rule are different ones.
    exact: Vec<Option<usize>>,
    /// Those of `kinds` that matter for a status.
    demanded: HashSet<usize>,
    /// Who reported what about which operation, by `kinds`.
    reports: HashMap<(usize, usize), Vec<usize>>,
    /// What the decisions about an operation come down to.
    now: HashMap<usize, bool>,
    /// By operation, who wrote it, and by author, their standing before it is capped.
    authors: Vec<usize>,
    standing: Vec<i64>,
    /// What everybody says that adds to a standing or lowers it.
    votes: Votes,
}

/// How often something was said that matters for the standing of the author of an operation.
#[derive(Default)]
struct Votes {
    rejected: HashMap<usize, i64>,
    /// That it passed, by [`Index::kinds`], and whatever the kind.
    passed: HashMap<(usize, usize), i64>,
    passed_any: HashMap<usize, i64>,
}

impl Votes {
    /// What those say who are `by`.
    fn of(heard: &Heard, index: &Index, by: impl Fn(usize) -> bool) -> Self {
        let mut votes = Self::default();
        let decisions = heard.decisions.iter().zip(&index.decisions);
        for (d, _) in decisions.filter(|(_, who)| by(**who)) {
            for op in index.places(&d.rejected_ops) {
                *votes.rejected.entry(op).or_default() += 1;
            }
        }
        for (i, e) in heard.evidence.iter().enumerate() {
            let adds = e.result == EvidenceResult::Pass && e.produced_by.kind != ActorKind::AiAgent;
            if !adds || !by(index.evidence[i]) {
                continue;
            }
            for op in index.places(&e.for_ops) {
                *votes.passed_any.entry(op).or_default() += 1;
                if let Some(kind) = index.kinds[i] {
                    *votes.passed.entry((op, kind)).or_default() += 1;
                }
            }
        }
        votes
    }

    /// Whether the authors stand as they do without what these say of `words`.
    fn keep_standing(&self, index: &Index, words: &Words) -> bool {
        let mut change: HashMap<usize, i64> = HashMap::new();
        let mut add = |op: usize, by: Option<&i64>, sign: i64| {
            if let Some(by) = by {
                *change.entry(index.authors[op]).or_default() += sign * by;
            }
        };
        for op in &words.rejected {
            add(*op, self.rejected.get(op), 1);
        }
        for op in &words.reported_any {
            add(*op, self.passed_any.get(op), -1);
        }
        for said in &words.reported {
            if !words.reported_any.contains(&said.0) {
                add(said.0, self.passed.get(said), -1);
            }
        }
        let capped = |n: i64| n.clamp(-RELIABILITY_CAP, RELIABILITY_CAP);
        change.into_iter().all(|(author, by)| {
            let now = index.standing[author];
            capped(now) == capped(now + by)
        })
    }
}

impl<'a> Index<'a> {
    fn new(found: &'a Gathered, heard: &Heard) -> Result<Self, RepoError> {
        let trust = found.records.trust;
        let places = found.ops.iter().enumerate();
        let places = places.filter_map(|(i, op)| Some((op.oid.as_deref()?, i)));
        let ops: HashMap<&str, usize> = places.collect();
        let mut of = vec![Vec::new(); found.ops.len()];
        let mut groups = Vec::new();
        for group in contenders(&found.ops, found.records.store.stop())? {
            let group: Vec<usize> = group.iter().map(|op| ops[op.as_str()]).collect();
            for &op in &group {
                of[op].push(groups.len());
            }
            groups.push(group);
        }
        let mut parts = vec![usize::MAX; found.ops.len()];
        for op in 0..parts.len() {
            let mut todo = vec![op];
            while let Some(i) = todo.pop() {
                if parts[i] == usize::MAX {
                    parts[i] = op;
                    todo.extend(of[i].iter().flat_map(|g: &usize| &groups[*g]));
                }
            }
        }

        let mut people: Vec<Vec<String>> = Vec::new();
        let mut known: HashMap<String, usize> = HashMap::new();
        let mut person = |name: &String| {
            if let Some(&who) = known.get(name) {
                return who;
            }
            let who = people.iter().position(|p| trust.same_person(&p[0], name));
            let who = who.unwrap_or(people.len());
            if who == people.len() {
                people.push(Vec::new());
            }
            people[who].push(name.clone());
            known.insert(name.clone(), who);
            who
        };
        let decisions = heard.decisions.iter();
        let decisions = decisions.map(|d| person(&d.decided_by.id)).collect();
        let evidence = heard.evidence.iter();
        let evidence = evidence.map(|e| person(&e.produced_by.id)).collect();

        let rules = Kinds::new(&heard.policy);
        let (mut seen, mut seen_exact) = (HashMap::new(), HashMap::new());
        let (mut kinds, mut exact) = (Vec::new(), Vec::new());
        for e in &heard.evidence {
            let passes = e.result == EvidenceResult::Pass;
            let counts = e.from_untrusted_runner != Some(true) && (passes || rules.asks_for(e));
            let kind = match e.kind.as_str() {
                kind if passes && kind.ends_with("test") => "test",
                kind => kind,
            };
            let number = |seen: &mut HashMap<_, usize>, kind| {
                let next = seen.len();
                *seen.entry((kind, e.result.as_str())).or_insert(next)
            };
            kinds.push(counts.then(|| number(&mut seen, kind)));
            let own = if passes { rules.of(e) } else { kind };
            let matters = counts && own != rules.other;
            exact.push(matters.then(|| number(&mut seen_exact, own)));
        }
        let demanded = kinds.iter().zip(&exact);
        let demanded = demanded.filter_map(|(kind, exact)| exact.and(*kind));
        let mut index = Self {
            demanded: demanded.collect(),
            ops,
            verdicts: HashMap::new(),
            groups,
            of,
            parts,
            people,
            decisions,
            evidence,
            kinds,
            exact,
            reports: HashMap::new(),
            now: HashMap::new(),
            authors: Vec::new(),
            standing: Vec::new(),
            votes: Votes::default(),
        };
        index.verdicts = index.decided(heard);
        let last = index.verdicts.iter();
        index.now = last
            .filter_map(|(op, all)| Some((*op, all.iter().max()?.chosen)))
            .collect();
        for (i, e) in heard.evidence.iter().enumerate() {
            for op in index.places(&e.for_ops).collect::<Vec<_>>() {
                if let Some(kind) = index.kinds[i] {
                    let by = index.reports.entry((op, kind)).or_default();
                    by.push(index.evidence[i]);
                }
            }
        }
        index.votes = Votes::of(heard, &index, |_| true);
        let mut known: HashMap<&str, usize> = HashMap::new();
        for op in &found.ops {
            let next = known.len();
            let author = *known.entry(&op.actor.id).or_insert(next);
            index.authors.push(author);
        }
        index.standing = vec![0; known.len()];
        for (op, n) in &index.votes.passed_any {
            index.standing[index.authors[*op]] += n;
        }
        for (op, n) in &index.votes.rejected {
            index.standing[index.authors[*op]] -= n;
        }
        for (op, n) in &heard.more {
            if let Some(op) = index.ops.get(op.as_str()) {
                index.standing[index.authors[*op]] += n;
            }
        }
        Ok(index)
    }

    /// See [`Index::verdicts`].
    fn decided(&self, heard: &Heard) -> HashMap<usize, Vec<Verdict>> {
        let mut times: Vec<&String> = heard.decisions.iter().map(|d| &d.created_at).collect();
        times.sort_by(|a, b| cmp_utf16(a, b));
        times.dedup();
        let mut verdicts: HashMap<usize, Vec<Verdict>> = HashMap::new();
        for (i, d) in heard.decisions.iter().enumerate() {
            let at = times.binary_search_by(|t| cmp_utf16(t, &d.created_at));
            for (chosen, ops) in [(true, &d.chosen_ops), (false, &d.rejected_ops)] {
                for op in self.places(ops).filter(|op| !self.of[*op].is_empty()) {
                    verdicts.entry(op).or_default().push(Verdict {
                        weight: heard.authority.get(i).copied().unwrap_or(0),
                        at: at.unwrap_or_default(),
                        chosen,
                        who: self.decisions[i],
                    });
                }
            }
        }
        verdicts
    }

    /// What the decisions about `op` come down to, of those that are `left`.
    fn verdict(&self, op: usize, left: impl Fn(&Verdict) -> bool) -> Option<bool> {
        let all = self.verdicts.get(&op).into_iter().flatten();
        all.filter(|v| left(v)).max().map(|v| v.chosen)
    }

    /// The places of `ops`, as far as they have one.
    fn places<'s>(&'s self, ops: &'s [String]) -> impl Iterator<Item = usize> + 's {
        ops.iter()
            .filter_map(|op| self.ops.get(op.as_str()).copied())
    }
}

/// What is said about operations.
#[derive(Clone, Default)]
struct Words {
    chosen: HashSet<usize>,
    rejected: HashSet<usize>,
    /// What was reported about them, by [`Index::kinds`].
    reported: HashSet<(usize, usize)>,
    /// About these, everything that was.
    reported_any: HashSet<usize>,
}

impl Words {
    /// What `who` says that has a say in what counts.
    fn of(who: usize, heard: &Heard, index: &Index) -> Self {
        let mut words = Self::default();
        let verdict = |op: usize| index.now.get(&op).copied();
        let decisions = heard.decisions.iter().zip(&index.decisions);
        for (d, _) in decisions.filter(|(_, by)| **by == who) {
            let chosen = index.places(&d.chosen_ops);
            words
                .chosen
                .extend(chosen.filter(|op| verdict(*op) == Some(true)));
            let rejected = index.places(&d.rejected_ops);
            words
                .rejected
                .extend(rejected.filter(|op| verdict(*op) == Some(false)));
        }
        for (i, e) in heard.evidence.iter().enumerate() {
            if index.evidence[i] == who
                && let Some(kind) = index.kinds[i]
            {
                let ops = index.places(&e.for_ops);
                let ops = ops.filter(|op| verdict(*op) != Some(false));
                words.reported.extend(ops.map(|op| (op, kind)));
            }
        }
        words
    }

    fn is_empty(&self) -> bool {
        let said = [&self.chosen, &self.rejected, &self.reported_any];
        self.reported.is_empty() && said.iter().all(|ops| ops.is_empty())
    }

    fn add(&mut self, other: &Words) {
        self.chosen.extend(&other.chosen);
        self.rejected.extend(&other.rejected);
        self.reported.extend(&other.reported);
        self.reported_any.extend(&other.reported_any);
    }

    /// Add what comes down to the same: that something contends with what is accepted and is
    /// rejected, or the other way round.
    fn add_alike(&mut self, index: &Index) {
        let up: HashSet<usize> = self.reported.iter().map(|(op, _)| *op).collect();
        let up: HashSet<usize> = up.union(&self.chosen).copied().collect();
        let rivals = |ops: &HashSet<usize>| -> HashSet<usize> {
            let groups: HashSet<usize> =
                ops.iter().flat_map(|op| &index.of[*op]).copied().collect();
            let all = groups.into_iter().flat_map(|g| &index.groups[g]).copied();
            all.filter(|op| !ops.contains(op)).collect()
        };
        let (below, above) = (rivals(&up), rivals(&self.rejected));
        self.reported_any.extend(self.chosen.iter().chain(&above));
        self.chosen.extend(up.iter().chain(&above));
        self.rejected.extend(below);
    }
}

/// What was taken out of a [`Heard`].
struct Taken {
    /// By the place of the decision: chosen, rejected.
    decisions: Vec<(usize, [Vec<String>; 2])>,
    evidence: Vec<(usize, Vec<String>)>,
    lifting: Lifting,
}

impl Taken {
    /// Take out what `who` says of `own`, or all of it, and what others do of `words`. Nothing is
    /// copied: it may be a lot.
    fn take(
        heard: &mut Heard,
        index: &Index,
        who: usize,
        own: Option<&Words>,
        words: &Words,
    ) -> Self {
        let mut taken = Self {
            decisions: Vec::new(),
            evidence: Vec::new(),
            lifting: Vec::new(),
        };
        // Of whoever it is by; `None` if everything goes.
        let of = |by: usize| if by == who { own } else { Some(words) };
        let place = |op: &String| index.ops.get(op.as_str()).copied();
        for (i, d) in heard.decisions.iter_mut().enumerate() {
            let words = of(index.decisions[i]);
            let is = |op: &String, those: fn(&Words) -> &HashSet<usize>| {
                words.is_none_or(|w| {
                    !those(w).is_empty() && place(op).is_some_and(|op| those(w).contains(&op))
                })
            };
            let out = [
                move_out(&mut d.chosen_ops, |op| is(op, |w| &w.chosen)),
                move_out(&mut d.rejected_ops, |op| is(op, |w| &w.rejected)),
            ];
            if out.iter().any(|ops| !ops.is_empty()) {
                taken.decisions.push((i, out));
            }
        }
        let reported = |i: usize, op: &String| {
            of(index.evidence[i]).is_none_or(|w| {
                if w.reported.is_empty() && w.reported_any.is_empty() {
                    return false;
                }
                place(op).is_some_and(|op| {
                    // One that counts for nothing but the standing of an author matters by whom it is.
                    let any = index.evidence[i] == who || index.kinds[i].is_some();
                    (any && w.reported_any.contains(&op))
                        || index.kinds[i].is_some_and(|kind| w.reported.contains(&(op, kind)))
                })
            })
        };
        for (i, e) in heard.evidence.iter_mut().enumerate() {
            let out = move_out(&mut e.for_ops, |op| reported(i, op));
            if !out.is_empty() {
                taken.evidence.push((i, out));
            }
        }
        heard.lifting.retain_mut(|(i, op)| {
            let out = reported(*i, op);
            if out {
                taken.lifting.push((*i, std::mem::take(op)));
            }
            !out
        });
        taken
    }

    /// Put it back. The order makes no difference.
    fn put_back(self, heard: &mut Heard) {
        for (i, [chosen, rejected]) in self.decisions {
            heard.decisions[i].chosen_ops.extend(chosen);
            heard.decisions[i].rejected_ops.extend(rejected);
        }
        for (i, ops) in self.evidence {
            heard.evidence[i].for_ops.extend(ops);
        }
        heard.lifting.extend(self.lifting);
    }
}

/// Move those of `ops` that are `out` out of it.
fn move_out(ops: &mut Vec<String>, out: impl Fn(&String) -> bool) -> Vec<String> {
    let mut moved = Vec::new();
    let mut i = 0;
    while i < ops.len() {
        match out(&ops[i]) {
            true => moved.push(ops.swap_remove(i)),
            false => i += 1,
        }
    }
    moved
}

/// All of what was heard that a reduction depends on.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
struct Effect {
    /// The operations that contend, with what the decisions about them come down to.
    verdicts: BTreeSet<(usize, bool)>,
    /// What was reported about operations, by [`Index::exact`], and whether that only
    /// [satisfies a rule](avcs_reducer::ReduceInput::lifting).
    reports: BTreeSet<(usize, usize, bool)>,
    standing: BTreeSet<(String, i64)>,
}

impl Effect {
    fn of(found: &Gathered, heard: &Heard, index: &Index) -> Self {
        let decided = index.decided(heard).into_iter();
        let verdicts = decided.filter_map(|(op, all)| Some((op, all.iter().max()?.chosen)));
        let mut reports = BTreeSet::new();
        for (i, e) in heard.evidence.iter().enumerate() {
            if let Some(kind) = index.exact[i] {
                reports.extend(index.places(&e.for_ops).map(|op| (op, kind, false)));
            }
        }
        for (i, op) in &heard.lifting {
            if let (Some(kind), Some(op)) = (index.exact[*i], index.ops.get(op.as_str())) {
                reports.insert((*op, kind, true));
            }
        }
        let standing = heard.standing(&found.ops).into_iter();
        Self {
            verdicts: verdicts.collect(),
            reports,
            standing: standing.filter(|(_, n)| *n != 0).collect(),
        }
    }

    /// About how many bytes it takes up in a table.
    fn footprint(&self) -> usize {
        let names = self.standing.iter().map(|(name, _)| name.len());
        let sizes = self.verdicts.len() * size_of::<(usize, bool)>()
            + self.reports.len() * size_of::<(usize, usize, bool)>()
            + self.standing.len() * size_of::<(String, i64)>();
        // The nodes of a set can be half empty.
        2 * (size_of::<Self>() + 64 + sizes) + names.sum::<usize>()
    }

    /// What is only in one of the two.
    fn difference(&self, other: &Self) -> Self {
        Self {
            verdicts: &self.verdicts ^ &other.verdicts,
            reports: &self.reports ^ &other.reports,
            standing: &self.standing ^ &other.standing,
        }
    }
}

/// Tells whether the tree is another one without some of what was heard.
struct Trials<'a> {
    found: &'a Gathered<'a>,
    index: &'a Index<'a>,
    tree: &'a str,
    whole: Effect,
    standing: HashMap<String, i64>,
    /// The answers so far, by what was different, as long as there is `room` for them.
    known: HashMap<Effect, bool>,
    room: usize,
}

/// How many bytes the answers of [`Trials`] take up at most, about.
const KNOWN_BYTES: usize = 16 << 20;

impl Trials<'_> {
    /// Whether it is without what `who` says of `own`, or all of it, and what others do of `words`.
    /// If `stands`, everybody's standing stays what it is.
    fn differs(
        &mut self,
        heard: &mut Heard,
        who: usize,
        own: Option<&Words>,
        words: &Words,
        stands: bool,
    ) -> Result<bool, RepoError> {
        self.found.records.store.go_on()?;
        let taken = Taken::take(heard, self.index, who, own, words);
        let mut effect = Effect::of(self.found, heard, self.index);
        if stands {
            effect.standing.clone_from(&self.whole.standing);
        }
        let effect = effect.difference(&self.whole);
        let differs = match self.known.get(&effect) {
            _ if effect == Effect::default() => Ok(false),
            Some(differs) => Ok(*differs),
            None => {
                let now = match stands {
                    true => self.found.reduce_with(heard, &self.standing),
                    false => self.found.reduce(heard),
                };
                now.map(|(now, _)| now.tree_hash != self.tree)
            }
        };
        taken.put_back(heard);
        let differs = differs?;
        let size = effect.footprint();
        if size <= self.room && self.known.insert(effect, differs).is_none() {
            self.room -= size;
        }
        Ok(differs)
    }
}

/// How many selections of what somebody said about operations that contend are looked at, at most.
/// Beyond that each word is looked at by itself.
const SELECTIONS: usize = 27;

/// How many selections of what one person said are looked at, and again without what others said
/// alike. Whoever said so much that there are more answers for the tree.
const TRIALS: usize = 200;

/// Some of what somebody said, to be left out.
struct Selection {
    words: Words,
    /// Whether everybody's standing is to stay what it is.
    stands: bool,
}

/// Selections of what `who` says that may make a difference by themselves, where the rest of it
/// speaks against that or for something else. If `alike`, others who say the same are left out as
/// well.
///
/// Different files depend on each other only by the standing of authors. So one selection is about
/// all of them at once, and those that change a standing are also looked at file by file. There may
/// be some missing if there are more than [`TRIALS`].
fn selections(who: usize, heard: &Heard, index: &Index, alike: bool) -> Vec<Selection> {
    let (mut decided, mut reported) = (BTreeSet::new(), BTreeSet::new());
    // What only matters for the standing of authors.
    let (mut rejections, mut passes) = (Words::default(), Words::default());
    for (d, _) in heard
        .decisions
        .iter()
        .zip(&index.decisions)
        .filter(|(_, by)| **by == who)
    {
        decided.extend(index.places(&d.chosen_ops));
        for op in index.places(&d.rejected_ops) {
            decided.insert(op);
            rejections.rejected.insert(op);
        }
    }
    for (i, e) in heard.evidence.iter().enumerate() {
        if index.evidence[i] == who {
            for op in index.places(&e.for_ops) {
                passes.reported_any.insert(op);
                reported.extend(index.kinds[i].map(|kind| (op, kind)));
            }
        }
    }

    // For each part that contends, what can be left out of it: one of each inner list, or nothing.
    let mut parts: BTreeMap<usize, Vec<Vec<Words>>> = BTreeMap::new();
    let mut choices = |op: usize, words: Vec<Words>| {
        if !words.is_empty() {
            parts.entry(index.parts[op]).or_default().push(words);
        }
    };
    for op in decided {
        let now = index.now.get(&op).copied();
        let Some(says) = now else {
            continue;
        };
        let own = |chosen: bool| {
            let all = index.verdicts[&op].iter();
            all.clone().any(|v| v.who == who && v.chosen == chosen)
        };
        if !own(says) {
            continue;
        }
        let without = |sides: &[bool]| {
            index.verdict(op, |v| {
                !sides.contains(&v.chosen) || (v.who != who && !alike)
            })
        };
        // First what speaks for it, and then also what speaks against it.
        let mut words = Vec::new();
        let mut last = now;
        for sides in [&[says][..], &[says, !says]] {
            let then = without(sides);
            if then != last && sides.iter().all(|side| own(*side)) {
                let mut one = Words::default();
                for side in sides {
                    match side {
                        true => one.chosen.insert(op),
                        false => one.rejected.insert(op),
                    };
                }
                words.push(one);
                last = then;
            }
        }
        if !words.is_empty() {
            rejections.rejected.remove(&op);
        }
        choices(op, words);
    }
    let own;
    let votes = match alike {
        true => &index.votes,
        false => {
            own = Votes::of(heard, index, |by| by == who);
            &own
        }
    };
    for (op, kind) in reported {
        // The others count for nothing but a standing, which `passes` are about.
        if !index.demanded.contains(&kind) {
            continue;
        }
        let others = index.reports[&(op, kind)].iter().any(|by| *by != who);
        if !index.of[op].is_empty() && (alike || !others) {
            let one = Words {
                reported: HashSet::from([(op, kind)]),
                ..Words::default()
            };
            choices(op, vec![one]);
        }
    }

    let mut selected: Vec<Words> = Vec::new();
    // Those that change nobody's standing, and each of the others.
    let (mut standing, mut single): (Vec<Words>, Vec<Words>) = (Vec::new(), Vec::new());
    // Others who said something else that adds to the same standing did not say the same.
    if !alike {
        let mut files: BTreeMap<usize, [Words; 2]> = BTreeMap::new();
        for op in &rejections.rejected {
            let [rejected, _] = files.entry(index.parts[*op]).or_default();
            rejected.rejected.insert(*op);
        }
        for op in &passes.reported_any {
            let [_, passed] = files.entry(index.parts[*op]).or_default();
            passed.reported_any.insert(*op);
        }
        if files.len() > 1 {
            for [rejected, passed] in files.into_values() {
                let mut both = Words::default();
                if !rejected.is_empty() && !passed.is_empty() {
                    both.add(&rejected);
                    both.add(&passed);
                }
                let all = [rejected, passed, both].into_iter();
                single.extend(all.filter(|words| !votes.keep_standing(index, words)));
                if single.len() > TRIALS {
                    break;
                }
            }
        }
        let mut both = rejections.clone();
        both.add(&passes);
        selected.extend([rejections, passes, both]);
    }
    let one_file = parts.len() == 1;
    // The first of these are not about one file alone.
    let mixed = selected.len();
    for choices in parts.into_values() {
        let count = choices
            .iter()
            .try_fold(1_usize, |n, c| n.checked_mul(c.len() + 1))
            .filter(|n| *n <= SELECTIONS);
        let mut of_part: Vec<Words> = Vec::new();
        match count {
            Some(count) => {
                for n in 1..count {
                    let (mut n, mut words) = (n, Words::default());
                    for c in &choices {
                        if let Some(one) = (n % (c.len() + 1)).checked_sub(1) {
                            words.add(&c[one]);
                        }
                        n /= c.len() + 1;
                    }
                    of_part.push(words);
                }
            }
            None => of_part.extend(choices.into_iter().flatten().take(TRIALS + 1)),
        }
        for (i, words) in of_part.into_iter().enumerate() {
            match selected.get_mut(i) {
                Some(all) => all.add(&words),
                None => selected.push(words.clone()),
            }
            if one_file && i >= mixed {
                continue;
            }
            if votes.keep_standing(index, &words) {
                match standing.get_mut(i) {
                    Some(all) => all.add(&words),
                    None => {
                        standing.resize_with(i, Words::default);
                        standing.push(words);
                    }
                }
            } else if single.len() <= TRIALS {
                single.push(words);
            }
        }
    }
    let selection = |stands| move |words| Selection { words, stands };
    let all = selected.into_iter().map(selection(false));
    let all = all.chain(standing.into_iter().map(selection(true)));
    all.chain(single.into_iter().map(selection(false)))
        .filter(|s| !s.words.is_empty())
        .collect()
}

/// Whose word matters for `tree`, which `found` gives by what was `heard`: those who decided about
/// its operations, and those who only reported something about them.
///
/// That is everybody without whom the tree would be another one. If others say the same as somebody
/// about an operation, or something else that comes down to it, neither would be missed. So the tree
/// is also looked at without both: each of them answers for it. The same goes for somebody who said
/// different things: they are also looked at without only a part of it, unless that is too much, see
/// [`TRIALS`].
fn answerable(
    found: &Gathered,
    heard: &mut Heard,
    tree: &str,
) -> Result<[BTreeSet<String>; 2], RepoError> {
    answerable_within(found, heard, tree, KNOWN_BYTES)
}

/// [`answerable`], where the answers that are kept take up at most `room` bytes.
fn answerable_within(
    found: &Gathered,
    heard: &mut Heard,
    tree: &str,
    room: usize,
) -> Result<[BTreeSet<String>; 2], RepoError> {
    let index = Index::new(found, heard)?;
    let mut trials = Trials {
        found,
        index: &index,
        tree,
        whole: Effect::of(found, heard, &index),
        standing: heard.standing(&found.ops),
        known: HashMap::new(),
        room,
    };
    let mut matter = [BTreeSet::new(), BTreeSet::new()];
    for (who, names) in index.people.iter().enumerate() {
        let said = Words::of(who, heard, &index);
        let decisions = heard.decisions.iter().zip(&index.decisions);
        let mut decisions = decisions.filter(|(_, by)| **by == who);
        // A rejection also lowers the standing of an author.
        let lowers = decisions.any(|(d, _)| index.places(&d.rejected_ops).next().is_some());
        let decides = lowers || !said.chosen.is_empty();
        let evidence = heard.evidence.iter().zip(&index.evidence);
        let mut evidence = evidence.filter(|(_, by)| **by == who);
        if !decides && evidence.all(|(e, _)| e.for_ops.is_empty()) {
            continue;
        }
        if matters(&mut trials, heard, who, &said)? {
            matter[usize::from(!decides)].extend(names.iter().cloned());
        }
    }
    Ok(matter)
}

/// Whether the tree would be another one without what `who` says, or a part of it. `said` is what
/// speaks for the tree as it is.
fn matters(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    said: &Words,
) -> Result<bool, RepoError> {
    let nothing = Words::default();
    let mut alike = said.clone();
    alike.add_alike(trials.index);
    // First only without them, then without the same words of others, then without all that comes
    // down to the same.
    for own in [None, Some(said)] {
        for others in [&nothing, said, &alike] {
            if trials.differs(heard, who, own, others, false)? {
                return Ok(true);
            }
        }
    }
    let selections = [false, true].map(|alike| selections(who, heard, trials.index, alike));
    if selections.iter().any(|all| all.len() > TRIALS) {
        return Ok(true);
    }
    for (alike, selections) in [false, true].into_iter().zip(selections) {
        for Selection { words, stands } in selections {
            let others = if alike { &words } else { &nothing };
            if trials.differs(heard, who, Some(&words), others, stands)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// What `results` and `lifting`, as [`by_others`] returns them, still say about `ops`: about those
/// that no decision names. Also how often operations passed besides. Nothing if for each there is
/// another one that counts for the same and their authors stand as they did, for then nothing depends
/// on these.
#[allow(clippy::type_complexity)]
fn not_replaced(
    ops: &[Operation],
    heard: &mut Heard,
    kinds: &Kinds,
    (mut results, times): (Vec<Evidence>, Vec<HashMap<String, i64>>),
    mut lifting: Lifting,
) -> Option<(Vec<Evidence>, Lifting, HashMap<String, i64>)> {
    let decided: HashSet<&String> = heard.decisions.iter().flat_map(named_in).collect();
    lifting.retain(|(_, op)| !decided.contains(op));
    let mut more: HashMap<String, i64> = HashMap::new();
    for (said, times) in results.iter_mut().zip(times) {
        said.for_ops.retain(|op| !decided.contains(op));
        if said.result == EvidenceResult::Pass && said.produced_by.kind != ActorKind::AiAgent {
            for op in said.for_ops.iter().filter(|op| times[*op] > 1) {
                *more.entry(op.clone()).or_default() += times[op] - 1;
            }
        }
    }
    let counted = |e: &Evidence| (kinds.of(e).to_owned(), e.result.to_string());
    let again: HashSet<((String, String), &String)> = heard
        .evidence
        .iter()
        .flat_map(|e| e.for_ops.iter().map(move |op| (counted(e), op)))
        .collect();
    // These have what stands for their kind already.
    let kind = |e: &Evidence| (e.kind.to_string(), e.result.to_string());
    let named = results
        .iter()
        .flat_map(|e| e.for_ops.iter().map(move |op| (kind(e), op)));
    let lifted = lifting.iter().map(|(i, op)| (kind(&results[*i]), op));
    let mut counting = named
        .chain(lifted)
        .filter(|((kind, _), _)| *kind != kinds.other);
    if counting.all(|said| again.contains(&said)) {
        let standing = heard.standing(ops);
        let n = heard.evidence.len();
        heard.evidence.extend(results.iter().cloned());
        std::mem::swap(&mut heard.more, &mut more);
        let before = heard.standing(ops);
        std::mem::swap(&mut heard.more, &mut more);
        heard.evidence.truncate(n);
        if before == standing {
            return None;
        }
    }
    Some((results, lifting, more))
}

/// The operations that a decision is about.
pub(crate) fn named_in(d: &Decision) -> impl Iterator<Item = &String> {
    d.chosen_ops.iter().chain(&d.rejected_ops)
}

#[cfg(test)]
mod tests {
    use avcs_reducer::Limit;
    use serde_json::json;

    use super::*;
    use crate::finalize::common::Repo;
    use crate::read::OTHER_MAX;
    use crate::{Finalize, Verdict, finalize, finalize_message, fold_view, fold_view_until};

    #[test]
    fn what_a_revoked_key_passed_again_and_again_takes_up_no_more() {
        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let ops = ["a", "b"].map(|path| r.risky(path, "ai:a", Some(&ai)));
        let long = "x".repeat(20_000);
        let pass = |n: usize, kind: &str| {
            let mut about = ops.to_vec();
            about.extend((0..200).map(|i| format!("operation_{i}")));
            // Every other one is only about one of them, and some are about something else.
            let about = &about[[0, 1, 2, 1][n % 4]..];
            r.put(
                json!({ "type": "evidence", "forOps": about, "kind": kind,
                    "result": "pass", "producedBy": { "kind": "ci_bot", "id": "ci:x" },
                    "detail": long, "more": [long, n], "createdAt": "t" }),
                Some(&ci),
            );
        };
        for n in 0..40 {
            pass(n, "unit_test");
        }
        let head: HashSet<String> = ops.iter().cloned().collect();
        let read = |max| {
            let trust = Trust::load(&r.store).unwrap();
            let policy = active_policy(&r.store).unwrap();
            let mut records = Records::new(Source::new(&r.store), &trust, "main");
            records.held.max = max;
            let said = revoked_results(&mut records, &head, &Kinds::new(&policy));
            said.map(|p| (p.results, p.times, records.held.sum()))
        };
        assert!(read(0).unwrap().0.is_empty());
        r.revoke("ci:x", "proposer", &ci);
        let (passes, times, held) = read(100_000).unwrap();
        assert_eq!(passes.len(), 1);
        let mut both = ops.to_vec();
        both.sort();
        assert!(passes[0].for_ops == both && passes[0].detail.is_none());
        assert_eq!((times[0][&ops[0]], times[0][&ops[1]]), (10, 30));
        assert!(held < 2_000, "{held}");
        assert!(read(held).is_ok());
        let err = read(held - 1).err().unwrap();
        assert_eq!(err.limit(), Some(Limit::ObjectBytes));

        // Nor does it matter how many kinds there are: they count as another test, or as nothing.
        for n in 0..40 {
            let end = if n % 2 == 0 { "test" } else { "" };
            pass(n, &format!("{n}{long}{end}"));
        }
        let (passes, _, held) = read(100_000).unwrap();
        assert_eq!(passes.len(), 3);
        assert!(held < 6_000, "{held}");
    }

    #[test]
    fn kinds_of_evidence_that_stand_for_others_are_none_that_a_rule_demands() {
        let mut policy = avcs_reducer::policy::default_policy("");
        let rule = policy.rules[0].clone();
        for kind in ["test", "_test", "other"] {
            let mut rule = rule.clone();
            rule.effect = PolicyEffect::RequireEvidence {
                evidence: kind.into(),
                result: EvidenceResult::Pass,
            };
            policy.rules.push(rule);
        }
        let kinds = Kinds::new(&policy);
        let of = |kind: &str| {
            let e = json!({ "forOps": [], "result": "pass", "kind": kind, "createdAt": "t",
                "producedBy": { "kind": "ci_bot", "id": "c" } });
            kinds.of(&serde_json::from_value(e).unwrap()).to_owned()
        };
        for asked in ["unit_test", "test", "_test", "other"] {
            assert_eq!(of(asked), asked);
        }
        assert_eq!(
            (of("e2e_test"), of("lint")),
            ("__test".into(), "_other".into())
        );
    }

    /// How often a member passed something counts for the standing of its author, also if the same
    /// was said again.
    #[test]
    fn passes_that_are_kept_once_count_as_often_as_they_were_said() {
        for times in [1, 2, 3] {
            let r = Repo::new();
            let (a, b) = (r.member("ai:a", "proposer"), r.member("ai:b", "proposer"));
            let ci = r.member("ci:x", "proposer");
            let done = r.write("done", "ai:a", Some(&a), json!({}));
            let base = r.blob("base\n");
            let edits: Vec<String> = [("ai:a", &a, "a\n"), ("ai:b", &b, "b\n")]
                .map(|(by, key, text)| {
                    r.put(
                        json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
                            "actor": { "kind": "ai_agent", "id": by },
                            "target": { "entityKind": "file", "entityId": "f" },
                            "body": { "kind": "edit_file", "path": "f", "baseBlobOid": base,
                                "blobOid": r.blob(text) },
                            "causalDeps": [], "declaredPurpose": "p", "lamport": 1,
                            "createdAt": "t" }),
                        Some(key),
                    )
                })
                .into();
            let other = r.write("other", "ai:b", Some(&b), json!({}));
            let lint = |op: &str, by: &str, key, n: usize| {
                r.put(
                    json!({ "type": "evidence", "forOps": [op], "kind": "lint", "result": "pass",
                        "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": n.to_string() }),
                    Some(key),
                );
            };
            let stays = r.member("ci:y", "proposer");
            for n in 0..2 {
                lint(&other, "ci:y", &stays, n);
            }
            let head = [&done, &other, &edits[0], &edits[1]].map(String::as_str);
            for n in 0..times {
                lint(&done, "ci:x", &ci, n);
            }
            let before = r.tree_hash();
            r.protect(&head);
            r.revoke("ci:x", "proposer", &ci);
            let fold = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
            let changed = fold.reduction.tree_hash != before;
            assert_eq!(fold.weakened.count > 0, changed, "{times}");
            // Three passes stand against two.
            if times == 3 {
                assert!(changed);
            }
        }
    }

    /// Compared with the tree that there is without somebody's words, in many small histories.
    #[test]
    fn whoever_would_be_missed_answers_for_it() {
        // Only a few selections of what somebody said are looked at, so it is not quite all.
        let [missed, together, partly, part_missed] = compare(2, 2_000, 6, 7);
        assert!(missed > 500 && together > 50, "{missed} {together}");
        assert!(partly > 50 && part_missed < 5, "{partly} {part_missed}");
        // Several files at once.
        let [_, _, partly, part_missed] = compare(3, 400, 14, 1);
        assert!(partly > 30 && part_missed < 2, "{partly} {part_missed}");
    }

    /// How often somebody would be missed, two would only together, somebody would for a part of
    /// what they said, and was not told in that case.
    fn compare(files: usize, rounds: usize, words: usize, seed: u32) -> [usize; 4] {
        let mut state = seed;
        let mut below = |n: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % n
        };
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let names = ["human:p", "human:q", "human:r"];
        let blob = |n: usize| format!("blob_{n}");
        let texts = (0..9).map(|n| (blob(n), format!("{n}\ntwo\n").into_bytes()));
        let blobs: HashMap<String, Vec<u8>> = texts.collect();
        let (mut missed, mut only_together) = (0, 0);
        let (mut contradicted, mut part_missed) = (0, 0);
        for round in 0..rounds {
            let mut ops: Vec<Operation> = Vec::new();
            for n in 0..files + below(2 * files) {
                let path = below(files).to_string();
                let before = ops.iter().filter_map(|op| op.oid.clone());
                let deps: Vec<String> = before.filter(|_| below(4) == 0).collect();
                let body = match below(3) {
                    0 => json!({ "kind": "edit_file", "path": path, "baseBlobOid": blob(8),
                        "blobOid": blob(n) }),
                    1 => json!({ "kind": "rename_file", "fromPath": path,
                        "path": below(files + 1).to_string() }),
                    _ => json!({ "kind": "put_file", "path": path, "blobOid": blob(n) }),
                };
                let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": format!("ai:{}", below(2)) },
                    "target": { "entityKind": "file", "entityId": path }, "body": body,
                    "causalDeps": deps, "declaredPurpose": "p", "lamport": n, "createdAt": "t",
                    "effects": { "changesBehavior": below(3) == 0 } });
                let mut op: Operation = serde_json::from_value(op).unwrap();
                op.oid = Some(format!("operation_{n}"));
                ops.push(op);
            }
            let (mut evidence, mut decisions) = (Vec::new(), Vec::new());
            for _ in 0..1 + below(words) {
                let by = json!({ "kind": "human", "id": names[below(3)] });
                let some = ops.iter().filter_map(|op| op.oid.clone());
                let some: Vec<String> = some.filter(|_| below(2) == 0).collect();
                let at = below(3).to_string();
                let kind = ["unit_test", "e2e_test", "lint"][below(3)];
                let said = below(3);
                if said == 0 {
                    let e = json!({ "forOps": some, "result": "pass", "kind": kind,
                        "producedBy": by, "createdAt": at });
                    evidence.push(serde_json::from_value::<Evidence>(e).unwrap());
                } else {
                    let mut two = [json!([]), json!([])];
                    two[said - 1] = json!(some);
                    let [chosen, rejected] = two;
                    let d = json!({ "conflictId": "c", "chosenOps": chosen,
                        "rejectedOps": rejected, "decidedBy": by, "reason": "r", "createdAt": at });
                    decisions.push(serde_json::from_value::<Decision>(d).unwrap());
                }
            }
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, blobs.clone());
            let mut heard = Heard::of(evidence, decisions);
            let tree = |heard: &Heard| found.reduce(heard).unwrap().0;
            let now = tree(&heard);
            let differs = |gone: &[&str]| {
                let evidence = heard.evidence.iter();
                let evidence = evidence.filter(|e| !gone.contains(&e.produced_by.id.as_str()));
                let decisions = heard.decisions.iter();
                let decisions = decisions.filter(|d| !gone.contains(&d.decided_by.id.as_str()));
                let rest = Heard::of(evidence.cloned().collect(), decisions.cloned().collect());
                tree(&rest).tree_hash != now.tree_hash
            };
            // Whether it is another one without some of what somebody said, whatever it is.
            let partly = names.map(|name| {
                let mine = |by: &str, n: usize, left: u32| by != name || left & (1 << n) != 0;
                let (es, ds) = (&heard.evidence, &heard.decisions);
                let own = es.iter().filter(|e| e.produced_by.id == name).count()
                    + ds.iter().filter(|d| d.decided_by.id == name).count();
                (0..(1_u32 << own) - 1).any(|left| {
                    let mut n = 0;
                    let mut stays = |by: &str| {
                        let stays = mine(by, n, left);
                        n += usize::from(by == name);
                        stays
                    };
                    let evidence = es.iter().filter(|e| stays(&e.produced_by.id));
                    let evidence = evidence.cloned().collect();
                    let decisions = ds.iter().filter(|d| stays(&d.decided_by.id));
                    let rest = Heard::of(evidence, decisions.cloned().collect());
                    tree(&rest).tree_hash != now.tree_hash
                })
            });
            let alone = names.map(|name| differs(&[name]));
            let pairs = [[0, 1], [0, 2], [1, 2]].map(|p| (p, differs(&p.map(|i| names[i]))));
            let [decided, passed] = answerable(&found, &mut heard, &now.tree_hash).unwrap();
            let nothing_known = answerable_within(&found, &mut heard, &now.tree_hash, 0).unwrap();
            assert_eq!(nothing_known, [decided.clone(), passed.clone()], "{round}");
            let answers = names.map(|n| decided.contains(n) || passed.contains(n));
            for i in 0..3 {
                assert!(answers[i] || !alone[i], "{round}: {}", names[i]);
                missed += usize::from(alone[i]);
                part_missed += usize::from(partly[i] && !answers[i]);
                contradicted += usize::from(partly[i] && !alone[i]);
            }
            for ([a, b], both) in pairs {
                // Of two who can stand in for each other.
                if both && !alone[a] && !alone[b] {
                    only_together += usize::from(answers[a] || answers[b]);
                }
            }
            // What was heard is as it was.
            assert_eq!(tree(&heard), now);
        }
        [missed, only_together, contradicted, part_missed]
    }

    /// What somebody chose counts also if the rest of what they said, about another file, would hide
    /// that by the standing of the authors.
    #[test]
    fn whoever_chose_answers_for_it_whatever_else_they_said() {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let written = [
            ("x", "f", "ai:a", false),
            ("y", "f", "ai:b", false),
            // These lack a test, so they are not accepted either way.
            ("a", "g", "ai:a", true),
            ("b", "h", "ai:b", true),
        ];
        let ops = written.map(|(oid, path, by, risky)| {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": format!("blob_{oid}") },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": { "changesBehavior": risky } });
            let mut op: Operation = serde_json::from_value(op).unwrap();
            op.oid = Some(oid.into());
            op
        });
        let blobs = written.map(|(oid, ..)| (format!("blob_{oid}"), oid.as_bytes().to_vec()));
        let decision = |by: &str, chosen: &[&str], rejected: &[&str]| -> Decision {
            let d = json!({ "conflictId": "c", "chosenOps": chosen, "rejectedOps": rejected,
                "decidedBy": { "kind": "human", "id": by }, "reason": "r", "createdAt": "t" });
            serde_json::from_value(d).unwrap()
        };
        let rejects_b = decision("human:p", &[], &["b"]);
        let rejects_a = decision("human:q", &[], &["a"]);
        let chooses = decision("human:p", &["y"], &[]);
        let records = Records::new(Source::new(&r.store), &trust, "main");
        let found = Gathered::of(records, ops.to_vec(), blobs.into());
        let tree = |decisions: Vec<Decision>| {
            let heard = Heard::of(Vec::new(), decisions);
            found.reduce(&heard).unwrap().0.tree_hash
        };
        let whole = vec![
            rejects_b.clone(),
            rejects_b.clone(),
            rejects_a.clone(),
            chooses,
        ];
        let now = tree(whole.clone());
        // Without all of it nothing changes, but without the choice.
        assert_eq!(tree(vec![rejects_a.clone()]), now);
        assert_ne!(tree(vec![rejects_b.clone(), rejects_b, rejects_a]), now);
        let mut heard = Heard::of(Vec::new(), whole);
        let [decided, _] = answerable(&found, &mut heard, &now).unwrap();
        assert!(decided.contains("human:p"), "{decided:?}");
    }

    /// `ops` operations, each of its own author and about a file of its own, that one member passed.
    /// Another one rejected them, so that each pass matters for the standing of an author.
    fn passed_once(ops: usize) -> (Vec<Operation>, Heard) {
        let oid = |n: usize| format!("operation_{n}");
        let written = (0..ops).map(|n| {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": format!("ai:{n}") },
                "target": { "entityKind": "file", "entityId": n.to_string() },
                "body": { "kind": "note" }, "causalDeps": [], "declaredPurpose": "p",
                "lamport": n, "createdAt": "t" });
            let mut op: Operation = serde_json::from_value(op).unwrap();
            op.oid = Some(oid(n));
            op
        });
        let evidence = (0..ops).map(|n| {
            let e = json!({ "forOps": [oid(n)], "result": "pass", "kind": "lint",
                "producedBy": { "kind": "human", "id": "human:p" }, "createdAt": "t" });
            serde_json::from_value(e).unwrap()
        });
        let decisions = (0..ops).map(|n| {
            let d = json!({ "conflictId": "c", "chosenOps": [], "rejectedOps": [oid(n)],
                "decidedBy": { "kind": "human", "id": "human:q" }, "reason": "r",
                "createdAt": "t" });
            serde_json::from_value(d).unwrap()
        });
        (
            written.collect(),
            Heard::of(evidence.collect(), decisions.collect()),
        )
    }

    #[test]
    fn whoever_said_too_much_to_look_at_answers_for_it() {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        for (ops, expected) in [(TRIALS / 2, false), (TRIALS + 1, true)] {
            let (ops, mut heard) = passed_once(ops);
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, HashMap::new());
            let tree = found.reduce(&heard).unwrap().0.tree_hash;
            let [decided, passed] = answerable(&found, &mut heard, &tree).unwrap();
            assert_eq!(passed.contains("human:p"), expected);
            assert_eq!(decided.contains("human:q"), expected);

            // What is known about the tree does not take up more than there is room for.
            let index = Index::new(&found, &heard).unwrap();
            let mut trials = Trials {
                found: &found,
                index: &index,
                tree: &tree,
                whole: Effect::of(&found, &heard, &index),
                standing: heard.standing(&found.ops),
                known: HashMap::new(),
                room: 2_000,
            };
            let who = index.evidence[0];
            let all = selections(who, &heard, &index, false);
            let count = all.len();
            for own in all {
                let own = Some(&own.words);
                let nothing = Words::default();
                trials
                    .differs(&mut heard, who, own, &nothing, false)
                    .unwrap();
            }
            let size: usize = trials.known.keys().map(Effect::footprint).sum();
            assert!(size > 0 && size <= 2_000, "{size}");
            assert_eq!(trials.room, 2_000 - size);
            assert!(trials.known.len() < count, "{count}");
        }
    }

    #[test]
    fn whose_it_is_does_not_depend_on_what_is_packed() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let op = r.risky("a", "ai:a", Some(&ai));
        r.protect(&[&op]);
        let gone: Vec<_> = (0..4)
            .map(|n| {
                let by = format!("ci:{n}");
                let key = r.member(&by, "proposer");
                (by, key)
            })
            .collect();
        for n in 0..12 {
            // Some are packed and some are not.
            if n == 6 {
                r.store.pack().unwrap();
            }
            let kind = ["unit_test", "e2e_test", "lint"][n % 3];
            for (by, key) in &gone {
                r.put(
                    json!({ "type": "evidence", "forOps": [op, format!("{by}{n}")],
                        "result": "pass", "kind": kind,
                        "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": "t" }),
                    Some(key),
                );
            }
        }
        for (by, key) in &gone {
            r.revoke(by, "proposer", key);
        }
        let told = || {
            let trust = Trust::load(&r.store).unwrap();
            let policy = active_policy(&r.store).unwrap();
            let head = HashSet::from([op.clone()]);
            let within = |max| {
                let mut records = Records::new(Source::new(&r.store), &trust, "main");
                records.held.max = max;
                match revoked_results(&mut records, &head, &Kinds::new(&policy)) {
                    Err(RepoError::TooMuch { shares, .. }) => Some(shares),
                    said => said.map(|_| None).unwrap(),
                }
            };
            (0..16).map(|n| within(n * 500)).collect::<Vec<_>>()
        };
        let before = told();
        assert!(before.iter().flatten().count() > 5);
        r.store.pack().unwrap();
        assert_eq!(told(), before);
    }

    #[test]
    fn what_is_too_much_to_look_at_is_told() {
        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let (gone, m) = (
            r.member("ci:g", "proposer"),
            r.member("human:m", "maintainer"),
        );
        let op = r.risky("a", "ai:a", Some(&ai));
        r.protect(&[&op]);
        let pass = |by: &str, key, n: usize| {
            r.put(
                json!({ "type": "evidence", "forOps": [op], "result": "pass",
                    "kind": format!("{n}{}", "x".repeat(10_000)), "createdAt": "t",
                    "producedBy": { "kind": "ci_bot", "id": by } }),
                Some(key),
            );
        };
        r.passes(&op, "ci:g", Some(&gone));
        for n in 0..10 {
            pass("ci:x", &ci, n);
            pass("ci:g", &gone, n);
        }
        r.revoke("ci:g", "proposer", &gone);
        let options = FoldOptions::default();
        let fold = |max| {
            OTHER_MAX.set(Some((Limit::ObjectBytes, max)));
            let fold = fold_view(&r.store, "main", &options);
            OTHER_MAX.set(None);
            fold
        };
        let whole = fold(1 << 20).unwrap();
        assert_eq!((whole.weakened.count, &whole.unchecked), (1, &None));
        // Enough for all but the passes of the revoked key.
        let (mut less, mut least) = (0, 1 << 20);
        while less + 1 < least {
            let max = (less + least) / 2;
            match fold(max) {
                Ok(_) => least = max,
                Err(e) => {
                    assert_eq!(e.limit(), Some(Limit::ObjectBytes));
                    less = max;
                }
            }
        }
        let part = fold(least).unwrap();
        assert_eq!(part.reduction, whole.reduction);
        assert!(part.weakened.is_empty());
        let shares = part.unchecked.unwrap();
        let of_gone = shares.iter().find(|s| s.actor == "ci:g").unwrap();
        assert!(of_gone.revoked && of_gone.bytes > 0, "{shares:?}");
        assert_eq!(of_gone.public_key, gone.public_key);

        // Nothing becomes the head then, and the error tells whose it is.
        let checkpoint = r.checkpoint(&[&op], &whole.reduction.tree_hash);
        let parent = r.store.get_ref("head:main").unwrap();
        let message = finalize_message("main", &checkpoint, parent.as_deref());
        let signature = avcs_core::identity::sign_message(&m.private_key, &message).unwrap();
        let request = Finalize {
            view: "main",
            checkpoint: &checkpoint,
            parent: parent.as_deref(),
            by: "human:m",
            signature: Some(&signature),
        };
        OTHER_MAX.set(Some((Limit::ObjectBytes, least)));
        let verdict = finalize(&r.store, &request);
        OTHER_MAX.set(None);
        let Err(RepoError::TooMuch { shares, .. }) = verdict else {
            panic!("{verdict:?}")
        };
        assert!(shares.iter().any(|s| s.actor == "ci:g" && s.revoked));

        // Being told to stop is something else.
        let asked = std::cell::Cell::new(0);
        let until = |times: usize| {
            asked.set(0);
            let stop = || asked.replace(asked.get() + 1) >= times;
            fold_view_until(&r.store, "main", &options, &stop)
        };
        until(usize::MAX).unwrap();
        for times in 0..asked.get() {
            assert!(until(times).unwrap_err().is_stopped(), "{times}");
        }

        // With somebody else's word for it, nothing depends on them any more, however many there are.
        for _ in 0..200 {
            r.passes(&op, "ci:g", Some(&gone));
        }
        for n in 0..200 {
            pass("ci:g", &gone, n);
        }
        assert_eq!(fold(1 << 20).unwrap().weakened.count, 1);
        r.passes(&op, "ci:x", Some(&ci));
        let checkpoint = r.checkpoint(&[&op], &r.tree_hash());
        let message = finalize_message("main", &checkpoint, parent.as_deref());
        let signature = avcs_core::identity::sign_message(&m.private_key, &message).unwrap();
        let request = Finalize {
            checkpoint: &checkpoint,
            signature: Some(&signature),
            ..request
        };
        OTHER_MAX.set(Some((Limit::ObjectBytes, 1 << 20)));
        let verdict = finalize(&r.store, &request);
        OTHER_MAX.set(None);
        assert_eq!(verdict.unwrap(), Verdict::Finalized);
    }
}
