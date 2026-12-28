//! AVCS core: the byte-exact parts every implementation has to agree on.
//!
//! An object's identity (`oid`) is the sha256 of its canonical JSON, so a single differing
//! byte here means two honest replicas never converge. The reference is the TypeScript
//! implementation in `src/core`; `spec/canonical-vectors.json` and the cross round-trip
//! suite in `test/cross` pin the two together.

pub mod base64;
pub mod bytes;
pub mod canonical;
pub mod cbor;
pub mod clock;
pub mod identity;
mod outline;
pub mod signature;
pub mod value;
pub mod weight;

pub use canonical::{
    assert_interop_safe, canonicalize, compute_digest, compute_oid, sha256, sha256_hex,
};
pub use cbor::{cbor_each_field, cbor_len, cbor_text, decode_cbor, encode_cbor, looks_like_cbor};
pub use outline::{Outline, Wanted};
pub use value::Value;
pub use weight::MAX_WEIGHT;

/// How deeply arrays and objects may nest.
///
/// Encoding, decoding and dropping a [`Value`] recurse, and in Rust running out of stack
/// aborts the process rather than raising a catchable error. Bytes received from a peer must
/// not be able to do that, so depth is bounded on the way in and at the storage gate. Real
/// AVCS objects nest fewer than ten levels.
pub const MAX_DEPTH: usize = 128;

/// Why a value could not be canonicalized, encoded, decoded or signed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// The value is outside the subset that hashes identically in every language.
    #[error("{path}: {reason}")]
    NotInteropSafe {
        /// Where in the value, e.g. `$.evidence`.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The value has no canonical form (a non-finite number).
    #[error("non-finite number is not serializable: {0}")]
    NonFinite(String),
    /// Malformed CBOR.
    #[error("CBOR: {0}")]
    Cbor(String),
    /// CBOR or JSON that nests deeper than [`MAX_DEPTH`]. It need not be malformed.
    #[error("nested deeper than {MAX_DEPTH} levels")]
    TooDeep,
    /// A value that takes more memory than [`MAX_WEIGHT`]. It need not be malformed.
    #[error("takes more than {} MiB of memory", MAX_WEIGHT >> 20)]
    TooLarge,
    /// Malformed JSON.
    #[error("JSON: {0}")]
    Json(String),
    /// A key that is not an ed25519 key in the expected PEM encoding.
    #[error("invalid key: {0}")]
    Key(String),
    /// The operating system could not supply randomness.
    #[error("no system randomness: {0}")]
    Random(String),
}
