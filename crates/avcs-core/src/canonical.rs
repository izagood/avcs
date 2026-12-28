//! Canonical JSON and content addressing. Mirrors `src/core/canonical.ts`; the written
//! specification is `docs/24-canonical-interop.md`.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};
use unicode_normalization::is_nfc;

use crate::value::{Map, Value, is_safe_integer};
use crate::{CoreError, MAX_DEPTH};

/// Refuse a value that another language could hash differently.
///
/// This is the gate every object passes before it is stored: integers only and within
/// ±(2^53 - 1); object keys NFC-normalized and inside the Basic Multilingual Plane, where a
/// UTF-16 sort and a code-point sort agree. String *values* are unrestricted. Lone
/// surrogates, which the reference also refuses, cannot exist in a Rust `String`.
pub fn assert_interop_safe(value: &Value, path: &str) -> Result<(), CoreError> {
    check(value, path, 0)
}

fn check(value: &Value, path: &str, depth: usize) -> Result<(), CoreError> {
    let refuse = |reason: String| {
        Err(CoreError::NotInteropSafe {
            path: path.to_owned(),
            reason,
        })
    };
    if depth > MAX_DEPTH {
        return refuse(format!("nested deeper than {MAX_DEPTH} levels"));
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Str(_) => Ok(()),
        Value::Num(n) if n.fract() != 0.0 || !n.is_finite() => refuse(format!(
            "only integer numbers are interop-safe (got {n}) — float formatting differs between languages"
        )),
        Value::Num(n) if !is_safe_integer(*n) => refuse(format!(
            "integer out of safe range (got {n}) — outside ±2^53-1 is not interop-safe"
        )),
        Value::Num(_) => Ok(()),
        Value::Arr(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(i, v)| check(v, &format!("{path}[{i}]"), depth + 1)),
        Value::Obj(map) => map.iter().try_for_each(|(k, v)| {
            if k.chars().any(|c| c > '\u{FFFF}') {
                return refuse(format!(
                    "object key {k:?} contains an astral character — a UTF-16 sort and a code-point \
                     sort disagree on it, so the canonical order (and the oid) would differ by implementation"
                ));
            }
            if !is_nfc(k) {
                return refuse(format!(
                    "object key {k:?} is not NFC-normalized — the same character in two encodings \
                     would hash to two different oids"
                ));
            }
            check(v, &format!("{path}.{k}"), depth + 1)
        }),
    }
}

/// Serialize deterministically: keys in code-point order, no insignificant whitespace.
pub fn canonicalize(value: &Value) -> Result<String, CoreError> {
    let mut out = String::new();
    encode(&mut out, value)?;
    Ok(out)
}

fn encode(out: &mut String, value: &Value) -> Result<(), CoreError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Num(n) => write_number(out, *n)?,
        Value::Str(s) => write_string(out, s),
        Value::Arr(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode(out, v)?;
            }
            out.push(']');
        }
        Value::Obj(map) => encode_fields(out, map, &[])?,
    }
    Ok(())
}

fn encode_fields(out: &mut String, map: &Map, skip: &[&str]) -> Result<(), CoreError> {
    out.push('{');
    let mut first = true;
    for (k, v) in map.iter().filter(|(k, _)| !skip.contains(&k.as_str())) {
        if !first {
            out.push(',');
        }
        first = false;
        write_string(out, k);
        out.push(':');
        encode(out, v)?;
    }
    out.push('}');
    Ok(())
}

