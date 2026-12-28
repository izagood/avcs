//! Signatures of the records that a repository with commits consists of.
//!
//! Every implementation has to give the same answer about a signature, and a signature inside a
//! record is part of the record's oid. So there is one way to write a signature and one to write a
//! key, and what implementations differ about is refused. The signatures of older objects are
//! read by [`identity`](crate::identity), which is lenient.

use p256::ecdsa::signature::Verifier as _;

use crate::base64;
use crate::identity::{PublicKey, p256_key};

/// The 64 bytes of a signature. Of Ed25519 they are the usual ones. Of P-256 they are r and s, 32
/// bytes each with the highest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureBytes([u8; 64]);

impl SignatureBytes {
    /// Read the 88 characters of standard base64 that a record has.
    pub fn from_text(text: &str) -> Option<Self> {
        base64::decode(text)?.try_into().ok().map(Self)
    }
}

/// A public key that signs records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKey {
    /// The key of a computer, a server or a runner, or a backup key of an owner.
    Ed25519(PublicKey),
    /// Only owners have one, mostly as a passkey, and the service that recovers their keys.
    P256(p256::PublicKey),
}

impl RecordKey {
    /// Read a key in the one way of writing it: SPKI PEM with LF, and one LF at the end. Refuses
    /// a private key and a weak key.
    pub fn from_pem(pem: &str) -> Option<Self> {
        if let Some(key) = p256_key(pem) {
            return Some(Self::P256(key));
        }
        let key = PublicKey::from_pem(pem).ok()?;
        (key.is_canonical() && key.to_pem() == pem).then_some(Self::Ed25519(key))
    }

    /// What a record calls the way this key signs.
    pub fn alg(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => "Ed25519",
            Self::P256(_) => "ES256",
        }
    }

    /// Whether `signature` is this key's signature of `message`.
    ///
    /// For Ed25519 this is the strict check. For P-256 the hash is SHA-256, and s must not be more
    /// than half of the order: else anybody could make a second signature out of the first.
    pub fn verify(&self, message: &[u8], signature: &SignatureBytes) -> bool {
        match self {
            Self::Ed25519(key) => key.verify_strict(message, &signature.0),
            Self::P256(key) => {
                p256::ecdsa::Signature::from_slice(&signature.0).is_ok_and(|signature| {
                    let key = p256::ecdsa::VerifyingKey::from(key);
                    signature.normalize_s() == signature && key.verify(message, &signature).is_ok()
                })
            }
        }
    }
}
