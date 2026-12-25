//! Telling a stored record that was damaged from one that was stored the way it is but is not an
//! object to this implementation.

use avcs_core::{
    CoreError, Value, cbor_fields, cbor_len, cbor_text, compute_oid, decode_cbor, encode_cbor,
    looks_like_cbor,
};
use serde::Deserialize;

use crate::oid::{has_type, is_oid, type_of};
use crate::pack::{object_len, oid_written_in};
use crate::{ObjectStore, StoreError};

/// What the bytes stored under an oid are.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    /// The object.
    Good,
    /// Not the object, or not one that can be read, but just what was stored there, for this
    /// reason.
    Foreign(&'static str),
    /// Anything else, for this reason. The object may have been there.
    Damaged(String),
}

/// Decode stored bytes: CBOR, or the JSON that older stores hold. The parts of a signature that
/// nest too deeply are left out, as the oid does not cover them.
pub(crate) fn decode(raw: &[u8]) -> Result<Value, CoreError> {
    if !looks_like_cbor(raw) {
        return Value::from_json(&String::from_utf8_lossy(raw));
    }
    match decode_cbor(raw) {
        Err(CoreError::TooDeep) => decode_with_flat_sig(raw)?.ok_or(CoreError::TooDeep),
        decoded => decoded,
    }
}

/// `None` if `raw` is not a map.
fn decode_with_flat_sig(raw: &[u8]) -> Result<Option<Value>, CoreError> {
    let mut object = avcs_core::value::Map::new();
    let Some(fields) = cbor_fields(raw) else {
        return Ok(None);
    };
    for (key, value) in fields {
        let value = match decode_cbor(value) {
            Err(CoreError::TooDeep) if key == "sig" => {
                let mut sig = avcs_core::value::Map::new();
                for (key, value) in cbor_fields(value).unwrap_or_default() {
                    match decode_cbor(value) {
                        Err(CoreError::TooDeep) => {}
                        value => _ = sig.insert(key.to_owned(), value?),
                    }
                }
                Value::Obj(sig)
            }
            value => value?,
        };
        object.insert(key.to_owned(), value);
    }
    // One level more than the limit is too many here as well.
    decode_cbor(&encode_cbor(&Value::Obj(object))?).map(Some)
}

/// Whether the content of `value` has the address `oid`.
fn hashes_to(oid: &str, value: &Value) -> bool {
    let (Some(kind), Some(map)) = (type_of(oid), value.as_obj()) else {
        return false;
    };
    compute_oid(kind, map).is_ok_and(|actual| actual == oid)
}

/// Whether `raw` is a copy of the object `oid`, vouched for or not.
pub(crate) fn is_copy(oid: &str, raw: &[u8]) -> bool {
    decode(raw).is_ok_and(|value| hashes_to(oid, &value))
}

/// Whether `obj` marks a blob whose content was evicted.
pub(crate) fn is_evicted(obj: &Value) -> bool {
    obj.str_field("type") == Some("blob")
        && obj.get("redacted").and_then(Value::as_bool) == Some(true)
}

/// Tell what `raw`, the bytes stored under `oid`, are.
///
/// Damage does not pass for something foreign: that takes content which hashes to the oid written
/// in it, a mark that names this oid, or a complete record with this oid that nests deeper than
/// anything this implementation stores.
pub(crate) fn condition(oid: &str, raw: &[u8]) -> Condition {
    const ELSEWHERE: &str = "a record of something that is not an object";
    let value = match decode(raw) {
        Ok(value) => value,
        Err(e) => {
            let whole = match looks_like_cbor(raw) {
                true => cbor_len(raw).ok(),
                false => object_len(raw),
            } == Some(raw.len());
            let written = oid_written_in(raw).filter(|_| whole && e == CoreError::TooDeep);
            return match written {
                Some(written) if written == oid => Condition::Foreign("nested too deeply to read"),
                Some(written) if !is_oid(&written) => Condition::Foreign(ELSEWHERE),
                _ => Condition::Damaged(e.to_string()),
            };
        }
    };
    let Some(map) = value.as_obj() else {
        return Condition::Damaged("not an object".into());
    };
    let written = value.str_field("oid");
    if is_evicted(&value) && (has_type(oid, "blob") || written == Some(oid)) {
        return match has_type(oid, "blob") {
            true => Condition::Good, // the sanctioned overwrite
            false => Condition::Foreign("marked as evicted, but not a blob"),
        };
    }
    let kind = value.str_field("type").unwrap_or("undefined");
    if hashes_to(oid, &value) {
        return match has_type(oid, kind) {
            true => Condition::Good,
            false => Condition::Foreign("its type is not a text"),
        };
    }
    if written.is_some_and(|written| !is_oid(written) && hashes_to(written, &value)) {
        return Condition::Foreign(ELSEWHERE);
    }
    Condition::Damaged(match compute_oid(kind, map) {
        Ok(actual) => format!("content hashes to {actual}"),
        Err(e) => format!("unhashable content: {e}"),
    })
}

