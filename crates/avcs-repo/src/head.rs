//! What has changed about a protected head since it was finalized.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use avcs_objects::{
    ActorKind, Decision, Evidence, EvidenceResult, Operation, OperationKind, OperationStatus,
    Policy, PolicyEffect, RoleName,
};
use avcs_reducer::policy::RELIABILITY_CAP;
use avcs_reducer::{FileConflict, Reduction, cmp_utf16, contenders, keys_of};

use crate::read::{Source, active_policy, if_present, read, typed};
use crate::trust::Records;
use crate::view::{
    FILTER, FoldOptions, Gathered, Heard, Lifting, Scope, by_others, cut, gather, hear,
};
use crate::{Listed, RepoError, Trust};

mod orders;

/// What there is to say about a protected head.
#[derive(Default)]
pub(crate) struct Review {
    /// Whether its operations no longer give the tree it was finalized with.
    pub differs: bool,
    /// See [`Fold::weakened`](crate::Fold::weakened).
    pub weakened: Listed<String>,
    /// If its operations no longer give the tree it was finalized with, everybody who may have
    /// brought that about: whose decisions matter for the tree they give now, see [`answerable`], and
    /// who promoted those that count only because the promoter passed them.
    pub changed_by: BTreeSet<String>,
    /// The same for those who only reported that some of them pass.
    pub passed_by: BTreeSet<String>,
    /// Those of [`Asked`] for whom that was too much to find out, and whether they decided anything.
    /// They may have brought it about.
    pub unknown: BTreeMap<String, bool>,
}

/// About whom to find out whether they brought about that a head gives another tree. It takes long,
/// so there is no more of it than somebody needs.
#[derive(Clone, Copy)]
pub(crate) struct Asked<'a> {
    /// These come first.
    pub first: &'a BTreeSet<String>,
    /// Whether also about everybody else who decided anything.
    pub others: bool,
    /// Not about these: they are known to answer for something already.
    pub known: &'a BTreeSet<String>,
}

/// How much work is left to find out who answers for something, see [`WORK`]. All that is asked for
/// one judgment shares it.
pub(crate) struct Work(u64);

impl Work {
    pub fn new() -> Self {
        #[cfg(not(test))]
        let work = WORK;
        #[cfg(test)]
        let work = OTHER_WORK.get().unwrap_or(WORK);
        Self(work)
    }

    /// Set half of it apart. So whoever is asked about next is looked at although others said a lot
    /// that matters for this.
    pub fn half(&mut self) -> Self {
        let half = self.0 / 2;
        self.0 -= half;
        Self(half)
    }

    /// Set all of it apart.
    pub fn all(&mut self) -> Self {
        Self(std::mem::take(&mut self.0))
    }

    /// Take back what is left of a part.
    pub fn give_back(&mut self, part: Self) {
        self.0 += part.0;
    }
}

/// Operations of a protected head that leave its files, and the paths they are about.
#[derive(PartialEq, Eq)]
pub(crate) struct Left<'a> {
    pub ops: &'a HashSet<String>,
    pub files: &'a HashSet<String>,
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
    tree: Option<(&str, Asked, &mut Work)>,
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
        losses: None,
        filter: FILTER,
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
    if tree.is_none() && extra.is_none() {
        return Ok(review);
    }
    let (mut now, overlaps) = found.reduce(&heard)?;
    // Only the oids are compared, and more is reduced below.
    now.synth_blobs.clear();
    match tree {
        Some((tree, _, _)) if tree == now.tree_hash => review.changed_by.clear(),
        Some((_, asked, work)) => {
            review.differs = true;
            let seen = Seen::tree(&now);
            let found = answerable(&found, &mut heard, (&now, &overlaps), seen, asked, work)?;
            review.changed_by.extend(found.decided);
            review.passed_by = found.passed;
            review.unknown = found.unknown;
        }
        None => {}
    }
    // Not needed below either, where more is reduced.
    drop(overlaps);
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

/// Whose word matters for that `left` leaves the files of the view, reduced as `scope` says, or for what
/// these files hold instead.
pub(crate) fn leaving_by(
    store: Source,
    trust: &Trust,
    view: &str,
    scope: Scope,
    left: &Left,
    asked: Asked,
    work: &mut Work,
) -> Result<Answerable, RepoError> {
    let mut found = gather(store, trust, view, &FoldOptions::default(), scope)?;
    let mut heard = hear(&mut found)?;
    let (now, overlaps) = found.reduce(&heard)?;
    let seen = Seen::left(left, &now);
    answerable(&found, &mut heard, (&now, &overlaps), seen, asked, work)
}

/// What of a reduction it is asked about who answers for it.
#[derive(Clone, PartialEq, Eq)]
enum Seen<'a> {
    /// All files, by the hash of the tree.
    Tree(String),
    /// Some operations and files.
    Left {
        left: &'a Left<'a>,
        /// Those of the operations that are part of the files.
        there: BTreeSet<&'a str>,
        /// What each of the files holds.
        files: BTreeMap<&'a str, Option<String>>,
    },
}

impl<'a> Seen<'a> {
    fn tree(now: &Reduction) -> Self {
        Self::Tree(now.tree_hash.clone())
    }

    fn left(left: &'a Left, now: &Reduction) -> Self {
        let ops = left.ops.iter().map(String::as_str);
        let files = left.files.iter();
        Self::Left {
            left,
            there: ops.filter(|op| is_there(now, op)).collect(),
            files: files
                .map(|path| (path.as_str(), now.tree.get(path).cloned()))
                .collect(),
        }
    }

    /// The same of another reduction.
    fn of(&self, now: &Reduction) -> Self {
        match self {
            Self::Tree(_) => Self::tree(now),
            Self::Left { left, .. } => Self::left(left, now),
        }
    }
}

