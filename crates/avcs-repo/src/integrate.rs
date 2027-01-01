//! Joining a checkpoint with the protected head of a view, whatever that is by now.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use avcs_core::sha256_hex;
use avcs_objects::{
    AnyObject, Approval, Checkpoint, Decision, EvidenceKind, Integration, Operation, Protection,
    RoleName,
};
use avcs_reducer::merge3::ConflictRegion;
use avcs_reducer::policy::MATERIALIZER_VERSION;
use avcs_reducer::{conflict_id_for, keys_of};
use avcs_store::{ObjectStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::finalize::{
    ATTEMPTS, Basis, Case, Change, Checked, Early, Folds, Proposal, history, is_timestamp, lock,
    tell_early, timestamp, weigh,
};
use crate::memo::Memo;
use crate::read::{Source, active_policy, checkpoint, closure, if_present, read_typed};
use crate::trust::{Records, Said};
use crate::{Fold, Listed, Refusal, RepoError, Trust};

/// A request to join a checkpoint with the protected head of a view.
#[derive(Debug, Clone, Copy)]
pub struct Integrate<'a> {
    /// The name of the view.
    pub view: &'a str,
    /// The checkpoint.
    pub checkpoint: &'a str,
    /// Who asks for it.
    pub by: &'a str,
    /// Their signature of [`integrate_message`]. Not needed in a repository without members.
    pub signature: Option<&'a str>,
    /// What to call this request, to ask again without it being done twice: letters, digits, `.`,
    /// `_` and `-`, at most 128. If `None`, it is [`ticket_of`] the view and the checkpoint.
    pub ticket: Option<&'a str>,
    /// Only tell what the answer would be. Neither the head nor the queue changes, and nothing is
    /// recorded. The checkpoint of [`Integrated::Advanced`] or [`Integrated::NeedsEvidence`] is
    /// stored all the same, so that it can be looked at.
    pub dry_run: bool,
}

/// What whoever integrates has to sign. `ticket` is the one of the request, not the one that stands
/// in for it.
pub fn integrate_message(view: &str, checkpoint: &str, ticket: Option<&str>) -> String {
    format!("integrate:{view}:{checkpoint}:{}", ticket.unwrap_or(""))
}

/// The ticket of a request that names none.
pub fn ticket_of(view: &str, checkpoint: &str) -> String {
    sha256_hex(format!("{view}:{checkpoint}"))
}

/// The answer to an [`Integrate`]. `integration` is the oid of the record of it, which there is none
/// of after a dry run.
#[derive(Debug, Clone, PartialEq)]
#[must_use = "the checkpoint may not have been integrated"]
pub enum Integrated {
    /// The head contains the checkpoint now.
    Advanced {
        /// The head: the checkpoint itself if it contained the one before, or else a new one that
        /// has the operations of both.
        head: String,
        /// The record.
        integration: Option<String>,
    },
    /// The operations of the checkpoint and of the head contradict each other. Somebody has to
    /// decide, then ask again.
    Conflict {
        /// What about.
        conflicts: Vec<Contention>,
        /// The record.
        integration: Option<String>,
    },
    /// The checks have to run once for the tree that both give together. Then ask again with the
    /// same ticket. Until then, or until some time has passed, others are [`Queued`](Self::Queued).
    NeedsEvidence {
        /// The ticket.
        ticket: String,
        /// A checkpoint with that tree.
        checkpoint: String,
        /// The hash of the tree, which the evidence has to name.
        tree_hash: String,
        /// The checks.
        required_checks: Vec<EvidenceKind>,
        /// The operations of the head that the checkpoint was not built on, and the contents they
        /// name. Whoever has the checkpoint needs these to get the tree.
        missing_locally: Vec<String>,
        /// Evidence for that tree that was left out because it is dated later than now; see
        /// [`finalize`](crate::finalize).
        left_out: Listed<Early>,
        /// The record.
        integration: Option<String>,
    },
    /// The head is what it was.
    Refused {
        /// Why.
        why: Refusal,
        /// The record. There is none if the request is not signed by a member.
        integration: Option<String>,
    },
    /// Another ticket waits for its checks.
    Queued {
        /// The ticket.
        behind: String,
        /// When to ask again.
        retry_after: Duration,
    },
}

