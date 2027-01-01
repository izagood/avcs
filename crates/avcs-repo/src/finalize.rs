//! Making a checkpoint the protected head of a view.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use avcs_core::{Outline, Value, Wanted};
use avcs_objects::{
    Actor, ActorKind, Approval, Checkpoint, Decision, Evidence, EvidenceKind, EvidenceResult,
    Operation, OperationKind, OperationStatus, Override, Protection, RoleName,
};
use avcs_reducer::{ReduceError, cmp_utf16, keys_of};
use avcs_store::lock::{LockGuard, LockOptions};
use avcs_store::membership::role_weight;
use avcs_store::{ObjectStore, StoreError};

use crate::head::{self, named_in};
use crate::memo::Memo;
use crate::read::{
    Condition, Inspection, Source, active_policy, as_typed, check_oid, checkpoint, closure, deps,
    get_view, if_present, read, read_operation, read_typed,
};
use crate::trust::{Records, Said};
use crate::view::{FILTER, Scope, cut, fold, intents, is_unclear};
use crate::{Fold, FoldOptions, Listed, RepoError, Trust};

/// A request to make a checkpoint the protected head of a view.
#[derive(Debug, Clone, Copy)]
pub struct Finalize<'a> {
    /// The name of the view.
    pub view: &'a str,
    /// The checkpoint.
    pub checkpoint: &'a str,
    /// The head it is to replace, or `None` if there is none yet.
    pub parent: Option<&'a str>,
    /// Who asks for it.
    pub by: &'a str,
    /// Their signature of [`finalize_message`]. Not needed in a repository without members.
    pub signature: Option<&'a str>,
}

/// What whoever finalizes has to sign.
pub fn finalize_message(view: &str, checkpoint: &str, parent: Option<&str>) -> String {
    format!("finalize:{view}:{checkpoint}:{}", parent.unwrap_or(""))
}

/// The answer to a [`Finalize`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "the checkpoint may have been refused"]
pub enum Verdict {
    /// The checkpoint is the protected head now.
    Finalized,
    /// The head is what it was.
    Refused(Refusal),
}

/// Something that an operation names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The operation.
    pub operation: String,
    /// The oid of what it names.
    pub oid: String,
}

/// Something that is dated later than now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Early {
    /// Its oid.
    pub oid: String,
    /// The time it gives.
    pub created_at: String,
}

/// Why a checkpoint does not become the head. Oids are listed as far as [`Listed`] keeps them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The head is not the one to be replaced. It is the checkpoint itself if an earlier request
    /// was carried out but its answer got lost.
    #[error("head moved: it is {}", current.as_deref().unwrap_or("not set"))]
    HeadMoved {
        /// The head.
        current: Option<String>,
    },
    /// Whoever asks did not sign for it with a key that goes with the role it takes.
    #[error("{by} did not sign with a key of the role {needs} or a higher one")]
    Role {
        /// Who asks.
        by: String,
        /// The least role.
        needs: RoleName,
    },
    /// The checkpoint shows a workspace that has not joined its line.
    #[error("the checkpoint is of workspace {0}, which has to land first")]
    Workspace(String),
    /// The view shows operations with other statuses than `accepted`. What becomes a head has to be
    /// accepted, so this one takes a view that shows nothing else.
    #[error("the view does not show just the operations that are accepted")]
    Statuses(Vec<OperationStatus>),
    /// Operations that the checkpoint was built on have not arrived.
    #[error("{} operation(s) in the history have not arrived", .0.count)]
    Missing(Listed<String>),
    /// The intents of operations that the checkpoint was built on have not arrived. An intent can
    /// hold an operation back.
    #[error("the intent of {} operation(s) in the history has not arrived", .0.count)]
    MissingIntents(Listed<Named>),
    /// Contents that operations in the history name have not arrived, or not with all their parts.
    #[error("{} content(s) in the history have not arrived", .0.count)]
    MissingContents(Listed<Named>),
    /// Contents that operations in the history name are not what they were stored as, and no
    /// redaction took their place. This copy of them, or of a part of them, was changed.
    #[error("{} content(s) in the history are damaged", .0.count)]
    DamagedContents(Listed<Named>),
    /// Operations that the checkpoint was built on are held back: nobody vouches for them, they
    /// do not have the form of one, or a content they name is malformed. A reviewer can promote
    /// the first. Whatever else is named as an operation is listed here, too.
    #[error("{} operation(s) in the history are held back", .0.count)]
    Quarantined(Listed<String>),
    /// New operations that no member signed count only as part of the head of another view. For a
    /// protected view somebody has to answer for them: a reviewer can promote them.
    #[error("{} new operation(s) are neither signed by a member nor promoted", .0.count)]
    Unpromoted(Listed<String>),
    /// New operations that no member signed are part of the history, but not accepted, so whoever
    /// looks at the tree does not see them. A view that asks for approvals or checks takes them
    /// only once somebody else reports that they pass, or a decision picks them.
    #[error("{} new operation(s) that no member signed are not accepted", .0.count)]
    Unaccepted(Listed<String>),
    /// The tree of the checkpoint is not the one its operations give. What was said about them may
    /// have changed since, or an operation that is part of the tree is not part of the history; make
    /// a new checkpoint.
    #[error("the operations of the checkpoint give the tree {actual}")]
    Tree {
        /// The hash of the tree they give.
        actual: String,
    },
    /// As the head, the checkpoint would not give its own tree: its operations count for more once
    /// they are part of it. A new checkpoint would be refused as well. Somebody who did not promote
    /// them has to report that they pass, or a decision has to pick them or turn them down.
    #[error(
        "as the head, the operations of the checkpoint would give the tree {actual}; they need the evidence of somebody else, or a decision"
    )]
    TreeAsHead {
        /// The hash of the tree they would give.
        actual: String,
        /// The operations that would get another status.
        changed: Listed<String>,
    },
    /// Operations of the head that a checkpoint of the view as it is now would keep are not part
    /// of this one, or it cannot be told because they have not all arrived. Make a new checkpoint
    /// of the view as it is now. To go back to an old one, the protection has to allow it
    /// (`allowForcePush`).
    #[error("{} operation(s) of the head would be lost", .0.count)]
    Rollback(Listed<String>),
    /// Without what somebody passed whose key was revoked since, the operations of the head do not
    /// give the same files any more. For these, somebody else has to report that they pass, or a
    /// reviewer has to decide about them. Then make a new checkpoint.
    #[error("{} operation(s) of the head passed only by the word of a key that was revoked", .0.count)]
    Weakened(Listed<String>),
    /// A check that the view requires did not pass.
    #[error("required check {check} did not pass")]
    Check {
        /// The check.
        check: EvidenceKind,
        /// The evidence of the result that counts, if there is any.
        evidence: Option<String>,
    },
    /// A check that the view requires passed, but not for this very tree.
    #[error("required check {check} did not pass for this very tree")]
    Unbound {
        /// The check.
        check: EvidenceKind,
        /// The evidence.
        evidence: String,
    },
    /// Reviewers asked for changes.
    #[error("changes requested in {} approval(s)", .0.count)]
    ChangesRequested(Listed<String>),
    /// Too few people approved the checkpoint, not counting who wrote what is new in it, or
    /// promoted it if no member signed it, and who brought about that something of the head is gone
    /// or changed; see [`finalize`].
    #[error("needs {needs} approval(s), has {}", approvals.count)]
    Approvals {
        /// How many it takes.
        needs: i64,
        /// Those that count.
        approvals: Listed<String>,
    },
    /// Operations of the head leave with the checkpoint, or the head gives other files now than when
    /// it was finalized. So only approvals that name this head in `replaces` count, and without the
    /// `others` there are too few, or none of a maintainer. Who gave these has to look at what
    /// [leaves](leaving) and how the files change, and approve the checkpoint again.
    #[error(
        "operations of the head {head} leave or count otherwise than before, and {} approval(s) do not say that they replace it; approve again after looking at what changes",
        others.count
    )]
    Replaces {
        /// The head.
        head: String,
        /// How many approvals it takes.
        needs: i64,
        /// Those that count.
        approvals: Listed<String>,
        /// Those that would count if they named the head.
        others: Listed<String>,
    },
    /// No maintainer is among those who approved the checkpoint.
    #[error("needs the approval of a maintainer")]
    OwnerApproval,
    /// There is more to merge than is merged at once, so the tree is without something of the history
    /// that nothing speaks against; see [`Fold::set_aside`] and [`Fold::unmerged`]. Decide about it,
    /// or build on what is there.
    #[error(
        "{} operation(s) are left out and {} file(s) are not merged because there is too much to merge",
        operations.count,
        files.count
    )]
    Unmerged {
        /// The operations of the history that are set aside.
        operations: Listed<String>,
        /// The files that are not merged and where something of the history waits for a decision
        /// that was not part of the head.
        files: Listed<String>,
    },
    /// The operations of the head give other files than when it was finalized, and it takes too much
    /// to find out whether those who gave `others` brought that about. So these do not count, and
    /// without them there are too few approvals, or none of a maintainer. Somebody who said less
    /// about these operations, or nothing, has to approve the checkpoint.
    #[error(
        "{} approval(s) do not count because it takes too much to find out whether they are of somebody who changed the head; somebody who said less about its operations has to approve",
        others.count
    )]
    Unclear {
        /// How many approvals it takes.
        needs: i64,
        /// Those that count.
        approvals: Listed<String>,
        /// Those that may not count.
        others: Listed<String>,
    },
    /// What `why` says, and results of that check or approvals were left out because they are dated
    /// later than now; see [`finalize`]. Correct the clock of whoever gave them and ask for them
    /// again, or wait until then.
    #[error("{why}; {} dated later than now: {}", left_out.count, tell_early(left_out))]
    Early {
        /// What is missing without them.
        why: Box<Refusal>,
        /// What was left out.
        left_out: Listed<Early>,
    },
}

/// The first of `early`, for a message.
pub(crate) fn tell_early(early: &Listed<Early>) -> String {
    const SHOWN: usize = 3;
    let each = early.first.iter().take(SHOWN).map(|e| {
        // Somebody else wrote the time, so it can be any text.
        let at: String = e.created_at.chars().take(40).collect();
        format!("{} ({at:?})", e.oid)
    });
    let more = if early.count > SHOWN { ", …" } else { "" };
    each.collect::<Vec<_>>().join(", ") + more
}

