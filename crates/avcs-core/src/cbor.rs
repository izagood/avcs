//! Canonical CBOR, the on-disk encoding. Mirrors `src/core/cbor.ts`.
//!
//! Identity does not depend on it — oids come from the canonical JSON — but the bytes are
//! still deterministic: definite lengths, shortest headers, map keys in UTF-8 byte order.

use crate::value::{Map, Value, is_safe_integer};
use crate::weight::Room;
use crate::{CoreError, MAX_DEPTH};

const UINT: u8 = 0;
const NEGINT: u8 = 1;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;

/// Encode a value to canonical CBOR.
pub fn encode_cbor(value: &Value) -> Result<Vec<u8>, CoreError> {
    let mut out = Vec::new();
    encode(&mut out, value)?;
    Ok(out)
}

fn header(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if let Ok(v) = u8::try_from(n) {
        out.extend([m | 24, v]);
    } else if let Ok(v) = u16::try_from(n) {
        out.push(m | 25);
        out.extend(v.to_be_bytes());
    } else if let Ok(v) = u32::try_from(n) {
        out.push(m | 26);
        out.extend(v.to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend(n.to_be_bytes());
    }
}

fn text(out: &mut Vec<u8>, s: &str) {
    header(out, TEXT, s.len() as u64);
    out.extend(s.as_bytes());
}

fn encode(out: &mut Vec<u8>, value: &Value) -> Result<(), CoreError> {
    match value {
        Value::Null => out.push(0xf6),
        Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
        Value::Num(n) if !n.is_finite() => return Err(CoreError::NonFinite(n.to_string())),
        Value::Num(n) if is_safe_integer(*n) => {
            let i = *n as i64;
            if i >= 0 {
                header(out, UINT, i as u64);
            } else {
                header(out, NEGINT, (-1 - i) as u64);
            }
        }
        Value::Num(n) => {
            out.push(0xfb);
            out.extend(n.to_be_bytes());
        }
        Value::Str(s) => text(out, s),
        Value::Arr(items) => {
            header(out, ARRAY, items.len() as u64);
            for v in items {
                encode(out, v)?;
            }
        }
        Value::Obj(map) => {
            header(out, MAP, map.len() as u64);
            for (k, v) in map {
                text(out, k);
                encode(out, v)?;
            }
        }
    }
    Ok(())
}

/// Decode CBOR bytes. Trailing bytes are an error, and so is what nests deeper than [`MAX_DEPTH`]
/// or weighs more than [`MAX_WEIGHT`](crate::MAX_WEIGHT).
pub fn decode_cbor(buf: &[u8]) -> Result<Value, CoreError> {
    let mut r = Reader { buf };
    let v = r.value(0, &mut Room::full())?;
    if r.buf.is_empty() {
        Ok(v)
    } else {
        Err(CoreError::Cbor("trailing bytes".into()))
    }
}

/// How many bytes the CBOR value at the start of `buf` takes up. Nothing else about it
/// is checked.
pub fn cbor_len(buf: &[u8]) -> Result<usize, CoreError> {
    let mut r = Reader { buf };
    r.skip_all()?;
    Ok(buf.len() - r.buf.len())
}

/// The text that the CBOR map at the start of `buf` has under `key`, or `None` if it has none.
/// Nothing else about it is checked.
pub fn cbor_text<'a>(buf: &'a [u8], key: &str) -> Option<&'a str> {
    let mut r = Reader { buf };
    let ib = r.uint(1).ok()? as u8;
    if ib >> 5 != MAP {
        return None;
    }
    for _ in 0..r.arg(ib & 0x1f).ok()? {
        let found = r.text()? == key.as_bytes();
        if found {
            return std::str::from_utf8(r.text()?).ok();
        }
        r.skip_all().ok()?;
    }
    None
}

/// Call `each` with every key of the CBOR map that `buf` is and the encoded value, which is not
/// checked further, for as long as it succeeds. `None` if it did not, or if `buf` is anything else or
/// has something after the map.
pub fn cbor_each_field<'a>(
    buf: &'a [u8],
    mut each: impl FnMut(&'a str, &'a [u8]) -> Option<()>,
) -> Option<()> {
    let mut r = Reader { buf };
    let ib = r.uint(1).ok()? as u8;
    if ib >> 5 != MAP {
        return None;
    }
    for _ in 0..r.arg(ib & 0x1f).ok()? {
        let key = std::str::from_utf8(r.text()?).ok()?;
        let value = r.buf;
        r.skip_all().ok()?;
        each(key, &value[..value.len() - r.buf.len()])?;
    }
    r.buf.is_empty().then_some(())
}

/// A value, or the start of one that has others in it.
pub(crate) enum Token<'a> {
    Null,
    Bool(bool),
    Num(f64),
    Text(&'a str),
    /// With so many values in it, if that is known.
    Array(Option<u64>),
    /// With so many entries, if that is known.
    Map(Option<u64>),
}