/// Something that a person has to decide before a checkpoint can be integrated.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contention {
    /// What it is about, such as `file:src/a.ts`.
    pub key: String,
    /// Why it has to be decided.
    pub reason: String,
    /// The operations to choose from.
    pub options: Vec<Contestant>,
    /// The lines, if it is about lines of a file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regions: Option<Vec<ConflictRegion>>,
    /// What reviewers decided about the same before.
    pub prior_decisions: Vec<Ruling>,
}

/// An operation to choose from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Contestant {
    /// The operation.
    pub op: String,
    /// Its author.
    pub actor: String,
    /// What its author said it is for.
    pub purpose: String,
}

/// What a reviewer decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ruling {
    /// Why.
    pub reason: String,
    /// What to do the next time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub future_policy: Option<String>,
    /// Who.
    pub decided_by: String,
}

/// Join a checkpoint with the protected head of a view, if the rules of the repository allow it.
///
/// Unlike [`finalize`](crate::finalize), it does not mind that the head has moved since the
/// checkpoint was made. If the checkpoint contains the head, it becomes the head. If not, a new one is
/// made of the operations of both, and of no others.
///
/// - A request that has already succeeded gets the same answer again, by its ticket.
/// - The rules are those of [`finalize`](crate::finalize), for what becomes the head: who may ask,
///   the history, the tree, who counts as an author, the approvals. An approval of the checkpoint
///   counts for what is made of it. If approvals are required, the operations of the checkpoint have
///   to give its tree, as that is what was looked at.
/// - If the head has moved, checks that passed for the checkpoint count (`evidenceMode` of the
///   protection):
///   - `carry-disjoint`, or none: if the head and the checkpoint have not changed the same files
///     since they parted.
///   - `carry-always`: always.
///   - anything else: never.
///
///   They do not count if the protection takes only evidence for the very tree. Where they do not
///   count, the answer is [`Integrated::NeedsEvidence`].
/// - A checkpoint is not judged by what it says about evidence itself, but by what is stored.
/// - Each answer except [`Integrated::Queued`] is recorded as an `integration`, which the ref
///   `integration:<view>:<ticket>` names.
///
/// It holds the same lock as [`finalize`](crate::finalize), and keeps who waits for checks where the
/// reference implementation does.
pub fn integrate(store: &ObjectStore, request: &Integrate) -> Result<Integrated, RepoError> {
    integrate_until(store, request, &|| false)
}

/// [`integrate`], which gives up soon after `stop` returns true; see
/// [`finalize_until`](crate::finalize_until).
pub fn integrate_until(
    store: &ObjectStore,
    request: &Integrate,
    stop: &dyn Fn() -> bool,
) -> Result<Integrated, RepoError> {
    integrate_with(Source::until(store, stop), request, || ())
}

/// [`integrate_until`]; `judged` is called each time that there is an answer.
fn integrate_with(
    store: Source,
    request: &Integrate,
    mut judged: impl FnMut(),
) -> Result<Integrated, RepoError> {
    let name = format!("finalize:{}", request.view);
    let lock = lock(store, &name)?;
    for _ in 0..ATTEMPTS {
        store.go_on()?;
        let basis = Basis::read(&store, request.view)?;
        let mut queue = Queue::new(store, request)?;
        let memo = Memo::default();
        let answer = answer(store.with(&memo), request, &basis, &mut queue)?;
        judged();
        if Basis::read(&store, request.view)? != basis {
            continue;
        }
        store.go_on()?;
        if !lock.renew() {
            return Err(RepoError::LockLost(name));
        }
        return carry_out(store, request, &basis, queue, answer);
    }
    Err(RepoError::Unsettled)
}

/// Who waits for checks, as the reference implementation writes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reservation {
    ticket_id: String,
    submitted_checkpoint: String,
    integrated_checkpoint: String,
    tree_hash: String,
    required_checks: Vec<EvidenceKind>,
    by: String,
    expires_at: String,
}

/// The queue of a view, of which at most one waits for checks.
struct Queue {
    file: String,
    ticket: String,
    held: Option<Reservation>,
    /// One that waited for too long.
    expired: Option<Reservation>,
}

