//! What has changed about a protected head since it was finalized.

use std::collections::{BTreeSet, HashMap, HashSet};

use avcs_objects::{Decision, Evidence, EvidenceKind, EvidenceResult, Operation, RoleName};
use avcs_reducer::policy::compute_reliability;
use avcs_reducer::{Limit, contenders, keys_of, verdicts};

use crate::read::{Meter, Source, if_present, read, typed};
use crate::view::{FoldOptions, Gathered, Heard, Lifting, Scope, by_others, cut, gather, hear};
use crate::{Listed, RepoError, Trust};

/// What there is to say about a protected head.
#[derive(Default)]
pub(crate) struct Review {
    /// See [`Fold::weakened`](crate::Fold::weakened).
    pub weakened: Listed<String>,
    /// If its operations no longer give the tree it was finalized with, everybody who may have
    /// brought that about: whose decisions matter for the tree they give now, see [`deciders`], and
    /// who promoted those that count only because the promoter passed them.
    pub changed_by: BTreeSet<String>,
}

/// What members reported to pass about the operations `head` and signed with a key that was revoked
/// since, as far as a reduction needs it. `held` counts how much memory that takes up.
fn revoked_passes(
    store: Source,
    trust: &Trust,
    head: &HashSet<String>,
    held: &mut Meter,
) -> Result<Vec<Evidence>, RepoError> {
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
            held.add(bytes)?;
            passes.push(pass);
        }
    }
    Ok(passes)
}

/// Look at the protected head of `view`, which was built on `head`, its own operations included, by
/// itself: whatever is not part of it makes no difference. With `tree`, the one it was finalized
/// with, also tells who changed it. For `lenient` see [`Records::lenient`](crate::trust::Records).
pub(crate) fn review(
    store: Source,
    trust: &Trust,
    view: &str,
    head: &HashSet<String>,
    tree: Option<&str>,
    lenient: bool,
) -> Result<Review, RepoError> {
    let mut held = Meter::new(Limit::ObjectBytes);
    let passes = revoked_passes(store, trust, head, &mut held)?;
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
    // All of it is held at the same time.
    found.records.hold(held.sum(), None)?;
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
    let may_differ = !review.changed_by.is_empty() || heard.decisions.iter().any(decided);
    if !(tree.is_some() && may_differ) && extra.is_none() {
        return Ok(review);
    }
    let (now, _) = found.reduce(&heard)?;
    if tree == Some(now.tree_hash.as_str()) {
        review.changed_by.clear();
    } else if tree.is_some() {
        let deciders = deciders(&found, &mut heard, &now.tree_hash)?;
        review.changed_by.extend(deciders);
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

/// Whose decisions matter for `tree`, which `found` gives by what was `heard`.
///
/// That is everybody without whom the tree would be another one. If others say the same as somebody
/// about an operation, or the opposite about one that contends with it, neither would be missed, so
/// that is taken away with them: each of them answers for it.
fn deciders(
    found: &Gathered,
    heard: &mut Heard,
    tree: &str,
) -> Result<BTreeSet<String>, RepoError> {
    let trust = found.records.trust;
    let ops: HashSet<&str> = found
        .ops
        .iter()
        .filter_map(|op| op.oid.as_deref())
        .collect();
    let all = std::mem::take(&mut heard.decisions);
    let authority = std::mem::take(&mut heard.authority);
    let relevant = all.iter().zip(&authority);
    let relevant: Vec<(&Decision, i64)> = relevant
        .filter(|(d, _)| named_in(d).any(|op| ops.contains(op.as_str())))
        .map(|(d, weight)| (d, *weight))
        .collect();
    let verdicts = verdicts(&all, &authority);
    let groups = contenders(&found.ops, found.records.store.stop())?;
    let mut rivals: HashMap<&str, Vec<&str>> = HashMap::new();
    for group in &groups {
        for op in group.iter().filter(|op| verdicts.contains_key(op.as_str())) {
            let others = group.iter().filter(|other| *other != op);
            let others = others.map(String::as_str);
            rivals.entry(op).or_default().extend(others);
        }
    }

    // Everybody once, under all their names.
    let mut people: Vec<Vec<&str>> = Vec::new();
    let mut names: HashSet<&str> = HashSet::new();
    for name in relevant.iter().map(|(d, _)| d.decided_by.id.as_str()) {
        if names.insert(name) {
            match people.iter_mut().find(|p| trust.same_person(p[0], name)) {
                Some(person) => person.push(name),
                None => people.push(vec![name]),
            }
        }
    }
    let mut matter = BTreeSet::new();
    for person in people {
        let theirs = |d: &Decision| person.contains(&d.decided_by.id.as_str());
        // What is taken away of what others say: about which operation, and whether they chose it.
        let mut away: HashSet<(&str, bool)> = HashSet::new();
        let mut lowers = false;
        for (d, _) in relevant.iter().filter(|(d, _)| theirs(d)) {
            lowers |= d.rejected_ops.iter().any(|op| ops.contains(op.as_str()));
            let chosen = d.chosen_ops.iter().map(|op| (op.as_str(), true));
            let rejected = d.rejected_ops.iter().map(|op| (op.as_str(), false));
            for (op, said) in chosen.chain(rejected) {
                if verdicts.get(op) == Some(&said)
                    && let Some(rivals) = rivals.get(op)
                {
                    away.insert((op, said));
                    away.extend(rivals.iter().map(|rival| (*rival, !said)));
                }
            }
        }
        // Then it is the same without them. A rejection also lowers the standing of an author.
        if away.is_empty() && !lowers {
            continue;
        }
        let rest = relevant.iter().filter(|(d, _)| !theirs(d));
        (heard.decisions, heard.authority) = rest
            .map(|(d, weight)| {
                let mut d = (*d).clone();
                d.chosen_ops.retain(|op| !away.contains(&(op, true)));
                d.rejected_ops.retain(|op| !away.contains(&(op, false)));
                (d, *weight)
            })
            .unzip();
        if found.reduce(heard)?.0.tree_hash != tree {
            matter.extend(person.into_iter().map(str::to_owned));
        }
    }
    (heard.decisions, heard.authority) = (all, authority);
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
    use serde_json::json;

    use super::*;
    use crate::finalize::common::Repo;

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
            let mut held = Meter::new(Limit::ObjectBytes);
            held.max = max;
            let passes = revoked_passes(Source::new(&r.store), &trust, &head, &mut held);
            passes.map(|p| (p, held.sum()))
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
}
