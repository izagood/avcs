//! What has changed about a protected head since it was finalized.

use std::collections::{BTreeSet, HashMap, HashSet};

use avcs_objects::{Decision, Evidence, EvidenceKind, EvidenceResult, Operation, RoleName};
use avcs_reducer::policy::compute_reliability;
use avcs_reducer::{contenders, keys_of, verdicts};

use crate::read::{Source, if_present, read, typed};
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

/// What members reported to pass about the operations `head` and signed with a key that was revoked
/// since, as far as a reduction needs it. `records` counts how much memory that takes up.
fn revoked_passes(
    records: &mut Records,
    head: &HashSet<String>,
) -> Result<Vec<Evidence>, RepoError> {
    let (store, trust) = (records.store, records.trust);
    let mut passes = Vec::new();
    if !trust.has_revoked() {
        return Ok(passes);
    }
    for oid in store.list_oids(Some("evidence"))? {
        let obj = match if_present(read(store, &oid)) {
            // It would not have counted before either.
            Err(RepoError::Malformed { .. }) => continue,
            obj => obj?,
        };
        if let Some(obj) = obj
            && obj.str_field("result") == Some(EvidenceResult::Pass.as_str())
            && trust.counted(&oid, &obj, &RoleName::Proposer)
            && let Ok(mut pass) = typed(&oid, &obj)
            && let Some(bytes) = cut(&mut pass, |op| head.contains(op))
        {
            records.hold_revoked(bytes, &oid, &obj)?;
            passes.push(pass);
        }
    }
    Ok(passes)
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
    let passes = revoked_passes(&mut held, head)?;
    let mut review = Review::default();
    if passes.is_empty() && tree.is_none() {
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

    let (passes, lifting) = by_others(&found.records, &found.ops, passes)?;
    let extra = not_replaced(&found.ops, &heard, passes, lifting);
    let decided = |d: &Decision| named_in(d).any(|op| head.contains(op));
    let may_differ = !review.changed_by.is_empty()
        || heard.decisions.iter().any(decided)
        || heard.evidence.iter().any(|e| !e.for_ops.is_empty());
    if !(tree.is_some() && may_differ) && extra.is_none() {
        return Ok(review);
    }
    let (now, _) = found.reduce(&heard)?;
    if tree == Some(now.tree_hash.as_str()) {
        review.changed_by.clear();
    } else if tree.is_some() {
        let [decided, passed] = answerable(&found, &mut heard, &now.tree_hash)?;
        review.changed_by.extend(decided);
        review.passed_by = passed;
    }
    let Some((passes, lifting)) = extra else {
        return Ok(review);
    };
    let passed: HashSet<String> = {
        let ops = passes.iter().flat_map(|e| &e.for_ops);
        ops.chain(lifting.iter().map(|(_, op)| op))
            .cloned()
            .collect()
    };
    let offset = heard.evidence.len();
    heard.evidence.extend(passes);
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
            || (passed.contains(oid) && keys_of(op)?.iter().any(is_other))
        {
            weakened.push(oid.to_owned());
        }
    }
    if weakened.is_empty() {
        weakened.extend(passed);
    }
    weakened.sort();
    review.weakened = weakened.into_iter().collect();
    Ok(review)
}

/// Whether `e` can make an operation count for more.
fn is_pass(e: &Evidence) -> bool {
    e.result == EvidenceResult::Pass && e.from_untrusted_runner != Some(true)
}

/// Operations by their place in [`Gathered::ops`], and who says what about them.
struct Index<'a> {
    ops: HashMap<&'a str, usize>,
    /// What the decisions come down to.
    verdicts: Vec<Option<bool>>,
    /// The groups of [`contenders`], and which of them each operation is part of.
    groups: Vec<Vec<usize>>,
    of: Vec<Vec<usize>>,
    /// Everybody once, under all their names.
    people: Vec<Vec<String>>,
    /// Who made each decision and each piece of evidence.
    decisions: Vec<usize>,
    evidence: Vec<usize>,
    /// Of each piece of evidence that [passes](is_pass) something, its kind. Those that count the
    /// same for a score are one.
    kinds: Vec<Option<usize>>,
}

