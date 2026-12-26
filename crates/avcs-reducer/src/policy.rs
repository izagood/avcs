//! Scoring one operation under a policy.
//!
//! From strongest to weakest: a human decision (handled by the reducer), rules that reserve a
//! change for a human or demand evidence, the preferred actor, intent constraints, passing
//! tests, and the actor's place on the trust ladder. Recency is never part of the score.

use std::collections::HashMap;

use avcs_objects::{
    Actor, ActorKind, Decision, Evidence, EvidenceKind, EvidenceResult, Operation, OperationKind,
    OwnerRule, Policy, PolicyEffect, PolicyRule, PolicyWhen,
};

/// Identity of the whole materialization algorithm, stamped into checkpoints.
pub const MATERIALIZER_VERSION: &str = "avcs-text3/0.4.1";

/// The policy of a repository that has not written its own.
pub fn default_policy(created_at: &str) -> Policy {
    let when = PolicyWhen {
        op_kind: None,
        breaks_public_api: None,
        changes_behavior: None,
        on_conflict: None,
        extra: Default::default(),
    };
    let rule = |name: &str, when, effect| PolicyRule {
        name: name.to_owned(),
        when,
        effect,
        extra: Default::default(),
    };
    Policy {
        version: "default/2026.06".into(),
        actor_trust: vec![ActorKind::AiAgent, ActorKind::CiBot, ActorKind::Human],
        rules: vec![
            rule(
                "behavior_change_requires_test",
                PolicyWhen {
                    changes_behavior: Some(true),
                    ..when.clone()
                },
                PolicyEffect::RequireEvidence {
                    evidence: EvidenceKind::UnitTest,
                    result: EvidenceResult::Pass,
                },
            ),
            rule(
                "public_api_break_requires_human",
                PolicyWhen {
                    breaks_public_api: Some(true),
                    ..when.clone()
                },
                PolicyEffect::RequireHuman,
            ),
            rule(
                "formatting_low_priority",
                PolicyWhen {
                    op_kind: Some(OperationKind::Note),
                    ..when.clone()
                },
                PolicyEffect::Priority { weight: -50.0 },
            ),
            rule(
                "human_wins_conflicts",
                PolicyWhen {
                    on_conflict: Some(true),
                    ..when
                },
                PolicyEffect::PreferActor {
                    kind: ActorKind::Human,
                },
            ),
        ],
        created_at: created_at.to_owned(),
        oid: None,
        sig: None,
        require_signed_evidence: None,
        require_signed_decisions: None,
        owners: None,
        extra: Default::default(),
    }
}

/// What a policy says about one operation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Evaluation {
    /// The evidence rule it failed. Such an operation cannot be accepted.
    pub blocked: Option<String>,
    /// Only a human may accept it.
    pub requires_human: bool,
    /// Higher wins.
    pub score: f64,
    /// Why, for people to read.
    pub notes: Vec<String>,
}

fn matches(when: &PolicyWhen, op: &Operation, in_conflict: bool) -> bool {
    let effect = |f: fn(&avcs_objects::Effects) -> Option<bool>| {
        op.effects.as_ref().and_then(f).unwrap_or(false)
    };
    when.op_kind.as_ref().is_none_or(|k| *k == op.body.kind)
        && when
            .breaks_public_api
            .is_none_or(|w| w == effect(|e| e.breaks_public_api))
        && when
            .changes_behavior
            .is_none_or(|w| w == effect(|e| e.changes_behavior))
        && when.on_conflict.is_none_or(|w| w == in_conflict)
}

/// Evaluate `op` given the evidence attached to it.
pub fn evaluate_op(
    policy: &Policy,
    op: &Operation,
    evidence: &[&Evidence],
    in_conflict: bool,
    intent_satisfied: bool,
    reliability: i64,
) -> Evaluation {
    evaluate(
        policy,
        op,
        [evidence, &[]],
        in_conflict,
        intent_satisfied,
        reliability,
    )
}

