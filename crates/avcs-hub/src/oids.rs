//! Oids in what a hub sends.

use std::fmt;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Whether `oid` is one: a type, `_`, and 32 lowercase hex digits.
pub fn is_oid(oid: &str) -> bool {
    oid.rsplit_once('_').is_some_and(|(kind, hex)| {
        let is_word = |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
        (1..=64).contains(&kind.len())
            && kind.bytes().all(is_word)
            && hex.len() == 32
            && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The type of the object `oid`.
pub fn type_of(oid: &str) -> &str {
    oid.rsplit_once('_').map_or("", |(kind, _)| kind)
}

/// The oids in a list. Whatever else is in it is left out while it is read, so that it takes no
/// memory.
#[derive(Debug, Default)]
pub struct Oids(pub Vec<String>);

impl<'de> Deserialize<'de> for Oids {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Oids;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of oids")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Oids, A::Error> {
                let mut oids = Vec::new();
                while let Some(item) = seq.next_element::<Item>()? {
                    oids.extend(item.0);
                }
                Ok(Oids(oids))
            }
        }
        d.deserialize_seq(List)
    }
}

/// An oid, or something else.
struct Item(Option<String>);

impl<'de> Deserialize<'de> for Item {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> Visitor<'de> for Any {
            type Value = Item;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("anything")
            }
            fn visit_str<E>(self, text: &str) -> Result<Item, E> {
                Ok(Item(is_oid(text).then(|| text.to_owned())))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Item, E> {
                Ok(Item(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Item, E> {
                Ok(Item(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Item, E> {
                Ok(Item(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Item, E> {
                Ok(Item(None))
            }
            fn visit_unit<E>(self) -> Result<Item, E> {
                Ok(Item(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Item, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Item(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Item, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Item(None))
            }
        }
        d.deserialize_any(Any)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_oids_are_taken_from_a_list() {
        let oid = "blob_0123456789abcdef0123456789abcdef";
        let list = format!(r#"["{oid}", 1, null, {{"a":[]}}, "x", "../{oid}", "{oid}\n"]"#);
        let read: Oids = serde_json::from_str(&list).unwrap();
        assert_eq!(read.0, [oid]);
        assert_eq!(type_of(oid), "blob");
        assert!(serde_json::from_str::<Oids>("{}").is_err());
    }
}