impl<'a> Index<'a> {
    fn new(found: &'a Gathered, heard: &Heard) -> Result<Self, RepoError> {
        let trust = found.records.trust;
        let places = found.ops.iter().enumerate();
        let places = places.filter_map(|(i, op)| Some((op.oid.as_deref()?, i)));
        let ops: HashMap<&str, usize> = places.collect();
        let mut decided = vec![None; found.ops.len()];
        for (op, verdict) in verdicts(&heard.decisions, &heard.authority) {
            if let Some(&op) = ops.get(op) {
                decided[op] = Some(verdict);
            }
        }
        let mut of = vec![Vec::new(); found.ops.len()];
        let mut groups = Vec::new();
        for group in contenders(&found.ops, found.records.store.stop())? {
            let group: Vec<usize> = group.iter().map(|op| ops[op.as_str()]).collect();
            for &op in &group {
                of[op].push(groups.len());
            }
            groups.push(group);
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
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut kinds = Vec::new();
        for e in &heard.evidence {
            let kind = match e.kind.as_str() {
                kind if kind.ends_with("test") => "test",
                kind => kind,
            };
            let next = seen.len();
            kinds.push(is_pass(e).then(|| *seen.entry(kind).or_insert(next)));
        }
        Ok(Self {
            ops,
            verdicts: decided,
            groups,
            of,
            people,
            decisions,
            evidence,
            kinds,
        })
    }

    /// The places of `ops`, as far as they have one.
    fn places<'s>(&'s self, ops: &'s [String]) -> impl Iterator<Item = usize> + 's {
        ops.iter()
            .filter_map(|op| self.ops.get(op.as_str()).copied())
    }
}

/// What is said about operations.
#[derive(Default)]
struct Words {
    chosen: HashSet<usize>,
    rejected: HashSet<usize>,
    /// That they passed, with the kind of the evidence.
    passed: HashSet<(usize, usize)>,
    /// That they passed, whatever the kind.
    passed_any: HashSet<usize>,
}

impl Words {
    /// What `who` says that has a say in what counts.
    fn of(who: usize, heard: &Heard, index: &Index) -> Self {
        let mut words = Self::default();
        let decisions = heard.decisions.iter().zip(&index.decisions);
        for (d, _) in decisions.filter(|(_, by)| **by == who) {
            // What others were built on is history, whatever is decided about it.
            let counts =
                |op: &usize, said| index.verdicts[*op] == Some(said) && !index.of[*op].is_empty();
            let chosen = index.places(&d.chosen_ops);
            words.chosen.extend(chosen.filter(|op| counts(op, true)));
            let rejected = index.places(&d.rejected_ops);
            words
                .rejected
                .extend(rejected.filter(|op| counts(op, false)));
        }
        for (i, e) in heard.evidence.iter().enumerate() {
            if index.evidence[i] == who
                && let Some(kind) = index.kinds[i]
            {
                let ops = index.places(&e.for_ops);
                let ops = ops.filter(|op| index.verdicts[*op] != Some(false));
                words.passed.extend(ops.map(|op| (op, kind)));
            }
        }
        words
    }