pub(crate) struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The next value. Those in an array or a map come one by one after it.
    pub fn token(&mut self) -> Result<Token<'a>, CoreError> {
        let ib = self.uint(1)? as u8;
        let (major, info) = (ib >> 5, ib & 0x1f);
        Ok(match (major, info) {
            (ARRAY, _) => Token::Array(Some(self.arg(info)?)),
            (MAP, _) => Token::Map(Some(self.arg(info)?)),
            (TEXT, _) => {
                let len = self.arg(info)?;
                let text = std::str::from_utf8(self.take(len)?);
                Token::Text(text.map_err(|e| CoreError::Cbor(e.to_string()))?)
            }
            _ => match self.scalar(major, info)? {
                Value::Bool(b) => Token::Bool(b),
                Value::Num(n) => Token::Num(n),
                _ => Token::Null,
            },
        })
    }

    /// A value that is neither a text nor has others in it.
    fn scalar(&mut self, major: u8, info: u8) -> Result<Value, CoreError> {
        match major {
            UINT => Ok(Value::Num(self.arg(info)? as f64)),
            NEGINT => Ok(Value::Num(-1.0 - self.arg(info)? as f64)),
            7 => match info {
                20 => Ok(Value::Bool(false)),
                21 => Ok(Value::Bool(true)),
                22 | 23 => Ok(Value::Null),
                26 => Ok(Value::Num(f64::from(f32::from_bits(self.uint(4)? as u32)))),
                27 => Ok(Value::Num(f64::from_bits(self.uint(8)?))),
                _ => Err(CoreError::Cbor(format!("unsupported simple value {info}"))),
            },
            _ => Err(CoreError::Cbor(format!("unsupported major type {major}"))),
        }
    }

    fn take(&mut self, n: u64) -> Result<&'a [u8], CoreError> {
        let split = usize::try_from(n)
            .ok()
            .and_then(|n| self.buf.split_at_checked(n));
        let (head, tail) = split.ok_or_else(|| CoreError::Cbor("unexpected end".into()))?;
        self.buf = tail;
        Ok(head)
    }

    fn uint(&mut self, width: u64) -> Result<u64, CoreError> {
        Ok(self
            .take(width)?
            .iter()
            .fold(0, |n, b| (n << 8) | u64::from(*b)))
    }

    /// The argument that follows an initial byte's low five bits.
    fn arg(&mut self, info: u8) -> Result<u64, CoreError> {
        let n = match info {
            0..=23 => u64::from(info),
            24..=27 => self.uint(1 << (info - 24))?,
            _ => return Err(CoreError::Cbor(format!("bad additional info {info}"))),
        };
        if n > (1 << 53) - 1 {
            return Err(CoreError::Cbor("integer too large".into()));
        }
        Ok(n)
    }

    /// The bytes of a text, or `None` if something else comes next.
    fn text(&mut self) -> Option<&'a [u8]> {
        let ib = self.uint(1).ok()? as u8;
        if ib >> 5 != TEXT {
            return None;
        }
        let len = self.arg(ib & 0x1f).ok()?;
        self.take(len).ok()
    }

    /// Pass over one value and all those in it.
    fn skip_all(&mut self) -> Result<(), CoreError> {
        // How many values are still to come. Each takes up a byte or more.
        let mut left = 1_u64;
        while left > 0 {
            if left > self.buf.len() as u64 {
                return Err(CoreError::Cbor("unexpected end".into()));
            }
            left += self.skip()?;
            left -= 1;
        }
        Ok(())
    }

    /// Pass over one value, but not over those in it. Returns how many these are.
    fn skip(&mut self) -> Result<u64, CoreError> {
        let ib = self.uint(1)? as u8;
        let (major, info) = (ib >> 5, ib & 0x1f);
        let bytes = match (major, info) {
            (UINT | NEGINT, _) => {
                self.arg(info)?;
                0
            }
            (TEXT, _) => self.arg(info)?,
            (ARRAY, _) => return self.arg(info),
            (MAP, _) => return Ok(2 * self.arg(info)?),
            (7, 20..=23) => 0,
            (7, 26) => 4,
            (7, 27) => 8,
            _ => return Err(CoreError::Cbor(format!("unsupported initial byte {ib}"))),
        };
        self.take(bytes)?;
        Ok(0)
    }

    fn value(&mut self, depth: usize, room: &mut Room) -> Result<Value, CoreError> {
        if depth > MAX_DEPTH {
            return Err(CoreError::TooDeep);
        }
        room.value()?;
        let ib = self.uint(1)? as u8;
        let (major, info) = (ib >> 5, ib & 0x1f);
        match major {
            TEXT => {
                room.text()?;
                let len = self.arg(info)?;
                // Lossy like Node's `toString("utf8")`: corrupt text then fails the address
                // check instead of being reported as a different kind of damage.
                Ok(Value::Str(
                    String::from_utf8_lossy(self.take(len)?).into_owned(),
                ))
            }
            ARRAY => {
                // Never pre-allocate from `len`: it is unverified input.
                let len = self.arg(info)?;
                let mut out = Vec::new();
                for n in 0..len {
                    room.item(n)?;
                    out.push(self.value(depth + 1, room)?);
                }
                Ok(Value::Arr(out))
            }
            MAP => {
                let len = self.arg(info)?;
                let mut out = Map::new();
                for n in 0..len {
                    room.entry(n)?;
                    let Value::Str(k) = self.value(depth + 1, room)? else {
                        return Err(CoreError::Cbor("non-string map key".into()));
                    };
                    let v = self.value(depth + 1, room)?;
                    out.insert(k, v);
                }
                Ok(Value::Obj(out))
            }
            _ => self.scalar(major, info),
        }
    }
}