impl Refusal {
    /// This, because `left_out` was left out, if there is anything.
    fn without(self, left_out: Listed<Early>) -> Self {
        match left_out.is_empty() {
            true => self,
            false => Refusal::Early {
                why: Box::new(self),
                left_out,
            },
        }
    }

    /// If `fold` is without something of the history `within` because there is too much to merge.
    /// `replaced` are the operations of the head: a file that is not merged is as they left it.
    pub(crate) fn unmerged(
        fold: &Fold,
        within: &HashSet<String>,
        replaced: &HashSet<String>,
    ) -> Option<Self> {
        let waits = |oid: &String| {
            let status = fold.reduction.statuses.get(oid);
            within.contains(oid)
                && !replaced.contains(oid)
                && status == Some(&OperationStatus::NeedsDecision)
        };
        let aside = fold.set_aside.iter().map(|s| &s.operation);
        let aside: Vec<String> = aside.filter(|oid| within.contains(*oid)).cloned().collect();
        let files = fold.unmerged.iter().zip(&fold.unmerged_ops);
        let files = files.filter(|(_, ops)| ops.iter().any(waits));
        let files: Vec<String> = files.map(|(u, _)| u.file.clone()).collect();
        if aside.is_empty() && files.is_empty() {
            return None;
        }
        Some(Refusal::Unmerged {
            operations: aside.into_iter().collect(),
            files: files.into_iter().collect(),
        })
    }

    /// A name for programs to go by.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Early { why, .. } => why.code(),
            Refusal::HeadMoved { .. } => "head_moved",
            Refusal::Role { .. } => "role",
            Refusal::Workspace(_) => "workspace",
            Refusal::Statuses(_) => "statuses",
            Refusal::Missing(_) => "missing",
            Refusal::MissingIntents(_) => "missing_intents",
            Refusal::MissingContents(_) => "missing_contents",
            Refusal::DamagedContents(_) => "damaged_contents",
            Refusal::Quarantined(_) => "quarantined",
            Refusal::Unpromoted(_) => "unpromoted",
            Refusal::Unaccepted(_) => "unaccepted",
            Refusal::Tree { .. } => "tree",
            Refusal::TreeAsHead { .. } => "tree_as_head",
            Refusal::Rollback(_) => "rollback",
            Refusal::Weakened(_) => "weakened",
            Refusal::Check { .. } => "check",
            Refusal::Unbound { .. } => "unbound",
            Refusal::ChangesRequested(_) => "changes_requested",
            Refusal::Approvals { .. } => "approvals",
            Refusal::Replaces { .. } => "replaces",
            Refusal::Unclear { .. } => "unclear",
            Refusal::OwnerApproval => "owner_approval",
            Refusal::Unmerged { .. } => "unmerged",
        }
    }
}

/// Judging a large repository can take longer than others wait before they take a lock for
/// abandoned.
const LOCK: LockOptions = LockOptions {
    max_wait: Duration::from_millis(100),
    stale: Duration::from_secs(30),
    heartbeat: Some(Duration::from_secs(5)),
};
/// How long to wait for the lock. That is done in steps of `LOCK.max_wait`, to be able to stop.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often to judge again when the members or the rules have changed meanwhile.
pub(crate) const ATTEMPTS: usize = 5;
/// How far the clock of somebody else may be ahead of the one here.
const AHEAD: Duration = Duration::from_secs(5 * 60);

/// Make a checkpoint the protected head of a view, if the rules of the repository allow it.
///
/// - Every operation that the checkpoint was built on has to be here, and none may be held back;
///   see [`fold_view`](crate::fold_view). This holds for every view, as whatever is part of a
///   protected head counts from then on. The tree has to be the one that the operations give.
/// - The intents and contents that these operations name have to be here, too, and each content has
///   to be the one its oid stands for, unless it was redacted.
/// - The tree must still be the same once the checkpoint is the head, which can make an operation
///   count for more. This holds for every view, too.
/// - What is part of the head and would be part of a checkpoint of the view as it is now has to be
///   part of this one, unless the protection allows to force. A view without a protection does not.
/// - If the head has other files now because a key was revoked that somebody passed its operations
///   with, that has to be settled first; see [`Refusal::Weakened`].
/// - The view has to show the operations that are accepted and no others; see
///   [`Refusal::Statuses`].
/// - Whoever asks has to be a member and have signed for it: with the role that the view's
///   protection names, or as a maintainer if it has none.
/// - What the checkpoint says about evidence is ignored. The required checks have to have passed
///   by what is stored, unless an admin waived them, and the required approvals have to be there.
///   The word of somebody who wrote part of what is new does not count for it, under whatever name.
///   So does that of somebody who brought about that the head changes otherwise:
///   - If operations of the head are not part of the history, those who decided about them, and those
///     who wrote or promoted others that are about the same files, or decided about these.
///   - If they are, but new ones take their place, those who decided about either.
///   - If the operations of the head do not give its tree any more, those who decided about them, and
///     those who promoted any that no member signed and that only their own word lets pass. Those
///     without whose evidence they would give yet another tree do not approve it either, but the
///     checks that they report count. Somebody who said different things
///     answers for what of it counts now.
/// - What is dated more than five minutes later than now by the clock here counts only against the
///   checkpoint. An approval or a result that passes does not count. Any other result only takes
///   back what the same person passed in the same check, and if it is not for this very tree, not what
///   passed for it. A request for changes, or whatever else a reviewer says instead of approving,
///   counts as ever. If the checkpoint is refused, [`Refusal::Early`] tells what was left out.
/// - As many people as the approvals that it takes can agree to approve what one of them did. If no
///   approval is required, a maintainer finalizes alone.
/// - The state that the checkpoint stands for has to be [complete](Refusal::Unmerged). If operations of
///   the head leave, whoever decided about a file with more edits than are merged is taken for one of
///   the authors.
/// - If operations of the head [leave](leaving), or do not give its tree any more, and the protection
///   does not allow to force, an approval counts only if its `replaces` is the head. One that does
///   not count takes nothing back that was said before it. A request for changes always counts.
/// - Whoever promoted a new operation that no member signed is taken for one of its authors. If
///   nobody did, a view with a protection refuses it, also if it is part of another view's head.
///   If the protection asks for approvals or checks, such an operation has to be accepted, or
///   superseded by a later one, too.
/// - With neither root keys nor memberships, only the parent, the workspace and the history are
///   looked at, and a view with a protection cannot be finalized: nobody has a role.
/// - A protection, policy, view or head that is malformed is an error, and so are a protection that
///   lets a lower role than maintainer finalize and a malformed approval of this checkpoint, which
///   may be a request for changes. An approval in a form that is not read here (see
///   [`ObjectStore::unread`]) is malformed, too, but only a reviewer's holds the checkpoint up.
/// - An operation of the history that is stored in such a form is an error that tells why, and so is
///   one of a kind that this version does not know, or a decision of a reviewer about an operation of
///   the history or the head that is in such a form. Evidence in such a form counts if it is a
///   member's and says that a required check failed.
///
/// The head is written last and at once, under a lock that other processes and the reference
/// implementation respect. Just before that the members, revocations and rules are read again, and
/// if they have changed the checkpoint is judged anew. A revocation that is stored later than that
/// takes effect with the next checkpoint.
pub fn finalize(store: &ObjectStore, request: &Finalize) -> Result<Verdict, RepoError> {
    finalize_until(store, request, &|| false)
}

/// [`finalize`], which gives up soon after `stop` returns true; [`RepoError::is_stopped`] tells that
/// this is why there is no answer. The head is what it was then, and others can finalize at once.
///
/// `stop` is asked as by [`fold_view_until`](crate::fold_view_until), and also while another process
/// holds the lock and just before the head is written. It is not asked while the members are checked
/// and the objects are listed.
pub fn finalize_until(
    store: &ObjectStore,
    request: &Finalize,
    stop: &dyn Fn() -> bool,
) -> Result<Verdict, RepoError> {
    finalize_with(Source::until(store, stop), request, || ())
}

/// [`finalize_until`]; `judged` is called each time that the checkpoint was found to be fine.
fn finalize_with(
    store: Source,
    request: &Finalize,
    mut judged: impl FnMut(),
) -> Result<Verdict, RepoError> {
    let name = format!("finalize:{}", request.view);
    let lock = lock(store, &name)?;
    for _ in 0..ATTEMPTS {
        store.go_on()?;
        let basis = Basis::read(&store, request.view)?;
        let memo = Memo::default();
        if let Some(refusal) = judge(store.with(&memo), request, &basis)? {
            return Ok(Verdict::Refused(refusal));
        }
        judged();
        if Basis::read(&store, request.view)? != basis {
            continue;
        }
        store.go_on()?;
        if !lock.renew() {
            return Err(RepoError::LockLost(name));
        }
        store.set_ref(&format!("head:{}", request.view), request.checkpoint)?;
        return Ok(Verdict::Finalized);
    }
    Err(RepoError::Unsettled)
}

/// What a checkpoint would take out of the protected head of a view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leaving {
    /// The protected head now. Whoever approves the checkpoint names it in `replaces`.
    pub head: Option<String>,
    /// The operations of the head that are not part of the checkpoint, or no longer of its files.
    /// Not those that the files of the head are already without, if they are still part of the
    /// checkpoint. Always empty in a repository without members.
    pub operations: Listed<String>,
    /// Whether an approval of the checkpoint counts only if it names the head in `replaces`. So it is
    /// if `operations` leave, and also if there are none but the operations of the head do not give
    /// its tree any more: then look at how the files change. Never if the view has no protection, or
    /// one that allows to force.
    pub needs_replaces: bool,
}

