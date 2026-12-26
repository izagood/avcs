use avcs_reducer::{Limit, ReduceError};
use avcs_store::{Listed, StoreError};

/// An object that has not arrived although a protected head was built on it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Absent {
    /// What names it: an operation that was built on it, or the checkpoint that is the head.
    pub named_by: String,
    /// The oid of what is not here.
    pub oid: String,
}

/// How much of what is read somebody signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// The member.
    pub actor: String,
    /// The key it is signed with, as a membership holds it. Revoking it takes this away, or most of
    /// it.
    pub public_key: String,
    /// Whether the key was revoked already. What is left of it is a trace of each operation, and
    /// what it passed of a protected head.
    pub revoked: bool,
    /// About how many bytes of memory it takes up. What operations were built on counts once for
    /// each key, however many of its operations name the same, and so does a content. Others may
    /// share them, so that all shares together can be more than there is.
    pub bytes: u64,
    /// How many operations it is.
    pub operations: u64,
    /// How many others these name as what they were built on, counted each time.
    pub deps: u64,
}

impl Share {
    /// How much it is of what `limit` is about. The names of what operations were built on stand
    /// for what is read to follow them.
    pub(crate) fn of(&self, limit: Limit) -> u64 {
        match limit {
            Limit::Operations => self.operations,
            Limit::CausalDeps | Limit::MergedAncestorBytes => self.deps,
            _ => self.bytes,
        }
    }
}

/// How much of what is part of a protected head is in files where somebody has edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledShare {
    /// The member. Of several names of one person only one.
    pub actor: String,
    /// About how much it is of what there is too much of. A file counts for everybody who has edits
    /// there, so that all shares together can be more than there is.
    pub amount: u64,
}

/// Whose the largest of `shares` is, to go with `source`.
fn most(source: &ReduceError, shares: &[Share]) -> String {
    match (source, shares.first()) {
        // Counted in something else than the shares are.
        (ReduceError::LimitExceeded { limit, .. }, Some(s))
            if *limit == Limit::MergedAncestorBytes =>
        {
            let (names, by) = (s.of(*limit), &s.actor);
            format!(", {names} names of what operations were built on signed by {by}")
        }
        (ReduceError::LimitExceeded { limit, .. }, Some(s)) => {
            format!(", {} of them signed by {}", s.of(*limit), s.actor)
        }
        _ => String::new(),
    }
}

/// Why a question about a repository has no answer.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    /// There is no view of this name.
    #[error("no such view: {0}")]
    NoSuchView(String),
    /// The repository has members, but the store was given no root key to check them with.
    #[error("the repository has members, but no root key is registered to check them with")]
    NoRoot,
    /// An object that is needed is not of the form its type has.
    #[error("malformed object {oid}: {reason}")]
    Malformed {
        /// The object.
        oid: String,
        /// What is wrong with it.
        reason: String,
    },
    /// An object that counts because of its oid, or a content that is malformed, is not what the
    /// oid stands for: this copy of it was changed.
    #[error("object {0} does not have the content it was stored with")]
    Mismatch(String),
    /// The content that was asked for, or a part of it, was redacted.
    #[error("the content {0} was redacted")]
    Redacted(String),
    /// A content that an operation names cannot be read. If `source` is
    /// [`StoreError::NotFound`], the operation is part of a protected head and the content may
    /// still arrive.
    #[error("content of operation {operation}: {source}")]
    Content {
        /// The operation.
        operation: String,
        /// Why, naming the blob.
        source: Box<RepoError>,
    },
    /// What a protected head was built on has not all arrived, so files that were settled would be
    /// missing. Listed as far as [`Listed`] keeps them; there may be more once these are here.
    #[error(
        "{} object(s) that a protected head was built on have not arrived{}",
        .0.count,
        .0.first.first().map_or(String::new(), |a| format!(", such as {}, named by {}", a.oid, a.named_by))
    )]
    Incomplete(Listed<Absent>),
    /// The members or the rules of the repository changed each time that something was judged by
    /// them. Nothing was changed; try again.
    #[error("the members or rules of the repository keep changing")]
    Unsettled,
    /// The process was suspended for so long that another one may have taken its lock. Nothing was
    /// changed; try again.
    #[error("lost the lock {0}")]
    LockLost(String),
    /// There are too many records of a view: [`Limit::Operations`], [`Limit::CausalDeps`], or
    /// [`Limit::ObjectBytes`] if they and the contents take up too much memory. Or it is too much
    /// work to follow what they were built on: [`Limit::MergedAncestorBytes`].
    #[error("{source}{}", most(source, shares))]
    TooMuch {
        /// The limit.
        source: ReduceError,
        /// Who signed most of what was read until then, at most [`MAX_SHARES`](Self::MAX_SHARES)
        /// keys, the largest share of what there is too much of first, or the most
        /// [names](Share::deps) for [`Limit::MergedAncestorBytes`]. An
        /// intent belongs to whoever signed the first operation that names it.
        shares: Vec<Share>,
    },
    /// Merging what is part of a protected head takes too much by itself. Whatever else there is
    /// does not matter for that: see [`Fold::set_aside`](crate::Fold::set_aside).
    #[error("{source}{}", shares.first().map_or(String::new(), |s| format!(
        ", about {} of them in settled files that {} edited", s.amount, s.actor)))]
    TooMuchSettled {
        /// The limit.
        source: ReduceError,
        /// Who has edits in the files that take the most, the largest share first, at most
        /// [`MAX_SHARES`](Self::MAX_SHARES).
        shares: Vec<SettledShare>,
    },
    /// The operations could not be reduced, or whoever asked for it did not want to wait any
    /// longer: [`ReduceError::Stopped`].
    #[error(transparent)]
    Reduce(#[from] ReduceError),
    /// The store could not be read.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl RepoError {
    /// How many keys [`TooMuch`](Self::TooMuch) names, and how many members
    /// [`TooMuchSettled`](Self::TooMuchSettled) does.
    pub const MAX_SHARES: usize = 10;

    /// The limit that was exceeded, if that is why.
    pub fn limit(&self) -> Option<Limit> {
        match self {
            RepoError::Reduce(source)
            | RepoError::TooMuch { source, .. }
            | RepoError::TooMuchSettled { source, .. } => match source {
                ReduceError::LimitExceeded { limit, .. } => Some(*limit),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether [`fold_view_until`](crate::fold_view_until) or
    /// [`finalize_until`](crate::finalize_until) was told to stop.
    pub fn is_stopped(&self) -> bool {
        matches!(self, RepoError::Reduce(ReduceError::Stopped))
    }

    pub(crate) fn malformed(oid: &str, reason: impl ToString) -> Self {
        RepoError::Malformed {
            oid: oid.to_owned(),
            reason: reason.to_string(),
        }
    }
}