/// JSON string escaping as `JSON.stringify` does it: the short escapes (including `\b` and
/// `\f`), lowercase `\u00xx` for the other control characters, everything else verbatim.
pub(crate) fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32); // writing to a String cannot fail
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// ECMAScript `Number::toString`.
///
/// New objects hold only integers, but the gate is younger than the format: an object stored
/// before it may carry a float, and checking such an object's address means printing that
/// float exactly as JavaScript did.
pub(crate) fn write_number(out: &mut String, n: f64) -> Result<(), CoreError> {
    if !n.is_finite() {
        return Err(CoreError::NonFinite(n.to_string()));
    }
    if n == 0.0 {
        out.push('0'); // -0 prints as 0
        return Ok(());
    }
    // `{:e}` yields the shortest digits that round-trip, which is what ECMAScript asks for.
    let sci = format!("{:e}", n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits = mantissa.replace('.', "");
    let k = digits.len() as i32;
    let point = exp.parse::<i32>().unwrap_or(0) + 1; // decimal point position within `digits`
    if n < 0.0 {
        out.push('-');
    }
    if k <= point && point <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', (point - k) as usize));
    } else if 0 < point && point <= 21 {
        let (a, b) = digits.split_at(point as usize);
        out.push_str(a);
        out.push('.');
        out.push_str(b);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', -point as usize));
        out.push_str(&digits);
    } else {
        let (a, b) = digits.split_at(1);
        out.push_str(a);
        if !b.is_empty() {
            out.push('.');
            out.push_str(b);
        }
        let _ = write!(out, "e{:+}", point - 1);
    }
    Ok(())
}

/// The 32 bytes of a sha256.
pub fn sha256(data: impl AsRef<[u8]>) -> [u8; 32] {
    Sha256::digest(data.as_ref()).into()
}

/// Lowercase hex sha256.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(64);
    for b in sha256(data) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The object id of a payload: `<type>_` and the first 32 hex digits of
/// `sha256("<type> " + canonical JSON)`.
///
/// `oid` and `sig` are left out of the hash: the first is the result itself, and the second
/// signs the result. The type is an argument, not read from the payload.
pub fn compute_oid(object_type: &str, payload: &Map) -> Result<String, CoreError> {
    let digest = compute_digest(object_type, payload)?;
    Ok(format!("{object_type}_{}", &digest[..32]))
}

/// The whole hash that [`compute_oid`] takes the first half of: 64 hex digits.
pub fn compute_digest(object_type: &str, payload: &Map) -> Result<String, CoreError> {
    let mut material = format!("{object_type} ");
    encode_fields(&mut material, payload, &["oid", "sig"])?;
    Ok(sha256_hex(material))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(n: f64) -> String {
        canonicalize(&Value::Num(n)).unwrap()
    }

    #[test]
    fn numbers_print_as_in_ecmascript() {
        for (n, want) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.5, "1.5"),
            (-1.25, "-1.25"),
            (100.0, "100"),
            (123456.789, "123456.789"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e300, "1.5e+300"),
            (0.000001, "0.000001"),
            (0.0000001, "1e-7"),
            (1.25e-9, "1.25e-9"),
            (5e-324, "5e-324"),
            (9007199254740991.0, "9007199254740991"),
        ] {
            assert_eq!(num(n), want);
        }
        assert!(canonicalize(&Value::Num(f64::NAN)).is_err());
        assert!(canonicalize(&Value::Num(f64::INFINITY)).is_err());
    }

    #[test]
    fn control_characters_use_the_short_escapes_where_json_has_them() {
        let s = canonicalize(&Value::from("\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}\"\\/")).unwrap();
        assert_eq!(s, "\"\\b\\f\\n\\r\\t\\u0001\\u001f\u{7f}\\\"\\\\/\"");
    }

    #[test]
    fn oid_and_sig_do_not_change_the_address() {
        let bare = Value::from_json(r#"{"a":1}"#).unwrap();
        let full = Value::from_json(r#"{"a":1,"oid":"x","sig":{"keyId":"k"}}"#).unwrap();
        assert_eq!(
            compute_oid("note", bare.as_obj().unwrap()),
            compute_oid("note", full.as_obj().unwrap())
        );
        let digest = compute_digest("note", full.as_obj().unwrap()).unwrap();
        assert_eq!(digest, sha256_hex(r#"note {"a":1}"#));
        let oid = compute_oid("note", full.as_obj().unwrap()).unwrap();
        assert_eq!(oid, format!("note_{}", &digest[..32]));
    }

    #[test]
    fn nesting_beyond_the_limit_is_refused() {
        let nest = |n| (0..n).fold(Value::Null, |v, _| Value::Arr(vec![v]));
        assert!(assert_interop_safe(&nest(MAX_DEPTH), "$").is_ok());
        assert!(assert_interop_safe(&nest(MAX_DEPTH + 1), "$").is_err());
    }
}