impl Queue {
    fn new(store: Source, request: &Integrate) -> Result<Self, RepoError> {
        let ticket = request.ticket.map(str::to_owned);
        let ticket = ticket.unwrap_or_else(|| ticket_of(request.view, request.checkpoint));
        let file = format!("queue/{}.json", request.view);
        let held = store.read_aux(&file)?;
        // What cannot be read holds nobody up.
        let held = held.and_then(|raw| serde_json::from_slice::<Option<Reservation>>(&raw).ok());
        let (mut held, mut expired) = (held.flatten(), None);
        let now = timestamp(SystemTime::now());
        let over = |r: &mut Reservation| !is_timestamp(&r.expires_at) || r.expires_at <= now;
        if let Some(over) = held.take_if(over) {
            expired = Some(over);
        }
        Ok(Self {
            file,
            ticket,
            held,
            expired,
        })
    }
}

/// What there is to say to a request, and to do for it.
enum Answer {
    /// It was carried out before.
    Again {
        head: String,
        integration: String,
    },
    Queued {
        behind: String,
    },
    Refused(Refusal),
    /// No member signed the request, so it leaves no trace.
    Unsigned(Refusal),
    Conflict(Vec<Contention>),
    Advance {
        /// The new head, unless it is the checkpoint of the request.
        checkpoint: Option<Box<Checkpoint>>,
        carried: bool,
        approvals: Option<Vec<String>>,
    },
    Wait {
        checkpoint: Box<Checkpoint>,
        required: Vec<EvidenceKind>,
        missing: Vec<String>,
        left_out: Listed<Early>,
        /// For how long.
        time: Duration,
    },
}

/// Whether `ticket` can be part of what is signed without being taken for something else, and of the
/// name of a ref.
fn is_ticket(ticket: &str) -> bool {
    let fine = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    (1..=128).contains(&ticket.len()) && ticket.bytes().all(fine)
}