/// What `checkpoint` would take out of the protected head of `view`, to be shown before somebody
/// approves it. [`finalize`] goes by the same. It is refused if the history of the checkpoint is not
/// in order, if its operations do not give its tree, or if it [loses](Refusal::Rollback) something
/// of the head.
///
/// That it is not refused does not mean that [`finalize`] takes the checkpoint. Besides who asks, the
/// checks and the approvals, that also looks at whether the head [passed](Refusal::Weakened) by a key
/// that was revoked, at whether the tree [stays](Refusal::TreeAsHead) once the checkpoint is the
/// head, and at who answers for what is new.
///
/// Take [`Leaving::head`] for the approval, and do not read the head again: it may have moved.
pub fn leaving(
    store: &ObjectStore,
    view: &str,
    checkpoint: &str,
) -> Result<Result<Leaving, Refusal>, RepoError> {
    leaving_until(store, view, checkpoint, &|| false)
}

/// [`leaving`], which gives up soon after `stop` returns true; see [`finalize_until`].
pub fn leaving_until(
    store: &ObjectStore,
    view: &str,
    checkpoint: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Result<Leaving, Refusal>, RepoError> {
    let found = look(Source::until(store, stop), view, checkpoint, false)?;
    Ok(found.map(|(leaving, _)| leaving))
}

/// How a checkpoint would change the files of the protected head of a view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files {
    /// The files that differ, by path.
    pub changed: BTreeMap<String, FileChange>,
    /// Whether the tree of the head could be told, from its operations and what had been said about
    /// them by then. If not, `changed` is the difference from what they give now, and the files of
    /// the head were others. Tell whoever looks.
    pub head_is_as_it_was: bool,
}

/// The contents of a file before and after, by the oids of their blobs. One that was merged may
/// not be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// In the head. `None` if the file is new.
    pub before: Option<String>,
    /// In the checkpoint. `None` if the file is gone.
    pub after: Option<String>,
}

/// [`leaving`], and how the files change, for a person to look at before they approve. Both go by
/// the same head. The files are `None` in a repository without members, where nobody approves.
pub fn proposal(
    store: &ObjectStore,
    view: &str,
    checkpoint: &str,
) -> Result<Result<(Leaving, Option<Files>), Refusal>, RepoError> {
    look(Source::new(store), view, checkpoint, true)
}

fn look(
    store: Source,
    view: &str,
    checkpoint: &str,
    with_files: bool,
) -> Result<Result<(Leaving, Option<Files>), Refusal>, RepoError> {
    let basis = Basis::read(&store, view)?;
    let force = basis.rules(store)?.is_some_and(|p| p.allow_force_push);
    let checkpoint = crate::read::checkpoint(store, checkpoint)?;
    let (mut operations, mut needs_replaces) = (Listed::default(), false);
    let mut files = None;
    match compare(store, view, &checkpoint, &basis, force)? {
        Ok(Some(change)) => {
            let folds = change.folds(store, &basis.trust, view);
            let mut gone: Vec<String> = change.gone(&folds)?.all.into_iter().collect();
            gone.sort();
            if basis.protection.is_some() && !force {
                needs_replaces = !gone.is_empty() || change.head_differs(&folds)?;
            }
            operations = gone.into_iter().collect();
            if with_files {
                files = Some(change.files(&folds)?);
            }
        }
        Ok(None) => (),
        Err(refusal) => return Ok(Err(refusal)),
    }
    let leaving = Leaving {
        head: basis.head,
        operations,
        needs_replaces,
    };
    Ok(Ok((leaving, files)))
}

/// Take the lock `name`, as long as `store` goes on.
pub(crate) fn lock(store: Source, name: &str) -> Result<LockGuard, RepoError> {
    let since = Instant::now();
    loop {
        store.go_on()?;
        match store.lock(name, &LOCK) {
            Err(StoreError::LockTimeout(_)) if since.elapsed() < PATIENCE => (),
            lock => return Ok(lock?),
        }
    }
}

/// What a judgment rests on that must not change before it is carried out.
#[derive(PartialEq)]
pub(crate) struct Basis {
    pub trust: Trust,
    pub head: Option<String>,
    protection: Option<String>,
    pub policy: Option<String>,
    pub view: Option<String>,
}

impl Basis {
    /// The rules of the view.
    pub fn rules(&self, store: Source) -> Result<Option<Protection>, RepoError> {
        let oid = self.protection.as_ref();
        oid.map(|oid| protection(store, oid)).transpose()
    }

    pub fn read(store: &ObjectStore, view: &str) -> Result<Self, RepoError> {
        Ok(Self {
            head: store.get_ref(&format!("head:{view}"))?,
            protection: store.get_ref(&format!("protection:{view}"))?,
            policy: store.get_ref("policy")?,
            view: store.get_ref(&format!("view:{view}"))?,
            // Whoever may store something can add a membership without effect at any time.
            trust: Trust::load(store)?.effective(),
        })
    }
}

fn judge(store: Source, request: &Finalize, basis: &Basis) -> Result<Option<Refusal>, RepoError> {
    let trust = &basis.trust;
    let protection = basis.rules(store)?;
    let force = protection.as_ref().is_some_and(|p| p.allow_force_push);
    // A signature must not be readable as one of something else.
    let readable = !request.parent.is_some_and(|p| p.contains(':'));
    if basis.head.as_deref() != request.parent && !(force && readable) {
        let current = basis.head.clone();
        return Ok(Some(Refusal::HeadMoved { current }));
    }
    if trust.is_governed() || protection.is_some() {
        let needs = protection
            .as_ref()
            .map_or(RoleName::Maintainer, |p| p.finalize_role.clone());
        let message = finalize_message(request.view, request.checkpoint, request.parent);
        let signature = request.signature.unwrap_or_default();
        if !trust.signed(request.by, &message, signature, &needs) {
            let by = request.by.to_owned();
            return Ok(Some(Refusal::Role { by, needs }));
        }
    }

    let proposal = Proposal {
        view: request.view,
        checkpoint: &checkpoint(store, request.checkpoint)?,
        approved: request.checkpoint,
    };
    weigh(store, &proposal, basis, protection.as_ref(), None)
}

/// A checkpoint that is to become the head of a view.
pub(crate) struct Proposal<'a> {
    pub view: &'a str,
    pub checkpoint: &'a Checkpoint,
    /// The oid of the checkpoint whose approvals count. It has the same new operations.
    pub approved: &'a str,
}

/// Looks at the checks once there are enough approvals.
pub(crate) type Last<'l> =
    &'l mut dyn FnMut(&Case, &Change, &[Said<Approval>]) -> Result<Option<Refusal>, RepoError>;

/// Whether `proposal` may become the head, whoever asks for it. If `last` is given, it is called
/// after everything else instead of looking at the checks before the approvals. It is not called if
/// the view has no `protection`.
pub(crate) fn weigh(
    store: Source,
    proposal: &Proposal,
    basis: &Basis,
    protection: Option<&Protection>,
    last: Option<Last>,
) -> Result<Option<Refusal>, RepoError> {
    let (trust, view) = (&basis.trust, proposal.view);
    let force = protection.is_some_and(|p| p.allow_force_push);
    let change = match compare(store, view, proposal.checkpoint, basis, force)? {
        Ok(Some(change)) => change,
        Ok(None) => return Ok(None),
        Err(refusal) => return Ok(Some(refusal)),
    };
    let folds = change.folds(store, trust, view);
    let (mut authors, mut passers) = (BTreeSet::<String>::new(), BTreeSet::new());
    let mut unclear = BTreeMap::new();
    let gone = match protection {
        Some(_) => change.gone(&folds)?,
        None => Gone::default(),
    };
    let mut leaves = !gone.all.is_empty();
    let mut files = HashSet::new();
    if leaves {
        (authors, files) =
            folds.displaced_by(&change.replaced, &gone, change.now(), change.by_view())?;
    }
    let Change {
        history,
        replaced,
        head,
        fold,
        whole,
        ..
    } = &change;
    let mut case = protection.map(|protection| Case {
        store,
        trust,
        view,
        checkpoint: proposal.approved,
        protection,
        authors: BTreeSet::new(),
        passers: BTreeSet::new(),
        unclear: BTreeMap::new(),
        replaces: None,
        latest: timestamp(SystemTime::now() + AHEAD),
    });
    let said = match case.as_ref().map(|case| case.said()) {
        Some(Err(e)) if e.is_stopped() => return Err(e),
        said => said,
    };
    if let Some(head) = head {
        // If that failed, it is told where they are counted.
        let approvers = said.iter().flatten().flatten().map(|a| a.what.by.clone());
        let approvers = approvers.collect();
        let others = protection.is_some_and(|p| !p.required_checks.is_empty());
        let mut work = head::Work::new();
        if leaves {
            let left = head::Left {
                ops: &gone.all,
                files: &files,
            };
            let mut part = work.half();
            // What is not in the history can have made the difference as well.
            let scopes: &[bool] = match change.by_view() {
                true => &[false],
                false if folds.is_all()? => &[true],
                false => &[true, false],
            };
            for own in scopes {
                let asked = head::Asked {
                    first: &approvers,
                    others,
                    known: &authors,
                };
                let scope = folds.scope(*own, None);
                let found = head::leaving_by(store, trust, view, scope, &left, asked, &mut part)?;
                authors.extend(found.decided);
                passers.extend(found.passed);
                for (who, decides) in found.unknown {
                    *unclear.entry(who).or_default() |= decides;
                }
            }
            work.give_back(part);
        }
        let asked = head::Asked {
            first: &approvers,
            others,
            known: &authors,
        };
        let tree = protection.map(|_| (head.tree_hash.as_str(), asked, &mut work));
        let review = head::review(store, trust, view, replaced, tree, false)?;
        if !review.weakened.is_empty() {
            return Ok(Some(Refusal::Weakened(review.weakened)));
        }
        authors.extend(review.changed_by);
        passers.extend(review.passed_by);
        for (who, decides) in review.unknown {
            *unclear.entry(who).or_default() |= decides;
        }
        leaves |= review.differs;
    }
    let (Some(protection), Some(case), Some(said)) = (protection, &mut case, said) else {
        return folds.as_head(fold, *whole);
    };

    let (mut unpromoted, mut unaccepted) = (Vec::new(), Vec::new());
    for (oid, written) in history.iter().filter(|(oid, _)| !replaced.contains(*oid)) {
        authors.insert(written.by.clone());
        if let Some(promoters) = &written.promoters {
            authors.extend(promoters.iter().map(|p| p.to_string()));
            if promoters.is_empty() {
                unpromoted.push(oid.clone());
            }
            let status = fold.reduction.statuses.get(oid);
            if !matches!(
                status,
                Some(OperationStatus::Accepted | OperationStatus::Superseded)
            ) {
                unaccepted.push(oid.clone());
            }
        }
    }
    if !unpromoted.is_empty() {
        unpromoted.sort();
        let unpromoted = unpromoted.into_iter().collect();
        return Ok(Some(Refusal::Unpromoted(unpromoted)));
    }
    let asks = protection.required_approvals > 0
        || protection.require_owner_approval
        || !protection.required_checks.is_empty();
    if asks && !unaccepted.is_empty() {
        unaccepted.sort();
        let unaccepted = unaccepted.into_iter().collect();
        return Ok(Some(Refusal::Unaccepted(unaccepted)));
    }
    if let Some(refusal) = folds.as_head(fold, *whole)? {
        return Ok(Some(refusal));
    }
    (case.authors, case.passers, case.unclear) = (authors, passers, unclear);
    case.replaces = basis.head.as_deref().filter(|_| leaves && !force);
    let Some(last) = last else {
        if let Some(refusal) = case.checks(history, fold)? {
            return Ok(Some(refusal));
        }
        return case.approvals(&said?);
    };
    let said = said?;
    match case.approvals(&said)? {
        None => last(case, &change, &said),
        refusal => Ok(refusal),
    }
}