/// [`evaluate_op`] given two kinds of evidence: what counts for everything, and what does nothing
/// but satisfy a rule that demands evidence.
pub(crate) fn evaluate(
    policy: &Policy,
    op: &Operation,
    [evidence, lifting]: [&[&Evidence]; 2],
    in_conflict: bool,
    intent_satisfied: bool,
    reliability: i64,
) -> Evaluation {
    let rank = policy.actor_trust.iter().position(|k| *k == op.actor.kind);
    let mut ev = Evaluation {
        score: rank.map_or(0.0, |i| (i + 1) as f64 * 100.0),
        ..Default::default()
    };
    if reliability != 0 {
        ev.score += reliability as f64 * 30.0;
        ev.notes.push(format!("reliability {reliability:+}"));
    }

    // An author cannot vouch for their own change, whatever kind of actor they are, and an
    // outsider's runner counts only once somebody trusted has re-run it.
    let is_trusted =
        |e: &&&Evidence| e.from_untrusted_runner != Some(true) && e.produced_by.id != op.actor.id;
    let trusted: Vec<&&Evidence> = evidence.iter().filter(is_trusted).collect();
    let ignored = evidence.len() - trusted.len();
    if ignored > 0 {
        ev.notes
            .push(format!("{ignored} self-reported evidence ignored"));
    }
    if intent_satisfied {
        ev.score += 200.0;
    } else {
        ev.score -= 200.0;
        ev.notes.push("violates intent constraints".into());
    }
    if trusted
        .iter()
        .any(|e| e.result == EvidenceResult::Pass && e.kind.as_str().ends_with("test"))
    {
        ev.score += 150.0;
        ev.notes.push("has passing tests".into());
    }

    for rule in &policy.rules {
        if !matches(&rule.when, op, in_conflict) {
            continue;
        }
        let name = &rule.name;
        match &rule.effect {
            PolicyEffect::RequireHuman => {
                ev.requires_human = true;
                ev.notes
                    .push(format!("rule {name}: requires human decision"));
            }
            PolicyEffect::RequireEvidence { evidence, result } => {
                let lifting = lifting.iter().filter(is_trusted);
                if !lifting
                    .chain(trusted.iter().copied())
                    .any(|e| e.kind == *evidence && e.result == *result)
                {
                    let why = format!("rule {name}: missing trusted {evidence}={result}");
                    ev.notes.push(why.clone());
                    ev.blocked = Some(why);
                }
            }
            PolicyEffect::Priority { weight } => ev.score += weight,
            PolicyEffect::PreferActor { kind } => {
                if op.actor.kind == *kind {
                    ev.score += 500.0;
                    ev.notes
                        .push(format!("rule {name}: preferred actor {kind}"));
                }
            }
        }
    }
    ev
}

/// The owners of a contended key such as `file:src/a.ts`, most specific rule first.
pub fn owners_for(key: &str, rules: &[OwnerRule]) -> Vec<String> {
    let owns = |scope: &str| {
        let pat = scope.trim_end_matches('*');
        let prefix = scope.ends_with('*') || pat.ends_with('/');
        let hit = |k: &str| k == pat || (prefix && k.starts_with(pat));
        hit(key)
            || (pat.starts_with("file:")
                && key.strip_prefix("symbol:").is_some_and(|s| {
                    hit(&format!("file:{}", s.split('#').next().unwrap_or_default()))
                }))
    };
    let mut hits: Vec<&OwnerRule> = rules.iter().filter(|r| owns(&r.scope)).collect();
    // UTF-16 length, as the reference implementation measures it.
    hits.sort_by_key(|r| std::cmp::Reverse(r.scope.encode_utf16().count()));
    let mut out: Vec<String> = Vec::new();
    for owner in hits.iter().flat_map(|r| &r.owners) {
        if !out.contains(owner) {
            out.push(owner.clone());
        }
    }
    out
}

/// How far history may move an actor's standing in either direction.
pub const RELIABILITY_CAP: i64 = 3;

/// Each actor's standing: +1 per operation with passing evidence from somebody other than an
/// AI agent, -1 per operation a decision rejected. Filter the evidence for trust first.
pub fn compute_reliability(
    ops: &[Operation],
    evidence: &[Evidence],
    decisions: &[Decision],
) -> HashMap<String, i64> {
    compute_reliability_with(ops, evidence, decisions, &HashMap::new())
}

/// [`compute_reliability`], where each operation in `more` passed that many times more than
/// `evidence` says.
pub fn compute_reliability_with(
    ops: &[Operation],
    evidence: &[Evidence],
    decisions: &[Decision],
    more: &HashMap<String, i64>,
) -> HashMap<String, i64> {
    let author: HashMap<&str, &Actor> = ops
        .iter()
        .filter_map(|o| Some((o.oid.as_deref()?, &o.actor)))
        .collect();
    let passed = evidence
        .iter()
        .filter(|e| e.result == EvidenceResult::Pass && e.produced_by.kind != ActorKind::AiAgent)
        .flat_map(|e| e.for_ops.iter().map(|o| (o, 1)));
    let rejected = decisions
        .iter()
        .flat_map(|d| d.rejected_ops.iter().map(|o| (o, -1)));
    let mut out: HashMap<String, i64> = HashMap::new();
    let more = more.iter().map(|(op, times)| (op, *times));
    for (op, by) in passed.chain(rejected).chain(more) {
        if let Some(a) = author.get(op.as_str()).filter(|a| !a.id.is_empty()) {
            *out.entry(a.id.clone()).or_default() += by;
        }
    }
    for v in out.values_mut() {
        *v = (*v).clamp(-RELIABILITY_CAP, RELIABILITY_CAP);
    }
    out
}