/// True if the first byte opens a CBOR map rather than legacy JSON text.
pub fn looks_like_cbor(buf: &[u8]) -> bool {
    matches!(buf.first(), Some(0xa0..=0xbf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_headers_are_the_shortest_possible() {
        for (n, want) in [
            (0.0, vec![0x00]),
            (23.0, vec![0x17]),
            (24.0, vec![0x18, 24]),
            (255.0, vec![0x18, 0xff]),
            (256.0, vec![0x19, 1, 0]),
            (65536.0, vec![0x1a, 0, 1, 0, 0]),
            (4294967296.0, vec![0x1b, 0, 0, 0, 1, 0, 0, 0, 0]),
            (-1.0, vec![0x20]),
            (-25.0, vec![0x38, 24]),
        ] {
            let bytes = encode_cbor(&Value::Num(n)).unwrap();
            assert_eq!(bytes, want, "{n}");
            assert_eq!(decode_cbor(&bytes).unwrap(), Value::Num(n));
        }
    }

    #[test]
    fn the_length_of_a_value_is_told_without_what_follows() {
        let json =
            r#"{"a":[1,-1,300,-70000,5000000000,1.5,"x",[],{}],"b":{"c":null,"d":true},"é":""}"#;
        let bytes = encode_cbor(&Value::from_json(json).unwrap()).unwrap();
        for tail in [&[][..], &[0xff], &bytes] {
            assert_eq!(cbor_len(&[&bytes, tail].concat()), Ok(bytes.len()));
        }
        assert_eq!(cbor_len(&[0xfa, 0, 0, 0, 0, 0]), Ok(5));
        for end in 0..bytes.len() {
            assert!(cbor_len(&bytes[..end]).is_err(), "{end}");
        }
    }

    #[test]
    fn a_text_in_a_map_is_found_without_decoding_the_rest() {
        let json = r#"{"a":[{"oid":"in"}],"n":1,"oid":"x_1","z":{}}"#;
        let bytes = encode_cbor(&Value::from_json(json).unwrap()).unwrap();
        assert_eq!(cbor_text(&bytes, "oid"), Some("x_1"));
        assert_eq!(
            cbor_text(&[&bytes[..], &[0xff]].concat(), "oid"),
            Some("x_1")
        );
        for key in ["n", "z", "in", ""] {
            assert_eq!(cbor_text(&bytes, key), None, "{key}");
        }
        for bad in [
            &[][..],
            &[0x63, b'o', b'i', b'd'],
            &[0xa1],
            &[0xa1, 1, 1],
            &bytes[..9],
        ] {
            assert_eq!(cbor_text(bad, "oid"), None, "{bad:?}");
        }
    }

    #[test]
    fn a_map_is_taken_apart_without_decoding_the_values() {
        let deep = [&[0x81; 1000][..], &[1]].concat();
        let bytes = [&[0xa2, 0x61, b'a'][..], &deep, &[0x61, b'b', 0xf5]].concat();
        assert_eq!(decode_cbor(&bytes), Err(CoreError::TooDeep));
        let fields = |buf| {
            let mut fields = Vec::new();
            let each = |k, v| {
                fields.push((k, v));
                Some(())
            };
            cbor_each_field(buf, each).map(|()| fields)
        };
        let expected = vec![("a", &deep[..]), ("b", &[0xf5][..])];
        assert_eq!(fields(&bytes[..]), Some(expected));
        assert_eq!(cbor_each_field(&bytes, |_, _| None), None);
        assert_eq!(fields(&[0xa0]), Some(Vec::new()));
        assert_eq!(
            cbor_each_field(&[&bytes[..], &[0]].concat(), |_, _| Some(())),
            None
        );
        for end in 0..bytes.len() {
            assert_eq!(fields(&bytes[..end]), None, "{end}");
        }
        for bad in [&[0x81, 1][..], &[0xa1, 1, 1], &[0xa1, 0x61, 0xff, 1]] {
            assert_eq!(fields(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hostile_input_is_an_error_not_a_crash() {
        for bad in [
            &[][..],
            &[0xa1],                                                 // map cut short
            &[0x00, 0x00],                                           // trailing bytes
            &[0x9b, 0, 0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],    // 2^53-1 items, none present
            &[0x7b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], // huge text
            &[0xa1, 0x01, 0x01],                                     // integer key
            &[0x40],                                                 // byte string
            &[0x9f, 0xff],                                           // indefinite length
        ] {
            assert!(decode_cbor(bad).is_err(), "{bad:?}");
            assert!(cbor_len(bad).map_or(true, |n| n < bad.len() || bad[1] == 1));
        }
        assert!(decode_cbor(&vec![0x81; 1_000_000]).is_err(), "deep nesting");
    }
}
