//! Telling a stored record that was damaged from one that was stored the way it is but is not an
//! object to this implementation.

use avcs_core::value::Map;
use avcs_core::{
    CoreError, Value, cbor_fields, cbor_len, cbor_text, compute_oid, decode_cbor, looks_like_cbor,
};
use serde::Deserialize;
use serde::de::IgnoredAny;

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
    if looks_like_cbor(raw) {
        return Form::Cbor.decode(raw);
    }
    // Corrupt text then fails the address check, as it does in CBOR.
    Form::Json.decode(String::from_utf8_lossy(raw).as_bytes())
}

/// How a record is stored.
#[derive(Clone, Copy)]
enum Form {
    Cbor,
    Json,
}

impl Form {
    fn decode(self, raw: &[u8]) -> Result<Value, CoreError> {
        match self.decode_all(raw) {
            Err(CoreError::TooDeep) => self.decode_with_flat_sig(raw),
            decoded => decoded,
        }
    }

    fn decode_all(self, raw: &[u8]) -> Result<Value, CoreError> {
        match self {
            Self::Cbor => decode_cbor(raw),
            Self::Json => Value::from_json(&String::from_utf8_lossy(raw)),
        }
    }

    fn decode_with_flat_sig(self, raw: &[u8]) -> Result<Value, CoreError> {
        let mut object = Map::new();
        for (key, value) in self.fields(raw).ok_or(CoreError::TooDeep)? {
            let value = match self.decode_inside(1, value) {
                Err(CoreError::TooDeep) if key == "sig" => {
                    let mut sig = Map::new();
                    for (key, value) in self.fields(value).unwrap_or_default() {
                        match self.decode_inside(2, value) {
                            Err(CoreError::TooDeep) => {}
                            value => _ = sig.insert(key, value?),
                        }
                    }
                    Value::Obj(sig)
                }
                value => value?,
            };
            object.insert(key, value);
        }
        Ok(Value::Obj(object))
    }

