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