/// The object that `raw` is, if it is one: the oid that is written in it and that it hashes to.
pub(crate) fn object_in(raw: &[u8]) -> Option<String> {
    let oid = oid_written_in(raw).filter(|oid| is_oid(oid))?;
    is_copy(&oid, raw).then_some(oid)
}

/// The signature in `raw`, whether or not the rest can be decoded.
fn signature_in(raw: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Signed {
        sig: Sig,
    }
    #[derive(Deserialize)]
    struct Sig {
        sig: String,
    }
    if looks_like_cbor(raw) {
        let fields = cbor_fields(raw)?;
        let (_, sig) = fields.into_iter().find(|(key, _)| *key == "sig")?;
        return cbor_text(sig, "sig").map(str::to_owned);
    }
    let signed: Signed = serde_json::from_slice(raw).ok()?;
    Some(signed.sig.sig)
}

impl ObjectStore {
    /// Whether `raw`, stored as a copy of `oid`, may once have been a better copy than can be told
    /// now: it is damaged, or it is a membership that a root signed and that cannot be read.
    pub(crate) fn is_lost(&self, oid: &str, raw: &[u8]) -> bool {
        match condition(oid, raw) {
            Condition::Good => false,
            Condition::Damaged(_) => true,
            Condition::Foreign(_) => {
                has_type(oid, "membership")
                    && decode(raw).is_err()
                    && signature_in(raw)
                        .is_some_and(|sig| self.roots.iter().any(|root| root.verify(oid, &sig)))
            }
        }
    }

