use avcs_core::CoreError;
use avcs_objects::tree::TreeError;

/// Why a change could not be looked at. That it does not merge is no error, but an
/// [`Outcome`](crate::Outcome).
#[derive(Debug, thiserror::Error)]
pub enum LandError {
    /// A folder is not there or not in order.
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// A content that is needed is not there.
    #[error("{0} is not there")]
    Missing(String),
    /// What is stored is not what its oid or its hash says.
    #[error("{0} has other content")]
    Damaged(String),
    /// A content is larger than [`MOST_CONTENT`](crate::MOST_CONTENT).
    #[error("{0} is too large")]
    TooLarge(String),
    /// The change does not say what it did between its two folders.
    #[error("not a change: {0}")]
    Change(String),
    /// The commits after the one that the change began with do not lead to the folder that it is
    /// merged into.
    #[error("the commits do not lead to this folder: {0}")]
    History(String),
    /// A record could not be written in its one form.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Reading failed.
    #[error("cannot read: {0}")]
    Read(String),
}