/// Whether the operation is part of the files, or what replaced it is.
pub(crate) fn is_there(now: &Reduction, op: &str) -> bool {
    use avcs_objects::OperationStatus::{Accepted, Superseded};
    matches!(now.statuses.get(op), Some(Accepted | Superseded))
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
    oids: Vec<&'a str>,
    /// Whether each of them edits a file.
    edits: Vec<bool>,
    /// What was decided about each operation that contends with others or could, and so has one of
    /// `groups`. About the others it makes no difference: what others were built on is history.
    verdicts: HashMap<usize, Vec<Verdict>>,
    /// The groups of [`contenders`], and which of them each operation is part of.
    groups: Vec<Vec<usize>>,
    of: Vec<Vec<usize>>,
    /// Those whose lines overlap contend as well, also if others were built on them.
    overlaps: HashSet<usize>,
    /// The same number for all that are in one group or overlap, or are so by way of others.
    parts: Vec<usize>,
    /// The same number for all that are about the same file, or are so by way of others.
    files: Vec<usize>,
    /// Everybody once, under all their names.
    people: Vec<Vec<String>>,
    /// Who made each decision and each piece of evidence.
    decisions: Vec<usize>,
    evidence: Vec<usize>,
    /// The places of what each of them decided and reported.
    said: Vec<[Vec<usize>; 2]>,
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
    names: Vec<&'a str>,
    standing: Vec<i64>,
    /// The same number for all authors who share files, or do so by way of others, and nothing for
    /// those who share none.
    sharing: Vec<Option<usize>>,
    /// How many operations that contend each author has among each of `parts`.
    contending: HashMap<(usize, usize), usize>,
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
    /// What the decisions and the evidence at these places say.
    fn of(
        heard: &Heard,
        index: &Index,
        decisions: impl Iterator<Item = usize>,
        evidence: impl Iterator<Item = usize>,
    ) -> Self {
        let mut votes = Self::default();
        for i in decisions {
            for op in index.places(&heard.decisions[i].rejected_ops) {
                *votes.rejected.entry(op).or_default() += 1;
            }
        }
        for i in evidence {
            let e = &heard.evidence[i];
            if e.result != EvidenceResult::Pass || e.produced_by.kind == ActorKind::AiAgent {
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

/// Numbers of which some come to be the same.
struct Joined(Vec<usize>);

impl Joined {
    fn new(count: usize) -> Self {
        Self((0..count).collect())
    }

    /// The least of the numbers that are the same as `n`.
    fn least(&mut self, mut n: usize) -> usize {
        while self.0[n] != n {
            self.0[n] = self.0[self.0[n]];
            n = self.0[n];
        }
        n
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.least(a), self.least(b));
        self.0[a.max(b)] = a.min(b);
    }

    fn all(mut self) -> Vec<usize> {
        (0..self.0.len()).map(|n| self.least(n)).collect()
    }
}

/// The operations whose lines overlap where `now` was put together, those together that do so in one
/// file. `open` are those that were left to a person.
fn overlapping(now: &Reduction, open: &[FileConflict]) -> Vec<Vec<String>> {
    let settled = now.auto_decisions.iter().filter(|d| d.region.is_some());
    let settled = settled.map(|d| {
        let ops = std::iter::once(&d.chosen_op).chain(&d.rejected_ops);
        ops.cloned().collect()
    });
    settled.chain(open.iter().map(|c| c.ops.clone())).collect()
}

impl<'a> Index<'a> {
    fn new(
        found: &'a Gathered,
        heard: &Heard,
        overlapping: &[Vec<String>],
    ) -> Result<Self, RepoError> {
        let trust = found.records.trust;
        let places = found.ops.iter().enumerate();
        let places = places.filter_map(|(i, op)| Some((op.oid.as_deref()?, i)));
        let ops: HashMap<&str, usize> = places.collect();
        let edits = found.ops.iter();
        let edits = edits.map(|op| op.body.kind == OperationKind::EditFile);
        let oids = found.ops.iter();
        let oids = oids.map(|op| op.oid.as_deref().unwrap_or_default());
        let mut of = vec![Vec::new(); found.ops.len()];
        let mut groups = Vec::new();
        for group in contenders(&found.ops, found.records.store.stop())? {
            let group: Vec<usize> = group.iter().map(|op| ops[op.as_str()]).collect();
            for &op in &group {
                of[op].push(groups.len());
            }
            groups.push(group);
        }
        let mut parts = Joined::new(found.ops.len());
        for group in &groups {
            for op in group {
                parts.join(group[0], *op);
            }
        }
        let mut overlaps = HashSet::new();
        for group in overlapping {
            let group = group.iter().filter_map(|op| ops.get(op.as_str()).copied());
            let group: Vec<usize> = group.collect();
            for op in &group {
                parts.join(group[0], *op);
            }
            overlaps.extend(group);
        }
        let mut files = Joined::new(found.ops.len());
        let mut first: HashMap<String, usize> = HashMap::new();
        for (i, op) in found.ops.iter().enumerate() {
            for key in keys_of(op)? {
                files.join(*first.entry(key).or_insert(i), i);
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
        let decisions: Vec<usize> = decisions.map(|d| person(&d.decided_by.id)).collect();
        let evidence = heard.evidence.iter();
        let evidence: Vec<usize> = evidence.map(|e| person(&e.produced_by.id)).collect();
        let mut said = vec![[Vec::new(), Vec::new()]; people.len()];
        for (n, by) in [&decisions, &evidence].into_iter().enumerate() {
            by.iter()
                .enumerate()
                .for_each(|(i, who)| said[*who][n].push(i));
        }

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
            oids: oids.collect(),
            edits: edits.collect(),
            verdicts: HashMap::new(),
            groups,
            of,
            overlaps,
            parts: parts.all(),
            files: files.all(),
            people,
            decisions,
            evidence,
            said,
            kinds,
            exact,
            reports: HashMap::new(),
            now: HashMap::new(),
            authors: Vec::new(),
            names: Vec::new(),
            standing: Vec::new(),
            sharing: Vec::new(),
            contending: HashMap::new(),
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
        index.votes = Votes::of(
            heard,
            &index,
            0..heard.decisions.len(),
            0..heard.evidence.len(),
        );
        let mut known: HashMap<&str, usize> = HashMap::new();
        for op in &found.ops {
            let next = known.len();
            let author = *known.entry(&op.actor.id).or_insert(next);
            index.authors.push(author);
            if author == next {
                index.names.push(&op.actor.id);
            }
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
        let mut joined = Joined::new(index.standing.len());
        for (author, file) in index.authors.iter().zip(&index.files) {
            joined.join(*author, index.authors[*file]);
        }
        let joined = joined.all();
        let mut count = vec![0_usize; joined.len()];
        joined.iter().for_each(|a| count[*a] += 1);
        let shared = joined.into_iter().map(|a| (count[a] > 1).then_some(a));
        index.sharing = shared.collect();
        for (op, author) in index.authors.iter().enumerate() {
            if index.contends(op) {
                *index
                    .contending
                    .entry((index.parts[op], *author))
                    .or_default() += 1;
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

    /// Whether what is reported about `op` can matter for more than the standing of its author.
    fn contends(&self, op: usize) -> bool {
        !self.of[op].is_empty() || self.overlaps.contains(&op)
    }

    /// What `who` decided and reported.
    fn said_by<'h>(
        &'h self,
        who: usize,
        heard: &'h Heard,
    ) -> (
        impl Iterator<Item = &'h Decision> + 'h,
        impl Iterator<Item = (usize, &'h Evidence)> + 'h,
    ) {
        let [decisions, evidence] = &self.said[who];
        (
            decisions.iter().map(|i| &heard.decisions[*i]),
            evidence.iter().map(|i| (*i, &heard.evidence[*i])),
        )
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
    /// By operation, the decision that is no part of this where it rejects it, once.
    but: HashMap<usize, usize>,
    /// What was reported about them, by [`Index::kinds`].
    reported: HashSet<(usize, usize)>,
    /// The same by [`Index::exact`].
    exactly: HashSet<(usize, usize)>,
    /// About these, everything that was.
    reported_any: HashSet<usize>,
}

impl Words {
    /// What `who` says that has a say in what counts.
    fn of(who: usize, heard: &Heard, index: &Index) -> Self {
        let mut words = Self::default();
        let verdict = |op: usize| index.now.get(&op).copied();
        let (decisions, evidence) = index.said_by(who, heard);
        for d in decisions {
            let chosen = index.places(&d.chosen_ops);
            words
                .chosen
                .extend(chosen.filter(|op| verdict(*op) == Some(true)));
            let rejected = index.places(&d.rejected_ops);
            words
                .rejected
                .extend(rejected.filter(|op| verdict(*op) == Some(false)));
        }
        for (i, e) in evidence {
            if let Some(kind) = index.kinds[i] {
                let ops = index.places(&e.for_ops);
                let ops = ops.filter(|op| verdict(*op) != Some(false));
                words.reported.extend(ops.map(|op| (op, kind)));
            }
        }
        words
    }

    /// The operations it is about.
    fn ops(&self) -> impl Iterator<Item = usize> + '_ {
        let decided = self.rejected.iter().chain(&self.chosen);
        let reported = self.reported.iter().chain(&self.exactly);
        let reported = reported.map(|(op, _)| op);
        decided.chain(&self.reported_any).chain(reported).copied()
    }

    /// What of it is said against `op` and for others.
    fn against(&self, op: usize) -> Self {
        let others = |ops: &HashSet<usize>| ops.iter().copied().filter(|o| *o != op).collect();
        let reported = self.reported.iter().copied();
        Self {
            rejected: self.rejected.get(&op).copied().into_iter().collect(),
            but: HashMap::new(),
            chosen: others(&self.chosen),
            reported: reported.filter(|(o, _)| *o != op).collect(),
            exactly: HashSet::new(),
            reported_any: others(&self.reported_any),
        }
    }

    fn is_empty(&self) -> bool {
        let said = [&self.chosen, &self.rejected, &self.reported_any];
        self.reported.is_empty() && self.exactly.is_empty() && said.iter().all(|ops| ops.is_empty())
    }

    fn add(&mut self, other: &Words) {
        self.chosen.extend(&other.chosen);
        self.rejected.extend(&other.rejected);
        self.reported.extend(&other.reported);
        self.exactly.extend(&other.exactly);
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
            // A decision can name an operation more than once.
            let mut stay = HashSet::new();
            let mut stays = |op: &String| {
                let but = words.map(|w| &w.but).filter(|but| !but.is_empty());
                but.zip(place(op))
                    .is_some_and(|(but, op)| but.get(&op) == Some(&i) && stay.insert(op))
            };
            let out = [
                move_out(&mut d.chosen_ops, |op| is(op, |w| &w.chosen)),
                move_out(&mut d.rejected_ops, |op| {
                    is(op, |w| &w.rejected) && !stays(op)
                }),
            ];
            if out.iter().any(|ops| !ops.is_empty()) {
                taken.decisions.push((i, out));
            }
        }
        let reported = |i: usize, op: &String| {
            of(index.evidence[i]).is_none_or(|w| {
                if w.reported.is_empty() && w.exactly.is_empty() && w.reported_any.is_empty() {
                    return false;
                }
                place(op).is_some_and(|op| {
                    // One that counts for nothing but the standing of an author matters by whom it is.
                    let any = index.evidence[i] == who || index.kinds[i].is_some();
                    (any && w.reported_any.contains(&op))
                        || index.kinds[i].is_some_and(|kind| w.reported.contains(&(op, kind)))
                        || index.exact[i].is_some_and(|kind| w.exactly.contains(&(op, kind)))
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
fn move_out(ops: &mut Vec<String>, mut out: impl FnMut(&String) -> bool) -> Vec<String> {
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

/// Tells whether what is [`Seen`] is something else without some of what was heard.
struct Trials<'a> {
    found: &'a Gathered<'a>,
    index: &'a Index<'a>,
    seen: &'a Seen<'a>,
    edited: &'a orders::Edited,
    whole: Effect,
    standing: Rc<HashMap<String, i64>>,
    /// What came first where the tree is what it is.
    first: First,
    /// The answers so far, by what was different, as long as there is `room` for them.
    known: HashMap<Effect, bool>,
    room: usize,
    /// How much work is left, and how much it is to look at what was heard and to reduce it.
    left: u64,
    looking: u64,
    reducing: u64,
}

/// How much work [`answerable`] is at most, for all people together: as much as going through that
/// many operations. It is counted and not timed, so that everybody comes to the same answer.
const WORK: u64 = 8_000_000;

/// How many bytes of contents are as much work as an operation.
const BYTES_PER_OP: u64 = 1_000;

/// How many bytes the answers of [`Trials`] take up at most, about.
const KNOWN_BYTES: usize = 16 << 20;

impl<'a> Trials<'a> {
    fn new(
        found: &'a Gathered,
        heard: &Heard,
        index: &'a Index,
        (seen, edited): (&'a Seen<'a>, &'a orders::Edited),
        (room, work): (usize, u64),
    ) -> Self {
        let decided = heard.decisions.iter().map(|d| named_in(d).count());
        let reported = heard.evidence.iter().map(|e| e.for_ops.len());
        let looking = (found.ops.len() + decided.chain(reported).sum::<usize>()) as u64;
        let deps: usize = found.ops.iter().map(|op| op.causal_deps.len()).sum();
        let bytes: u64 = found.content_bytes();
        Self {
            found,
            index,
            seen,
            edited,
            whole: Effect::of(found, heard, index),
            standing: Rc::new(heard.standing(&found.ops)),
            first: First::new(),
            known: HashMap::new(),
            room,
            left: work,
            looking,
            reducing: looking + deps as u64 + bytes / BYTES_PER_OP,
        }
    }

    /// Whether it is without what `who` says of `own`, or all of it, and what others do of `words`.
    /// If `stands`, everybody's standing stays what it is. Nothing if that is too much work.
    fn differs(
        &mut self,
        heard: &mut Heard,
        who: usize,
        own: Option<&Words>,
        words: &Words,
        stands: bool,
    ) -> Result<Option<bool>, RepoError> {
        let standing = stands.then(|| self.standing.clone());
        let trial = self.trial(heard, who, own, words, standing.as_deref(), None)?;
        Ok(trial.map(|trial| trial.differs))
    }

    /// The same where the authors stand as `standing` says, if it says so. If the tree is not another
    /// one, and there are `those`, also which operations came first, and which of `those` are in it.
    fn trial(
        &mut self,
        heard: &mut Heard,
        who: usize,
        own: Option<&Words>,
        words: &Words,
        standing: Option<&HashMap<String, i64>>,
        those: Option<&HashSet<usize>>,
    ) -> Result<Option<Trial>, RepoError> {
        self.found.records.store.go_on()?;
        if !self.spend(self.looking) {
            return Ok(None);
        }
        let taken = Taken::take(heard, self.index, who, own, words);
        let mut effect = Effect::of(self.found, heard, self.index);
        if let Some(standing) = standing {
            let some = standing.iter().filter(|(_, n)| **n != 0);
            effect.standing = some.map(|(name, n)| (name.clone(), *n)).collect();
        }
        let effect = effect.difference(&self.whole);
        let same = effect == Effect::default();
        let known = match same {
            true => Some(false),
            false => self.known.get(&effect).copied(),
        };
        let trial = match known {
            Some(differs) if differs || those.is_none() => Ok(Some(Trial {
                differs,
                ..Trial::default()
            })),
            _ if same && those.is_some_and(HashSet::is_empty) => Ok(Some(Trial {
                first: self.first.clone(),
                ..Trial::default()
            })),
            _ if !self.spend(self.reducing) => Ok(None),
            _ => {
                let now = match standing {
                    Some(standing) => self.found.reduce_with(heard, standing),
                    None => self.found.reduce(heard),
                };
                now.map(|(now, open)| Some(Trial::of(&now, &open, self.seen, self.index, those)))
            }
        };
        taken.put_back(heard);
        let Some(trial) = trial? else {
            return Ok(None);
        };
        if known.is_none() {
            let size = effect.footprint();
            if size <= self.room && self.known.insert(effect, trial.differs).is_none() {
                self.room -= size;
            }
        }
        Ok(Some(trial))
    }

    /// Whether there is that much work left, which is done then.
    fn spend(&mut self, work: u64) -> bool {
        let left = self.left.checked_sub(work);
        self.left = left.unwrap_or(self.left);
        left.is_some()
    }
}

/// What the tree is without some of what was heard.
#[derive(Default)]
struct Trial {
    differs: bool,
    /// Operations that contend and were accepted, or have the lines that count.
    accepted: Vec<usize>,
    /// Those among which a person has to choose.
    open: Vec<usize>,
    first: First,
}

/// Which operations came first among those they contend with, by the place in [`Index::groups`]. More
/// than one if they do the same.
type First = Vec<(usize, usize)>;

impl Trial {
    fn of(
        now: &Reduction,
        open: &[FileConflict],
        seen: &Seen,
        index: &Index,
        those: Option<&HashSet<usize>>,
    ) -> Self {
        let mut trial = Self {
            differs: seen.of(now) != *seen,
            ..Self::default()
        };
        let Some(those) = those.filter(|_| !trial.differs) else {
            return trial;
        };
        trial.first = first_of(now, index);
        if those.is_empty() {
            return trial;
        }
        let place = |op: &String| index.ops.get(op.as_str()).filter(|op| those.contains(op));
        let (mut accepted, mut undecided) = (BTreeSet::new(), BTreeSet::new());
        for (op, status) in &now.statuses {
            let op = place(op).filter(|op| !index.of[**op].is_empty());
            match status {
                OperationStatus::Accepted => accepted.extend(op),
                OperationStatus::NeedsDecision => undecided.extend(op),
                _ => {}
            }
        }
        let lines = now.auto_decisions.iter().filter(|d| d.region.is_some());
        accepted.extend(lines.filter_map(|d| place(&d.chosen_op)));
        undecided.extend(open.iter().flat_map(|c| &c.ops).filter_map(place));
        trial.accepted = accepted.into_iter().copied().collect();
        trial.open = undecided.into_iter().copied().collect();
        trial
    }
}

/// See [`First`].
fn first_of(now: &Reduction, index: &Index) -> First {
    let accepted = |op: &usize| {
        let oid = index.oids[*op];
        now.statuses.get(oid) == Some(&OperationStatus::Accepted)
    };
    let mut first = First::new();
    for (n, group) in index.groups.iter().enumerate() {
        if group.len() > 1 {
            let accepted = || group.iter().copied().filter(accepted);
            // Edits do not have to do the same to be accepted together.
            if accepted().nth(1).is_none() || !accepted().any(|op| index.edits[op]) {
                first.extend(accepted().map(|op| (n, op)));
            }
        }
    }
    first
}

/// How many selections of what somebody said about operations that contend are looked at, at most.
/// Beyond that it is each word by itself, all of them, all but one, and for each operation what is
/// against it.
const SELECTIONS: usize = 27;

/// How many selections of what one person said are looked at, and again without what others said
/// alike. If somebody said so much that there are more, it is not found out about them.
const TRIALS: usize = 600;

/// Selections of what somebody says that may make a difference by themselves, where the rest of it
/// speaks against that or for something else.
///
/// Different files depend on each other only by the standing of authors. So one selection is about
/// all of them at once, and what matters by a standing is looked at author by author, see
/// [`Favouring`]. Each is put together only when it is looked at: all of them can be a lot more than
/// what was said.
struct Selections {
    /// What only matters for the standing of authors.
    mixed: Vec<Words>,
    parts: Vec<Part>,
    /// What says that adds to a standing or lowers it, unless that is [`Index::votes`].
    votes: Option<Votes>,
}

/// What can be left out about operations that contend with each other.
struct Part {
    /// One of each inner list, or nothing.
    choices: Vec<Vec<Words>>,
    /// How many ways there are to choose, unless they are more than [`SELECTIONS`]. The first is
    /// nothing.
    ways: Option<usize>,
    /// All that can be left out, and the operations it is about, if there are more.
    whole: Words,
    ops: Vec<usize>,
}

impl Part {
    fn of(choices: Vec<Vec<Words>>) -> Self {
        let ways = choices
            .iter()
            .try_fold(1_usize, |n, c| n.checked_mul(c.len() + 1))
            .filter(|n| *n <= SELECTIONS);
        let mut whole = Words::default();
        if ways.is_none() {
            choices.iter().flatten().for_each(|one| whole.add(one));
        }
        let ops: BTreeSet<usize> = whole.ops().collect();
        Self {
            choices,
            ways,
            whole,
            ops: ops.into_iter().collect(),
        }
    }

    fn count(&self) -> usize {
        let single = self.choices.iter().map(Vec::len).sum::<usize>();
        let more = || 1 + self.choices.len() + self.ops.len() + single;
        self.ways.map_or_else(more, |ways| ways - 1)
    }

    /// The selection at `n`, if there are as many.
    fn at(&self, mut n: usize) -> Option<Words> {
        if n >= self.count() {
            return None;
        }
        let mut words = Words::default();
        if self.ways.is_some() {
            n += 1;
            for c in &self.choices {
                if let Some(one) = (n % (c.len() + 1)).checked_sub(1) {
                    words.add(&c[one]);
                }
                n /= c.len() + 1;
            }
            return Some(words);
        }
        // All of them, and all but one.
        if n <= self.choices.len() {
            let all = self.choices.iter().enumerate();
            let all = all.filter(|(i, _)| i + 1 != n);
            all.for_each(|(_, c)| words.add(&c[c.len() - 1]));
            return Some(words);
        }
        n -= self.choices.len() + 1;
        // An operation gains most without all that is said against it and for others.
        if let Some(op) = self.ops.get(n) {
            return Some(self.whole.against(*op));
        }
        self.choices
            .iter()
            .flatten()
            .nth(n - self.ops.len())
            .cloned()
    }
}

impl Selections {
    /// How many there are at most that change a standing.
    fn count(&self) -> usize {
        self.mixed.len() + self.parts.iter().map(Part::count).max().unwrap_or(0)
    }

    /// The selection at `n`. If everybody's standing is to stay what it is, only of what does not
    /// change it by itself.
    fn at(&self, n: usize, stands: bool, index: &Index) -> Words {
        #[cfg(test)]
        PUT_TOGETHER.set(PUT_TOGETHER.get() + 1);
        let Some(n) = n.checked_sub(self.mixed.len()) else {
            return match stands {
                true => Words::default(),
                false => self.mixed[n].clone(),
            };
        };
        let votes = self.votes.as_ref().unwrap_or(&index.votes);
        let mut all = Words::default();
        for words in self.parts.iter().filter_map(|part| part.at(n)) {
            if !stands || votes.keep_standing(index, &words) {
                all.add(&words);
            }
        }
        all
    }
}

#[cfg(test)]
thread_local! {
    /// How many [`Selections`], and of [`Next`], were put together.
    static PUT_TOGETHER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The [`Selections`] of what `who` says. If `alike`, others who say the same are to be left out as
/// well. Nothing if that is too much work.
fn selections(
    trials: &mut Trials,
    who: usize,
    heard: &Heard,
    alike: bool,
) -> Result<Option<Selections>, RepoError> {
    let index = trials.index;
    trials.found.records.store.go_on()?;
    let (mut decided, mut reported) = (BTreeSet::new(), BTreeSet::new());
    // What only matters for the standing of authors.
    let (mut rejections, mut passes) = (Words::default(), Words::default());
    let (decisions, evidence) = index.said_by(who, heard);
    for d in decisions {
        decided.extend(index.places(&d.chosen_ops));
        for op in index.places(&d.rejected_ops) {
            decided.insert(op);
            rejections.rejected.insert(op);
        }
    }
    for (i, e) in evidence {
        for op in index.places(&e.for_ops) {
            passes.reported_any.insert(op);
            reported.extend(index.kinds[i].map(|kind| (op, kind)));
        }
    }
    // Others may have decided about the same.
    let others = decided.iter().filter_map(|op| index.verdicts.get(op));
    if !trials.spend(others.map(|all| all.len() as u64).sum()) {
        return Ok(None);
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
    let votes = (!alike).then(|| {
        let [decisions, evidence] = &index.said[who];
        let (decisions, evidence) = (decisions.iter().copied(), evidence.iter().copied());
        Votes::of(heard, index, decisions, evidence)
    });
    for (op, kind) in reported {
        // The others count for nothing but a standing, which `passes` are about.
        if !index.demanded.contains(&kind) {
            continue;
        }
        let others = index.reports[&(op, kind)].iter().any(|by| *by != who);
        if index.contends(op) && (alike || !others) {
            let one = Words {
                reported: HashSet::from([(op, kind)]),
                ..Words::default()
            };
            choices(op, vec![one]);
        }
    }

    // Others who said something else that adds to the same standing did not say the same.
    let mut mixed = Vec::new();
    if !alike {
        let mut both = rejections.clone();
        both.add(&passes);
        mixed.extend([rejections, passes, both]);
    }
    Ok(Some(Selections {
        mixed,
        parts: parts.into_values().map(Part::of).collect(),
        votes,
    }))
}

/// What somebody says, by the authors it is about whose operations share files with those of others.
///
/// If an author gains by leaving out a part of it, they do so by leaving out what is said against
/// them and for the others, in all files. Authors who share no file, not even by way of others, are
/// looked at together, and so are all those who are not named.
struct Favouring {
    rejected: Vec<usize>,
    /// The decision that counts most of those that reject an operation.
    rejects: HashMap<usize, usize>,
    chosen: Vec<usize>,
    passed: Vec<usize>,
    /// The place of each author who is named among those who share files with them.
    places: HashMap<usize, usize>,
}

impl Favouring {
    fn of(who: usize, heard: &Heard, index: &Index) -> Self {
        let mut said = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
        let mut rejects: HashMap<usize, usize> = HashMap::new();
        let counts = |i: usize| (heard.authority.get(i), &heard.decisions[i].created_at);
        let more = |a: usize, b: usize| {
            let ((a, at), (b, before)) = (counts(a), counts(b));
            a.cmp(&b).then_with(|| cmp_utf16(at, before)).is_gt()
        };
        for i in index.said[who][0].iter().copied() {
            for op in index.places(&heard.decisions[i].rejected_ops) {
                let most = rejects.entry(op).or_insert(i);
                if more(i, *most) {
                    *most = i;
                }
            }
        }
        let (decisions, evidence) = index.said_by(who, heard);
        for d in decisions {
            said[0].extend(index.places(&d.rejected_ops));
            said[1].extend(index.places(&d.chosen_ops));
        }
        for (_, e) in evidence {
            said[2].extend(index.places(&e.for_ops));
        }
        let shares = |op: &usize| index.sharing[index.authors[*op]].is_some();
        let [rejected, chosen, passed] =
            said.map(|ops| ops.into_iter().filter(shares).collect::<Vec<usize>>());

        let mut places: HashMap<usize, usize> = HashMap::new();
        let mut counts: HashMap<Option<usize>, usize> = HashMap::new();
        for op in rejected.iter().chain(&chosen).chain(&passed) {
            let author = index.authors[*op];
            places.entry(author).or_insert_with(|| {
                let count = counts.entry(index.sharing[author]).or_default();
                *count += 1;
                *count
            });
        }
        Self {
            rejected,
            rejects,
            chosen,
            passed,
            places,
        }
    }

    /// How many selections there are. The first is for those who are not named.
    fn count(&self) -> usize {
        self.places.values().max().map_or(0, |most| most + 1)
    }

    /// What is said against the authors at `place` and for the others.
    fn at(&self, place: usize, index: &Index) -> Words {
        let is_there = |op: &&usize| self.places[&index.authors[**op]] == place;
        let others = |ops: &[usize]| ops.iter().filter(|op| !is_there(op)).copied().collect();
        Words {
            rejected: self.rejected.iter().filter(is_there).copied().collect(),
            but: HashMap::new(),
            chosen: others(&self.chosen),
            reported: HashSet::new(),
            exactly: HashSet::new(),
            reported_any: others(&self.passed),
        }
    }

    /// The operations of the authors at `place` that something is said about and that contend with
    /// others of the same author.
    fn own_rivals(&self, place: usize, index: &Index) -> HashSet<usize> {
        let said = [&self.rejected, &self.chosen, &self.passed];
        let is_one = |op: &usize| {
            let author = index.authors[*op];
            let among = index.contending.get(&(index.parts[*op], author));
            self.places[&author] == place && among.is_some_and(|n| *n > 1)
        };
        said.into_iter().flatten().copied().filter(is_one).collect()
    }

    /// What more of what is said about `op` can speak against it than `before`.
    fn next(&self, op: usize, before: Option<Against>, demanded: &Demanded) -> Option<Against> {
        let said = |ops: &[usize]| ops.binary_search(&op).is_ok();
        let all = [
            (Against::Unchosen, said(&self.chosen)),
            (Against::Rejected, said(&self.rejected)),
            (Against::Unasked, demanded.contains_key(&op)),
        ];
        let mut all = all
            .into_iter()
            .filter(|(how, is)| *is && Some(*how) > before);
        all.next().map(|(how, _)| how)
    }

    /// [`at`](Self::at), but with `rivals` among the others.
    fn but(
        &self,
        place: usize,
        rivals: &BTreeMap<usize, Against>,
        demanded: &Demanded,
        index: &Index,
    ) -> Words {
        let mut words = self.at(place, index);
        for (op, how) in rivals {
            if self.chosen.binary_search(op).is_ok() {
                words.chosen.insert(*op);
            }
            match how {
                Against::Unchosen => {}
                Against::Rejected => {
                    words.but.insert(*op, self.rejects[op]);
                }
                Against::Unasked => {
                    let kinds = demanded.get(op).into_iter().flatten();
                    words.reported.extend(kinds.map(|kind| (*op, *kind)));
                }
            }
        }
        words
    }
}

/// What nobody but somebody reported about operations and that matters for a status, by
/// [`Index::kinds`].
type Demanded = HashMap<usize, BTreeSet<usize>>;

/// How to leave out what is said about an operation so that it does not come before another one of
/// the same author. What else is said about it only matters for their standing, see [`Rivals`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Against {
    /// Nobody chose it.
    Unchosen,
    /// Its rejection stays, once however often it was said.
    Rejected,
    /// Without the results that a rule demands.
    Unasked,
}

/// Selections that are left to look at of what is said about operations of one author that contend,
/// each put together only when it is looked at.
struct Next {
    before: Rc<BTreeMap<usize, Against>>,
    /// What speaks more against those that came first than before.
    more: Vec<(usize, Against)>,
    /// Those of them that can come first without the others, which are looked at from the last to the
    /// first, and `None` for all together.
    but: Vec<Option<usize>>,
}

impl Next {
    /// After those `before`, with which these operations were accepted and left open.
    fn of(
        [accepted, open]: &[Vec<usize>; 2],
        before: Rc<BTreeMap<usize, Against>>,
        next: impl Fn(usize, Option<Against>) -> Option<Against>,
    ) -> Self {
        let none = accepted.is_empty();
        let first = if none { open } else { accepted };
        let more = first
            .iter()
            .filter_map(|op| Some((*op, next(*op, before.get(op).copied())?)));
        let more: Vec<(usize, Against)> = more.collect();
        // One of those that are left open can come first without the others.
        let but = more.iter().filter(|_| none && more.len() > 1);
        let mut but: Vec<Option<usize>> = but.map(|(op, _)| Some(*op)).collect();
        but.extend((!more.is_empty()).then_some(None));
        Self { before, more, but }
    }

    fn take(&mut self) -> Option<BTreeMap<usize, Against>> {
        let but = self.but.pop()?;
        #[cfg(test)]
        PUT_TOGETHER.set(PUT_TOGETHER.get() + 1);
        let mut rivals = BTreeMap::clone(&self.before);
        rivals.extend(self.more.iter().copied().filter(|(op, _)| Some(*op) != but));
        Some(rivals)
    }
}

/// Whose word matters for a tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Answerable {
    /// Those who decided about its operations.
    pub decided: BTreeSet<String>,
    /// Those who only reported something about them.
    pub passed: BTreeSet<String>,
    /// Those for whom it was not found out, and whether they decided anything.
    pub unknown: BTreeMap<String, bool>,
}

/// Whose word matters for what is `seen` of `now`, which `found` gives by what was `heard`, of those
/// who are `asked` about. `open` are its conflicts by lines. Below, that is called its tree.
///
/// That is everybody without whom the tree would be another one. If others say the same as somebody
/// about an operation, or something else that comes down to it, neither would be missed. So the tree
/// is also looked at without both: each of them answers for it. The same goes for somebody who said
/// different things: they are also looked at without only a part of it.
///
/// Who said so much that this is too much, see [`TRIALS`], is unknown. So is who is left when all of
/// it together gets to be too much, see [`WORK`]. Those who said less come first, and nothing is done
/// for the others before, so nobody is left out for what somebody else said a lot.
fn answerable(
    found: &Gathered,
    heard: &mut Heard,
    now: (&Reduction, &[FileConflict]),
    seen: Seen,
    asked: Asked,
    work: &mut Work,
) -> Result<Answerable, RepoError> {
    let (answer, left) = answerable_within(found, heard, now, seen, asked, (KNOWN_BYTES, work.0))?;
    #[cfg(test)]
    SHARED.with_borrow_mut(|shared| shared.push((work.0, left)));
    work.0 = left;
    Ok(answer)
}

#[cfg(test)]
thread_local! {
    /// Taken instead of [`WORK`].
    static OTHER_WORK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// How much work was left before and after each [`answerable`].
    static SHARED: std::cell::RefCell<Vec<(u64, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// [`answerable`], where the answers that are kept take up at most `room` bytes, and which is at most
/// that much `work`. Also returns how much of that is left.
fn answerable_within(
    found: &Gathered,
    heard: &mut Heard,
    (now, open): (&Reduction, &[FileConflict]),
    seen: Seen,
    asked: Asked,
    (room, work): (usize, u64),
) -> Result<(Answerable, u64), RepoError> {
    let index = Index::new(found, heard, &overlapping(now, open))?;
    let edited = orders::Edited::of(now, heard, &index);
    let mut trials = Trials::new(found, heard, &index, (&seen, &edited), (room, work));
    trials.first = first_of(now, &index);
    let mut answerable = Answerable::default();
    let trust = found.records.trust;
    let mut people = Vec::new();
    for (who, names) in index.people.iter().enumerate() {
        let mut first = asked.first.iter();
        let first = first.any(|name| trust.same_person(name, &names[0]));
        if !first && !asked.others {
            continue;
        }
        let mut known = asked.known.iter();
        if known.any(|name| trust.same_person(name, &names[0])) {
            continue;
        }
        found.records.store.go_on()?;
        let said = Words::of(who, heard, &index);
        // A rejection also lowers the standing of an author.
        let (mut decisions, mut evidence) = index.said_by(who, heard);
        let lowers = decisions.any(|d| index.places(&d.rejected_ops).next().is_some());
        let decides = lowers || !said.chosen.is_empty();
        if !decides && (!first || evidence.all(|(_, e)| e.for_ops.is_empty())) {
            continue;
        }
        let (decisions, evidence) = index.said_by(who, heard);
        let count = decisions.map(|d| named_in(d).count()).sum::<usize>()
            + evidence.map(|(_, e)| e.for_ops.len()).sum::<usize>();
        let name = names.iter().min_by(|a, b| cmp_utf16(a, b));
        people.push((!first, count, name, who, said, decides));
    }
    // By name last, as whoever looks at the same has to come to the same answer.
    people.sort_by(|a, b| {
        let order = |p: &(bool, usize, _, _, _, _)| (p.0, p.1);
        let name = |n: Option<&String>| n.cloned().unwrap_or_default();
        let by_name = || cmp_utf16(&name(a.2), &name(b.2));
        order(a).cmp(&order(b)).then_with(by_name)
    });
    for (_, _, _, who, said, decides) in people {
        let matters = matters(&mut trials, heard, who, &said)?;
        let names = index.people[who].iter().cloned();
        let place = match matters {
            None => {
                answerable.unknown.extend(names.map(|name| (name, decides)));
                continue;
            }
            Some(false) => continue,
            Some(true) if decides => &mut answerable.decided,
            Some(true) => &mut answerable.passed,
        };
        place.extend(names);
    }
    Ok((answerable, trials.left))
}

/// Whether the tree would be another one without all that `who` says, or without all of it that
/// speaks for the tree as it is, which is `said`. Nothing if that is too much work.
fn whole_matters(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    said: &Words,
) -> Result<Option<bool>, RepoError> {
    let nothing = Words::default();
    let mut alike = said.clone();
    alike.add_alike(trials.index);
    // First only without them, then without the same words of others, then without all that comes
    // down to the same.
    for own in [None, Some(said)] {
        for others in [&nothing, said, &alike] {
            match trials.differs(heard, who, own, others, false)? {
                Some(false) => {}
                found => return Ok(found),
            }
        }
    }
    Ok(Some(false))
}

/// [`whole_matters`], or without a part of what `who` says. Nothing also if there are more than
/// [`TRIALS`] parts to look at.
fn matters(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    said: &Words,
) -> Result<Option<bool>, RepoError> {
    match whole_matters(trials, heard, who, said)? {
        Some(false) => {}
        found => return Ok(found),
    }
    let favouring = Favouring::of(who, heard, trials.index);
    let Some(own) = selections(trials, who, heard, false)? else {
        return Ok(None);
    };
    let Some(mut more) = TRIALS.checked_sub(favouring.count() + own.count()) else {
        return Ok(None);
    };
    match favouring_matters(trials, heard, who, &favouring, &mut more)? {
        Some(false) => {}
        found => return Ok(found),
    }
    match edits_matter(trials, heard, who, &favouring, &own, &mut more)? {
        Some(false) => {}
        found => return Ok(found),
    }
    match selected_matters(trials, heard, who, &own, false)? {
        Some(false) => {}
        found => return Ok(found),
    }
    match orders::orders_matter(trials, heard, who, &mut more)? {
        Some(false) => {}
        found => return Ok(found),
    }
    drop(own);
    match selections(trials, who, heard, true)? {
        Some(alike) if alike.count() <= TRIALS => {
            selected_matters(trials, heard, who, &alike, true)
        }
        _ => Ok(None),
    }
}

/// Whether the tree would be another one without one of `selections`, and if `alike`, without what
/// others say of it.
fn selected_matters(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    selections: &Selections,
    alike: bool,
) -> Result<Option<bool>, RepoError> {
    let nothing = Words::default();
    for stands in [false, true] {
        for n in 0..selections.count() {
            let words = selections.at(n, stands, trials.index);
            if words.is_empty() {
                // To find that out is work as well.
                trials.found.records.store.go_on()?;
                if !trials.spend(trials.looking) {
                    return Ok(None);
                }
                continue;
            }
            let others = if alike { &words } else { &nothing };
            match trials.differs(heard, who, Some(&words), others, stands)? {
                Some(false) => {}
                found => return Ok(found),
            }
        }
    }
    Ok(Some(false))
}

/// Whether the tree would be another one without one of `selections` about edits, where some authors
/// stand as high as they can besides and the others as low. Nothing if that takes `more` trials.
///
/// Edits can be accepted together, so which of them there are matters by itself, and what they come
/// to depends on the standing of all their authors.
fn edits_matter(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    favouring: &Favouring,
    selections: &Selections,
    more: &mut usize,
) -> Result<Option<bool>, RepoError> {
    let index = trials.index;
    let edits = |part: &&Part| {
        let mut ops = part.choices.iter().flatten().flat_map(Words::ops);
        part.ways.is_some() && ops.any(|op| index.edits[op])
    };
    let parts: Vec<&Part> = selections.parts.iter().filter(edits).collect();
    let count = parts.iter().map(|part| part.count()).max().unwrap_or(0);
    let Some(votes) = selections.votes.as_ref().filter(|_| count > 0) else {
        return Ok(Some(false));
    };
    let nothing = Words::default();
    for n in 0..count {
        let mut words = Words::default();
        parts
            .iter()
            .filter_map(|part| part.at(n))
            .for_each(|one| words.add(&one));
        let mut bounds: BTreeMap<usize, [i64; 2]> = BTreeMap::new();
        let now = |author| [index.standing[author]; 2];
        for (op, times) in &votes.rejected {
            let author = index.authors[*op];
            let [low, high] = bounds.entry(author).or_insert_with(|| now(author));
            *high += times;
            match words.rejected.contains(op) {
                true => *low += times,
                // Once is enough.
                false => *high -= i64::from(index.contends(*op)),
            }
        }
        for (op, times) in &votes.passed_any {
            let author = index.authors[*op];
            bounds.entry(author).or_insert_with(|| now(author))[0] -= times;
        }
        for place in 0..favouring.count() {
            let Some(left) = more.checked_sub(1) else {
                return Ok(None);
            };
            *more = left;
            let mut standing = HashMap::clone(&trials.standing);
            for (author, bounds) in &bounds {
                let high = favouring.places.get(author) == Some(&place);
                let n = bounds[usize::from(high)].clamp(-RELIABILITY_CAP, RELIABILITY_CAP);
                standing.insert(index.names[*author].to_owned(), n);
            }
            let own = Some(&words);
            match trials.trial(heard, who, own, &nothing, Some(&standing), None)? {
                Some(trial) if !trial.differs => {}
                found => return Ok(found.map(|_| true)),
            }
        }
    }
    Ok(Some(false))
}

/// Whether the tree would be another one without what is said against some authors and for the
/// others.
///
/// If it is the same because another operation of the same author comes first, it is also looked at
/// with that one among the others, where they contend: in all other files the author still gains.
/// If it is the same although others come first than before, it is also looked at what is between, see
/// [`Rivals`]. Nothing if that takes `more` trials.
fn favouring_matters(
    trials: &mut Trials,
    heard: &mut Heard,
    who: usize,
    favouring: &Favouring,
    more: &mut usize,
) -> Result<Option<bool>, RepoError> {
    let index = trials.index;
    let nothing = Words::default();
    let mut demanded = Demanded::new();
    for (i, e) in index.said_by(who, heard).1 {
        if let Some(kind) = index.kinds[i].filter(|kind| index.demanded.contains(kind)) {
            for op in index.places(&e.for_ops) {
                if index.contends(op) && index.reports[&(op, kind)].iter().all(|by| *by == who) {
                    demanded.entry(op).or_default().insert(kind);
                }
            }
        }
    }
    if favouring.count() == 0 {
        return Ok(Some(false));
    }
    let mut won: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    // Where one came first alone.
    let mut alone: HashSet<usize> = HashSet::new();
    let mut add = |first: &First| {
        for same in first.chunk_by(|a, b| a.0 == b.0) {
            let group = same[0].0;
            won.entry(group)
                .or_default()
                .extend(same.iter().map(|(_, op)| op));
            if same.len() == 1 {
                alone.insert(group);
            }
        }
    };
    add(&trials.first);
    for place in 0..favouring.count() {
        let rivals = favouring.own_rivals(place, index);
        let words = favouring.at(place, index);
        let trial = trials.trial(heard, who, Some(&words), &nothing, None, Some(&rivals))?;
        let trial = match trial {
            Some(trial) if !trial.differs => trial,
            found => return Ok(found.map(|_| true)),
        };
        add(&trial.first);
        let mut parts: BTreeMap<usize, [Vec<usize>; 2]> = BTreeMap::new();
        for (n, ops) in [&trial.accepted, &trial.open].into_iter().enumerate() {
            for op in ops {
                parts.entry(index.parts[*op]).or_default()[n].push(*op);
            }
        }
        let next = |first: &[Vec<usize>; 2], before| {
            Next::of(first, before, |op, how| favouring.next(op, how, &demanded))
        };
        for (part, first) in parts {
            let mut seen = HashSet::new();
            let mut left = vec![next(&first, Rc::default())];
            while let Some(last) = left.last_mut() {
                // To put it together is work as well, also if it was looked at before.
                trials.found.records.store.go_on()?;
                let size = last.before.len() + last.more.len();
                if last.but.is_empty() {
                    left.pop();
                    continue;
                }
                if *more == 0 || !trials.spend(size as u64) {
                    return Ok(None);
                }
                *more -= 1;
                let Some(others) = last.take().map(Rc::new) else {
                    continue;
                };
                if !seen.insert(others.clone()) {
                    continue;
                }
                let words = favouring.but(place, &others, &demanded, index);
                match trials.trial(heard, who, Some(&words), &nothing, None, Some(&rivals))? {
                    Some(trial) if !trial.differs => {
                        add(&trial.first);
                        let here = [&trial.accepted, &trial.open].map(|ops| {
                            let ops = ops.iter().copied();
                            ops.filter(|op| index.parts[*op] == part).collect()
                        });
                        left.push(next(&here, others));
                    }
                    found => return Ok(found.map(|_| true)),
                }
            }
        }
    }
    // Those that do the same do not contend, unless there is something else that somebody rejected.
    won.retain(|group, ops| {
        let mut all = index.groups[*group].iter();
        let rejected = |op| favouring.rejected.binary_search(op).is_ok();
        ops.len() > 1 && (alone.contains(group) || all.any(rejected))
    });
    if won.is_empty() {
        return Ok(Some(false));
    }
    let rivals = Rivals::of(who, heard, index, &demanded);
    for (group, ops) in won {
        let ops = rivals.unlike(trials.found, ops, 2);
        for (n, one) in ops.iter().enumerate() {
            for other in &ops[n + 1..] {
                match rivals.matter(trials, heard, group, [*one, *other], more)? {
                    Some(false) => {}
                    found => return Ok(found),
                }
            }
        }
    }
    Ok(Some(false))
}

/// What somebody says, for two operations that contend and each come first without some of it, while
/// the tree is the same.
///
/// Between the two there can be a standing of their authors where neither comes first. It is enough
/// to look at each difference between the two standings once, as high as they can be, where all others
/// who contend stand as low as they can: whoever is in front of both there always is.
struct Rivals<'a> {
    who: usize,
    index: &'a Index<'a>,
    demanded: &'a Demanded,
    chosen: HashSet<usize>,
    votes: Votes,
    /// By author, how often that rejects something of theirs, and says that it passed.
    counts: HashMap<usize, [i64; 2]>,
    /// What was reported about each operation, by [`Index::exact`], and whether by them or by its
    /// author.
    reports: HashMap<usize, BTreeSet<(usize, [bool; 2])>>,
}

impl<'a> Rivals<'a> {
    fn of(who: usize, heard: &Heard, index: &'a Index, demanded: &'a Demanded) -> Self {
        let [decisions, evidence] = &index.said[who];
        let chosen = index.said_by(who, heard).0;
        let chosen = chosen.flat_map(|d| index.places(&d.chosen_ops)).collect();
        let (decisions, evidence) = (decisions.iter().copied(), evidence.iter().copied());
        let votes = Votes::of(heard, index, decisions, evidence);
        let mut counts: HashMap<usize, [i64; 2]> = HashMap::new();
        for (n, said) in [&votes.rejected, &votes.passed_any].into_iter().enumerate() {
            for (op, times) in said {
                counts.entry(index.authors[*op]).or_default()[n] += times;
            }
        }
        let mut reports: HashMap<usize, BTreeSet<(usize, [bool; 2])>> = HashMap::new();
        for (i, e) in heard.evidence.iter().enumerate() {
            for op in index.places(&e.for_ops).filter(|op| index.contends(*op)) {
                if let Some(kind) = index.exact[i] {
                    let by = [
                        index.evidence[i] == who,
                        e.produced_by.id == index.names[index.authors[op]],
                    ];
                    reports.entry(op).or_default().insert((kind, by));
                }
            }
        }
        Self {
            who,
            index,
            demanded,
            chosen,
            votes,
            counts,
            reports,
        }
    }

    /// Of those `ops` that count the same whatever is left out, as many as `most`.
    fn unlike(
        &self,
        found: &Gathered,
        ops: impl IntoIterator<Item = usize>,
        most: usize,
    ) -> Vec<usize> {
        let mut seen: HashMap<_, usize> = HashMap::new();
        let mut unlike = Vec::new();
        for op in ops {
            let it = &found.ops[op];
            let effects = it.effects.as_ref();
            let effects = effects.map(|e| (e.breaks_public_api, e.changes_behavior));
            let does = (it.body.kind.as_str(), &it.body.path, &it.body.blob_oid);
            let from = (&it.body.from_path, &it.body.base_blob_oid);
            let said = (self.reports.get(&op), self.votes.rejected.contains_key(&op));
            let author = self.index.authors[op];
            let alike = (author, &it.intent_oid, effects, does, from, said);
            let count = seen.entry(alike).or_default();
            if *count < most {
                *count += 1;
                unlike.push(op);
            }
        }
        unlike
    }

    /// Whether the tree is another one somewhere between `two` that contend. Nothing if that takes
    /// `more` trials.
    fn matter(
        &self,
        trials: &mut Trials,
        heard: &mut Heard,
        group: usize,
        two: [usize; 2],
        more: &mut usize,
    ) -> Result<Option<bool>, RepoError> {
        let nothing = BTreeSet::new();
        let ways = two.map(|op| {
            let kinds = self.demanded.get(&op);
            let mut ways = vec![BTreeSet::new()];
            ways.extend(kinds.into_iter().flatten().map(|kind| [*kind].into()));
            ways.extend(kinds.filter(|kinds| kinds.len() > 1).cloned());
            ways
        });
        let ops = &self.index.groups[group];
        for one in &ways[0] {
            for other in &ways[1] {
                let two = [(two[0], one), (two[1], other)];
                match self.between(trials, heard, group, &two, more)? {
                    Some(Between::Same) => {}
                    // They do not contend with each other unless there is another one.
                    Some(Between::Together) => {
                        let others = ops.iter().copied().filter(|op| {
                            let said = self.votes.rejected.contains_key(op)
                                || self.demanded.contains_key(op);
                            said && two.iter().all(|t| t.0 != *op)
                        });
                        for op in self.unlike(trials.found, others, 1) {
                            // With what was reported about it, and without it.
                            let without = self.demanded.get(&op);
                            let rejected = self.votes.rejected.contains_key(&op);
                            let without = without.filter(|_| rejected);
                            for without in [Some(&nothing), without].into_iter().flatten() {
                                let three = [two[0], two[1], (op, without)];
                                match self.between(trials, heard, group, &three, more)? {
                                    Some(Between::Differs) => return Ok(Some(true)),
                                    Some(_) => {}
                                    None => return Ok(None),
                                }
                            }
                        }
                    }
                    Some(Between::Differs) => return Ok(Some(true)),
                    None => return Ok(None),
                }
            }
        }
        Ok(Some(false))
    }

    /// The same for the first two of `those`, which are all of the `group`: nobody rejects them, and these kinds are not reported about them.
    fn between(
        &self,
        trials: &mut Trials,
        heard: &mut Heard,
        group: usize,
        those: &[(usize, &BTreeSet<usize>)],
        more: &mut usize,
    ) -> Result<Option<Between>, RepoError> {
        let index = self.index;
        let ops = &index.groups[group];
        let two = [those[0].0, those[1].0];
        let mut words = Words {
            chosen: ops
                .iter()
                .copied()
                .filter(|op| self.chosen.contains(op))
                .collect(),
            rejected: those.iter().map(|(op, _)| *op).collect(),
            ..Words::default()
        };
        for op in ops {
            let one = those.iter().find(|(one, _)| one == op);
            let kinds = one.map_or(self.demanded.get(op), |(_, without)| Some(*without));
            let kinds = kinds.into_iter().flatten();
            words.reported.extend(kinds.map(|kind| (*op, *kind)));
        }

        // How low and how high each author who contends can stand.
        let mut bounds: BTreeMap<usize, [i64; 2]> = BTreeMap::new();
        for op in ops {
            let author = index.authors[*op];
            let [rejected, passed] = self.counts.get(&author).copied().unwrap_or_default();
            let now = index.standing[author];
            bounds.insert(author, [now - passed, now + rejected]);
        }
        for (op, without) in those {
            let [low, high] = bounds.entry(index.authors[*op]).or_default();
            *low += self.votes.rejected.get(op).copied().unwrap_or(0);
            for kind in self.demanded.get(op).into_iter().flatten() {
                let times = self.votes.passed.get(&(*op, *kind)).copied().unwrap_or(0);
                match without.contains(kind) {
                    true => *high -= times,
                    // Once is enough.
                    false => *low += times.min(1),
                }
            }
        }
        let capped = |n: i64| n.clamp(-RELIABILITY_CAP, RELIABILITY_CAP);
        let authors = two.map(|op| index.authors[op]);
        let [[low, high], [other_low, other_high]] = authors.map(|a| bounds[&a].map(capped));
        let mut steps: Vec<[i64; 2]> = (low..=high).map(|n| [n, other_high]).collect();
        if authors[0] == authors[1] {
            steps = vec![[high; 2]];
        } else {
            steps.extend((other_low..other_high).rev().map(|n| [high, n]));
        }
        let mut standing = HashMap::clone(&trials.standing);
        let mut stand = |author: usize, n: i64| {
            standing.insert(index.names[author].to_owned(), n);
        };
        for (author, [low, _]) in &bounds {
            stand(*author, capped(*low));
        }

        let nothing = Words::default();
        let mut look = |step: &[i64; 2]| {
            for (author, n) in authors.into_iter().zip(step) {
                standing.insert(index.names[author].to_owned(), *n);
            }
            let Some(left) = more.checked_sub(1) else {
                return Ok(None);
            };
            *more = left;
            let (own, those) = (Some(&words), HashSet::new());
            trials.trial(
                heard,
                self.who,
                own,
                &nothing,
                Some(&standing),
                Some(&those),
            )
        };
        // The first of the two comes in front more and more, so where it does so is found by halves.
        let (mut first, mut last) = (0, steps.len() - 1);
        let mut ends = 0;
        while ends < 2 || last - first > 1 {
            let at = match ends {
                0 => first,
                1 => last,
                _ => first + (last - first) / 2,
            };
            let trial = match look(&steps[at])? {
                Some(trial) if !trial.differs => trial,
                found => return Ok(found.map(|_| Between::Differs)),
            };
            let whole = trial.first.iter();
            let front = whole.filter(|(n, _)| *n == group).map(|(_, op)| *op);
            let front: Vec<usize> = front.collect();
            if two.iter().all(|op| front.contains(op)) {
                return Ok(Some(Between::Together));
            }
            // Whoever is in front of both always is.
            let Some(front) = two.iter().position(|op| front.contains(op)) else {
                break;
            };
            match (ends, front) {
                (0, 1) | (1, 0) => ends += 1,
                (0 | 1, _) => break,
                (_, 0) => last = at,
                _ => first = at,
            }
        }
        Ok(Some(Between::Same))
    }
}

/// What there is between two operations that contend.
enum Between {
    Differs,
    Same,
    /// Both come first, as they do the same.
    Together,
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
    use std::cell::Cell;

    use avcs_core::identity::Keypair;
    use avcs_reducer::Limit;
    use serde_json::json;

    use super::*;
    use crate::finalize::common::Repo;
    use crate::read::OTHER_MAX;
    use crate::{
        Finalize, Refusal, Verdict, finalize, finalize_message, fold_view, fold_view_until,
    };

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

    fn asked(first: &BTreeSet<String>) -> Asked<'_> {
        Asked {
            first,
            others: false,
            known: const { &BTreeSet::new() },
        }
    }

    /// What there is to say about `people`.
    fn told(found: &Gathered, heard: &mut Heard, people: &[&str]) -> Answerable {
        let (now, open) = found.reduce(heard).unwrap();
        let people = people.iter().map(|p| p.to_string()).collect();
        let (seen, work) = (Seen::tree(&now), &mut Work::new());
        answerable(found, heard, (&now, &open), seen, asked(&people), work).unwrap()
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
            let (now, open) = found.reduce(&heard).unwrap();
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
            let everybody = names.map(String::from).into();
            let within = |heard: &mut Heard, room, work| {
                let open = &open;
                let seen = Seen::tree(&now);
                let limits = (room, work);
                answerable_within(&found, heard, (&now, open), seen, asked(&everybody), limits)
                    .unwrap()
                    .0
            };
            let all = within(&mut heard, KNOWN_BYTES, WORK);
            assert_eq!(within(&mut heard, 0, WORK), all, "{round}");
            assert!(all.unknown.is_empty(), "{round}");
            // With less work there is less to tell, but nothing else.
            let less = within(&mut heard, 0, 200);
            let told = |some: &BTreeSet<String>, whole: &BTreeSet<String>| {
                some.is_subset(whole)
                    && whole.difference(some).all(|n| less.unknown.contains_key(n))
            };
            assert!(told(&less.decided, &all.decided) && told(&less.passed, &all.passed));
            let answers = names.map(|n| all.decided.contains(n) || all.passed.contains(n));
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
        let told = told(&found, &mut heard, &["human:p"]);
        assert!(told.decided.contains("human:p"), "{told:?}");
    }

    /// What somebody said for an operation is looked at apart from what they said for all others.
    #[test]
    fn whoever_spoke_for_the_others_answers_for_it() {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let written = [
            (
                "x",
                json!({ "kind": "put_file", "path": "f", "blobOid": "blob_x" }),
                false,
            ),
            (
                "w",
                json!({ "kind": "put_file", "path": "f", "blobOid": "blob_x" }),
                false,
            ),
            (
                "v",
                json!({ "kind": "put_file", "path": "f", "blobOid": "blob_v" }),
                true,
            ),
            (
                "u",
                json!({ "kind": "put_file", "path": "f", "blobOid": "blob_u" }),
                true,
            ),
        ];
        let ops = written.map(|(oid, body, risky)| {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": oid }, "body": body,
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": { "changesBehavior": risky } });
            let mut op: Operation = serde_json::from_value(op).unwrap();
            op.oid = Some(oid.into());
            op
        });
        let blobs = ["x", "v", "u"].map(|n| (format!("blob_{n}"), n.as_bytes().to_vec()));
        let passes = |op: &str, kind: &str| -> Evidence {
            let e = json!({ "forOps": [op], "result": "pass", "kind": kind,
                "producedBy": { "kind": "human", "id": "human:p" }, "createdAt": "t" });
            serde_json::from_value(e).unwrap()
        };
        let chooses = |op: &str| -> Decision {
            let d = json!({ "conflictId": "c", "chosenOps": [op], "rejectedOps": [],
                "decidedBy": { "kind": "human", "id": "human:p" }, "reason": "r",
                "createdAt": "t" });
            serde_json::from_value(d).unwrap()
        };
        let mut policy = avcs_reducer::policy::default_policy("t");
        let mut lint = policy.rules[0].clone();
        lint.effect = avcs_objects::PolicyEffect::RequireEvidence {
            evidence: avcs_objects::EvidenceKind::Lint,
            result: EvidenceResult::Pass,
        };
        policy.rules.push(lint);
        let records = Records::new(Source::new(&r.store), &trust, "main");
        let found = Gathered::of(records, ops.to_vec(), blobs.into());
        let heard = |decisions: Vec<Decision>| {
            let evidence = [("v", "unit_test"), ("v", "lint"), ("u", "lint")];
            let evidence = evidence.map(|(op, kind)| passes(op, kind)).to_vec();
            let mut heard = Heard::of(evidence, decisions);
            heard.policy = policy.clone();
            heard
        };
        let tree = |heard: &Heard| found.reduce(heard).unwrap().0.tree_hash;
        let mut whole = heard(vec![chooses("x"), chooses("w")]);
        let now = tree(&whole);
        assert_eq!(tree(&heard(vec![chooses("x")])), now);
        assert_eq!(tree(&heard(vec![chooses("w")])), now);
        assert_ne!(tree(&heard(vec![])), now);
        let told = told(&found, &mut whole, &["human:p"]);
        assert!(told.decided.contains("human:p"), "{told:?}");
    }

    /// Operations that others are built on also contend where they changed the same lines.
    #[test]
    fn whoever_spoke_for_what_others_are_built_on_answers_for_it() {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let written: [(&str, &str, &[&str]); 4] = [
            ("base", "1\n2\n3\n4\n5\n", &[]),
            ("x", "x\n2\n3\n4\n5\n", &["base"]),
            ("y", "y\n2\n3\n4\n5\n", &["base"]),
            ("z", "", &["base", "x", "y"]),
        ];
        let ops = written.map(|(oid, _, deps)| {
            let blob = format!("blob_{oid}");
            let body = match oid {
                "base" => json!({ "kind": "put_file", "path": "f", "blobOid": blob }),
                "z" => json!({ "kind": "rename_file", "fromPath": "f", "path": "g" }),
                _ => json!({ "kind": "edit_file", "path": "f", "blobOid": blob,
                    "baseBlobOid": "blob_base" }),
            };
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" }, "body": body,
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 1, "createdAt": "t" });
            let mut op: Operation = serde_json::from_value(op).unwrap();
            op.oid = Some(oid.into());
            op
        });
        let blobs = written.map(|(oid, text, _)| (format!("blob_{oid}"), text.into()));
        let records = Records::new(Source::new(&r.store), &trust, "main");
        let found = Gathered::of(records, ops.to_vec(), blobs.into());
        let heard = |passed: &[&str]| {
            let passes = passed.iter().map(|op| {
                let e = json!({ "forOps": [op], "result": "pass", "kind": "unit_test",
                    "producedBy": { "kind": "human", "id": "human:p" }, "createdAt": "t" });
                serde_json::from_value(e).unwrap()
            });
            Heard::of(passes.collect(), Vec::new())
        };
        let tree = |heard: &Heard| found.reduce(heard).unwrap().0.tree_hash;
        let mut whole = heard(&["x", "y"]);
        let now = tree(&whole);
        assert_eq!(tree(&heard(&[])), now);
        assert!(["x", "y"].iter().any(|op| tree(&heard(&[op])) != now));
        let told = told(&found, &mut whole, &["human:p"]);
        assert!(told.passed.contains("human:p"), "{told:?}");
    }

    /// Operations of one author that contend with each other are looked at one by one.
    #[test]
    fn whoever_spoke_about_rivals_of_one_author_answers_for_it() {
        type Written<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, bool);
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let more = |name: &'static str, by| (name, name, by, Some("1"), true);
        let ways: [(Vec<Written>, Vec<&str>); 4] = [
            (
                vec![
                    ("v", "f", "ai:b", None, false),
                    ("w", "f", "ai:a", None, true),
                    ("x", "f", "ai:a", Some("1"), false),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                ],
                vec!["p lint a", "p - w", "p + w", "p - a", "p lint b"],
            ),
            (
                vec![
                    ("v", "f", "ai:b", None, false),
                    ("w", "f", "ai:a", Some("2"), false),
                    ("x", "f", "ai:a", Some("1"), false),
                    more("a", "ai:a"),
                    more("c", "ai:a"),
                ],
                vec!["q lint a", "q lint c", "p - w", "p - x", "p - a", "p - c"],
            ),
            (
                vec![
                    ("v", "f", "ai:b", Some("2"), false),
                    ("w", "f", "ai:a", Some("2"), true),
                    ("x", "f", "ai:a", Some("1"), false),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                    more("c", "ai:a"),
                ],
                vec![
                    "q lint b",
                    "p unit_test w",
                    "p lint w",
                    "p lint w",
                    "p - a",
                    "p - c",
                ],
            ),
            (
                vec![
                    ("v", "f", "ai:b", Some("2"), false),
                    ("w", "f", "ai:a", Some("2"), false),
                    ("x", "f", "ai:a", Some("1"), false),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                    more("c", "ai:a"),
                ],
                vec![
                    "q build v",
                    "p typecheck w",
                    "q unit_test w",
                    "q unit_test v",
                    "p lint a",
                    "p build w",
                ],
            ),
        ];
        for (n, (written, said)) in ways.into_iter().enumerate() {
            let ops = written.iter().map(|(oid, path, by, content, risky)| {
                let body = match content {
                    Some(blob) => json!({ "kind": "put_file", "path": path, "blobOid": blob }),
                    None => json!({ "kind": "delete_file", "path": path }),
                };
                let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": path }, "body": body,
                    "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                    "effects": { "changesBehavior": risky } });
                let mut op: Operation = serde_json::from_value(op).unwrap();
                op.oid = Some(oid.to_string());
                op
            });
            let blobs = ["1", "2"].map(|b| (b.to_owned(), b.as_bytes().to_vec()));
            let (mut evidence, mut decisions) = (Vec::new(), Vec::new());
            for (at, said) in said.iter().enumerate() {
                let words: Vec<&str> = said.split(' ').collect();
                let (by, op) = (format!("human:{}", words[0]), [words[2]]);
                let by = json!({ "kind": "human", "id": by });
                let (mut chosen, mut rejected) = (vec![], vec![]);
                match words[1] {
                    "+" => chosen.extend(op),
                    "-" => rejected.extend(op),
                    kind => {
                        let e = json!({ "forOps": op, "result": "pass", "kind": kind,
                            "producedBy": by, "createdAt": "t" });
                        evidence.push(serde_json::from_value::<Evidence>(e).unwrap());
                        continue;
                    }
                }
                let d = json!({ "conflictId": "c", "chosenOps": chosen, "rejectedOps": rejected,
                    "decidedBy": by, "reason": "r", "createdAt": at.to_string() });
                decisions.push(serde_json::from_value::<Decision>(d).unwrap());
            }
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops.collect(), blobs.into());
            let mut heard = Heard::of(evidence, decisions);
            // It is found by that alone, whatever else is looked at.
            let (now, open) = found.reduce(&heard).unwrap();
            let index = Index::new(&found, &heard, &overlapping(&now, &open)).unwrap();
            let limits = (KNOWN_BYTES, WORK);
            let seen = Seen::tree(&now);
            let edited = orders::Edited::default();
            let mut trials = Trials::new(&found, &heard, &index, (&seen, &edited), limits);
            let mut people = index.people.iter();
            let who = people.position(|names| names.iter().any(|name| name == "human:p"));
            let who = who.unwrap();
            trials.first = first_of(&now, &index);
            let favouring = Favouring::of(who, &heard, &index);
            let mut within = |more: &mut usize| {
                favouring_matters(&mut trials, &mut heard, who, &favouring, more).unwrap()
            };
            let mut left = TRIALS;
            assert_eq!(within(&mut left), Some(true), "{n}");
            // It is not found out with less to look at than that takes.
            let took = TRIALS - left;
            assert!(took > 0, "{n}");
            assert_eq!(within(&mut { took }), Some(true), "{n}");
            assert_eq!(within(&mut { took - 1 }), None, "{n}");
            // Neither with less work than it is to put together what is looked at.
            let within = |trials: &mut Trials, heard: &mut Heard| {
                favouring_matters(trials, heard, who, &favouring, &mut { TRIALS }).unwrap()
            };
            (trials.looking, trials.reducing, trials.left) = (0, 0, WORK);
            PUT_TOGETHER.set(0);
            assert_eq!(within(&mut trials, &mut heard), Some(true), "{n}");
            let work = WORK - trials.left;
            let count = PUT_TOGETHER.get() as u64;
            assert!(work >= count && (count > 0) == (n < 3), "{n}: {count}");
            if let Some(less) = work.checked_sub(1) {
                trials.left = less;
                assert_eq!(within(&mut trials, &mut heard), None, "{n}");
            }
            let told = told(&found, &mut heard, &["human:p"]);
            let mut who = told.decided.iter().chain(&told.passed);
            assert!(who.any(|name| name == "human:p"), "{n}: {told:?}");
        }
    }

    /// What somebody said is looked at together with how high and how low authors can stand by it.
    #[test]
    fn whoever_spoke_about_what_is_between_answers_for_it() {
        type Written<'a> = (&'a str, &'a str, &'a str, &'a str);
        // Those that are about no file of the tree lack a test.
        let more = |oid: &'static str, by| (oid, by, "", "");
        let ways: [(Vec<Written>, Vec<&str>); 5] = [
            (
                vec![
                    ("w", "ai:c", "risky", "2"),
                    ("x", "ai:b", "put", "1"),
                    ("y", "ai:a", "put", "1"),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                    more("c", "ai:c"),
                ],
                vec![
                    "p unit_test w",
                    "q - c",
                    "q unit_test x",
                    "p unit_test y",
                    "q unit_test a",
                    "q unit_test b",
                    "p lint x",
                ],
            ),
            (
                vec![
                    ("w", "ai:a", "put", "1"),
                    ("x", "ai:c", "put", "2"),
                    ("y", "ai:c", "put", "2"),
                    ("z", "ai:b", "put", "1"),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                ],
                vec![
                    "p - y", "p - x", "p lint w", "p lint z", "p lint w", "q - y", "q lint z",
                    "q - a", "q lint b", "q lint a",
                ],
            ),
            (
                vec![
                    ("w", "ai:c", "edit", "x\n2\n"),
                    ("x", "ai:a", "edit", "y\n2\n"),
                    ("y", "ai:c", "edit", "1\nx\n"),
                    ("z", "ai:b", "edit", "1\nx\n"),
                    more("b", "ai:b"),
                    more("c", "ai:c"),
                ],
                vec!["p - y", "p lint x", "q - c", "p lint b", "p - y"],
            ),
            (
                vec![
                    ("x", "ai:a", "edit", "1\ny\n"),
                    ("y", "ai:c", "edit", "y\n2\n"),
                    ("z", "ai:b", "edit", "1\ny\n"),
                    more("a", "ai:a"),
                    more("c", "ai:c"),
                ],
                vec![
                    "p lint z", "p lint x", "p lint c", "q lint a", "q - a", "p - x", "p - x",
                ],
            ),
            (
                vec![
                    ("w", "ai:b", "edit", "1\ny\n"),
                    ("x", "ai:a", "edit", "y\n2\n"),
                    ("y", "ai:b", "edit", "y\n2\n"),
                    ("z", "ai:a", "edit", "1\ny\n"),
                    more("a", "ai:a"),
                    more("b", "ai:b"),
                ],
                vec![
                    "p lint a",
                    "p lint w",
                    "p - z",
                    "q - b",
                    "p lint x",
                    "p - x",
                    "q unit_test b",
                    "q lint x",
                    "q - a",
                ],
            ),
        ];
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        for (n, (written, said)) in ways.into_iter().enumerate() {
            let mut blobs = HashMap::from([("".to_owned(), b"1\n2\n".to_vec())]);
            let ops = written.iter().map(|(oid, by, how, content)| {
                blobs.insert(
                    content.to_string(),
                    match *how {
                        "" => b"1\n2\n".to_vec(),
                        _ => content.as_bytes().to_vec(),
                    },
                );
                let path = if how.is_empty() { oid } else { "f" };
                let body = match *how {
                    "edit" => json!({ "kind": "edit_file", "path": path, "blobOid": content,
                        "baseBlobOid": "" }),
                    _ => json!({ "kind": "put_file", "path": path, "blobOid": content }),
                };
                let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": path }, "body": body,
                    "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                    "effects": { "changesBehavior": how.is_empty() || *how == "risky" } });
                let mut op: Operation = serde_json::from_value(op).unwrap();
                op.oid = Some(oid.to_string());
                op
            });
            let ops: Vec<Operation> = ops.collect();
            let (mut evidence, mut decisions) = (Vec::new(), Vec::new());
            for (at, said) in said.iter().enumerate() {
                let words: Vec<&str> = said.split(' ').collect();
                let by = json!({ "kind": "human", "id": format!("human:{}", words[0]) });
                if words[1] == "-" {
                    let d = json!({ "conflictId": "c", "chosenOps": [], "rejectedOps": [words[2]],
                        "decidedBy": by, "reason": "r", "createdAt": at.to_string() });
                    decisions.push(serde_json::from_value::<Decision>(d).unwrap());
                } else {
                    let e = json!({ "forOps": [words[2]], "result": "pass", "kind": words[1],
                        "producedBy": by, "createdAt": at.to_string() });
                    evidence.push(serde_json::from_value::<Evidence>(e).unwrap());
                }
            }
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, blobs);
            let mut heard = Heard::of(evidence, decisions);
            let told = told(&found, &mut heard, &["human:p"]);
            let mut who = told.decided.iter().chain(&told.passed);
            assert!(who.any(|name| name == "human:p"), "{n}: {told:?}");
        }
    }

    /// Whatever part of what somebody said is left out, it is found that the lines of a file are others
    /// then, or it is not found out about them.
    #[test]
    fn whoever_spoke_about_edits_answers_for_every_order_of_them() {
        // What is about another file lacks a test.
        type Written<'a> = (&'a str, &'a str, &'a str, &'a str);
        let more = |oid: &'static str, by| (oid, by, "", "");
        let ways: [(Vec<Written>, Vec<&str>); 3] = [
            (
                vec![
                    ("761", "ai:0", "edit_file risky", "x\nx\n"),
                    ("233", "ai:1", "edit_file risky", "1\ny\n"),
                    ("664", "ai:1", "edit_file", "x\nx\n"),
                    ("419", "ai:2", "edit_file", "x\nx\n"),
                    ("650", "ai:0", "edit_file", "x\n2\n"),
                    ("507", "ai:0", "edit_file", "y\n2\n"),
                    more("969", "ai:1"),
                    more("774", "ai:0"),
                ],
                vec![
                    "p lint 650",
                    "r lint 761",
                    "r - 650",
                    "r lint 969",
                    "q - 774",
                    "r unit_test 761",
                    "q e2e_test 761",
                    "q lint 664",
                    "r lint 761",
                    "r - 650",
                ],
            ),
            (
                vec![
                    ("195", "ai:1", "edit_file", "1\ny\n"),
                    ("840", "ai:1", "edit_file risky", "x\nx\n"),
                    ("960", "ai:2", "edit_file risky", "1\ny\n"),
                    ("423", "ai:0", "edit_file", "1\ny\n"),
                    ("650", "ai:2", "edit_file", "1\nx\n"),
                    ("338", "ai:1", "edit_file", "1\nx\n"),
                    ("373", "ai:0", "edit_file", "1\ny\n"),
                    ("940", "ai:0", "edit_file", "y\n2\n"),
                ],
                vec![
                    "r unit_test 195",
                    "r - 960",
                    "r lint 423",
                    "r - 338",
                    "r e2e_test 840",
                    "r - 195",
                ],
            ),
            (
                vec![
                    ("234", "ai:1", "edit_file risky", "1\nx\n"),
                    ("883", "ai:1", "edit_file", "1\ny\n"),
                    ("578", "ai:0", "edit_file", "1\ny\n"),
                    ("700", "ai:1", "edit_file", "y\n2\n"),
                    ("262", "ai:0", "edit_file", "y\n2\n"),
                    more("373", "ai:0"),
                ],
                vec![
                    "q lint 578",
                    "r - 700",
                    "r - 234",
                    "p - 578",
                    "r lint 234",
                    "r - 373",
                ],
            ),
        ];
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        for (n, (written, said)) in ways.into_iter().enumerate() {
            let base = "1\n2\n";
            let mut blobs = HashMap::from([(base.to_owned(), base.into())]);
            let mut ops = Vec::new();
            for (oid, by, how, content) in written {
                let (kind, content, path) = match how.split(' ').next().unwrap() {
                    "" => ("put_file", base, oid),
                    kind => (kind, content, "f"),
                };
                blobs.insert(content.to_owned(), content.into());
                let mut body = json!({ "kind": kind, "path": path, "blobOid": content });
                if kind == "edit_file" {
                    body["baseBlobOid"] = json!(base);
                }
                let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": path }, "body": body,
                    "causalDeps": [], "declaredPurpose": "p", "lamport": ops.len() + 1,
                    "createdAt": "t",
                    "effects": { "changesBehavior": how.is_empty() || how.ends_with("risky") } });
                let mut op: Operation = serde_json::from_value(op).unwrap();
                op.oid = Some(oid.to_owned());
                ops.push(op);
            }
            let (mut evidence, mut decisions) = (Vec::new(), Vec::new());
            for (at, said) in said.iter().enumerate() {
                let words: Vec<&str> = said.split(' ').collect();
                let by = json!({ "kind": "human", "id": format!("human:{}", words[0]) });
                if words[1] == "-" {
                    let d = json!({ "conflictId": "c", "chosenOps": [], "rejectedOps": [words[2]],
                        "decidedBy": by, "reason": "r", "createdAt": format!("{at:02}") });
                    decisions.push(serde_json::from_value::<Decision>(d).unwrap());
                } else {
                    let e = json!({ "forOps": [words[2]], "result": "pass", "kind": words[1],
                        "producedBy": by, "createdAt": format!("{at:02}") });
                    evidence.push(serde_json::from_value::<Evidence>(e).unwrap());
                }
            }
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, blobs);
            let mut heard = Heard::of(evidence, decisions);
            let result = told(&found, &mut heard, &["human:r"]);
            let mut who = result.decided.iter().chain(&result.passed);
            assert!(who.any(|name| name == "human:r"), "{n}: {result:?}");

            // It is not found out with less to look at than that takes, nor with less work.
            let (now, open) = found.reduce(&heard).unwrap();
            let index = Index::new(&found, &heard, &overlapping(&now, &open)).unwrap();
            let seen = Seen::tree(&now);
            let edited = orders::Edited::of(&now, &heard, &index);
            let mut trials = Trials::new(&found, &heard, &index, (&seen, &edited), (0, WORK));
            let who = index.people.iter().position(|names| names[0] == "human:r");
            let mut within = |work: u64, more: usize| {
                trials.left = work;
                let matters =
                    orders::orders_matter(&mut trials, &mut heard, who.unwrap(), &mut { more });
                (matters.unwrap(), work - trials.left)
            };
            let (matters, took) = within(WORK, TRIALS);
            assert_eq!(matters, Some(true), "{n}");
            assert_eq!(within(took, TRIALS).0, Some(true), "{n}");
            assert_eq!(within(took - 1, TRIALS).0, None, "{n}");
            assert_eq!(within(WORK, 0).0, None, "{n}");
        }
    }

    /// Nothing is put together for whom there is no work left, and it stops where it is told to.
    #[test]
    fn what_somebody_said_is_put_together_only_to_look_at_it() {
        let (mut ops, _) = passed_once(60);
        for op in &mut ops {
            let body = json!({ "kind": "put_file", "path": "f", "blobOid": "blob" });
            op.body = serde_json::from_value(body).unwrap();
        }
        put_together_only_to_look_at_it(&ops);
        // The same where one author wrote all of them but the last, and a person has to choose.
        for (n, op) in ops.iter_mut().enumerate().take(20) {
            let body = json!({ "kind": "delete_file", "path": "f", "baseBlobOid": n.to_string() });
            op.body = serde_json::from_value(body).unwrap();
            op.actor.id = "ai:0".into();
        }
        ops.truncate(21);
        ops[20].body.path = Some("g".into());
        ops.push(Operation {
            oid: Some("operation_g".into()),
            ..ops[0].clone()
        });
        ops[21].body.path = Some("g".into());
        put_together_only_to_look_at_it(&ops);
    }

    fn put_together_only_to_look_at_it(ops: &[Operation]) {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let evidence = ops.iter().map(|op| {
            let e = json!({ "forOps": [op.oid], "result": "pass", "kind": "unit_test",
                "producedBy": { "kind": "human", "id": "human:p" }, "createdAt": "t" });
            serde_json::from_value::<Evidence>(e).unwrap()
        });
        let evidence: Vec<Evidence> = evidence.collect();
        let (asked_for, before, most) = <(Cell<usize>, Cell<usize>, Cell<usize>)>::default();
        // What comes of it if it is told to stop when it asks for that many times.
        let within = |work: u64, times: usize| {
            asked_for.set(0);
            let stop = || {
                let count = PUT_TOGETHER.get();
                most.set(most.get().max(count - before.replace(count).min(count)));
                asked_for.replace(asked_for.get() + 1) >= times
            };
            let records = Records::new(Source::until(&r.store, &stop), &trust, "main");
            let blobs = HashMap::from([("blob".to_owned(), b"1".to_vec())]);
            let found = Gathered::of(records, ops.to_vec(), blobs.clone());
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let everything = Gathered::of(records, ops.to_vec(), blobs);
            let mut heard = Heard::of(evidence.clone(), Vec::new());
            let (now, open) = everything.reduce(&heard).unwrap();
            let people = BTreeSet::from(["human:p".to_owned()]);
            PUT_TOGETHER.set(0);
            asked_for.set(0);
            let told = answerable_within(
                &found,
                &mut heard,
                (&now, &open),
                Seen::tree(&now),
                asked(&people),
                (KNOWN_BYTES, work),
            );
            (told, PUT_TOGETHER.get())
        };
        let (told, count) = within(0, usize::MAX);
        assert!(told.unwrap().0.unknown.contains_key("human:p"));
        assert_eq!(count, 0);
        let (told, count) = within(WORK, usize::MAX);
        assert!(told.is_ok() && count > ops.len(), "{count}");
        // It asks again before it puts together the next.
        assert_eq!(most.get(), 1);
        let all = asked_for.get();
        for times in (0..all).step_by(1 + all / 40) {
            let (told, _) = within(WORK, times);
            assert!(told.unwrap_err().is_stopped(), "{times}");
            assert_eq!(asked_for.get(), times + 1);
        }
    }

    /// To reduce is more work the more operations others are built on.
    #[test]
    fn what_operations_are_built_on_is_work() {
        let r = Repo::new();
        let trust = Trust::load(&r.store).unwrap();
        let reducing = |deps: usize| {
            let (mut ops, heard) = passed_once(20);
            let names: Vec<String> = ops.iter().filter_map(|op| op.oid.clone()).collect();
            ops[19].causal_deps = names[..deps].to_vec().into();
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, HashMap::new());
            let index = Index::new(&found, &heard, &[]).unwrap();
            Trials::new(
                &found,
                &heard,
                &index,
                (&Seen::Tree(String::new()), &orders::Edited::default()),
                (0, WORK),
            )
            .reducing
        };
        assert_eq!(reducing(15), reducing(0) + 15);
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
        for (count, expected) in [(TRIALS / 4, false), (TRIALS + 1, true)] {
            // About files that are renamed from one to the next.
            let (mut ops, mut heard) = passed_once(count);
            for (n, op) in ops.iter_mut().enumerate() {
                let body = json!({ "kind": "rename_file", "fromPath": n.to_string(),
                    "path": (n + 1).to_string() });
                op.body = serde_json::from_value(body).unwrap();
            }
            let records = Records::new(Source::new(&r.store), &trust, "main");
            let found = Gathered::of(records, ops, HashMap::new());
            let told = told(&found, &mut heard, &["human:p", "human:q"]);
            let unknown = |name: &str| told.unknown.get(name).copied();
            assert_eq!(unknown("human:p"), expected.then_some(false), "{count}");
            assert!(!told.passed.contains("human:p"));
        }

        // What is known about the tree does not take up more than there is room for.
        let (ops, mut heard) = passed_once(20);
        let records = Records::new(Source::new(&r.store), &trust, "main");
        let found = Gathered::of(records, ops, HashMap::new());
        let tree = found.reduce(&heard).unwrap().0.tree_hash;
        let index = Index::new(&found, &heard, &[]).unwrap();
        let seen = Seen::Tree(tree.clone());
        let edited = orders::Edited::default();
        let mut trials = Trials::new(&found, &heard, &index, (&seen, &edited), (2_000, WORK));
        for op in 0..20 {
            let own = Words {
                reported_any: HashSet::from([op]),
                ..Words::default()
            };
            let nothing = Words::default();
            let who = index.evidence[0];
            trials
                .differs(&mut heard, who, Some(&own), &nothing, false)
                .unwrap();
        }
        let size: usize = trials.known.keys().map(Effect::footprint).sum();
        assert!(size > 0 && size <= 2_000, "{size}");
        assert_eq!(trials.room, 2_000 - size);
        assert!(trials.known.len() < 20);
    }

    /// The verdict on `main` as it is now, approved by `by`.
    fn approved_by(r: &Repo, by: &[(&str, &Keypair)], key: &Keypair) -> Verdict {
        approved_without(r, None, by, key)
    }

    /// The same with an operation that is not in the history.
    fn approved_without(
        r: &Repo,
        out: Option<&str>,
        by: &[(&str, &Keypair)],
        key: &Keypair,
    ) -> Verdict {
        let tree = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
        let statuses = &tree.reduction.statuses;
        let ops = statuses.keys().map(String::as_str);
        let ops: Vec<&str> = ops.filter(|op| Some(*op) != out).collect();
        let checkpoint = r.checkpoint(&ops, &tree.reduction.tree_hash);
        let parent = r.store.get_ref("head:main").unwrap();
        for (by, key) in by {
            let mut approval = json!({ "type": "approval", "checkpointOid": checkpoint, "by": by,
                "verdict": "approve", "createdAt": "1" });
            if let Some(head) = &parent {
                approval["replaces"] = json!(head);
            }
            r.put(approval, Some(key));
        }
        let message = finalize_message("main", &checkpoint, parent.as_deref());
        let signature = avcs_core::identity::sign_message(&key.private_key, &message).unwrap();
        let request = Finalize {
            view: "main",
            checkpoint: &checkpoint,
            parent: parent.as_deref(),
            by: "human:m",
            signature: Some(&signature),
        };
        finalize(&r.store, &request).unwrap()
    }

    #[test]
    fn who_said_little_is_looked_at_before_who_said_a_lot() {
        let r = Repo::new();
        r.protection(json!({ "requiredApprovals": 1 }));
        let ai = r.member("ai:a", "proposer");
        let maintainer = r.member("human:m", "maintainer");
        let [much, little] = ["human:a", "human:z"].map(|by| (by, r.member(by, "reviewer")));
        let changes = r.risky("x", "ai:a", Some(&ai));
        let ops: Vec<String> = (0..12)
            .map(|n| r.write(&n.to_string(), "ai:a", Some(&ai), json!({})))
            .collect();
        let start = approved_by(&r, &[("human:m", &maintainer)], &maintainer);
        assert_eq!(start, Verdict::Finalized);
        // Both said something that makes no difference, and the maintainer something that does.
        r.passes(&ops[0], little.0, Some(&little.1));
        for op in &ops {
            r.passes(op, much.0, Some(&much.1));
        }
        r.put(
            json!({ "type": "decision", "conflictId": "c", "chosenOps": [changes],
                "rejectedOps": [], "decidedBy": { "kind": "human", "id": "human:m" },
                "reason": "r", "createdAt": "t" }),
            Some(&maintainer),
        );
        let within = |work, by: &[&(&str, Keypair)]| {
            let by: Vec<(&str, &Keypair)> = by.iter().map(|(by, key)| (*by, key)).collect();
            let head = r.store.get_ref("head:main").unwrap().unwrap();
            OTHER_WORK.set(work);
            let verdict = approved_by(&r, &by, &maintainer);
            OTHER_WORK.set(None);
            r.store.set_ref("head:main", &head).unwrap();
            verdict
        };
        let refused = |verdict| match verdict {
            Verdict::Refused(Refusal::Unclear { others, .. }) => others.count,
            verdict => panic!("{verdict:?}"),
        };
        assert_eq!(refused(within(Some(0), &[&much])), 1);
        let enough = |by: &[&(&str, Keypair)]| {
            let mut work = (0..).step_by(20);
            work.find(|w| within(Some(*w), by) == Verdict::Finalized)
                .unwrap()
        };
        // It takes no more with somebody who said a lot, whose approval does not count then.
        let alone = enough(&[&much]);
        assert_eq!(refused(within(Some(0), &[&little])), 2);
        let first = enough(&[&little]);
        assert!(first > 0 && first < alone, "{first} {alone}");
        assert_eq!(within(None, &[]), Verdict::Finalized);
    }

    #[test]
    fn whose_word_about_what_leaves_is_not_found_out_does_not_approve_it() {
        let r = Repo::new();
        r.protection(json!({ "requiredApprovals": 1 }));
        let [ai, other, ci] = ["ai:a", "ai:b", "ci:x"].map(|by| r.member(by, "proposer"));
        let reviewer = r.member("human:r", "reviewer");
        let maintainer = r.member("human:m", "maintainer");
        r.write("a", "ai:a", Some(&ai), json!({}));
        let stays = r.write("b", "ai:a", Some(&ai), json!({}));
        let start = approved_by(&r, &[("human:m", &maintainer)], &maintainer);
        assert_eq!(start, Verdict::Finalized);
        let new = r.write_blob("a", &r.blob("new"), &[], &ai);
        r.passes(&new, "ci:x", Some(&ci));
        r.write("c", "ai:b", Some(&other), json!({}));
        // It makes no difference.
        r.passes(&stays, "human:r", Some(&reviewer));
        let within = |work| {
            OTHER_WORK.set(work);
            let verdict = approved_by(&r, &[("human:r", &reviewer)], &maintainer);
            OTHER_WORK.set(None);
            verdict
        };
        let refused = within(Some(0));
        let unclear = matches!(refused, Verdict::Refused(Refusal::Unclear { .. }));
        assert!(unclear, "{refused:?}");
        assert_eq!(within(None), Verdict::Finalized);
    }

    /// What leaves is looked at in the history and in the whole view, if that has more.
    #[test]
    fn what_leaves_is_looked_at_twice_with_a_share_for_each() {
        for more in [false, true] {
            let r = Repo::new();
            r.protection(json!({ "requiredApprovals": 1 }));
            let ai = r.member("ai:a", "proposer");
            let [reviewer, second] = ["human:r", "human:w"].map(|by| r.member(by, "reviewer"));
            let maintainer = r.member("human:m", "maintainer");
            let leaves = r.write("a", "ai:a", Some(&ai), json!({}));
            let stays = r.write("b", "ai:a", Some(&ai), json!({}));
            let start = approved_by(&r, &[("human:m", &maintainer)], &maintainer);
            assert_eq!(start, Verdict::Finalized);
            let out = more.then(|| r.risky("c", "ai:a", Some(&ai)));
            r.put(
                json!({ "type": "decision", "conflictId": "c", "chosenOps": [],
                    "rejectedOps": [leaves], "decidedBy": { "kind": "human", "id": "human:w" },
                    "reason": "r", "createdAt": "1" }),
                Some(&second),
            );
            r.passes(&stays, "human:r", Some(&reviewer));
            SHARED.take();
            let by = [("human:r", &reviewer)];
            let verdict = approved_without(&r, out.as_deref(), &by, &maintainer);
            assert_eq!(verdict, Verdict::Finalized);
            let shared = SHARED.take();
            if !more {
                assert_eq!((shared.len(), shared[0].0), (2, WORK / 2));
                continue;
            }
            let [(first, left), (then, last), (review, _)] = shared[..] else {
                panic!("{shared:?}");
            };
            assert_eq!(first, WORK / 4);
            // Each is there for the next as far as it is not used.
            assert_eq!(then, WORK / 4 + left);
            assert_eq!(review, WORK / 2 + last);
        }
    }

    /// All that is asked for one judgment, which is not about whoever is known already.
    #[test]
    fn what_leaves_and_what_changed_the_head_share_the_work() {
        let spent = |also: bool| {
            let r = Repo::new();
            r.protection(json!({ "requiredApprovals": 1 }));
            let ai = r.member("ai:a", "proposer");
            let [reviewer, second] = ["human:r", "human:w"].map(|by| r.member(by, "reviewer"));
            let maintainer = r.member("human:m", "maintainer");
            let leaves = r.write("a", "ai:a", Some(&ai), json!({}));
            let stays = r.write("b", "ai:a", Some(&ai), json!({}));
            let start = approved_by(&r, &[("human:m", &maintainer)], &maintainer);
            assert_eq!(start, Verdict::Finalized);
            r.put(
                json!({ "type": "decision", "conflictId": "c", "chosenOps": [],
                    "rejectedOps": [leaves], "decidedBy": { "kind": "human", "id": "human:w" },
                    "reason": "r", "createdAt": "1" }),
                Some(&second),
            );
            r.passes(&stays, "human:r", Some(&reviewer));
            let mut by = vec![("human:r", &reviewer)];
            by.extend(also.then_some(("human:w", &second)));
            SHARED.take();
            assert_eq!(approved_by(&r, &by, &maintainer), Verdict::Finalized);
            SHARED.take()
        };
        let shared = spent(false);
        let [(before, between), (then, after)] = shared[..] else {
            panic!("{shared:?}");
        };
        // What the first one leaves of its half is there for the second one.
        assert_eq!((before, WORK / 2 + between), (WORK / 2, then));
        assert!(before > between && then > after, "{shared:?}");
        // Whoever is found by what leaves is not looked at again.
        let [(before, between), (then, last)] = spent(true)[..] else {
            panic!();
        };
        assert!(before - between > shared[0].0 - shared[0].1);
        assert_eq!(then - last, shared[1].0 - after);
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