    /// The error for an object of which a copy [is lost](Self::is_lost).
    pub(crate) fn lost(oid: &str) -> StoreError {
        StoreError::Corrupt {
            oid: oid.to_owned(),
            reason: "a copy is damaged and none that can be read is confirmed".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use avcs_core::identity;

    use super::*;

    /// `json` as it is stored, with its oid.
    fn stored(json: &str) -> (String, Vec<u8>) {
        let object = ObjectStore::prepare(&Value::from_json(json).unwrap()).unwrap();
        (object.oid, encode_cbor(&object.value).unwrap())
    }

    #[test]
    fn damage_does_not_pass_for_something_foreign() {
        let (oid, raw) =
            stored(r#"{"type":"operation","n":[1,{"a":"b"}],"sig":{"keyId":"k","sig":"s"}}"#);
        assert_eq!(condition(&oid, &raw), Condition::Good);
        for at in 0..raw.len() {
            for bit in 0..8 {
                let mut raw = raw.clone();
                raw[at] ^= 1 << bit;
                let found = condition(&oid, &raw);
                assert!(
                    !matches!(found, Condition::Foreign(_)),
                    "{at} {bit}: {found:?}"
                );
            }
            let found = condition(&oid, &raw[..at]);
            assert!(matches!(found, Condition::Damaged(_)), "{at}: {found:?}");
        }
        // Another object.
        let (_, other) = stored(r#"{"type":"operation","n":2}"#);
        assert!(matches!(condition(&oid, &other), Condition::Damaged(_)));
    }

    #[test]
    fn a_signature_counts_whatever_else_is_next_to_it() {
        let nest = format!("{}1{}", "[".repeat(100), "]".repeat(100));
        let json = format!(r#"{{"type":"operation","sig":{{"sig":"s","x":{nest}}}}}"#);
        let (oid, raw) = stored(&json);
        // The same with more levels, which `prepare` does not let through.
        let at = raw.iter().position(|b| *b == 0x81).unwrap();
        let deep = [&raw[..at], &[0x81; 100], &raw[at..]].concat();
        assert_eq!(condition(&oid, &deep), Condition::Good);
        let sig = decode(&deep).unwrap().get("sig").cloned();
        assert_eq!(sig, Some(Value::from_json(r#"{"sig":"s"}"#).unwrap()));
        assert_eq!(signature_in(&deep).as_deref(), Some("s"));
        assert!(decode(&deep[..deep.len() - 1]).is_err());
    }

    /// A stored record of three fields, `last` being the encoded content of the last one.
    fn with_field(kind: &str, sig: Option<&str>, last: &[u8]) -> (String, Vec<u8>) {
        let json = format!(r#"{{"type":"{kind}"}}"#);
        let (oid, raw) = stored(&json);
        let mut raw = raw;
        assert_eq!(raw[0], 0xa2);
        raw[0] += 1;
        if let Some(sig) = sig {
            raw[0] += 1;
            let sig = Value::from_json(&format!(r#"{{"sig":"{sig}"}}"#)).unwrap();
            raw.extend([&[0x63][..], b"sig", &encode_cbor(&sig).unwrap()].concat());
        }
        raw.extend([&[0x61, b'z'][..], last].concat());
        (oid, raw)
    }

    #[test]
    fn a_record_that_nests_too_deeply_is_foreign_only_if_it_is_whole() {
        let deep = [&[0x81; 300][..], &[1]].concat();
        let (oid, raw) = with_field("operation", None, &deep);
        assert!(matches!(condition(&oid, &raw), Condition::Foreign(_)));
        let cut = &raw[..raw.len() - 1];
        assert!(matches!(condition(&oid, cut), Condition::Damaged(_)));
        let (other, _) = stored(r#"{"type":"operation","n":2}"#);
        assert!(matches!(condition(&other, &raw), Condition::Damaged(_)));
        // Whole, but nobody writes a number as a key.
        let (oid, raw) = with_field("operation", None, &[0xa1, 1, 1]);
        assert!(matches!(condition(&oid, &raw), Condition::Damaged(_)));
    }

    #[test]
    fn a_membership_that_a_root_signed_is_missed_if_it_cannot_be_read() {
        let keys = [(); 2].map(|()| identity::generate_keypair().unwrap());
        let root = identity::PublicKey::from_pem(&keys[0].public_key).unwrap();
        let store = ObjectStore::new("unused").with_roots([root]);
        let deep = [&[0x81; 300][..], &[1]].concat();
        for kind in ["membership", "operation"] {
            let (oid, _) = with_field(kind, None, &deep);
            for (key, by_root) in keys.iter().zip([true, false]) {
                let sig = identity::sign_message(&key.private_key, &oid).unwrap();
                let (_, raw) = with_field(kind, Some(&sig), &deep);
                assert!(matches!(condition(&oid, &raw), Condition::Foreign(_)));
                let missed = by_root && kind == "membership";
                assert_eq!(store.is_lost(&oid, &raw), missed, "{kind}");
            }
        }
    }

    #[test]
    fn what_is_not_an_object_is_foreign_wherever_it_is() {
        let map = Value::from_json(r#"{"type":"A"}"#).unwrap();
        let mut map = map.as_obj().unwrap().clone();
        let oid = compute_oid("A", &map).unwrap();
        map.insert("oid".into(), oid.as_str().into());
        let raw = encode_cbor(&Value::Obj(map)).unwrap();
        let (operation, _) = stored(r#"{"type":"operation"}"#);
        assert!(matches!(condition(&operation, &raw), Condition::Foreign(_)));

        // The mark of an eviction counts for a blob, and elsewhere only if it names the object.
        let mark = |oid: &str| {
            let json = format!(r#"{{"type":"blob","redacted":true,"oid":"{oid}"}}"#);
            encode_cbor(&Value::from_json(&json).unwrap()).unwrap()
        };
        let (blob, _) = stored(r#"{"type":"blob"}"#);
        assert_eq!(condition(&blob, &mark(&blob)), Condition::Good);
        let found = condition(&operation, &mark(&operation));
        assert!(matches!(found, Condition::Foreign(_)));
        let found = condition(&operation, &mark(&blob));
        assert!(matches!(found, Condition::Damaged(_)));
    }
}
