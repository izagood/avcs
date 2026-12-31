use avcs_core::CoreError;
use avcs_objects::tree::TreeError;

/// Whose fault it is that a change could not be looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// That of the change. It is returned, and the others go on.
    Change,
    /// Nobody's: something has not arrived yet. The change waits, and the others go on.
    NotHere,
    /// That of what is stored here or of the caller. It says nothing about the change.
    Here,
}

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
    /// A content is larger than [`MOST_CONTENT`](crate::MOST_CONTENT), or has more parts than
    /// [`MOST_PARTS`](avcs_objects::record::MOST_PARTS).
    #[error("{0} is too large")]
    TooLarge(String),
    /// The change does not say what it did between its two folders.
    #[error("not a change: {0}")]
    Change(String),
    /// The commits after the one that the change began with do not lead to the folder that it is
    /// merged into.
    #[error("the commits do not lead to this folder: {0}")]
    History(String),
    /// What was let in before, and not by this change, is not in order.
    #[error("what is stored is not in order: {0}")]
    Stored(String),
    /// A record could not be written in its one form.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Reading failed.
    #[error("cannot read: {0}")]
    Read(String),
}

impl LandError {
    /// The change has no file any more at `path`, and does not say that it deleted it.
    pub(crate) fn gone(path: &str) -> Self {
        Self::Change(format!("{path:?} is gone, but not deleted"))
    }

    /// Whose fault it is, if this came of [`Batch::add`](crate::Batch::add).
    pub fn fault(&self) -> Fault {
        match self {
            Self::Missing(_) | Self::Tree(TreeError::Missing(_)) => Fault::NotHere,
            Self::Tree(_) | Self::Damaged(_) | Self::TooLarge(_) | Self::Change(_) => Fault::Change,
            Self::History(_) | Self::Stored(_) | Self::Core(_) | Self::Read(_) => Fault::Here,
        }
    }
}
