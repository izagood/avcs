//! Telling a stored record that was damaged from one that was stored the way it is but is not an
//! object to this implementation.

use avcs_core::value::Map;
use avcs_core::weight::of_entry;
use avcs_core::{
    CoreError, MAX_WEIGHT, Value, cbor_each_field, cbor_len, cbor_text, compute_oid, decode_cbor,
    looks_like_cbor,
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
/// nest too deeply, or for which there is no room, are left out, as the oid does not cover them.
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
            Err(e) if is_unread(&e) => self.decode_with_flat_sig(raw, e),
            decoded => decoded,
        }
    }

    fn decode_all(self, raw: &[u8]) -> Result<Value, CoreError> {
        match self {
            Self::Cbor => decode_cbor(raw),
            Self::Json => Value::from_json(&String::from_utf8_lossy(raw)),
        }
    }

    /// Decode a record that cannot be decoded as a whole because of `e`.
    fn decode_with_flat_sig(self, raw: &[u8], e: CoreError) -> Result<Value, CoreError> {
        let mut object = Fields::with_room(MAX_WEIGHT)?;
        let mut sig = None;
        self.each_field(raw, |key, value| {
            match key {
                "sig" => sig = Some(value),
                _ => object.insert(key, self.decode_inside(1, value)?)?,
            }
            Ok(())
        })
        .ok_or(e)??;
        // Last, so that it gets the room that is left.
        if let Some(raw) = sig {
            let whole = self.decode_inside(1, raw);
            match whole.and_then(|sig| object.insert("sig", sig)) {
                Err(e) if is_unread(&e) => {
                    let left = object.left_for_next()?;
                    object.insert("sig", self.decode_sig(raw, left)?)?;
                }
                done => done?,
            }
        }
        Ok(Value::Obj(object.map))
    }

    /// What can be decoded of the signature `raw` and weighs no more than `most`. The signature
    /// proper comes first, wherever it is stored: if it is a text and there is no room for it,
    /// that is an error, because without it the object would pass for one that nobody signed. Then
    /// comes what else belongs to it, and then the rest, for as long as there is room.
    fn decode_sig(self, raw: &[u8], most: usize) -> Result<Value, CoreError> {
        const FIRST: [&str; 3] = ["sig", "keyId", "alg"];
        let mut first = [None; FIRST.len()];
        let read = self.each_field(raw, |key, value| {
            if let Some(n) = FIRST.iter().position(|name| *name == key) {
                first[n] = Some(value);
            }
            Ok(())
        });
        let mut sig = Fields::with_room(most)?;
        if read.is_none() {
            // Not a map, so there is no signature in it.
            return Ok(Value::Obj(sig.map));
        }
        for (name, value) in FIRST.into_iter().zip(first) {
            let Some(value) = value else { continue };
            let value = match self.decode_inside(2, value) {
                // Not a text, so it is no part of a signature.
                Err(e) if is_unread(&e) => continue,
                value => value?,
            };
            let is_signature = name == "sig" && value.as_str().is_some();
            match sig.insert(name, value) {
                Err(CoreError::TooLarge) if !is_signature => {}
                done => done?,
            }
        }
        let mut full = false;
        let read = self.each_field(raw, |key, value| {
            if full || FIRST.contains(&key) {
                return Ok(());
            }
            let value = self.decode_inside(2, value);
            match value.and_then(|value| sig.insert(key, value)) {
                Err(CoreError::TooLarge) => full = true,
                Err(CoreError::TooDeep) => {}
                done => done?,
            }
            Ok(())
        });
        read.unwrap_or(Ok(()))?;
        Ok(Value::Obj(sig.map))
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

    /// Call `each` with the fields of the map that `raw` is, each with the value as it is stored, up
    /// to the first error. `None` if it is anything else.
    fn each_field<'a>(
        self,
        raw: &'a [u8],
        mut each: impl FnMut(&str, &'a [u8]) -> Result<(), CoreError>,
    ) -> Option<Result<(), CoreError>> {
        let mut result = Ok(());
        let each = |key: &str, value: &'a [u8]| {
            result = each(key, value);
            result.is_ok().then_some(())
        };
        let whole = match self {
            Self::Cbor => cbor_each_field(raw, each),
            Self::Json => json_each_field(raw, each),
        };
        match result {
            Ok(()) => whole.map(Ok),
            e => Some(e),
        }
    }
}

