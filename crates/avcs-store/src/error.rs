use std::io;
use std::path::PathBuf;

use avcs_core::CoreError;

use crate::Refusal;

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A filesystem operation failed.
    #[error("{path}: {source}")]
    Io {
        /// What was being accessed.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// No object is stored under this oid.
    #[error("object not found: {0}")]
    NotFound(String),
    /// An object's bytes could not be decoded: bit-rot, truncation or a torn write.
    #[error("undecodable object {oid}: {reason}")]
    Corrupt {
        /// The object to repair.
        oid: String,
        /// What the decoder reported.
        reason: String,
    },
    /// The object is stored but cannot be read, and storing it again did not replace it; see
    /// [`Put::unreadable`](crate::Put::unreadable).
    #[error("object {0} is stored but cannot be read, and was left as it is")]
    Unreadable(String),
    /// It is a record that is not right, or that cannot be checked; see
    /// [`Put::refused`](crate::Put::refused). It was not stored.
    #[error("record {oid} was not stored: {reason}")]
    Refused {
        /// The record.
        oid: String,
        /// What is wrong with it, or what it takes to check it.
        reason: Refusal,
    },
    /// The string cannot name an object file. Oids arrive from peers inside other objects, so
    /// one that would escape the objects directory is refused rather than joined to a path.
    #[error("invalid oid: {0:?}")]
    InvalidOid(String),
    /// Not a storable object, or an invalid actor id.
    #[error("{0}")]
    Invalid(String),
    /// Another holder kept the lock for the whole wait.
    #[error("lock timeout acquiring {0:?}")]
    LockTimeout(String),
    /// The value cannot be canonicalized, encoded or signed.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Attach the path to an I/O error, which on its own never says which file it was about.
pub(crate) trait AtPath<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T, StoreError>;
}

impl<T> AtPath<T> for io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T, StoreError> {
        self.map_err(|source| StoreError::Io {
            path: path.into(),
            source,
        })
    }
}