/// What a checkpoint would make of the head.
pub(crate) struct Change {
    pub history: History,
    /// The operations in `history`.
    within: HashSet<String>,
    head: Option<Checkpoint>,
    /// The operations in the history of the head.
    replaced: HashSet<String>,
    /// The state that the checkpoint stands for.
    pub fold: Fold,
    /// Whether it took the whole view to get `fold`.
    whole: bool,
    /// The whole view if `fold` is not, and the history lacks something of the head.
    other: Option<Fold>,
}

impl Change {
    fn folds<'a>(&'a self, store: Source<'a>, trust: &'a Trust, view: &'a str) -> Folds<'a> {
        Folds {
            store,
            trust,
            view,
            within: &self.within,
        }
    }

    /// Whether [`now`](Self::now) is the whole view.
    fn by_view(&self) -> bool {
        self.whole || self.other.is_some()
    }

    /// What tells which operations of the head leave.
    fn now(&self) -> &Fold {
        self.other.as_ref().unwrap_or(&self.fold)
    }

    /// The operations of the head that leave: they are not in the history, or
    /// [left out](Folds::left_out).
    fn gone(&self, folds: &Folds) -> Result<Gone, RepoError> {
        let mut gone = folds.left_out(&self.replaced, self.head.as_ref(), self.now())?;
        let others = self.replaced.difference(&self.within).cloned();
        gone.all.extend(others);
        Ok(gone)
    }

    /// How the files of the head change.
    fn files(&self, folds: &Folds) -> Result<Files, RepoError> {
        let (mut before, mut head_is_as_it_was) = (BTreeMap::new(), true);
        if let Some(head) = &self.head {
            let itself = folds.as_it_was(&self.replaced, head)?.reduction;
            head_is_as_it_was = itself.tree_hash == head.tree_hash;
            before = itself.tree.into_iter().collect();
        }
        let after = &self.fold.reduction.tree;
        let mut changed = BTreeMap::new();
        for path in before.keys().chain(after.keys()) {
            let (before, after) = (before.get(path), after.get(path));
            if before != after {
                let change = FileChange {
                    before: before.cloned(),
                    after: after.cloned(),
                };
                changed.insert(path.clone(), change);
            }
        }
        Ok(Files {
            changed,
            head_is_as_it_was,
        })
    }

    /// Whether the operations of the head do not give its tree any more.
    fn head_differs(&self, folds: &Folds) -> Result<bool, RepoError> {
        let Some(head) = &self.head else {
            return Ok(false);
        };
        let itself = folds.itself(&self.replaced)?;
        Ok(itself.reduction.tree_hash != head.tree_hash)
    }
}

/// Operations of the head that leave.
#[derive(Default)]
struct Gone {
    all: HashSet<String>,
    /// Those of them that the head by itself does without now, whatever else there is.
    /// [`head::review`] tells who brought that about.
    by_head: HashSet<String>,
}