fn answer(
    store: Source,
    request: &Integrate,
    basis: &Basis,
    queue: &mut Queue,
) -> Result<Answer, RepoError> {
    let (trust, view) = (&basis.trust, request.view);
    let ticket = &queue.ticket;
    if !is_ticket(ticket) {
        let reason = format!("not a ticket: {ticket:?}");
        return Err(StoreError::Invalid(reason).into());
    }
    let rules = basis.rules(store)?;
    let rules = rules.as_ref();
    let needs = rules.map_or(RoleName::Maintainer, |p| p.finalize_role.clone());
    let restricted = trust.is_governed() || rules.is_some();
    let message = integrate_message(view, request.checkpoint, request.ticket);
    let signature = request.signature.unwrap_or_default();
    let signed = |min| trust.signed(request.by, &message, signature, min);
    let role = || Refusal::Role {
        by: request.by.to_owned(),
        needs: needs.clone(),
    };
    if restricted && !signed(&RoleName::Reader) {
        return Ok(Answer::Unsigned(role()));
    }

    if let Some(oid) = store.get_ref(&reference(view, ticket))?
        && let Some(before) = if_present(read_typed::<Integration>(store, &oid, "integration"))?
        && before.verdict == "advanced"
    {
        return Ok(Answer::Again {
            head: before
                .result_checkpoint
                .unwrap_or(before.submitted_checkpoint),
            integration: oid,
        });
    }
    if let Some(held) = queue.held.as_ref().filter(|r| r.ticket_id != *ticket) {
        let behind = held.ticket_id.clone();
        return Ok(Answer::Queued { behind });
    }
    if restricted && !signed(&needs) {
        return Ok(Answer::Refused(role()));
    }

    let submitted = checkpoint(store, request.checkpoint)?;
    if let Some(workspace) = submitted.workspace.as_ref().filter(|w| !w.is_empty()) {
        return Ok(Answer::Refused(Refusal::Workspace(workspace.clone())));
    }
    let head_ops = match &basis.head {
        Some(head) => checkpoint(store, head)?.head_ops,
        None => Vec::new(),
    };
    let heads: BTreeSet<String> = head_ops
        .iter()
        .chain(&submitted.head_ops)
        .cloned()
        .collect();
    let heads: Vec<String> = heads.into_iter().collect();
    if let Err(refusal) = history(store, trust, view, &heads)? {
        return Ok(Answer::Refused(refusal));
    }
    let nothing = HashSet::new();
    let ours = closure(store, submitted.head_ops.iter().cloned(), false, &nothing)?;
    let theirs = closure(store, head_ops.iter().cloned(), false, &nothing)?;
    let contains_head = head_ops.iter().all(|oid| ours.contains(oid));

    let both: HashSet<String> = ours.union(&theirs).cloned().collect();
    let folds = |within| Folds {
        store,
        trust,
        view,
        within,
    };
    let fold = folds(&both).fold(false, None)?;
    if !fold.reduction.conflicts.is_empty() {
        let conflicts = contentions(store, trust, view, fold)?;
        return Ok(Answer::Conflict(conflicts));
    }
    if let Some(refusal) = Refusal::unmerged(&fold, &both, &theirs) {
        return Ok(Answer::Refused(refusal));
    }

    let mut joined = joined(basis, ticket, &submitted, &fold);
    drop(fold);
    let proposal = Proposal {
        view,
        checkpoint: match contains_head {
            true => &submitted,
            false => &joined,
        },
        approved: request.checkpoint,
    };
    let reserved = queue.held.as_ref();
    let reserved = reserved.is_some_and(|r| r.tree_hash == joined.tree_hash);
    let (mut proof, mut approvals) = (Proof::None, None);
    // Approvals come first, so that nobody waits for the checks of what cannot become the head.
    let mut checks = |case: &Case, change: &Change, said: &[Said<Approval>]| {
        let rules = case.protection;
        let carry = rules.integration.as_ref().and_then(|i| i.carry_approvals);
        let approved = takes_approvals(rules);
        if approved && carry != Some(false) {
            approvals = Some(said.iter().map(|a| a.oid.clone()).collect());
        }
        if contains_head {
            return case.checks(&change.history, &change.fold);
        }
        let given = || match folds(&ours).matching(&submitted)? {
            Ok((fold, _)) => {
                let history = history(store, trust, view, &submitted.head_ops)?;
                Ok::<_, RepoError>(history.map(|history| (history, fold)))
            }
            Err(refusal) => Ok(Err(refusal)),
        };
        // What was approved has to be what the operations give.
        let mut looked_at = None;
        if approved {
            looked_at = match given()? {
                Ok(given) => Some(given),
                Err(refusal) => return Ok(Some(refusal)),
            };
        }
        let required = case.required()?;
        if reserved {
            let results = case.results(&change.history, &change.fold)?.bound();
            proof = match case.unmet(&required, &results) {
                None => Proof::Fresh(results.counted),
                Some(Refusal::Early { left_out, .. }) => Proof::Missing(required, left_out),
                Some(_) => Proof::Missing(required, Listed::default()),
            };
            return Ok(None);
        }
        if required.is_empty() {
            return Ok(None);
        }
        if rules.require_bound_evidence == Some(true) || !carries(store, rules, &ours, &theirs)? {
            proof = Proof::Missing(required, Listed::default());
            return Ok(None);
        }
        let (history, fold) = match looked_at {
            Some(given) => given,
            None => match given()? {
                Ok(given) => given,
                Err(refusal) => return Ok(Some(refusal)),
            },
        };
        let results = case.results(&history, &fold)?;
        let unmet = case.unmet(&required, &results);
        proof = Proof::Carried(results.counted);
        Ok(unmet)
    };
    if let Some(refusal) = weigh(store, &proposal, basis, rules, Some(&mut checks))? {
        return Ok(Answer::Refused(refusal));
    }

    let carried = matches!(proof, Proof::Carried(_));
    match proof {
        Proof::None => (),
        Proof::Fresh(results) => tell(&mut joined, results, "bound"),
        Proof::Carried(results) => {
            joined.summary += " (carried evidence)";
            tell(&mut joined, results, "carried");
        }
        Proof::Missing(required, left_out) => {
            joined.summary += " (awaiting evidence)";
            let time = rules.and_then(|p| p.integration.as_ref()?.reserve_ttl_ms);
            let time = time.map_or(RESERVED, |ms| Duration::from_millis(ms.max(0) as u64));
            return Ok(Answer::Wait {
                checkpoint: Box::new(joined),
                required,
                missing: not_in(store, &theirs, &ours)?,
                left_out,
                time: time.min(RESERVED_MOST),
            });
        }
    }
    Ok(Answer::Advance {
        checkpoint: (!contains_head).then(|| Box::new(joined)),
        carried,
        approvals,
    })
}