    /// Decode a value that is in as many maps, one in the other. These count for how deep it is, so
    /// what can be decoded here can be as part of the record, too.
    fn decode_inside(self, maps: usize, value: &[u8]) -> Result<Value, CoreError> {
        // Maps with one field, which has no name.
        let (open, close) = match self {
            Self::Cbor => (&[0xa1, 0x60][..], &[][..]),
            Self::Json => (&br#"{"":"#[..], &b"}"[..]),
        };
        let raw = [&open.repeat(maps), value, &close.repeat(maps)].concat();
        let mut value = self.decode_all(&raw)?;
        for _ in 0..maps {
            if let Value::Obj(mut map) = value {
                value = map.remove("").unwrap_or_default();
            }
        }
        Ok(value)
    }

    /// The fields of the map that `raw` is, each with the value as it is stored. `None` if it is
    /// anything else.
    fn fields(self, raw: &[u8]) -> Option<Vec<(String, &[u8])>> {
        match self {
            Self::Cbor => {
                let fields = cbor_fields(raw)?.into_iter();
                Some(fields.map(|(key, value)| (key.to_owned(), value)).collect())
            }
            Self::Json => json_fields(raw),
        }
    }
}

/// [`Form::fields`] for JSON. Nothing about the values is checked but where they end.
fn json_fields(raw: &[u8]) -> Option<Vec<(String, &[u8])>> {
    /// The value at the start of `raw`, and what follows it.
    fn next<'a, T: Deserialize<'a>>(raw: &'a [u8]) -> Option<(T, &'a [u8])> {
        let mut values = serde_json::Deserializer::from_slice(raw).into_iter();
        let value = values.next()?.ok()?;
        Some((value, raw.get(values.byte_offset()..)?.trim_ascii_start()))
    }
    let mut fields = Vec::new();
    let mut rest = raw.trim_ascii().strip_prefix(b"{")?.trim_ascii_start();
    if rest == b"}" {
        return Some(fields);
    }
    loop {
        let (key, value) = next::<String>(rest)?;
        let value = value.strip_prefix(b":")?;
        let (IgnoredAny, after) = next(value)?;
        fields.push((key, &value[..value.len() - after.len()]));
        match after {
            b"}" => return Some(fields),
            _ => rest = after.strip_prefix(b",")?,
        }
    }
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
/// in it, a mark that names this oid or none at all, or a complete record with this oid that nests deeper than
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
    let names_this = |written: &str| written == oid || !is_oid(written);
    if is_evicted(&value) && (has_type(oid, "blob") || written.is_some_and(names_this)) {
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
pub(crate) fn signature_in(raw: &[u8]) -> Option<String> {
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
    use avcs_core::{encode_cbor, identity};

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

    /// `value` as it is stored in either form, with `levels` arrays, one in the other, in the place
    /// of the text "deep".
    fn nested(value: &Value, levels: usize) -> [Vec<u8>; 2] {
        let put = |raw: Vec<u8>, mark: &[u8], nest: Vec<u8>| {
            let at = raw.windows(mark.len()).position(|w| w == mark).unwrap();
            [&raw[..at], &nest, &raw[at + mark.len()..]].concat()
        };
        let nest = format!("{}1{}", "[".repeat(levels), "]".repeat(levels));
        let json = serde_json::to_vec(value).unwrap();
        [
            put(
                encode_cbor(value).unwrap(),
                b"\x64deep",
                [&vec![0x81; levels][..], &[1]].concat(),
            ),
            put(json, b"\"deep\"", nest.into_bytes()),
        ]
    }

    const LEVELS: [usize; 13] = [
        1, 120, 124, 125, 126, 127, 128, 129, 130, 131, 200, 1000, 100_000,
    ];

    #[test]
    fn whatever_is_next_to_a_signature_the_record_is_read() {
        let keys = [(); 2].map(|()| identity::generate_keypair().unwrap());
        let root = identity::PublicKey::from_pem(&keys[0].public_key).unwrap();
        let store = ObjectStore::new("unused").with_roots([root]);
        for kind in ["membership", "operation"] {
            let (oid, raw) = stored(&format!(r#"{{"type":"{kind}","n":[1,{{"a":"b, }}"}}]}}"#));
            for (key, by_root) in keys.iter().zip([true, false]) {
                let good = identity::sign_message(&key.private_key, &oid).unwrap();
                // Next to the signature, before and after it, and a level further down.
                for (name, deep) in [
                    ("a", "\"deep\""),
                    ("z", "\"deep\""),
                    ("z", r#"{"b":"deep"}"#),
                ] {
                    let sig = format!(r#"{{"sig":"{good}","keyId":"k","{name}":{deep}}}"#);
                    let mut value = decode(&raw).unwrap().as_obj().unwrap().clone();
                    value.insert("sig".into(), Value::from_json(&sig).unwrap());
                    for levels in LEVELS {
                        let most = 126 - usize::from(deep != "\"deep\"");
                        let forms = nested(&Value::Obj(value.clone()), levels);
                        // JSON goes one level less deep.
                        for (raw, most) in forms.iter().zip([most, most - 1]) {
                            let case = format!("{kind} {name} {levels} {}", raw[0]);
                            assert_eq!(condition(&oid, raw), Condition::Good, "{case}");
                            let read = decode(raw).unwrap();
                            let sig = read.get("sig").unwrap();
                            assert_eq!(sig.str_field("sig"), Some(&good[..]), "{case}");
                            assert_eq!(sig.str_field("keyId"), Some("k"), "{case}");
                            assert_eq!(sig.get(name).is_some(), levels <= most, "{case}");
                            assert_eq!(root.verify(&oid, sig.str_field("sig").unwrap()), by_root);
                            assert!(!store.is_lost(&oid, raw), "{case}");
                            assert_eq!(object_in(raw), Some(oid.clone()), "{case}");
                            // What was read can be stored and read again.
                            assert_eq!(decode_cbor(&encode_cbor(&read).unwrap()), Ok(read));
                            let cut = &raw[..raw.len() - 1];
                            assert!(matches!(condition(&oid, cut), Condition::Damaged(_)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_record_that_nests_too_deeply_elsewhere_is_not_read() {
        for json in [
            r#"{"type":"operation","z":"deep"}"#,
            r#"{"type":"operation","sig":{"sig":"s"},"z":"deep"}"#,
        ] {
            let (oid, raw) = stored(json);
            for levels in LEVELS {
                for (raw, most) in nested(&decode(&raw).unwrap(), levels)
                    .iter()
                    .zip([127, 126])
                {
                    // The oid was made with something else there.
                    assert_eq!(decode(raw).is_ok(), levels <= most, "{levels}");
                    let foreign = matches!(condition(&oid, raw), Condition::Foreign(_));
                    assert_eq!(foreign, levels > most, "{levels}");
                }
            }
        }
    }

    #[test]
    fn a_json_map_is_taken_apart_without_decoding_the_values() {
        let deep = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
        let json = format!(r#" {{ "a" : {deep} , "\u0062":-1.5e3,"c":"}},", "d":{{"e":null}} }} "#);
        let fields = json_fields(json.as_bytes()).unwrap();
        let fields: Vec<_> = fields
            .iter()
            .map(|(key, value)| (&key[..], std::str::from_utf8(value).unwrap().trim()))
            .collect();
        let expected = [
            ("a", &deep[..]),
            ("b", "-1.5e3"),
            ("c", r#""},""#),
            ("d", r#"{"e":null}"#),
        ];
        assert_eq!(fields, expected);
        assert_eq!(json_fields(b"{ }"), Some(Vec::new()));
        for end in 0..json.len() - 2 {
            assert_eq!(json_fields(&json.as_bytes()[..end]), None, "{end}");
        }
        for bad in [
            "",
            "[]",
            "1",
            "{,}",
            r#"{"a"}"#,
            r#"{"a":1,}"#,
            r#"{"a":1 "b":2}"#,
            "{1:1}",
            "{}{}",
        ] {
            assert_eq!(json_fields(bad.as_bytes()), None, "{bad}");
        }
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
        for start in ["zz/../", "./", "/"] {
            let found = condition(&operation, &mark(&format!("{start}{operation}")));
            assert!(matches!(found, Condition::Foreign(_)), "{start}: {found:?}");
        }
        // Without a name it is not known to be one.
        let raw = encode_cbor(&Value::from_json(r#"{"type":"blob","redacted":true}"#).unwrap());
        let found = condition(&operation, &raw.unwrap());
        assert!(matches!(found, Condition::Damaged(_)));
        let cut = mark(&format!("./{operation}"));
        let found = condition(&operation, &cut[..cut.len() - 1]);
        assert!(matches!(found, Condition::Damaged(_)));
    }
}
