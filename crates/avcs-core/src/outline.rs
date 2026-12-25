//! Checking the address of a stored object, however deeply it nests, without decoding it.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::canonical::{write_number, write_string};
use crate::cbor::{Reader, Token};
use crate::{looks_like_cbor, sha256_hex};

/// What can be told about a stored object without a [`Value`](crate::Value) of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    /// The address that the content has.
    pub oid: String,
    /// The fields of the object that are texts.
    pub texts: BTreeMap<String, String>,
    /// The texts in those of its fields that are maps, by the name of the field and the key in it:
    /// only those that were [asked for](Wanted::inner).
    pub inner: BTreeMap<(String, String), String>,
    /// Which of the [oids asked for](Wanted::oids) are in its lists.
    pub named: BTreeSet<String>,
}

/// What to look for in an object besides its texts. An object can have lists of any length, so what
/// is in them is not returned, only which of these oids are.
#[derive(Debug, Clone, Copy)]
pub struct Wanted<'a> {
    /// Fields that are maps, each with a key of a text in it.
    pub inner: &'a [(&'a str, &'a str)],
    /// Fields that are lists of oids.
    pub lists: &'a [&'a str],
    /// The oids to look for in these lists.
    pub oids: &'a HashSet<String>,
}

impl Outline {
    /// Read `raw`, a stored object of type `kind`: CBOR, or the JSON that older stores hold. `None`
    /// if it is not a whole object, or has a key twice.
    ///
    /// The oid is the one that [`compute_oid`](crate::compute_oid) gives. This does not recurse, so
    /// it has no limit on how deeply the object nests. It uses about as much memory as `raw`, and
    /// more for a map with many keys.
    pub fn of(kind: &str, raw: &[u8]) -> Option<Self> {
        let wanted = Wanted {
            inner: &[],
            lists: &[],
            oids: &HashSet::new(),
        };
        Self::with(kind, raw, &wanted)
    }

    /// [`of`](Self::of), and what is `wanted` of the rest.
    pub fn with(kind: &str, raw: &[u8], wanted: &Wanted) -> Option<Self> {
        let mut writer = Writer {
            out: String::new(),
            open: Vec::new(),
            texts: BTreeMap::new(),
            wanted,
            inner: BTreeMap::new(),
            named: BTreeSet::new(),
            whole: None,
        };
        match looks_like_cbor(raw) {
            true => {
                let mut reader = Reader::new(raw);
                while !reader.is_empty() {
                    writer.token(reader.token().ok()?)?;
                }
            }
            false => read_json(std::str::from_utf8(raw).ok()?, &mut writer)?,
        }
        let content = writer.whole.filter(|_| writer.open.is_empty())?;
        let digest = sha256_hex(format!("{kind} {content}"));
        Some(Self {
            oid: format!("{kind}_{}", &digest[..32]),
            texts: writer.texts,
            inner: writer.inner,
            named: writer.named,
        })
    }
}

/// Give `writer` what is in `json`. Its punctuation is not checked: the address tells whether this
/// is the content.
fn read_json(json: &str, writer: &mut Writer) -> Option<()> {
    let mut rest = json;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n', ',', ':']);
        let Some(first) = rest.bytes().next() else {
            return Some(());
        };
        let len = match first {
            b'"' => {
                let mut escaped = false;
                let end = rest.bytes().skip(1).position(|b| {
                    let ends = b == b'"' && !escaped;
                    escaped = b == b'\\' && !escaped;
                    ends
                })?;
                end + 2
            }
            b'{' | b'}' | b'[' | b']' => 1,
            _ => rest
                .find([' ', '\t', '\r', '\n', ',', ':', '{', '}', '[', ']', '"'])
                .unwrap_or(rest.len()),
        };
        let (token, after) = rest.split_at(len);
        match token {
            "{" => writer.token(Token::Map(None)),
            "[" => writer.token(Token::Array(None)),
            "}" => writer.end(true),
            "]" => writer.end(false),
            "null" => writer.token(Token::Null),
            "true" => writer.token(Token::Bool(true)),
            "false" => writer.token(Token::Bool(false)),
            _ if first == b'"' => {
                let text: String = serde_json::from_str(token).ok()?;
                writer.token(Token::Text(&text))
            }
            _ => writer.token(Token::Num(serde_json::from_str(token).ok()?)),
        }?;
        rest = after;
    }
}