/// Compare `proposed`, a checkpoint of `view`, with the head. It is refused if its history or its
/// tree is not in order, or if it loses something of the head and that is not to be done by `force`.
/// `None` if there are no members, so that nothing but the history is looked at.
fn compare(
    store: Source,
    view: &str,
    proposed: &Checkpoint,
    basis: &Basis,
    force: bool,
) -> Result<Result<Option<Change>, Refusal>, RepoError> {
    let trust = &basis.trust;
    if let Some(workspace) = proposed.workspace.as_ref().filter(|w| !w.is_empty()) {
        return Ok(Err(Refusal::Workspace(workspace.clone())));
    }
    let history = match history(store, trust, view, &proposed.head_ops)? {
        Ok(history) => history,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if !trust.is_governed() {
        return Ok(Ok(None));
    }
    let within: HashSet<String> = history.keys().cloned().collect();
    let folds = Folds {
        store,
        trust,
        view,
        within: &within,
    };
    let State {
        head,
        replaced,
        fold,
        whole,
    } = match folds.state(proposed, basis.head.as_deref())? {
        Ok(state) => state,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let mut other = None;
    // What the whole view gives can leave out something of the head although the history names it.
    if !whole && !replaced.is_subset(&within) {
        other = Some(folds.fold(true, None)?);
    }
    if whole || other.is_some() {
        let lost = folds.lost(&replaced, other.as_ref().unwrap_or(&fold))?;
        if !force && !lost.is_empty() {
            return Ok(Err(Refusal::Rollback(lost)));
        }
    }
    Ok(Ok(Some(Change {
        history,
        within,
        head,
        replaced,
        fold,
        whole,
        other,
    })))
}

/// Fail if a reviewer decided about an operation of the history or of the head in a form that is not
/// read here: then the tree is not known. Without members nobody is known to be a reviewer, so
/// nothing fails.
fn decisions_are_read(
    store: Source,
    trust: &Trust,
    within: &HashSet<String>,
    replaced: &HashSet<String>,
) -> Result<(), RepoError> {
    let mut either = None;
    for oid in store.list_oids(Some("decision"))? {
        let e = match if_present(read(store, &oid)) {
            Err(e @ RepoError::Malformed { .. }) => e,
            read => {
                read?;
                continue;
            }
        };
        let wanted = Wanted {
            inner: &[],
            lists: &["chosenOps", "rejectedOps"],
            oids: either.get_or_insert_with(|| within.union(replaced).cloned().collect()),
        };
        let said = trust.vouched_outline(&store, &oid, &RoleName::Reviewer, &wanted)?;
        if said.is_some_and(|(outline, _)| !outline.named.is_empty()) {
            return Err(e);
        }
    }
    Ok(())
}

/// The rules of a view.
fn protection(store: Source, oid: &str) -> Result<Protection, RepoError> {
    let protection: Protection = read_typed(store, oid, "protection")?;
    let role = &protection.finalize_role;
    if role_weight(role) < role_weight(&RoleName::Maintainer) {
        let reason = format!("finalizeRole has to be maintainer or admin, not {role}");
        return Err(RepoError::malformed(oid, reason));
    }
    Ok(protection)
}

/// Who answers for an operation.
pub(crate) struct Written {
    /// The author that it names.
    by: String,
    /// See [`Records::promoters`].
    promoters: Option<Vec<Rc<str>>>,
}

/// The operations of a history.
pub(crate) type History = HashMap<String, Written>;

/// Every operation that `heads` were built on, and `heads` themselves, with who answers for each.
/// They, their intents and their contents have to be here and in order.
pub(crate) fn history(
    store: Source,
    trust: &Trust,
    view: &str,
    heads: &[String],
) -> Result<Result<History, Refusal>, RepoError> {
    let mut records = Records::new(store, trust, view);
    let (mut missing, mut held) = (Listed::default(), Vec::new());
    let mut ops: Vec<Operation> = Vec::new();
    let mut seen: HashSet<String> = heads.iter().cloned().collect();
    let mut todo: Vec<String> = seen.iter().cloned().collect();
    todo.sort();
    while let Some(oid) = todo.pop() {
        let Some(obj) = if_present(read_operation(store, &oid))? else {
            missing.push(oid);
            continue;
        };
        for dep in deps(&obj) {
            if !seen.contains(dep) {
                seen.insert(dep.to_owned());
                todo.push(dep.to_owned());
            }
        }
        let op = match obj.str_field("type") {
            Some("operation") => records.operation(&oid, &obj)?,
            _ => None,
        };
        match op {
            Some(op) => ops.push(op),
            None => held.push(oid),
        }
    }
    if !missing.is_empty() {
        return Ok(Err(Refusal::Missing(missing)));
    }
    let intents = intents(&mut records, &ops)?;
    ops.retain_mut(|op| {
        let unclear = is_unclear(op, &intents);
        if unclear {
            held.extend(op.oid.take());
        }
        !unclear
    });

    let mut inspection = Inspection::default();
    let (mut no_intent, mut no_content) = (Listed::default(), Listed::default());
    let mut damaged = Listed::default();
    for op in &ops {
        let operation = op.oid.as_deref().unwrap_or_default();
        let named = |oid: &String| Named {
            operation: operation.to_owned(),
            oid: oid.clone(),
        };
        if !intents.contains_key(&op.intent_oid) {
            no_intent.push(named(&op.intent_oid));
        }
        let mut malformed = false;
        let contents = [&op.body.blob_oid, &op.body.base_blob_oid];
        for oid in contents.into_iter().flatten().filter(|o| !o.is_empty()) {
            match inspection.content(store, oid)? {
                Condition::Sound => (),
                Condition::Missing => no_content.push(named(oid)),
                Condition::Malformed => malformed = true,
                Condition::Damaged => damaged.push(named(oid)),
            }
        }
        if malformed {
            held.push(operation.to_owned());
        }
    }
    if !held.is_empty() {
        return Ok(Err(Refusal::Quarantined(held.into_iter().collect())));
    }
    if !damaged.is_empty() {
        return Ok(Err(Refusal::DamagedContents(damaged)));
    }
    if !no_intent.is_empty() {
        return Ok(Err(Refusal::MissingIntents(no_intent)));
    }
    if !no_content.is_empty() {
        return Ok(Err(Refusal::MissingContents(no_content)));
    }
    // It would be left out of the tree, and nobody could look at the view with this version.
    for op in &ops {
        if let OperationKind::Other(kind) = &op.body.kind {
            let (oid, kind) = (op.oid.clone().unwrap_or_default(), kind.clone());
            return Err(ReduceError::UnknownKind { oid, kind }.into());
        }
    }
    let history = ops.into_iter().filter_map(|op| {
        let oid = op.oid?;
        let promoters = records.promoters(&oid).map(<[_]>::to_vec);
        let by = op.actor.id;
        Some((oid, Written { by, promoters }))
    });
    Ok(Ok(history.collect()))
}

/// Folds the view that a checkpoint is for.
pub(crate) struct Folds<'a> {
    pub store: Source<'a>,
    pub trust: &'a Trust,
    pub view: &'a str,
    /// The operations in the history of the checkpoint.
    pub within: &'a HashSet<String>,
}

/// The state that a checkpoint stands for; see [`Folds::state`].
pub(crate) struct State {
    /// The protected head.
    head: Option<Checkpoint>,
    /// The operations in the history of the head.
    replaced: HashSet<String>,
    pub fold: Fold,
    /// Whether it took the whole view to get `fold`.
    whole: bool,
}

impl Folds<'_> {
    /// The view, or if not `whole` only what is in the history. `head` is taken for the operations
    /// of the protected head, if given.
    pub fn fold(&self, whole: bool, head: Option<&HashSet<String>>) -> Result<Fold, RepoError> {
        let options = FoldOptions::default();
        let scope = self.scope(!whole, head);
        fold(self.store, self.trust, self.view, &options, scope)
    }

    /// What [`fold`](Self::fold) takes for given; `own` if it is only what is in the history.
    fn scope<'s>(&'s self, own: bool, head: Option<&'s HashSet<String>>) -> Scope<'s> {
        Scope {
            within: own.then_some(self.within),
            head,
            // See `history` and `lost`.
            gaps: true,
            lenient: false,
            filter: FILTER,
            until: None,
        }
    }

    /// Whether all operations there are, are in the history.
    fn is_all(&self) -> Result<bool, RepoError> {
        let ops = self.store.oids("operation")?;
        Ok(ops.iter().all(|oid| self.within.contains(oid)))
    }

    /// The state that `proposed` stands for, next to the protected head `head`. It is refused if the
    /// view shows other operations than the accepted ones, if those of the history do not give the
    /// tree, or if the state is not complete. It is an error if a decision of a reviewer about them is
    /// not read. Without members nobody is known to be one.
    pub fn state(
        &self,
        proposed: &Checkpoint,
        head: Option<&str>,
    ) -> Result<Result<State, Refusal>, RepoError> {
        let store = self.store;
        let statuses = get_view(&store, self.view)?.query.include_statuses;
        if statuses.is_empty() || statuses.iter().any(|s| *s != OperationStatus::Accepted) {
            return Ok(Err(Refusal::Statuses(statuses)));
        }
        let head = head.map(|head| checkpoint(store, head)).transpose()?;
        let heads = head.iter().flat_map(|head| head.head_ops.iter().cloned());
        let replaced = closure(store, heads, false, &HashSet::new())?;
        decisions_are_read(store, self.trust, self.within, &replaced)?;
        let (fold, whole) = match self.matching(proposed)? {
            Ok(found) => found,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if let Some(refusal) = Refusal::unmerged(&fold, self.within, &replaced) {
            return Ok(Err(refusal));
        }
        Ok(Ok(State {
            head,
            replaced,
            fold,
            whole,
        }))
    }

    /// The state that `proposed` stands for, if the operations in its history give its tree, and
    /// whether it took the whole view for that.
    pub fn matching(
        &self,
        proposed: &Checkpoint,
    ) -> Result<Result<(Fold, bool), Refusal>, RepoError> {
        let own = self.fold(false, None)?;
        if own.reduction.tree_hash == proposed.tree_hash {
            return Ok(Ok((own, false)));
        }
        // An operation that is still contended, or lost to another one, is not part of the
        // history, but can hold back or replace others that are. So the checkpoint is also fine if
        // it is how the view looks now.
        let whole = self.fold(true, None)?;
        if whole.reduction.tree_hash == proposed.tree_hash {
            // But not if it leaves out something that the tree has.
            let heads = whole.reduction.head_ops.iter().cloned();
            if closure(self.store, heads, false, self.within)?.is_empty() {
                return Ok(Ok((whole, true)));
            }
        }
        let actual = own.reduction.tree_hash;
        Ok(Err(Refusal::Tree { actual }))
    }

    /// The operations among `replaced`, those of the head, that are not in the history although
    /// they would be in that of a checkpoint of `now`, the whole view, or cannot be judged yet.
    fn lost(&self, replaced: &HashSet<String>, now: &Fold) -> Result<Listed<String>, RepoError> {
        let heads = now.reduction.head_ops.iter().cloned();
        let kept = closure(self.store, heads, false, &HashSet::new())?;
        let mut lost = Vec::new();
        for oid in replaced.difference(self.within) {
            if kept.contains(oid)
                || now.pending.binary_search(oid).is_ok()
                || !self.store.has(oid)?
            {
                lost.push(oid.clone());
            }
        }
        lost.sort();
        Ok(lost.into_iter().collect())
    }

    /// The operations among `replaced`, those of `head`, that `now`, the whole view, does without, or
    /// without lines that they wrote. Not those that the files of the head were already without.
    fn left_out(
        &self,
        replaced: &HashSet<String>,
        head: Option<&Checkpoint>,
        now: &Fold,
    ) -> Result<Gone, RepoError> {
        let without = |fold: &Fold, oid: &String| !head::is_there(&fold.reduction, oid);
        let out = replaced.iter().filter(|oid| without(now, oid));
        let mut all: HashSet<String> = out.cloned().collect();
        let mut by_head = HashSet::new();
        let lines = now.edits.may_lose(replaced);
        if let Some(head) = head.filter(|_| lines || !all.is_empty()) {
            let before = self.itself(replaced)?;
            if before.reduction.tree_hash == head.tree_hash {
                all.retain(|oid| !without(&before, oid));
            } else {
                let by_itself = all.iter().filter(|oid| without(&before, oid));
                by_head = by_itself.cloned().collect();
            }
            // The status of an edit is about all of it, and not about each line.
            if lines {
                let trees = [&before.reduction, &now.reduction];
                all.extend(now.edits.outdone(self.store, replaced, trees)?);
            }
        }
        Ok(Gone { all, by_head })
    }

    /// The head by itself as it is now, which was built on `replaced`, its own operations included.
    fn itself(&self, replaced: &HashSet<String>) -> Result<Fold, RepoError> {
        let itself = Folds {
            within: replaced,
            ..*self
        };
        itself.fold(false, Some(replaced))
    }

    /// `head`, which was built on `replaced`, with the tree it had, whatever was said since. If that
    /// cannot be found, [`itself`](Self::itself): compare the hash of the tree.
    fn as_it_was(&self, replaced: &HashSet<String>, head: &Checkpoint) -> Result<Fold, RepoError> {
        let itself = self.itself(replaced)?;
        if itself.reduction.tree_hash == head.tree_hash {
            return Ok(itself);
        }
        let folds = Folds {
            within: replaced,
            ..*self
        };
        for before in [Some(replaced), None] {
            let scope = Scope {
                until: Some(&head.created_at),
                ..folds.scope(true, before)
            };
            let options = FoldOptions::default();
            let then = fold(self.store, self.trust, self.view, &options, scope)?;
            if then.reduction.tree_hash == head.tree_hash {
                return Ok(then);
            }
        }
        Ok(itself)
    }

    /// Who may have brought about that `gone`, operations among `replaced`, those of the head,
    /// [leave](Change::gone): whoever wrote or promoted others in `now` that are about the same
    /// files, and whoever decided about either. If `now` is not the whole view, but what is in the
    /// history, not who only decided about what the head does without by itself. Also returns the
    /// paths of these files. Whose word matters in another way, [`head::leaving_by`] tells.
    fn displaced_by(
        &self,
        replaced: &HashSet<String>,
        gone: &Gone,
        now: &Fold,
        by_view: bool,
    ) -> Result<(BTreeSet<String>, HashSet<String>), RepoError> {
        let Gone { all, by_head } = gone;
        let mut gone = all.clone();
        let mut records = Records::new(self.store, self.trust, self.view);
        let mut read_op = |oid: &String| match if_present(read_operation(self.store, oid))? {
            Some(obj) => {
                let op = records.operation(oid, &obj)?;
                let promoters = records.promoters(oid).unwrap_or_default().to_vec();
                Ok::<_, RepoError>(op.map(|op| (op, promoters)))
            }
            None => Ok(None),
        };
        let mut files = HashSet::new();
        for oid in &gone {
            if let Some((op, _)) = read_op(oid)? {
                files.extend(keys_of(&op)?);
            }
        }
        if !by_view {
            gone.retain(|oid| !by_head.contains(oid));
        }
        let mut people = BTreeSet::new();
        for (oid, status) in &now.reduction.statuses {
            if *status == OperationStatus::Quarantined || replaced.contains(oid) {
                continue;
            }
            if let Some((op, promoters)) = read_op(oid)?
                && keys_of(&op)?.iter().any(|key| files.contains(key))
            {
                gone.insert(oid.clone());
                people.insert(op.actor.id);
                people.extend(promoters.iter().map(|p| p.to_string()));
            }
        }
        let mut records = Records::new(self.store, self.trust, self.view);
        let signed = active_policy(&self.store)?.require_signed_decisions == Some(true);
        let (decisions, _) = records.read::<Decision>("decision", &RoleName::Reviewer, signed)?;
        for decision in decisions {
            if named_in(&decision.what).any(|op| gone.contains(op)) {
                people.insert(decision.what.decided_by.id);
            }
        }
        let path = |key: String| key.strip_prefix("file:").map(str::to_owned);
        Ok((people, files.into_iter().filter_map(path).collect()))
    }

    /// Whether the tree of `fold`, made of the `whole` view or not, stays once the checkpoint is
    /// the head.
    fn as_head(&self, fold: &Fold, whole: bool) -> Result<Option<Refusal>, RepoError> {
        let after = self.fold(whole, Some(self.within))?.reduction;
        if after.tree_hash == fold.reduction.tree_hash {
            return Ok(None);
        }
        let before = &fold.reduction.statuses;
        let changed = after
            .statuses
            .iter()
            .filter(|(o, s)| before.get(*o) != Some(s));
        Ok(Some(Refusal::TreeAsHead {
            changed: changed.map(|(oid, _)| oid.clone()).collect(),
            actual: after.tree_hash,
        }))
    }
}

/// What a check said.
pub(crate) struct Checked {
    pub check: EvidenceKind,
    pub result: EvidenceResult,
    pub evidence: String,
    /// Whether it was obtained for this very tree.
    pub bound: bool,
}

/// What the checks said.
pub(crate) struct Results {
    /// The result of each that counts.
    pub counted: Vec<Checked>,
    /// What is dated later than now, in order, and whether it was obtained for this very tree.
    early: Vec<(EvidenceKind, bool, Early)>,
}

impl Results {
    /// Only those that were obtained for this very tree.
    pub fn bound(mut self) -> Self {
        self.counted.retain(|r| r.bound);
        self.early.retain(|(_, bound, _)| *bound);
        self
    }
}

/// A checkpoint that is to become the head of a protected view.
pub(crate) struct Case<'a> {
    store: Source<'a>,
    trust: &'a Trust,
    view: &'a str,
    checkpoint: &'a str,
    pub protection: &'a Protection,
    /// Who wrote what is new in it, or promoted it if no member signed it, or changed what is not.
    authors: BTreeSet<String>,
    /// Who changed what is not new by no more than reporting that something passes. They do not
    /// approve that, but their checks count: what checks a view is often one member, who passes
    /// everything.
    passers: BTreeSet<String>,
    /// Who may be among `authors`, or `passers` if they decided nothing, which it says as well. That
    /// is too much to find out, so they are taken for it.
    unclear: BTreeMap<String, bool>,
    /// The head, if operations of it leave or do not give its tree any more: then an approval has to
    /// name it.
    replaces: Option<&'a str>,
    /// What is dated later than this is not from now.
    latest: String,
}