/// For how long a ticket holds up the others if the protection does not say so.
const RESERVED: Duration = Duration::from_secs(10 * 60);
/// The most that a protection can say.
const RESERVED_MOST: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Why a new head passes the checks.
enum Proof {
    /// Nothing is to be said about it.
    None,
    /// They passed for its tree.
    Fresh(Vec<Checked>),
    /// They passed for the checkpoint of the request.
    Carried(Vec<Checked>),
    /// It does not yet: these are required. What is dated later than now was left out.
    Missing(Vec<EvidenceKind>, Listed<Early>),
}

/// The name of the ref to the last answer to `ticket`.
fn reference(view: &str, ticket: &str) -> String {
    format!("integration:{view}:{ticket}")
}

fn takes_approvals(rules: &Protection) -> bool {
    rules.required_approvals > 0 || rules.require_owner_approval
}

/// The checkpoint of what `fold` gives, the operations of `submitted` and of the head.
fn joined(basis: &Basis, ticket: &str, submitted: &Checkpoint, fold: &Fold) -> Checkpoint {
    let or = |oid: &Option<String>, other: &String| oid.as_ref().unwrap_or(other).clone();
    Checkpoint {
        view_oid: or(&basis.view, &submitted.view_oid),
        head_ops: fold.reduction.head_ops.clone(),
        tree_hash: fold.reduction.tree_hash.clone(),
        policy_oid: or(&basis.policy, &submitted.policy_oid),
        materializer_version: MATERIALIZER_VERSION.to_owned(),
        evidence: BTreeMap::new(),
        status: "verified".to_owned(),
        summary: format!("integration {}", ticket.get(..12).unwrap_or(ticket)),
        created_at: timestamp(SystemTime::now()),
        evidence_binding: None,
        workspace: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    }
}

/// Write `results` into `checkpoint`, and how they are bound to its tree.
fn tell(checkpoint: &mut Checkpoint, results: Vec<Checked>, binding: &str) {
    let mut bindings = BTreeMap::new();
    for r in results {
        bindings.insert(r.check.to_string(), binding.to_owned());
        checkpoint.evidence.insert(r.check.to_string(), r.result);
    }
    checkpoint.evidence_binding = Some(bindings).filter(|b| !b.is_empty());
}

/// Whether checks of the checkpoint built on `ours` count together with a head built on `theirs`.
fn carries(
    store: Source,
    rules: &Protection,
    ours: &HashSet<String>,
    theirs: &HashSet<String>,
) -> Result<bool, RepoError> {
    match rules.integration.as_ref().map(|i| i.evidence_mode.as_str()) {
        Some("carry-always") => Ok(true),
        None | Some("carry-disjoint") => {
            let changed = keys(store, ours.difference(theirs))?;
            Ok(changed.is_disjoint(&keys(store, theirs.difference(ours))?))
        }
        Some(_) => Ok(false),
    }
}

/// What `ops` are about.
fn keys<'a>(
    store: Source,
    ops: impl Iterator<Item = &'a String>,
) -> Result<HashSet<String>, RepoError> {
    let mut keys = HashSet::new();
    for oid in ops {
        store.go_on()?;
        let op: Operation = read_typed(store, oid, "operation")?;
        keys.extend(keys_of(&op)?);
    }
    Ok(keys)
}

/// The operations of `theirs` that are not among `ours`, and the contents that they name.
fn not_in(
    store: Source,
    theirs: &HashSet<String>,
    ours: &HashSet<String>,
) -> Result<Vec<String>, RepoError> {
    let mut missing = BTreeSet::new();
    for oid in theirs.difference(ours) {
        let op: Operation = read_typed(store, oid, "operation")?;
        let contents = [op.body.blob_oid, op.body.base_blob_oid];
        missing.extend(contents.into_iter().flatten().filter(|o| !o.is_empty()));
        missing.insert(oid.clone());
    }
    Ok(missing.into_iter().collect())
}