/// An array or a map that is not complete yet.
struct Open {
    is_map: bool,
    /// How many values are still to come, if that is known.
    left: Option<u64>,
    /// Where in the output its content starts.
    start: usize,
    /// Of a map, the keys so far and where in the output each entry starts.
    entries: Vec<(String, usize)>,
    /// Whether a value comes next, and not a key or the end. Always so in an array.
    value_next: bool,
}

/// Writes canonical JSON from the parts of a value, in the order they are stored in.
struct Writer<'w> {
    out: String,
    open: Vec<Open>,
    texts: BTreeMap<String, String>,
    wanted: &'w Wanted<'w>,
    inner: BTreeMap<(String, String), String>,
    named: BTreeSet<String>,
    /// The content of the object, without what its address does not cover.
    whole: Option<String>,
}

impl Writer<'_> {
    fn token(&mut self, token: Token) -> Option<()> {
        if self.whole.is_some() {
            return None; // something follows the object
        }
        if let (Token::Text(text), [_, within]) = (&token, &self.open[..])
            && within.value_next
        {
            self.look_at(text);
        }
        let depth = self.open.len();
        match (self.open.last_mut(), &token) {
            (None, Token::Map(_)) => {}
            (None, _) => return None,
            (Some(map), Token::Text(key)) if !map.value_next => {
                if !map.entries.is_empty() {
                    self.out.push(',');
                }
                map.entries.push(((*key).to_owned(), self.out.len()));
                map.value_next = true;
                write_string(&mut self.out, key);
                self.out.push(':');
                return Some(());
            }
            (Some(open), _) if !open.value_next => return None,
            (Some(map), Token::Text(text)) if depth == 1 => {
                let (key, _) = map.entries.last()?;
                self.texts.insert(key.clone(), (*text).to_owned());
            }
            (Some(map), _) if map.is_map => {}
            (Some(array), _) => {
                if self.out.len() > array.start {
                    self.out.push(',');
                }
            }
        }
        match token {
            Token::Null => self.out.push_str("null"),
            Token::Bool(true) => self.out.push_str("true"),
            Token::Bool(false) => self.out.push_str("false"),
            Token::Num(n) => write_number(&mut self.out, n).ok()?,
            Token::Text(text) => write_string(&mut self.out, text),
            Token::Array(left) | Token::Map(left) => {
                let is_map = matches!(token, Token::Map(_));
                self.out.push(if is_map { '{' } else { '[' });
                self.open.push(Open {
                    is_map,
                    left,
                    start: self.out.len(),
                    entries: Vec::new(),
                    value_next: !is_map,
                });
                return match left {
                    Some(0) => self.end(is_map),
                    _ => Some(()),
                };
            }
        }
        self.value_done()
    }

    /// Keep `text`, a value in a field of the object, if it is wanted.
    fn look_at(&mut self, text: &str) {
        let [object, within] = &self.open[..] else {
            return;
        };
        let Some((field, _)) = object.entries.last() else {
            return;
        };
        if !within.is_map {
            if self.wanted.lists.contains(&&**field) && self.wanted.oids.contains(text) {
                self.named.insert(text.to_owned());
            }
        } else if let Some((key, _)) = within.entries.last()
            && self.wanted.inner.contains(&(field, key))
        {
            let place = (field.clone(), key.clone());
            self.inner.insert(place, text.to_owned());
        }
    }

    /// A value is complete, and with it perhaps what it is in.
    fn value_done(&mut self) -> Option<()> {
        while let Some(open) = self.open.last_mut() {
            open.value_next = !open.is_map;
            if let Some(left) = &mut open.left {
                *left -= 1;
            }
            if open.left != Some(0) {
                break;
            }
            self.close()?;
        }
        Some(())
    }

    /// The end of a map or an array.
    fn end(&mut self, is_map: bool) -> Option<()> {
        let open = self.open.last()?;
        if open.is_map != is_map || open.value_next == is_map {
            return None;
        }
        self.close()?;
        self.value_done()
    }

    /// Complete the innermost map or array, with the entries of a map in order.
    fn close(&mut self) -> Option<()> {
        let open = self.open.pop()?;
        let outermost = self.open.is_empty();
        let in_order = open.entries.is_sorted_by(|(a, _), (b, _)| a < b);
        if open.is_map && (outermost || !in_order) {
            let content = self.out.split_off(open.start);
            let ends = open.entries.iter().skip(1).map(|(_, at)| at - 1);
            let ends = ends.chain([open.start + content.len()]);
            let mut entries: Vec<(&str, &str)> = open
                .entries
                .iter()
                .zip(ends)
                .map(|((key, at), end)| (&key[..], &content[at - open.start..end - open.start]))
                .collect();
            entries.sort_unstable();
            if entries.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return None;
            }
            let covered = |key: &str| !outermost || !matches!(key, "oid" | "sig");
            let entries = entries.into_iter().filter(|(key, _)| covered(key));
            for (n, (_, entry)) in entries.enumerate() {
                if n > 0 {
                    self.out.push(',');
                }
                self.out.push_str(entry);
            }
        }
        self.out.push(if open.is_map { '}' } else { ']' });
        if outermost {
            self.whole = Some(std::mem::take(&mut self.out));
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Value, compute_oid, encode_cbor};

    fn check(value: &Value) {
        let map = value.as_obj().unwrap();
        let expected = Outline {
            oid: compute_oid("note", map).unwrap(),
            texts: map
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect(),
            inner: BTreeMap::new(),
            named: BTreeSet::new(),
        };
        let forms = [
            encode_cbor(value).unwrap(),
            serde_json::to_vec(value).unwrap(),
            serde_json::to_vec_pretty(value).unwrap(),
        ];
        for raw in forms {
            assert_eq!(Outline::of("note", &raw).as_ref(), Some(&expected));
            for end in 0..raw.len() {
                assert_eq!(Outline::of("note", &raw[..end]), None, "{end}");
            }
            // Nothing may follow.
            for more in [&b"\x00"[..], b"1", b"{}", b"}"] {
                assert_eq!(Outline::of("note", &[&raw, more].concat()), None);
            }
        }
    }

    #[test]
    fn the_address_is_the_one_that_decoding_gives() {
        for json in [
            "{}",
            r#"{"oid":"x","sig":{"sig":"s"}}"#,
            r#"{"a":1,"oid":"note_1","b":"t","sig":{"sig":"s","x":[1]},"z":{"oid":"in","sig":"in"}}"#,
            r#"{"a":[],"b":{},"c":[[],[{}],{"d":[]}],"e":[1,"x",null,true,false,{"f":[2,3]}]}"#,
            r#"{"n":[0,-1,23,24,300,-70000,5000000000,9007199254740991,1.5,1e21,1e-7,-0.0]}"#,
            r#"{"s":"\"\\\/\b\f\n\r\t\u0001\u001f é 배포 🚀 {[,:]}","\"k\\":"\\","é":"\\\""}"#,
            r#"{"b":{"b":2,"a":1,"c":{"z":[1],"y":2}},"a":[{"d":1,"c":2}]}"#,
        ] {
            check(&Value::from_json(json).unwrap());
        }
    }

    #[test]
    fn the_order_of_keys_and_the_space_between_them_do_not_matter() {
        let want = Value::from_json(r#"{"a":{"b":[1,2],"c":"x"},"d":"y"}"#).unwrap();
        let want = compute_oid("note", want.as_obj().unwrap()).unwrap();
        let json = " { \"d\" : \"y\" ,\r\n\t\"oid\":\"o\", \"a\":{\"c\":\"x\",\"b\":[ 1 , 2 ]} } ";
        assert_eq!(Outline::of("note", json.as_bytes()).unwrap().oid, want);
        // Not the order this implementation writes.
        let cbor = b"\xa2\x61d\x61y\x61a\xa2\x61c\x61x\x61b\x82\x01\x02";
        assert_eq!(Outline::of("note", cbor).unwrap().oid, want);
    }

    #[test]
    fn what_is_not_one_object_has_no_address() {
        for bad in [
            &b""[..],
            b"[]",
            b"1",
            b"{1:1}",
            br#"{"a"}"#,
            br#"{"a":}"#,
            br#"{"a":1]"#,
            br#"{"a":[1}}"#,
            br#"{"a":nul}"#,
            br#"{"a":1,"a":1}"#,
            br#"{"a":{"b":1,"b":2}}"#,
            b"{\"a\":\"\xff\"}",
            b"\x81\xa0",
            b"\xa1\x01\x01",
            b"\xa1\xa0\x01",
            b"\xa2\x61a\x01\x61a\x01",
            b"\xa1\x61\xff\x01",
            b"\xbb\x00\x1f\xff\xff\xff\xff\xff\xff",
            b"\xa1\x61a\x9b\x00\x1f\xff\xff\xff\xff\xff\xff",
        ] {
            assert_eq!(Outline::of("note", bad), None, "{bad:?}");
        }
    }

    #[test]
    fn what_is_wanted_is_found_where_it_belongs() {
        let mut list: Vec<String> = (0..1000).map(|i| format!("o{i}")).collect();
        list.push("last".into());
        let value = serde_json::json!({
            "by": { "id": "me", "kind": "k", "more": { "id": "deeper" }, "n": 1 },
            "other": { "id": "not wanted" },
            "id": "a text of the object",
            "ops": [["nested"], { "id": "in a map" }, "last"],
            "list": list,
            "also": ["elsewhere"],
        });
        let value = Value::from(value);
        let oids = [
            "o7",
            "last",
            "nested",
            "in a map",
            "elsewhere",
            "by",
            "gone",
        ];
        let oids = oids.map(str::to_owned).into_iter().collect();
        let wanted = |lists: &[&str]| {
            let wanted = Wanted {
                inner: &[("by", "id"), ("by", "n"), ("list", "id"), ("id", "id")],
                lists,
                oids: &oids,
            };
            let forms = [
                encode_cbor(&value).unwrap(),
                serde_json::to_vec(&value).unwrap(),
            ];
            let [a, b] = forms.map(|raw| Outline::with("note", &raw, &wanted).unwrap());
            assert_eq!(a, b);
            assert_eq!(a.oid, compute_oid("note", value.as_obj().unwrap()).unwrap());
            let inner: Vec<_> = a.inner.into_iter().collect();
            assert_eq!(inner, [(("by".into(), "id".into()), "me".to_owned())]);
            a.named.into_iter().collect::<Vec<_>>()
        };
        assert_eq!(wanted(&["list"]), ["last", "o7"]);
        assert_eq!(wanted(&["ops", "by"]), ["last"]);
        assert_eq!(wanted(&["list", "also"]), ["elsewhere", "last", "o7"]);
        assert!(wanted(&[]).is_empty());
    }

    #[test]
    fn there_is_no_limit_on_the_depth() {
        const LEVELS: usize = 300_000;
        let nested = format!("{}1{}", "[".repeat(LEVELS), "]".repeat(LEVELS));
        let content = format!(r#"{{"a":"t","z":{nested}}}"#);
        let digest = sha256_hex(format!("note {content}"));
        let cbor = [&b"\xa2\x61a\x61t\x61z"[..], &vec![0x81; LEVELS], &[1]].concat();
        for raw in [cbor, content.into_bytes()] {
            let outline = Outline::of("note", &raw).unwrap();
            assert_eq!(outline.oid, format!("note_{}", &digest[..32]));
            assert_eq!(outline.texts["a"], "t");
        }
    }
}