impl Case<'_> {
    /// Whether `at`, when something was said, is later than now. It is compared as what is said is
    /// put in order, so what is not a time can be, too.
    fn is_early(&self, at: &str) -> bool {
        cmp_utf16(at, &self.latest).is_gt()
    }

    /// Whether `actor` is among the authors of what is new.
    fn is_author(&self, actor: &str) -> bool {
        self.is_one_of(&self.authors, actor)
    }

    fn is_one_of<'a>(&self, people: impl IntoIterator<Item = &'a String>, actor: &str) -> bool {
        let mut people = people.into_iter();
        people.any(|a| self.trust.same_person(a, actor))
    }

    /// Whether the required checks passed.
    pub fn checks(&self, history: &History, fold: &Fold) -> Result<Option<Refusal>, RepoError> {
        if self.protection.required_checks.is_empty() {
            return Ok(None);
        }
        let results = self.results(history, fold)?;
        Ok(self.unmet(&self.required()?, &results))
    }

    /// What the checks of the state `fold` said, which `history` gives. Of several results of one
    /// kind the last one counts, but one that was obtained for this very tree goes before the others.
    /// One that is dated later than now does not, but if it did not pass, it takes back what the same
    /// person passed.
    pub fn results(&self, history: &History, fold: &Fold) -> Result<Results, RepoError> {
        let mut records = Records::new(self.store, self.trust, self.view);
        let signed = active_policy(&self.store)?.require_signed_evidence == Some(true);
        let tree = &fold.reduction.tree_hash;
        let needed = |_: &Value, e: &mut Evidence| {
            let (stamp, at) = (e.tree_hash.take(), std::mem::take(&mut e.created_at));
            let stamp = stamp.filter(|h| !h.is_empty());
            if stamp.as_ref().is_some_and(|h| h != tree) {
                return None;
            }
            let bytes = cut(e, |op| history.contains_key(op))? + at.len() as u64;
            (e.tree_hash, e.created_at) = (stamp, at);
            Some(bytes)
        };
        let (mut evidence, _) =
            records.read_parts("evidence", &RoleName::Proposer, signed, needed)?;
        let statuses = &fold.reduction.statuses;
        let accepted = |op: &String| {
            history.contains_key(op) && statuses.get(op) == Some(&OperationStatus::Accepted)
        };
        let oids: HashSet<String> = history.keys().filter(|op| accepted(op)).cloned().collect();
        evidence.extend(self.failures_in(&records.unread, &oids, tree)?);
        evidence.sort_by(|a, b| in_order(a, b, |e| &e.created_at));
        let deciders = || self.unclear.iter().filter(|(_, d)| **d).map(|(who, _)| who);
        let counts = |said: &&Said<Evidence>| {
            let e = &said.what;
            if e.produced_by.kind == ActorKind::AiAgent || !e.for_ops.iter().any(accepted) {
                return false;
            }
            // A failure counts whoever reports it.
            let partial = e.from_untrusted_runner == Some(true)
                || self.is_author(&e.produced_by.id)
                || self.is_one_of(deciders(), &e.produced_by.id);
            e.result != EvidenceResult::Pass || !partial
        };
        let (early, evidence): (Vec<_>, Vec<_>) = evidence
            .iter()
            .filter(counts)
            .partition(|said| self.is_early(&said.what.created_at));
        // Who did not pass which check, and whether that was for this very tree.
        let mut taken_back: HashMap<&EvidenceKind, BTreeMap<&str, bool>> = HashMap::new();
        for said in &early {
            let e = &said.what;
            if e.result != EvidenceResult::Pass {
                let by = taken_back.entry(&e.kind).or_default();
                *by.entry(&e.produced_by.id).or_default() |= e.tree_hash.is_some();
            }
        }
        let mut results: HashMap<&EvidenceKind, (bool, &Said<Evidence>)> = HashMap::new();
        for said in evidence {
            let e = &said.what;
            let bound = e.tree_hash.is_some();
            let is_taken_back = || {
                let mut by = taken_back.get(&e.kind).into_iter().flatten();
                by.any(|(who, for_it)| {
                    (*for_it || !bound) && self.trust.same_person(who, &e.produced_by.id)
                })
            };
            if e.result == EvidenceResult::Pass && is_taken_back() {
                continue;
            }
            if bound || results.get(&e.kind).is_none_or(|(bound, _)| !bound) {
                results.insert(&e.kind, (bound, said));
            }
        }

        let results = results.into_iter().map(|(check, (bound, said))| Checked {
            check: check.clone(),
            result: said.what.result.clone(),
            evidence: said.oid.clone(),
            bound,
        });
        let early = early.into_iter().map(|said| {
            let e = &said.what;
            (
                e.kind.clone(),
                e.tree_hash.is_some(),
                said.early(&e.created_at),
            )
        });
        Ok(Results {
            counted: results.collect(),
            early: early.collect(),
        })
    }

    /// The checks that the view requires and nobody waived.
    pub fn required(&self) -> Result<Vec<EvidenceKind>, RepoError> {
        let mut required = self.protection.required_checks.clone();
        if !required.is_empty() {
            let waived = self.waived(&mut Records::new(self.store, self.trust, self.view))?;
            required.retain(|check| !waived.contains(check));
        }
        Ok(required)
    }

    /// The first of the checks `required` that did not pass by these `results`.
    pub fn unmet(&self, required: &[EvidenceKind], results: &Results) -> Option<Refusal> {
        let only_bound = self.protection.require_bound_evidence == Some(true);
        for check in required {
            let found = results.counted.iter().find(|r| r.check == *check);
            let refusal = match found {
                Some(r) if r.result == EvidenceResult::Pass => {
                    if r.bound || !only_bound {
                        continue;
                    }
                    Refusal::Unbound {
                        check: check.clone(),
                        evidence: r.evidence.clone(),
                    }
                }
                other => Refusal::Check {
                    check: check.clone(),
                    evidence: other.map(|r| r.evidence.clone()),
                },
            };
            let early = results.early.iter();
            let early = early.filter(|(of, bound, _)| of == check && (*bound || !only_bound));
            let early = early.map(|(_, _, early)| early.clone()).collect();
            return Some(refusal.without(early));
        }
        None
    }

    /// What members reported to have failed about any of `ops` in the evidence `unread`, which is in a
    /// form that is not read here, unless it was obtained for another tree than `tree`.
    fn failures_in(
        &self,
        unread: &[String],
        ops: &HashSet<String>,
        tree: &String,
    ) -> Result<Vec<Said<Evidence>>, RepoError> {
        let wanted = Wanted {
            inner: &[("producedBy", "kind")],
            lists: &["forOps"],
            oids: ops,
        };
        let mut failures = Vec::new();
        for oid in unread {
            let proposer = &RoleName::Proposer;
            let said = self
                .trust
                .vouched_outline(&self.store, oid, proposer, &wanted)?;
            if let Some((outline, weight)) = said
                && let Some(what) = failure(outline)
                && what.tree_hash.as_ref().is_none_or(|h| h == tree)
            {
                let oid = oid.clone();
                failures.push(Said { oid, what, weight });
            }
        }
        Ok(failures)
    }

    /// The checks that an admin waived for now.
    fn waived(&self, records: &mut Records) -> Result<Vec<EvidenceKind>, RepoError> {
        let (waivers, _) = records.read::<Override>("override", &RoleName::Admin, false)?;
        let now = timestamp(SystemTime::now());
        let waivers = waivers.into_iter().map(|w| w.what).filter(|w| {
            // Times are compared as text, so only the one form that is written counts.
            w.view == self.view && is_timestamp(&w.expires_at) && w.expires_at > now
        });
        Ok(waivers.flat_map(|w| w.waive_checks).collect())
    }

    /// The approval `oid` if it is one of this checkpoint and any copy of it is signed by the
    /// reviewer it names.
    fn signed_approval(&self, oid: &str) -> Result<Option<Said<Approval>>, RepoError> {
        let nothing = Wanted {
            inner: &[],
            lists: &[],
            oids: &HashSet::new(),
        };
        let reviewer = &RoleName::Reviewer;
        let said = self
            .trust
            .vouched_outline(&self.store, oid, reviewer, &nothing)?;
        let Some((outline, weight)) = said else {
            return Ok(None);
        };
        let of = outline.texts.get("checkpointOid");
        if of.is_none_or(|of| of != self.checkpoint) {
            return Ok(None);
        }
        let what = approval(oid, outline.texts)?;
        let oid = oid.to_owned();
        Ok(Some(Said { oid, what, weight }))
    }

    /// What reviewers said about the checkpoint, in order, if it takes approvals.
    fn said(&self) -> Result<Vec<Said<Approval>>, RepoError> {
        if self.protection.required_approvals <= 0 && !self.protection.require_owner_approval {
            return Ok(Vec::new());
        }
        let mut said: Vec<Said<Approval>> = Vec::new();
        for oid in self.store.list_oids(Some("approval"))? {
            let obj = match if_present(read(self.store, &oid)) {
                // Anybody can store one, so it is left out. But one of this checkpoint that counts
                // may be a request for changes, so it must not get lost.
                Err(e @ RepoError::Malformed { .. }) => match self.signed_approval(&oid)? {
                    Some(_) => return Err(e),
                    None => continue,
                },
                obj => obj?,
            };
            let Some(obj) = obj else {
                continue;
            };
            if self.trust.counts(&oid, &obj, &RoleName::Reviewer) {
                if obj.str_field("checkpointOid") != Some(self.checkpoint) {
                    continue;
                }
                let weight = self.trust.weight(&oid, &obj);
                let what = read_approval(&oid, obj)?;
                said.push(Said { oid, what, weight });
            } else {
                // Another copy may have the signature.
                let about = obj.str_field("checkpointOid") == Some(self.checkpoint);
                if !about && check_oid(&oid, &obj).is_ok() {
                    continue;
                }
                said.extend(self.signed_approval(&oid)?);
            }
        }
        said.sort_by(|a, b| in_order(a, b, |a| &a.created_at));
        Ok(said)
    }

    /// Whether enough people approved the checkpoint and nobody asks for changes, by what was
    /// `said`. The last word of each reviewer counts, except for approvals that are dated later than
    /// now.
    fn approvals(&self, said: &[Said<Approval>]) -> Result<Option<Refusal>, RepoError> {
        let needs = self.protection.required_approvals;
        let by_owner = self.protection.require_owner_approval;
        if needs <= 0 && !by_owner {
            return Ok(None);
        }
        let mut last: BTreeMap<&str, &Said<Approval>> = BTreeMap::new();
        // Those that were given without a look at what leaves the head now.
        let mut others: BTreeMap<&str, &Said<Approval>> = BTreeMap::new();
        let mut early: Vec<&Said<Approval>> = Vec::new();
        for approval in said {
            let what = &approval.what;
            if what.verdict == "approve" && self.is_early(&what.created_at) {
                early.push(approval);
                continue;
            }
            let named = self.replaces.is_none() || what.replaces.as_deref() == self.replaces;
            let counts = what.verdict != "approve" || named;
            let place = if counts { &mut last } else { &mut others };
            place.insert(&what.by, approval);
        }

        let asks = |a: &&&Said<Approval>| a.what.verdict == "request_changes";
        let requests: Listed<String> = last.values().filter(asks).map(|a| a.oid.clone()).collect();
        if !requests.is_empty() {
            let instead = |a: &&&Said<Approval>| last.get(&*a.what.by).as_ref().is_some_and(asks);
            let early = early.iter().filter(instead);
            let early = early.map(|a| a.early(&a.what.created_at)).collect();
            return Ok(Some(Refusal::ChangesRequested(requests).without(early)));
        }
        let unclear = |by: &String| self.is_one_of(self.unclear.keys(), by);
        let is_other = |by: &String| !self.is_author(by) && !self.is_one_of(&self.passers, by);
        let may = |by: &String| is_other(by) && !unclear(by);
        let is_owner = |a: &Said<Approval>| a.weight >= role_weight(&RoleName::Maintainer) as i64;
        let mut people: Vec<&Said<Approval>> = Vec::new();
        let mut owner = false;
        for approval in last.values().filter(|a| a.what.verdict == "approve") {
            let by = &approval.what.by;
            if !may(by) {
                continue;
            }
            owner |= is_owner(approval);
            if !people
                .iter()
                .any(|p| self.trust.same_person(&p.what.by, by))
            {
                people.push(approval);
            }
        }
        let short = (people.len() as i64) < needs;
        let no_owner = by_owner && !owner;
        if !short && !no_owner {
            return Ok(None);
        }
        let known = |by: &String| {
            let mut people = people.iter();
            people.any(|p| self.trust.same_person(&p.what.by, by))
        };
        let helps = |a: &Said<Approval>| short && !known(&a.what.by) || no_owner && is_owner(a);
        let early = early.iter().filter(|a| is_other(&a.what.by) && helps(a));
        let early = early.map(|a| a.early(&a.what.created_at)).collect();
        let others = others.values().filter(|a| may(&a.what.by) && helps(a));
        let others: Listed<String> = others.map(|a| a.oid.clone()).collect();
        let given = last.values().filter(|a| a.what.verdict == "approve");
        let doubtful = |a: &&&Said<Approval>| unclear(&a.what.by) && is_other(&a.what.by);
        let doubtful = given.filter(doubtful).filter(|a| helps(a));
        let doubtful: Listed<String> = doubtful.map(|a| a.oid.clone()).collect();
        let approvals = people.iter().map(|a| a.oid.clone()).collect();
        let refusal = match self.replaces {
            Some(head) if !others.is_empty() => Refusal::Replaces {
                head: head.to_owned(),
                needs,
                approvals,
                others,
            },
            _ if !doubtful.is_empty() => Refusal::Unclear {
                needs,
                approvals,
                others: doubtful,
            },
            _ if short => Refusal::Approvals { needs, approvals },
            _ => Refusal::OwnerApproval,
        };
        Ok(Some(refusal.without(early)))
    }
}

