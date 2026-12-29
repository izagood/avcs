//! ed25519 identity: signing and verifying object ids. Mirrors `src/core/identity.ts`.

use std::collections::HashMap;
use std::fmt;

use ed25519_dalek::{Signature as RawSignature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::base64;
use crate::sha256_hex;

/// DER header of a PKCS#8 v1 ed25519 private key; the 32-byte seed follows.
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
/// DER header of an SPKI ed25519 public key; the 32-byte point follows.
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// An ed25519 signature over an object's oid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// Which key signed (usually the actor id).
    #[serde(rename = "keyId")]
    pub key_id: String,
    /// Always `ed25519`.
    pub alg: String,
    /// Base64 signature over the UTF-8 bytes of the oid.
    pub sig: String,
}

/// A keypair in the PEM encodings key files use.
#[derive(Clone)]
pub struct Keypair {
    /// SPKI PEM.
    pub public_key: String,
    /// PKCS#8 PEM.
    pub private_key: String,
}

impl fmt::Debug for Keypair {
    /// Leaves the private key out, so a keypair cannot leak through a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keypair")
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

fn to_pem(label: &str, prefix: &[u8], key: &[u8; 32]) -> String {
    // 44- and 48-byte keys encode to at most 64 characters, i.e. one PEM line.
    let body = base64::encode(&[prefix, key].concat());
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
}

fn from_pem(pem: &str, label: &str, prefix: &[u8]) -> Result<[u8; 32], CoreError> {
    let bad = |why: &str| CoreError::Key(format!("{why} (expected an ed25519 {label} PEM)"));
    let (_, rest) = pem
        .split_once(&format!("-----BEGIN {label}-----"))
        .ok_or_else(|| bad("no PEM header"))?;
    let (body, _) = rest
        .split_once(&format!("-----END {label}-----"))
        .ok_or_else(|| bad("no PEM footer"))?;
    base64::decode_lenient(body)
        .strip_prefix(prefix)
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| bad("not an ed25519 key"))
}

fn signing_key(private_key_pem: &str) -> Result<SigningKey, CoreError> {
    from_pem(private_key_pem, "PRIVATE KEY", &PKCS8_PREFIX).map(|s| SigningKey::from_bytes(&s))
}

fn public_pem(key: &SigningKey) -> String {
    to_pem("PUBLIC KEY", &SPKI_PREFIX, key.verifying_key().as_bytes())
}

/// Generate a keypair from system randomness.
pub fn generate_keypair() -> Result<Keypair, CoreError> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| CoreError::Random(e.to_string()))?;
    Ok(Keypair {
        public_key: public_pem(&SigningKey::from_bytes(&seed)),
        private_key: to_pem("PRIVATE KEY", &PKCS8_PREFIX, &seed),
    })
}

/// Recover the public PEM from a private PEM.
pub fn public_key_from_private(private_key_pem: &str) -> Result<String, CoreError> {
    signing_key(private_key_pem).map(|k| public_pem(&k))
}

/// Sign the UTF-8 bytes of `message`; returns base64.
pub fn sign_message(private_key_pem: &str, message: &str) -> Result<String, CoreError> {
    let sig = signing_key(private_key_pem)?.sign(message.as_bytes());
    Ok(base64::encode(&sig.to_bytes()))
}

/// The verifying key in a PEM. Node also accepts a *private* PEM here and derives the public
/// half, so this does too: replicas must agree on which signatures count.
fn verifying_key(pem: &str) -> Option<VerifyingKey> {
    match from_pem(pem, "PUBLIC KEY", &SPKI_PREFIX) {
        Ok(point) => VerifyingKey::from_bytes(&point).ok(),
        Err(_) => signing_key(pem).ok().map(|k| k.verifying_key()),
    }
}

/// Whether `sig_b64` is a valid signature of `message`. Malformed input is simply `false`.
pub fn verify_message(public_key_pem: &str, message: &str, sig_b64: &str) -> bool {
    PublicKey::from_peer_pem(public_key_pem).is_some_and(|k| k.verify(message, sig_b64))
}

/// A parsed public key. Two PEM texts of the same key compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// Parse a key a person or a settings file supplied. Refuses a private key, and a weak
    /// key, for which anybody could make a signature.
    pub fn from_pem(pem: &str) -> Result<Self, CoreError> {
        let point = from_pem(pem, "PUBLIC KEY", &SPKI_PREFIX)?;
        VerifyingKey::from_bytes(&point)
            .ok()
            .filter(|k| !k.is_weak())
            .map(Self)
            .ok_or_else(|| CoreError::Key("not a usable ed25519 public key".into()))
    }

    /// Parse a key found in an object, as leniently as [`verify_message`] does.
    pub fn from_peer_pem(pem: &str) -> Option<Self> {
        verifying_key(pem).map(Self)
    }

    /// The PEM that key files and memberships hold.
    pub fn to_pem(&self) -> String {
        to_pem("PUBLIC KEY", &SPKI_PREFIX, self.0.as_bytes())
    }

    /// The SHA-256 of the key's DER, in hex: what
    /// `openssl pkey -pubin -outform DER | shasum -a 256` says.
    pub fn fingerprint(&self) -> String {
        sha256_hex([&SPKI_PREFIX[..], self.0.as_bytes()].concat())
    }

    /// Whether `sig_b64` is this key's signature of `message`.
    pub fn verify(&self, message: &str, sig_b64: &str) -> bool {
        // `verify`, not `verify_strict`: OpenSSL, behind the reference implementation, does not
        // reject small-order keys either, and replicas must reach the same verdict.
        RawSignature::from_slice(&base64::decode_lenient(sig_b64))
            .is_ok_and(|sig| self.0.verify(message.as_bytes(), &sig).is_ok())
    }

    /// Whether `signature` is this key's signature of `message`, by the strict check: no part of
    /// it may be written in a second way, and neither the key nor R may be weak.
    pub(crate) fn verify_strict(&self, message: &[u8], signature: &[u8; 64]) -> bool {
        let signature = RawSignature::from_bytes(signature);
        self.0.verify_strict(message, &signature).is_ok()
    }

    /// Whether the bytes of the key are the one way of writing its point.
    pub(crate) fn is_canonical(&self) -> bool {
        self.0.to_edwards().compress().as_bytes() == self.0.as_bytes()
    }
}