/// Whether an object can be whole although this is why it cannot be decoded.
fn is_unread(e: &CoreError) -> bool {
    matches!(e, CoreError::TooDeep | CoreError::TooLarge)
}

/// A map that is put together field by field, and what may still go in. It is weighed like one that
/// is decoded as a whole, so what fits there fits here.
#[derive(Default)]
struct Fields {
    map: Map,
    /// How many fields went in.
    count: usize,
    left: usize,
}

impl Fields {
    /// For a map that may weigh `most`.
    fn with_room(most: usize) -> Result<Self, CoreError> {
        let empty = Value::Obj(Map::new()).weight();
        Ok(Self {
            left: most.checked_sub(empty).ok_or(CoreError::TooLarge)?,
            ..Self::default()
        })
    }

    /// How much the value of the next field may weigh.
    fn left_for_next(&self) -> Result<usize, CoreError> {
        let left = self.left.checked_sub(of_entry(self.count));
        left.ok_or(CoreError::TooLarge)
    }

    fn insert(&mut self, key: &str, value: Value) -> Result<(), CoreError> {
        let left = self.left_for_next()?.checked_sub(value.weight());
        self.left = left.ok_or(CoreError::TooLarge)?;
        self.count += 1;
        self.map.insert(key.to_owned(), value);
        Ok(())
    }
}