impl<T> Said<T> {
    /// This, which was said at `at`.
    fn early(&self, at: &str) -> Early {
        Early {
            oid: self.oid.clone(),
            created_at: at.to_owned(),
        }
    }
}

/// `obj`, stored as `oid`, as an approval. If its `replaces` is not a text, it names no head.
fn read_approval(oid: &str, mut obj: Value) -> Result<Approval, RepoError> {
    if obj.str_field("replaces").is_none()
        && let Value::Obj(fields) = &mut obj
    {
        fields.remove("replaces");
    }
    as_typed(oid, &obj, "approval")
}

/// What `texts`, the fields of an approval, say.
fn approval(oid: &str, mut texts: BTreeMap<String, String>) -> Result<Approval, RepoError> {
    let replaces = texts.remove("replaces");
    let mut text = |field: &str| {
        let text = texts.remove(field);
        text.ok_or_else(|| RepoError::malformed(oid, format!("no text {field}")))
    };
    Ok(Approval {
        checkpoint_oid: text("checkpointOid")?,
        by: text("by")?,
        verdict: text("verdict")?,
        created_at: text("createdAt")?,
        reason: None,
        replaces,
        oid: None,
        sig: None,
        extra: Default::default(),
    })
}

/// The failure that `outline`, one of evidence, reports, if it does and is complete. Of the
/// operations it is about only those that were asked for are in it.
fn failure(mut outline: Outline) -> Option<Evidence> {
    let mut text = |field: &str| outline.texts.remove(field);
    let mut producer = |key: &str| {
        let place = ("producedBy".to_owned(), key.to_owned());
        outline.inner.remove(&place)
    };
    let result = EvidenceResult::from(text("result")?.as_str());
    if result != EvidenceResult::Fail || outline.named.is_empty() {
        return None;
    }
    Some(Evidence {
        for_ops: outline.named.into_iter().collect(),
        kind: text("kind")?.as_str().into(),
        result,
        produced_by: Actor {
            kind: producer("kind")?.as_str().into(),
            id: producer("id")?,
            model: None,
            name: None,
            email: None,
            extra: Default::default(),
        },
        created_at: text("createdAt")?,
        tree_hash: text("treeHash").filter(|h| !h.is_empty()),
        command: None,
        detail: None,
        from_untrusted_runner: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    })
}

/// The order in which things were said, the same on every replica.
fn in_order<T>(a: &Said<T>, b: &Said<T>, at: impl Fn(&T) -> &String) -> Ordering {
    cmp_utf16(at(&a.what), at(&b.what)).then_with(|| a.oid.cmp(&b.oid))
}

/// `at` as `2026-01-31T23:59:59.999Z`.
pub(crate) fn timestamp(at: SystemTime) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let (days, ms) = ((ms / 86_400_000) as i64, ms % 86_400_000);
    // Years that begin in March, so that a leap day comes last; eras of 400 of them.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (s, ms) = (ms / 1000, ms % 1000);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