/// What has to be decided in `fold`, with what was decided about the same before.
fn contentions(
    store: Source,
    trust: &Trust,
    view: &str,
    fold: Fold,
) -> Result<Vec<Contention>, RepoError> {
    let signed = active_policy(&store)?.require_signed_decisions == Some(true);
    let mut records = Records::new(store, trust, view);
    let (decisions, _) = records.read::<Decision>("decision", &RoleName::Reviewer, signed)?;
    let mut files = fold.file_conflicts;
    let mut found = Vec::new();
    for conflict in fold.reduction.conflicts {
        let id = conflict_id_for(&conflict.key);
        let about = |d: &&Said<Decision>| [&id, &conflict.key].contains(&&d.what.conflict_id);
        let rulings = decisions.iter().filter(about).map(|d| Ruling {
            reason: d.what.reason.clone(),
            future_policy: d.what.future_policy.clone(),
            decided_by: d.what.decided_by.id.clone(),
        });
        let prior_decisions = rulings.collect();
        let file = conflict.key.strip_prefix("file:");
        let file = files.iter_mut().find(|f| Some(f.file.as_str()) == file);
        let options = conflict.options.into_iter().map(|o| Contestant {
            op: o.op_oid,
            actor: o.actor,
            purpose: o.purpose,
        });
        found.push(Contention {
            regions: file.map(|f| std::mem::take(&mut f.regions)),
            options: options.collect(),
            reason: conflict.reason,
            key: conflict.key,
            prior_decisions,
        });
    }
    Ok(found)
}