/// [`Form::each_field`] for JSON. Nothing about the values is checked but where they end.
fn json_each_field<'a>(
    raw: &'a [u8],
    mut each: impl FnMut(&str, &'a [u8]) -> Option<()>,
) -> Option<()> {
    /// The value at the start of `raw`, and what follows it.
    fn next<'a, T: Deserialize<'a>>(raw: &'a [u8]) -> Option<(T, &'a [u8])> {
        let mut values = serde_json::Deserializer::from_slice(raw).into_iter();
        let value = values.next()?.ok()?;
        Some((value, raw.get(values.byte_offset()..)?.trim_ascii_start()))
    }
    let mut rest = raw.trim_ascii().strip_prefix(b"{")?.trim_ascii_start();
    if rest == b"}" {
        return Some(());
    }
    loop {
        let (key, value) = next::<String>(rest)?;
        let value = value.strip_prefix(b":")?;
        let (IgnoredAny, after) = next(value)?;
        each(&key, &value[..value.len() - after.len()])?;
        match after {
            b"}" => return Some(()),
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
/// in it, a mark that names this oid or none at all, or a complete record with this oid that nests deeper or
/// weighs more than anything this implementation stores.
pub(crate) fn condition(oid: &str, raw: &[u8]) -> Condition {
    const ELSEWHERE: &str = "a record of something that is not an object";
    let value = match decode(raw) {
        Ok(value) => value,
        Err(e) => {
            let whole = match looks_like_cbor(raw) {
                true => cbor_len(raw).ok(),
                false => object_len(raw),
            } == Some(raw.len());
            let written = oid_written_in(raw).filter(|_| whole && is_unread(&e));
            return match written {
                Some(written) if written == oid => Condition::Foreign(match e {
                    CoreError::TooLarge => "takes too much memory to read",
                    _ => "nested too deeply to read",
                }),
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

/// The signature in `raw`, whether or not the rest can be decoded. That of a record is a text, and
/// that of any other object is inside one.
pub(crate) fn signature_in(raw: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Signed {
        sig: Sig,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Sig {
        Text(String),
        Inside { sig: String },
    }
    if looks_like_cbor(raw) {
        let mut signature = None;
        cbor_each_field(raw, |key, value| {
            if key == "sig" {
                let text = || decode_cbor(value).ok()?.as_str().map(str::to_owned);
                signature = match cbor_text(value, "sig") {
                    Some(sig) => Some(sig.to_owned()),
                    None => text(),
                };
            }
            Some(())
        })?;
        return signature;
    }
    let signed: Signed = serde_json::from_slice(raw).ok()?;
    Some(match signed.sig {
        Sig::Text(sig) | Sig::Inside { sig } => sig,
    })
}

impl ObjectStore {
    /// Why this implementation does not read what is stored as `oid`, if that is not because of
    /// damage: whoever stores the same object has it like this, so waiting for another copy is of no
    /// use. `None` if it can be read, is damaged, or is not there.
    pub fn unread(&self, oid: &str) -> Result<Option<&'static str>, StoreError> {
        let raw = match self.read_raw(oid) {
            Ok(raw) => raw,
            Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(match condition(oid, &raw) {
            Condition::Foreign(reason) if decode(&raw).is_err() => Some(reason),
            _ => None,
        })
    }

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

    #[test]
    fn the_signature_of_a_record_is_a_text() {
        for (json, sig) in [
            (r#"{"type":"new_kind","sig":"s"}"#, Some("s")),
            (
                r#"{"type":"operation","sig":{"sig":"s","keyId":"k"}}"#,
                Some("s"),
            ),
            (r#"{"type":"new_kind","sig":5}"#, None),
            (r#"{"type":"new_kind"}"#, None),
        ] {
            assert_eq!(signature_in(json.as_bytes()).as_deref(), sig, "{json}");
            assert_eq!(signature_in(&stored(json).1).as_deref(), sig, "{json}");
        }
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
        let json_fields = |raw| {
            let mut fields = Vec::new();
            let each = |key: &str, value| {
                fields.push((key.to_owned(), value));
                Some(())
            };
            json_each_field(raw, each).map(|()| fields)
        };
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

    /// `n` maps with one entry in an array, which weigh a lot for their length.
    fn heavy(n: usize) -> Value {
        Value::Arr(vec![Value::from_json(r#"{"":0}"#).unwrap(); n])
    }

    /// How many of them can be decoded, not counting what else is in the record.
    const MOST: usize = MAX_WEIGHT / 752;

    /// `json` with `heavy` in place of the text "heavy", as it is stored in either form under the
    /// oid it has without `sig`.
    fn loaded(json: &str, heavy: &Value) -> (String, [Vec<u8>; 2]) {
        let mut map = Value::from_json(json).unwrap().as_obj().unwrap().clone();
        for value in map.values_mut() {
            if value.as_str() == Some("heavy") {
                *value = heavy.clone();
            } else if let Value::Obj(inner) = value {
                let inner = inner.values_mut();
                let marked = inner.filter(|v| v.as_str() == Some("heavy"));
                marked.for_each(|v| *v = heavy.clone());
            }
        }
        let oid = compute_oid(map["type"].as_str().unwrap(), &map).unwrap();
        map.insert("oid".into(), oid.as_str().into());
        let value = Value::Obj(map);
        let forms = [
            encode_cbor(&value).unwrap(),
            serde_json::to_vec(&value).unwrap(),
        ];
        (oid, forms)
    }

    #[test]
    fn a_heavy_record_is_foreign_only_if_it_is_whole() {
        let json = r#"{"type":"operation","z":"heavy"}"#;
        let (oid, forms) = loaded(json, &heavy(MOST - 2));
        for raw in &forms {
            assert_eq!(condition(&oid, raw), Condition::Good);
        }
        let (other, _) = stored(r#"{"type":"operation","n":2}"#);
        let (oid, forms) = loaded(json, &heavy(MOST + 1));
        for raw in &forms {
            assert_eq!(decode(raw), Err(CoreError::TooLarge));
            let expected = Condition::Foreign("takes too much memory to read");
            assert_eq!(condition(&oid, raw), expected);
            let cut = &raw[..raw.len() - 1];
            assert!(matches!(condition(&oid, cut), Condition::Damaged(_)));
            assert!(matches!(condition(&other, raw), Condition::Damaged(_)));
        }
    }

    #[test]
    fn a_heavy_part_of_a_signature_is_left_out() {
        let keys = [(); 2].map(|()| identity::generate_keypair().unwrap());
        let root = identity::PublicKey::from_pem(&keys[0].public_key).unwrap();
        let store = ObjectStore::new("unused").with_roots([root]);
        let light = Value::from_json(r#"{"type":"membership","n":1}"#).unwrap();
        let oid = compute_oid("membership", light.as_obj().unwrap()).unwrap();
        for (key, by_root) in keys.iter().zip([true, false]) {
            let good = identity::sign_message(&key.private_key, &oid).unwrap();
            for name in ["a", "z"] {
                let json = format!(
                    r#"{{"type":"membership","n":1,"sig":{{"alg":"ed25519","sig":"{good}","keyId":"k","{name}":"heavy"}}}}"#
                );
                for n in [1, MOST - 4, MOST - 1, MOST + 1, 2 * MOST] {
                    let (same, forms) = loaded(&json, &heavy(n));
                    assert_eq!(same, oid);
                    for raw in &forms {
                        let case = format!("{name} {n} {}", raw[0]);
                        assert_eq!(condition(&oid, raw), Condition::Good, "{case}");
                        let read = decode(raw).unwrap();
                        let sig = read.get("sig").unwrap();
                        assert_eq!(sig.str_field("sig"), Some(&good[..]), "{case}");
                        assert_eq!(sig.str_field("keyId"), Some("k"), "{case}");
                        assert_eq!(sig.get(name).is_some(), n < MOST - 1, "{case}");
                        assert_eq!(root.verify(&oid, sig.str_field("sig").unwrap()), by_root);
                        assert!(!store.is_lost(&oid, raw), "{case}");
                        assert_eq!(object_in(raw), Some(oid.clone()), "{case}");
                        assert_eq!(decode_cbor(&encode_cbor(&read).unwrap()), Ok(read));
                    }
                }
            }
        }
    }

    /// Something that weighs `weight`, or up to 31 bytes less.
    fn weighing(weight: usize) -> Value {
        let maps = weight / 752 - 1;
        let Value::Arr(mut items) = heavy(maps) else {
            unreachable!()
        };
        items.resize(maps + (weight - 32 - maps * 752) / 32, Value::Null);
        Value::Arr(items)
    }

    /// A map with these fields in this order, in either form.
    fn in_order(fields: &[(&str, Value)]) -> [Vec<u8>; 2] {
        let mut cbor = vec![0xa0 + fields.len() as u8];
        let mut json = Vec::new();
        for (name, value) in fields {
            cbor.extend(encode_cbor(&Value::from(*name)).unwrap());
            cbor.extend(encode_cbor(value).unwrap());
            json.extend(if json.is_empty() { b"{" } else { b"," });
            json.extend(format!("\"{name}\":").as_bytes());
            json.extend(serde_json::to_vec(value).unwrap());
        }
        json.push(b'}');
        [cbor, json]
    }

    /// A membership with this signature in the order of its parts, in either form, with its oid.
    fn with_sig(sig: &[(&str, Value)]) -> (String, [Vec<u8>; 2]) {
        let (oid, _) = stored(r#"{"type":"membership"}"#);
        let body = [("type", "membership".into()), ("oid", oid.as_str().into())];
        let mut forms = in_order(&body);
        forms[0][0] += 1;
        forms[1].pop();
        let sigs = in_order(sig);
        forms[0].extend([&b"\x63sig"[..], &sigs[0]].concat());
        forms[1].extend([&b",\"sig\":"[..], &sigs[1], b"}"].concat());
        (oid, forms)
    }

    #[test]
    fn the_signature_is_read_before_the_other_parts_wherever_it_is() {
        // How much room the heaviest part leaves. A text with its name takes 96, and more if it is
        // the first one.
        for spare in [0, 64, 160, 700, 1500] {
            for name in ["alg", "keyId", "a"] {
                let (_, forms) = with_sig(&[(name, Value::Null)]);
                let rest = decode(&forms[0]).unwrap().weight() - 32;
                let parts = [
                    (name, weighing(MAX_WEIGHT - rest - spare)),
                    ("sig", "s".into()),
                    ("z", weighing(4000)),
                ];
                for order in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
                    let sig = order.map(|n: usize| parts[n].clone());
                    let (oid, forms) = with_sig(&sig);
                    for raw in &forms {
                        let case = format!("{spare} {name} {order:?} {}", raw[0]);
                        let read = decode(raw).unwrap();
                        assert!(hashes_to(&oid, &read), "{case}");
                        assert!(read.weight() <= MAX_WEIGHT, "{case}");
                        let sig = read.get("sig").unwrap();
                        assert_eq!(sig.str_field("sig"), Some("s"), "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_signature_without_room_is_an_error_and_other_parts_do_not_take_its_room() {
        let keys = [(); 2].map(|()| identity::generate_keypair().unwrap());
        let root = identity::PublicKey::from_pem(&keys[0].public_key).unwrap();
        let store = ObjectStore::new("unused").with_roots([root]);
        for kind in ["membership", "operation"] {
            // What is left for a signature with its key and algorithm: just enough, or not.
            let plain = |sig: Value, content: Value| {
                let map = [("type", kind.into()), ("z", content), ("sig", sig)];
                let mut map: Map = map.map(|(k, v)| (k.to_owned(), v)).into();
                let oid = compute_oid(kind, &map).unwrap();
                map.insert("oid".into(), oid.as_str().into());
                (oid, map)
            };
            let sig = |s: &str| {
                let sig = [("alg", "ed25519"), ("keyId", "k"), ("sig", s)];
                Value::Obj(sig.map(|(k, v)| (k.to_owned(), v.into())).into())
            };
            let (_, rest) = plain(sig("s"), Value::Null);
            let left = MAX_WEIGHT + 32 - Value::Obj(rest).weight();
            for (more, fits) in [(0, true), (32, false), (900, false)] {
                for (key, by_root) in keys.iter().zip([true, false]) {
                    let content = weighing(left + more);
                    let (oid, _) = plain(Value::Null, content.clone());
                    let s = identity::sign_message(&key.private_key, &oid).unwrap();
                    let (_, mut map) = plain(sig(&s), content);
                    let mut check = |heavier: bool| {
                        if let (true, Some(Value::Obj(sig))) = (heavier, map.get_mut("sig")) {
                            sig.insert("a".into(), weighing(4000));
                        }
                        let value = Value::Obj(map.clone());
                        for raw in [
                            encode_cbor(&value).unwrap(),
                            serde_json::to_vec(&value).unwrap(),
                        ] {
                            let case = format!("{kind} {more} {heavier} {}", raw[0]);
                            let found = condition(&oid, &raw);
                            let lost = store.is_lost(&oid, &raw);
                            match decode(&raw) {
                                Ok(read) => {
                                    // Without its key it is still a signature.
                                    let read = read.get("sig").unwrap().str_field("sig");
                                    assert_eq!(read, Some(&s[..]), "{case}");
                                    assert_eq!(found, Condition::Good, "{case}");
                                    assert!(!lost, "{case}");
                                    assert!(more < 900, "{case}");
                                }
                                Err(e) => {
                                    assert!(!fits, "{case}");
                                    assert_eq!(e, CoreError::TooLarge, "{case}");
                                    assert!(matches!(found, Condition::Foreign(_)), "{case}");
                                    assert_eq!(lost, by_root && kind == "membership", "{case}");
                                }
                            }
                        }
                    };
                    check(false);
                    check(true);
                }
            }
        }
    }

    #[test]
    fn many_parts_of_a_signature_are_no_better_than_a_heavy_one() {
        let n = MAX_WEIGHT / 150;
        let mut sig: Map = (0..n).map(|i| (format!("{i:07}"), Value::Null)).collect();
        sig.insert("sig".into(), "s".into());
        let light = stored(r#"{"type":"operation"}"#).0;
        let (_, plain) = stored(r#"{"type":"operation"}"#);
        let mut map = decode(&plain).unwrap().as_obj().unwrap().clone();
        map.insert("sig".into(), Value::Obj(sig));
        let value = Value::Obj(map);
        for raw in [
            encode_cbor(&value).unwrap(),
            serde_json::to_vec(&value).unwrap(),
        ] {
            assert_eq!(condition(&light, &raw), Condition::Good);
            let read = decode(&raw).unwrap();
            assert!(read.weight() <= MAX_WEIGHT);
            assert_eq!(read.get("sig").unwrap().str_field("sig"), Some("s"));
        }
    }

    #[test]
    fn a_heavy_membership_is_missed_if_a_root_signed_it() {
        let keys = [(); 2].map(|()| identity::generate_keypair().unwrap());
        let root = identity::PublicKey::from_pem(&keys[0].public_key).unwrap();
        let store = ObjectStore::new("unused").with_roots([root]);
        for kind in ["membership", "operation"] {
            let plain = format!(r#"{{"type":"{kind}","z":"heavy"}}"#);
            let (oid, _) = loaded(&plain, &heavy(MOST + 1));
            for (key, by_root) in keys.iter().zip([true, false]) {
                let sig = identity::sign_message(&key.private_key, &oid).unwrap();
                let signed = format!(r#"{{"type":"{kind}","z":"heavy","sig":{{"sig":"{sig}"}}}}"#);
                for raw in &loaded(&signed, &heavy(MOST + 1)).1 {
                    assert!(matches!(condition(&oid, raw), Condition::Foreign(_)));
                    let missed = by_root && kind == "membership";
                    assert_eq!(store.is_lost(&oid, raw), missed, "{kind}");
                }
            }
        }
    }
}