/// Whether `text` has the form that [`timestamp`] gives.
pub(crate) fn is_timestamp(text: &str) -> bool {
    let form = b"0000-00-00T00:00:00.000Z";
    text.len() == form.len()
        && text.bytes().zip(form).all(|(b, f)| match f {
            b'0' => b.is_ascii_digit(),
            _ => b == *f,
        })
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod common;

#[cfg(test)]
mod tests {
    use avcs_core::identity::{Keypair, sign_message};
    use avcs_reducer::Limit;
    use serde_json::json;

    use super::common::Repo;
    use super::*;
    use crate::read::OTHER_MAX;

    #[test]
    fn times_are_written_as_the_reference_implementation_does() {
        let at = |ms| timestamp(UNIX_EPOCH + Duration::from_millis(ms));
        assert_eq!(at(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_399_999), "2000-02-28T23:59:59.999Z");
        assert_eq!(at(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(at(1_798_761_599_001), "2026-12-31T23:59:59.001Z");
        assert_eq!(at(4_107_542_400_000), "2100-03-01T00:00:00.000Z");
        assert!(is_timestamp(&at(5)) && !is_timestamp("2026-12-31T23:59:59Z"));
        assert!(!is_timestamp("2026-12-31T23:59:59.001+"));
    }

    /// Finalize the only operation of a new repository, with `meanwhile` happening after it was
    /// judged for the first time. Returns the verdict, how often it was judged, and the head.
    fn while_judging(
        meanwhile: impl Fn(&Repo, &str, [&Keypair; 2]),
    ) -> (Result<Verdict, RepoError>, usize, Option<String>) {
        each_time(|time, r, op, keys| {
            if time == 1 {
                meanwhile(r, op, keys);
            }
        })
    }

    /// The same with `meanwhile` happening each time, given how often it was judged by then.
    fn each_time(
        meanwhile: impl Fn(usize, &Repo, &str, [&Keypair; 2]),
    ) -> (Result<Verdict, RepoError>, usize, Option<String>) {
        let r = Repo::new();
        let (ai, m) = (
            r.member("ai:a", "proposer"),
            r.member("human:m", "maintainer"),
        );
        r.protection(json!({}));
        let op = r.write("a", "ai:a", Some(&ai), json!({}));
        let checkpoint = r.checkpoint(&[&op], &r.tree_hash());
        let message = finalize_message("main", &checkpoint, None);
        let signature = sign_message(&m.private_key, &message).unwrap();
        let request = Finalize {
            view: "main",
            checkpoint: &checkpoint,
            parent: None,
            by: "human:m",
            signature: Some(&signature),
        };
        let mut times = 0;
        let verdict = finalize_with(Source::new(&r.store), &request, || {
            times += 1;
            meanwhile(times, &r, &op, [&ai, &m]);
        });
        (verdict, times, r.store.get_ref("head:main").unwrap())
    }

    #[test]
    fn what_changes_while_judging_is_judged_again() {
        let (verdict, times, head) = while_judging(|_, _, _| ());
        assert_eq!((verdict.unwrap(), times), (Verdict::Finalized, 1));
        assert!(head.is_some());

        // A new member changes nothing for this checkpoint.
        let (verdict, times, _) = while_judging(|r, _, _| _ = r.member("ai:b", "proposer"));
        assert_eq!((verdict.unwrap(), times), (Verdict::Finalized, 2));

        // Revoking the key of whoever finalizes does, and that of an author, too.
        let (verdict, _, head) = while_judging(|r, _, [_, m]| r.revoke("human:m", "maintainer", m));
        assert!(matches!(
            verdict,
            Ok(Verdict::Refused(Refusal::Role { .. }))
        ));
        assert_eq!(head, None);
        let (verdict, _, head) = while_judging(|r, _, [ai, _]| r.revoke("ai:a", "proposer", ai));
        assert!(matches!(
            verdict,
            Ok(Verdict::Refused(Refusal::Quarantined(_)))
        ));
        assert_eq!(head, None);

        // A rule does.
        let (verdict, _, head) =
            while_judging(|r, _, _| _ = r.protection(json!({ "requiredApprovals": 1 })));
        let refused = Verdict::Refused(Refusal::Approvals {
            needs: 1,
            approvals: Listed::default(),
        });
        assert_eq!((verdict.unwrap(), head), (refused, None));

        // Then the operations are read again.
        let (verdict, times, head) = while_judging(|r, op, _| {
            r.alter(op, "declaredPurpose", json!("another"));
            r.member("ai:b", "proposer");
        });
        assert!(matches!(
            verdict,
            Ok(Verdict::Refused(Refusal::Quarantined(_)))
        ));
        assert_eq!((times, head), (1, None));

        // So does another head.
        let (verdict, _, head) = while_judging(|r, op, _| _ = r.protect(&[op]));
        assert_eq!(
            verdict.unwrap(),
            Verdict::Refused(Refusal::HeadMoved { current: head })
        );
    }

    #[test]
    fn a_file_that_is_not_merged_holds_up_only_what_waits_in_it() {
        let r = Repo::new();
        let (ai, m) = (
            r.member("ai:a", "proposer"),
            r.member("human:m", "maintainer"),
        );
        r.protection(json!({}));
        let text = |n: usize| -> String {
            let lines = (0..9).map(|i| format!("{}{i}\n", if i == n { "new " } else { "" }));
            lines.collect()
        };
        let base = r.blob(&text(99));
        let first = r.write_blob("f", &base, &[], &ai);
        let edit = |n: usize| {
            r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
                    "actor": { "kind": "ai_agent", "id": "ai:a" },
                    "target": { "entityKind": "file", "entityId": "f" },
                    "body": { "kind": "edit_file", "path": "f", "baseBlobOid": base,
                        "blobOid": r.blob(&text(n)) },
                    "causalDeps": [first], "declaredPurpose": "p", "lamport": 2 + n,
                    "createdAt": "t" }),
                Some(&ai),
            )
        };
        let ask = |checkpoint: &str| {
            let parent = r.store.get_ref("head:main").unwrap();
            let message = finalize_message("main", checkpoint, parent.as_deref());
            let signature = sign_message(&m.private_key, &message).unwrap();
            let request = Finalize {
                view: "main",
                checkpoint,
                parent: parent.as_deref(),
                by: "human:m",
                signature: Some(&signature),
            };
            finalize(&r.store, &request).unwrap()
        };
        assert_eq!(
            ask(&r.checkpoint(&[&first], &r.tree_hash())),
            Verdict::Finalized
        );
        let edits = [edit(1), edit(7)];
        // Something else waits for a decision, so it takes the whole view to get the tree.
        let [x, _] = ["1", "2"].map(|text| r.write_blob("x", &r.blob(text), &[], &ai));
        let other = r.write_blob("c", &r.blob("3"), &[&x], &ai);

        OTHER_MAX.set(Some((Limit::ComparedLines, 0)));
        let fold = crate::fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
        let files: Vec<&str> = fold.unmerged.iter().map(|u| u.file.as_str()).collect();
        assert_eq!(files, ["f"]);
        assert_eq!(fold.set_aside.len(), 2);
        let tree = &fold.reduction.tree_hash;
        let refused = Refusal::Unmerged {
            operations: [edits[0].clone()].into_iter().collect(),
            files: ["f".to_owned()].into_iter().collect(),
        };
        let with = r.checkpoint(&[&first, &other, &edits[0]], tree);
        assert_eq!(ask(&with), Verdict::Refused(refused));
        let without = r.checkpoint(&[&first, &other], tree);
        assert_eq!(ask(&without), Verdict::Finalized);

        // What waits for a choice is not set aside.
        let set: HashSet<String> = [first.clone(), edits[0].clone()].into();
        let mut fold = fold;
        fold.set_aside.clear();
        let head: HashSet<String> = [first].into();
        let files = |refusal| match refusal {
            Some(Refusal::Unmerged { operations, files }) => (operations.count, files.count),
            other => panic!("{other:?}"),
        };
        assert_eq!(files(Refusal::unmerged(&fold, &set, &head)), (0, 1));
        assert_eq!(Refusal::unmerged(&fold, &set, &set), None);
        OTHER_MAX.set(None);
    }

    #[test]
    fn memberships_without_effect_do_not_hold_it_up() {
        let stray = |r: &Repo, fields: serde_json::Value| {
            let key = common::keypair();
            let mut m = r.membership("human:x", "admin", &key);
            let more = fields.as_object().unwrap().clone();
            m.as_object_mut().unwrap().extend(more);
            r.put(m, Some(&key));
        };
        let (verdict, times, _) = each_time(|_, r, _, _| {
            stray(r, json!({}));
            stray(r, json!({ "revokedAt": "t" }));
        });
        assert_eq!((verdict.unwrap(), times), (Verdict::Finalized, 1));

        // One that has an effect is noticed among them.
        let (verdict, times, _) = each_time(|time, r, _, _| {
            stray(r, json!({}));
            if time <= 2 {
                r.member(&format!("ai:{time}"), "proposer");
            }
        });
        assert_eq!((verdict.unwrap(), times), (Verdict::Finalized, 3));
        let (verdict, times, head) = each_time(|time, r, _, _| {
            r.member(&format!("ai:{time}"), "proposer");
        });
        assert!(matches!(verdict, Err(RepoError::Unsettled)));
        assert_eq!((times, head), (ATTEMPTS, None));
    }

    #[test]
    fn nothing_is_written_once_it_is_told_to_stop() {
        let r = Repo::new();
        let (ai, m) = (
            r.member("ai:a", "proposer"),
            r.member("human:m", "maintainer"),
        );
        let op = r.write("a", "ai:a", Some(&ai), json!({}));
        let checkpoint = r.checkpoint(&[&op], &r.tree_hash());
        let message = finalize_message("main", &checkpoint, None);
        let signature = sign_message(&m.private_key, &message).unwrap();
        let request = Finalize {
            view: "main",
            checkpoint: &checkpoint,
            parent: None,
            by: "human:m",
            signature: Some(&signature),
        };
        let told = std::cell::Cell::new(false);
        let stop = || told.get();
        let verdict = finalize_with(Source::until(&r.store, &stop), &request, || told.set(true));
        assert!(verdict.unwrap_err().is_stopped());
        assert_eq!(r.store.get_ref("head:main").unwrap(), None);
    }

    #[test]
    fn nothing_is_written_without_the_lock() {
        let (verdict, _, head) = while_judging(|r, _, _| {
            let locks = r.store.root().join("locks");
            std::fs::remove_dir_all(locks).unwrap();
        });
        assert!(matches!(verdict, Err(RepoError::LockLost(_))));
        assert_eq!(head, None);
    }
}