    /// Add what comes down to the same: that something contends with what is accepted and is
    /// rejected, or the other way round.
    fn add_alike(&mut self, index: &Index) {
        let up: HashSet<usize> = self.passed.iter().map(|(op, _)| *op).collect();
        let up: HashSet<usize> = up.union(&self.chosen).copied().collect();
        let rivals = |ops: &HashSet<usize>| -> HashSet<usize> {
            let groups: HashSet<usize> =
                ops.iter().flat_map(|op| &index.of[*op]).copied().collect();
            let all = groups.into_iter().flat_map(|g| &index.groups[g]).copied();
            all.filter(|op| !ops.contains(op)).collect()
        };
        let (below, above) = (rivals(&up), rivals(&self.rejected));
        self.passed_any.extend(self.chosen.iter().chain(&above));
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
    /// How much of it others said.
    of_others: usize,
}

impl Taken {
    /// Take out what `who` says, and what others do of `words`. Nothing is copied: it may be a lot.
    fn take(heard: &mut Heard, index: &Index, who: usize, words: &Words) -> Self {
        let mut taken = Self {
            decisions: Vec::new(),
            evidence: Vec::new(),
            lifting: Vec::new(),
            of_others: 0,
        };
        let is = |op: &String, those: &HashSet<usize>| {
            !those.is_empty()
                && index
                    .ops
                    .get(op.as_str())
                    .is_some_and(|op| those.contains(op))
        };
        for (i, d) in heard.decisions.iter_mut().enumerate() {
            let own = index.decisions[i] == who;
            let out = [
                move_out(&mut d.chosen_ops, |op| own || is(op, &words.chosen)),
                move_out(&mut d.rejected_ops, |op| own || is(op, &words.rejected)),
            ];
            let n = out[0].len() + out[1].len();
            if n > 0 {
                taken.of_others += if own { 0 } else { n };
                taken.decisions.push((i, out));
            }
        }
        let some = !words.passed.is_empty() || !words.passed_any.is_empty();
        let passed = |i: usize, op: &String| {
            let (Some(kind), true) = (index.kinds[i], some) else {
                return false;
            };
            let place = index.ops.get(op.as_str());
            place.is_some_and(|&op| {
                words.passed_any.contains(&op) || words.passed.contains(&(op, kind))
            })
        };
        for (i, e) in heard.evidence.iter_mut().enumerate() {
            let own = index.evidence[i] == who;
            let out = move_out(&mut e.for_ops, |op| own || passed(i, op));
            if !out.is_empty() {
                taken.of_others += if own { 0 } else { out.len() };
                taken.evidence.push((i, out));
            }
        }
        let mut of_others = 0;
        heard.lifting.retain_mut(|(i, op)| {
            let own = index.evidence[*i] == who;
            let out = own || passed(*i, op);
            if out {
                of_others += usize::from(!own);
                taken.lifting.push((*i, std::mem::take(op)));
            }
            !out
        });
        taken.of_others += of_others;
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

/// Whose word matters for `tree`, which `found` gives by what was `heard`: those who decided about
/// its operations, and those who only passed some.
///
/// That is everybody without whom the tree would be another one. If others say the same as somebody
/// about an operation, or something else that comes down to it, neither would be missed. So the tree
/// is also looked at without both: each of them answers for it.
fn answerable(
    found: &Gathered,
    heard: &mut Heard,
    tree: &str,
) -> Result<[BTreeSet<String>; 2], RepoError> {
    let index = Index::new(found, heard)?;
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
        // First only without them, then without the same words of others, then without all that
        // comes down to the same.
        let mut said = Some(said);
        let mut away = Words::default();
        let mut of_others = 0;
        for step in 0..3 {
            match step {
                0 => (),
                1 => away = said.take().unwrap_or_default(),
                _ => away.add_alike(&index),
            }
            let taken = Taken::take(heard, &index, who, &away);
            let more = step == 0 || taken.of_others > of_others;
            of_others = taken.of_others;
            let differs = more && found.reduce(heard)?.0.tree_hash != tree;
            taken.put_back(heard);
            if differs {
                matter[usize::from(!decides)].extend(names.iter().cloned());
                break;
            }
        }
    }
    Ok(matter)
}

/// What `passes` and `lifting`, as [`by_others`] returns them, still say about `ops`: about those
/// that no decision names. Nothing if for each there is another pass of the same kind and their
/// authors stand as they did, for then nothing depends on these.
fn not_replaced(
    ops: &[Operation],
    heard: &Heard,
    mut passes: Vec<Evidence>,
    mut lifting: Lifting,
) -> Option<(Vec<Evidence>, Lifting)> {
    let decided: HashSet<&String> = heard.decisions.iter().flat_map(named_in).collect();
    lifting.retain(|(_, op)| !decided.contains(op));
    for pass in &mut passes {
        pass.for_ops.retain(|op| !decided.contains(op));
    }
    let counts =
        |e: &&Evidence| e.result == EvidenceResult::Pass && e.from_untrusted_runner != Some(true);
    let again: HashSet<(&EvidenceKind, &String)> = heard
        .evidence
        .iter()
        .filter(counts)
        .flat_map(|e| e.for_ops.iter().map(move |op| (&e.kind, op)))
        .collect();
    let named = passes
        .iter()
        .flat_map(|e| e.for_ops.iter().map(move |op| (&e.kind, op)));
    let lifted = lifting.iter().map(|(i, op)| (&passes[*i].kind, op));
    if named.chain(lifted).all(|pass| again.contains(&pass)) {
        let all: Vec<Evidence> = heard.evidence.iter().chain(&passes).cloned().collect();
        let standing = |evidence| compute_reliability(ops, evidence, &heard.decisions);
        if standing(&all) == standing(&heard.evidence) {
            return None;
        }
    }
    Some((passes, lifting))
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
    use crate::read::OBJECT_BYTES;
    use crate::{Finalize, finalize, finalize_message, fold_view, fold_view_until};

    #[test]
    fn passes_of_a_revoked_key_take_up_what_is_needed_of_them() {
        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let op = r.risky("a", "ai:a", Some(&ai));
        let long = "x".repeat(20_000);
        for n in 0..40 {
            let mut about = vec![op.clone()];
            about.extend((0..200).map(|i| format!("operation_{i}")));
            // Every other one is about something else.
            let about = &about[n % 2..];
            r.put(
                json!({ "type": "evidence", "forOps": about, "kind": "unit_test",
                    "result": "pass", "producedBy": { "kind": "ci_bot", "id": "ci:x" },
                    "detail": long, "more": [long, n], "createdAt": "t" }),
                Some(&ci),
            );
        }
        r.revoke("ci:x", "proposer", &ci);
        let trust = Trust::load(&r.store).unwrap();
        let head = HashSet::from([op.clone()]);
        let read = |max| {
            let mut records = Records::new(Source::new(&r.store), &trust, "main");
            records.held.max = max;
            let passes = revoked_passes(&mut records, &head);
            passes.map(|p| (p, records.held.sum()))
        };
        let (passes, held) = read(100_000).unwrap();
        assert_eq!(passes.len(), 20);
        assert!(
            passes
                .iter()
                .all(|p| p.for_ops == [op.clone()] && p.detail.is_none())
        );
        assert!(read(held).is_ok());
        assert_eq!(
            read(held - 1).unwrap_err().limit(),
            Some(Limit::ObjectBytes)
        );
    }

    /// Compared with the tree that there is without somebody's words, in many small histories.
    #[test]
    fn whoever_would_be_missed_answers_for_it() {
        let mut state = 7_u32;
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
        for round in 0..2_000 {
            let mut ops: Vec<Operation> = Vec::new();
            for n in 0..2 + below(4) {
                let path = below(2).to_string();
                let before = ops.iter().filter_map(|op| op.oid.clone());
                let deps: Vec<String> = before.filter(|_| below(4) == 0).collect();
                let body = match below(3) {
                    0 => json!({ "kind": "edit_file", "path": path, "baseBlobOid": blob(8),
                        "blobOid": blob(n) }),
                    1 => json!({ "kind": "rename_file", "fromPath": path,
                        "path": below(3).to_string() }),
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
            for _ in 0..1 + below(6) {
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
            let alone = names.map(|name| differs(&[name]));
            let pairs = [[0, 1], [0, 2], [1, 2]].map(|p| (p, differs(&p.map(|i| names[i]))));
            let [decided, passed] = answerable(&found, &mut heard, &now.tree_hash).unwrap();
            let answers = names.map(|n| decided.contains(n) || passed.contains(n));
            for i in 0..3 {
                assert!(answers[i] || !alone[i], "{round}: {}", names[i]);
                missed += usize::from(alone[i]);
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
        assert!(
            missed > 500 && only_together > 50,
            "{missed} {only_together}"
        );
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
            OBJECT_BYTES.set(Some(max));
            let fold = fold_view(&r.store, "main", &options);
            OBJECT_BYTES.set(None);
            fold
        };
        let whole = fold(1 << 20).unwrap();
        assert_eq!((whole.weakened.count, &whole.unchecked), (1, &None));
        // Too little for all of the passes, enough for all of the rest; then for either, but not for
        // both at once.
        for max in [130_000, 170_000] {
            let part = fold(max).unwrap();
            assert_eq!(part.reduction, whole.reduction);
            assert!(part.weakened.is_empty());
            let shares = part.unchecked.unwrap();
            let of_gone = shares.iter().find(|s| s.actor == "ci:g").unwrap();
            assert!(of_gone.revoked && of_gone.bytes > 100_000, "{shares:?}");
            assert_eq!(of_gone.public_key, gone.public_key);
        }
        assert_eq!(fold(50_000).unwrap_err().limit(), Some(Limit::ObjectBytes));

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
        OBJECT_BYTES.set(Some(170_000));
        let verdict = finalize(&r.store, &request);
        OBJECT_BYTES.set(None);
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
    }
}