/// DER header of an SPKI P-256 public key; the uncompressed point of 65 bytes follows.
const P256_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// The key in `pem` if it is a P-256 public key, as passkeys have, in the one way of writing it:
/// SPKI, lines of 64 characters that end with LF, and an uncompressed point.
pub(crate) fn p256_key(pem: &str) -> Option<p256::PublicKey> {
    let body = pem
        .strip_prefix("-----BEGIN PUBLIC KEY-----\n")?
        .strip_suffix("\n-----END PUBLIC KEY-----\n")?;
    let der = base64::decode_lenient(body);
    // 91 bytes are 124 characters.
    let text = base64::encode(&der);
    let (first, second) = text.split_at_checked(64)?;
    if body != format!("{first}\n{second}") {
        return None;
    }
    let point = der.strip_prefix(&P256_PREFIX)?;
    let is_whole = point.len() == 65;
    is_whole.then(|| p256::PublicKey::from_sec1_bytes(point).ok())?
}

/// A trusted public key and the actor it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyRecord {
    /// The key's id.
    pub key_id: String,
    /// SPKI PEM.
    pub public_key: String,
    /// The actor this key speaks for.
    pub actor_id: String,
    /// `human`, `ai_agent` or `ci_bot`.
    pub actor_kind: String,
}

/// Trusted public keys, by key id.
#[derive(Debug, Clone, Default)]
pub struct Keyring(HashMap<String, KeyRecord>);

impl Keyring {
    /// Trust a key, replacing any record with the same id.
    pub fn register(&mut self, rec: KeyRecord) {
        self.0.insert(rec.key_id.clone(), rec);
    }
    /// The record for a key id.
    pub fn get(&self, key_id: &str) -> Option<&KeyRecord> {
        self.0.get(key_id)
    }
    /// How many keys are trusted.
    pub fn len(&self) -> usize {
        self.0.len()
    }
    /// Whether no key is trusted.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Whether `sig` signs `oid` with a registered key that belongs to `claimed_actor_id` —
    /// one actor cannot sign as another.
    pub fn verify_for(&self, claimed_actor_id: &str, oid: &str, sig: Option<&Signature>) -> bool {
        sig.and_then(|s| Some((s, self.0.get(&s.key_id)?)))
            .is_some_and(|(s, rec)| {
                rec.actor_id == claimed_actor_id && verify_message(&rec.public_key, oid, &s.sig)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_sign_and_verify() {
        let k = generate_keypair().unwrap();
        assert_eq!(
            public_key_from_private(&k.private_key).unwrap(),
            k.public_key
        );
        let sig = sign_message(&k.private_key, "operation_ab").unwrap();
        assert!(verify_message(&k.public_key, "operation_ab", &sig));
        assert!(!verify_message(&k.public_key, "operation_ac", &sig));
        assert!(!verify_message("junk", "operation_ab", &sig));
        assert!(!verify_message(&k.public_key, "operation_ab", "junk"));
        assert!(!format!("{k:?}").contains("PRIVATE"));
    }

    #[test]
    fn a_supplied_public_key_must_be_public_and_strong() {
        let k = generate_keypair().unwrap();
        let parsed = PublicKey::from_pem(&k.public_key).unwrap();
        let reflowed = k.public_key.replace("MCow", "MC\r\now");
        assert_eq!(PublicKey::from_pem(&reflowed).unwrap(), parsed);
        assert_eq!(PublicKey::from_peer_pem(&k.private_key), Some(parsed));
        assert!(PublicKey::from_pem(&k.private_key).is_err());
        assert!(PublicKey::from_pem("junk").is_err());
        let mut identity_point = [0u8; 32];
        identity_point[0] = 1;
        let weak = to_pem("PUBLIC KEY", &SPKI_PREFIX, &identity_point);
        assert!(PublicKey::from_pem(&weak).is_err());
    }

    #[test]
    fn a_key_cannot_speak_for_another_actor() {
        let k = generate_keypair().unwrap();
        let mut ring = Keyring::default();
        ring.register(KeyRecord {
            key_id: "ai:x".into(),
            public_key: k.public_key,
            actor_id: "ai:x".into(),
            actor_kind: "ai_agent".into(),
        });
        let sig = Signature {
            key_id: "ai:x".into(),
            alg: "ed25519".into(),
            sig: sign_message(&k.private_key, "o").unwrap(),
        };
        assert!(ring.verify_for("ai:x", "o", Some(&sig)));
        assert!(!ring.verify_for("ci:bot", "o", Some(&sig)));
        assert!(!ring.verify_for("ai:x", "o", None));
    }
}
