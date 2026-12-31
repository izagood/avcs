use std::path::PathBuf;

use avcs_hub::HubError;
use avcs_repo::{CaptureError, CheckoutError, RepoError, WriteError};
use avcs_store::StoreError;

/// Why a command did not do what it was asked to.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// There is no store here.
    #[error("not an AVCS repo: {} (run `avcs init`)", .0.display())]
    NoRepo(PathBuf),
    /// The store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The view could not be folded.
    #[error(transparent)]
    Repo(#[from] RepoError),
    /// Reading or writing something outside of the store failed.
    #[error("{}: {source}", .path.display())]
    Io {
        /// What was being accessed.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// Something could not be written.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// The files of a view could not be written.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// What is in a directory was not committed.
    #[error(transparent)]
    Capture(#[from] CaptureError),
    /// Something with a hub, or with the store of a peer, failed.
    #[error(transparent)]
    Hub(#[from] HubError),
    /// Several lines for the person, none of which is empty.
    #[error("{}", .0.join("\n"))]
    Lines(Vec<String>),
    /// Like [`Lines`](Self::Lines): it cannot be signed as it has to be.
    #[error("{}", .0.join("\n"))]
    Signer(Vec<String>),
    /// Like [`Lines`](Self::Lines): the keys of this device cannot be read.
    #[error("{}", .0.join("\n"))]
    Unread(Vec<String>),
    /// Anything else, in words for the person.
    #[error("{0}")]
    Told(String),
}

impl CliError {
    /// An error in words.
    pub fn told(what: impl Into<String>) -> Self {
        Self::Told(what.into())
    }

    /// Says which file `source` is about.
    pub fn at(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }

    /// If `self` is that a file or a directory cannot be read, says that it is one for keys.
    pub fn of_keys(self) -> Self {
        match self {
            Self::Io { .. } | Self::Store(StoreError::Io { .. }) => Self::Unread(vec![
                self.to_string(),
                "  the keys of this computer are there: see to it that you can read them".into(),
            ]),
            e => e,
        }
    }
}