/// Do what `answer` says. The head is written before the record: if that fails, the request can be
/// made again.
fn carry_out(
    store: Source,
    request: &Integrate,
    basis: &Basis,
    queue: Queue,
    answer: Answer,
) -> Result<Integrated, RepoError> {
    let put = |obj: AnyObject| -> Result<String, RepoError> {
        let obj = obj.to_value().map_err(StoreError::from)?;
        Ok(store.put(&obj)?)
    };
    let new = |verdict: &str| Integration {
        view: request.view.to_owned(),
        ticket_id: queue.ticket.clone(),
        submitted_checkpoint: request.checkpoint.to_owned(),
        verdict: verdict.to_owned(),
        by: request.by.to_owned(),
        created_at: timestamp(SystemTime::now()),
        result_checkpoint: None,
        evidence_binding: None,
        carried_approvals: None,
        conflict_keys: None,
        reason: None,
        base_head: basis.head.clone(),
        oid: None,
        sig: None,
        extra: Default::default(),
    };
    let record = |integration: Integration| -> Result<Option<String>, RepoError> {
        if request.dry_run {
            return Ok(None);
        }
        let name = reference(&integration.view, &integration.ticket_id);
        let oid = put(integration.into())?;
        store.set_ref(&name, &oid)?;
        Ok(Some(oid))
    };
    let reserve = |reservation: Option<&Reservation>| -> Result<(), RepoError> {
        if !request.dry_run {
            let text = serde_json::to_string(&reservation).expect("only texts");
            store.write_aux(&queue.file, format!("{text}\n").as_bytes())?;
        }
        Ok(())
    };

    // Whoever gets one of these answers does not get to change the queue.
    match answer {
        Answer::Again { head, integration } => {
            let integration = Some(integration);
            return Ok(Integrated::Advanced { head, integration });
        }
        Answer::Unsigned(why) => {
            let integration = None;
            return Ok(Integrated::Refused { why, integration });
        }
        _ => (),
    }
    if let Some(old) = &queue.expired {
        record(Integration {
            ticket_id: old.ticket_id.clone(),
            submitted_checkpoint: old.submitted_checkpoint.clone(),
            result_checkpoint: Some(old.integrated_checkpoint.clone()),
            by: old.by.clone(),
            reason: Some(format!("no evidence until {}", old.expires_at)),
            ..new("expired")
        })?;
        reserve(None)?;
    }
    Ok(match answer {
        Answer::Again { .. } | Answer::Unsigned(_) => unreachable!("answered above"),
        Answer::Queued { behind } => {
            // Not all at the same time.
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let more = now.map_or(0, |d| u64::from(d.subsec_micros()) % 500);
            let retry_after = Duration::from_millis(1000 + more);
            Integrated::Queued {
                behind,
                retry_after,
            }
        }
        Answer::Refused(why) => {
            let integration = record(Integration {
                reason: Some(why.to_string()),
                ..new("rejected")
            })?;
            Integrated::Refused { why, integration }
        }
        Answer::Conflict(conflicts) => {
            let keys = conflicts.iter().map(|c| c.key.clone()).collect();
            let integration = record(Integration {
                conflict_keys: Some(keys),
                ..new("conflict")
            })?;
            Integrated::Conflict {
                conflicts,
                integration,
            }
        }
        Answer::Advance {
            checkpoint,
            carried,
            approvals,
        } => {
            let made = checkpoint.map(|c| put((*c).into())).transpose()?;
            let head = made.clone().unwrap_or(request.checkpoint.to_owned());
            if !request.dry_run {
                store.set_ref(&format!("head:{}", request.view), &head)?;
            }
            let binding = if carried { "carried" } else { "fresh" };
            let integration = record(Integration {
                result_checkpoint: made,
                evidence_binding: Some(binding.to_owned()),
                carried_approvals: approvals,
                ..new("advanced")
            })?;
            if queue.held.is_some() {
                reserve(None)?;
            }
            Integrated::Advanced { head, integration }
        }
        Answer::Wait {
            checkpoint,
            required,
            missing,
            left_out,
            time,
        } => {
            let tree_hash = checkpoint.tree_hash.clone();
            let held = queue.held.as_ref().filter(|r| r.tree_hash == tree_hash);
            let checkpoint = match held {
                Some(held) => held.integrated_checkpoint.clone(),
                None => put((*checkpoint).into())?,
            };
            reserve(Some(&Reservation {
                ticket_id: queue.ticket.clone(),
                submitted_checkpoint: request.checkpoint.to_owned(),
                integrated_checkpoint: checkpoint.clone(),
                tree_hash: tree_hash.clone(),
                required_checks: required.clone(),
                by: request.by.to_owned(),
                expires_at: timestamp(SystemTime::now() + time),
            }))?;
            let why = || format!("dated later than now: {}", tell_early(&left_out));
            let integration = record(Integration {
                result_checkpoint: Some(checkpoint.clone()),
                reason: (!left_out.is_empty()).then(why),
                ..new("needs_evidence")
            })?;
            Integrated::NeedsEvidence {
                ticket: queue.ticket.clone(),
                checkpoint,
                tree_hash,
                required_checks: required,
                missing_locally: missing,
                left_out,
                integration,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use avcs_core::identity::sign_message;
    use serde_json::json;

    use super::*;
    use crate::finalize::common::Repo;

    #[test]
    fn what_changes_meanwhile_is_judged_again() {
        let r = Repo::new();
        r.protection(json!({}));
        let ai = r.member("ai:a", "proposer");
        let maintainer = r.member("human:m", "maintainer");
        let op = r.write("a", "ai:a", Some(&ai), json!({}));
        let fold = crate::fold_view(&r.store, "main", &Default::default()).unwrap();
        let ops: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
        let cp = r.checkpoint(&ops, &fold.reduction.tree_hash);
        let message = integrate_message("main", &cp, None);
        let signature = sign_message(&maintainer.private_key, &message).unwrap();
        let request = Integrate {
            view: "main",
            checkpoint: &cp,
            by: "human:m",
            signature: Some(&signature),
            ticket: None,
            dry_run: false,
        };
        let store = Source::new(&r.store);
        let mut judged = 0;
        let answer = integrate_with(store, &request, || {
            judged += 1;
            if judged == 1 {
                r.protection(json!({ "requiredApprovals": 1 }));
            }
        });
        let Ok(Integrated::Refused { why, .. }) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!((why.code(), judged), ("approvals", 2));
        assert_eq!(r.store.get_ref("head:main").unwrap(), None);
        // Only the answer that was given is on record.
        assert_eq!(r.store.list_oids(Some("integration")).unwrap().len(), 1);

        // The operations are read again, too.
        r.protection(json!({}));
        let mut judged = 0;
        let answer = integrate_with(store, &request, || {
            judged += 1;
            if judged == 1 {
                r.alter(&op, "declaredPurpose", json!("another"));
                r.member("ai:b", "proposer");
            }
        });
        let Ok(Integrated::Refused { why, .. }) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!((why.code(), judged), ("quarantined", 2));

        let mut n = 0;
        let answer = integrate_with(store, &request, || {
            n += 1;
            r.protection(json!({ "requiredApprovals": 1 + n }));
        });
        assert!(matches!(answer, Err(RepoError::Unsettled)));
    }
}
