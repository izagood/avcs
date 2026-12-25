//! What has changed about a protected head since it was finalized.

use std::collections::{BTreeSet, HashSet};

use avcs_objects::{Decision, Evidence, EvidenceKind, EvidenceResult, Operation, RoleName};
use avcs_reducer::keys_of;
use avcs_reducer::policy::compute_reliability;

use crate::read::{Source, if_present, read, typed};
use crate::view::{FoldOptions, Heard, Lifting, Scope, by_others, gather, hear};
use crate::{Listed, RepoError, Trust};

/// What there is to say about a protected head.
#[derive(Default)]
pub(crate) struct Review {
    /// See [`Fold::weakened`](crate::Fold::weakened).
    pub weakened: Listed<String>,
    /// If its operations no longer give the tree it was finalized with, everybody who may have
    /// brought that about: who decided about its operations, and who promoted those that count only
    /// because the promoter passed them.
    pub changed_by: BTreeSet<String>,
}

/// What members reported to pass and signed with a key that was revoked since.
pub(crate) fn revoked_passes(store: Source, trust: &Trust) -> Result<Vec<Evidence>, RepoError> {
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
            && let Ok(pass) = typed(&oid, &obj)
        {
            passes.push(pass);
        }
    }
    Ok(passes)
}

/// Look at the protected head of `view`, which was built on `head`, its own operations included, by
/// itself: whatever is not part of it makes no difference. `passes` are the
/// [`revoked_passes`]. With `tree`, the one it was finalized with, also tells who changed it.
pub(crate) fn review(
    store: Source,
    trust: &Trust,
    view: &str,
    head: &HashSet<String>,
    mut passes: Vec<Evidence>,
    tree: Option<&str>,
) -> Result<Review, RepoError> {
    for pass in &mut passes {
        pass.for_ops.retain(|op| head.contains(op));
    }
    passes.retain(|pass| !pass.for_ops.is_empty());
    let mut review = Review::default();
    if passes.is_empty() && tree.is_none() {
        return Ok(review);
    }
    let scope = Scope {
        within: Some(head),
        head: Some(head),
        // Whoever asks looks at that.
        gaps: true,
    };
    let mut found = gather(store, trust, view, &FoldOptions::default(), scope)?;
    let mut heard = hear(&mut found)?;
    if tree.is_some() {
        let about = |d: &&Decision| named_in(d).any(|op| head.contains(op));
        let deciders = heard.decisions.iter().filter(about);
        let deciders = deciders.map(|d| d.decided_by.id.clone());
        review.changed_by = deciders.collect();
        for (_, op) in &heard.lifting {
            let promoters = found.records.promoters(op).unwrap_or_default();
            let promoters = promoters.iter().map(|p| p.to_string());
            review.changed_by.extend(promoters);
        }
    }

    let (passes, lifting) = by_others(&found.records, &found.ops, passes)?;
    let extra = not_replaced(&found.ops, &heard, passes, lifting);
    if review.changed_by.is_empty() && extra.is_none() {
        return Ok(review);
    }
    let (now, _) = found.reduce(&heard)?;
    if tree == Some(now.tree_hash.as_str()) {
        review.changed_by.clear();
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
