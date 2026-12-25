use avcs_reducer::{Limit, ReduceError};
use avcs_store::StoreError;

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
    /// The members or the rules of the repository changed each time that something was judged by
    /// them. Nothing was changed; try again.
    #[error("the members or rules of the repository keep changing")]
    Unsettled,
    /// The process was suspended for so long that another one may have taken its lock. Nothing was
    /// changed; try again.
    #[error("lost the lock {0}")]
    LockLost(String),
    /// The operations could not be reduced.
    #[error(transparent)]
    Reduce(#[from] ReduceError),
    /// The store could not be read.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl RepoError {
    /// The limit that was exceeded, if that is why.
    pub fn limit(&self) -> Option<Limit> {
        match self {
            RepoError::Reduce(ReduceError::LimitExceeded { limit, .. }) => Some(*limit),
            _ => None,
        }
    }

    pub(crate) fn malformed(oid: &str, reason: impl ToString) -> Self {
        RepoError::Malformed {
            oid: oid.to_owned(),
            reason: reason.to_string(),
        }
    }
}
