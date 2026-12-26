//! The JSON-compatible value space AVCS objects live in.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{DeserializeOwned, DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::CoreError;
use crate::weight::Room;

/// Largest integer every implementation represents exactly: 2^53 - 1.
pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// An object map. Rust orders `String` keys by UTF-8 bytes, which is code-point order — the
/// order both the canonical JSON and the canonical CBOR forms require.
pub type Map = BTreeMap<String, Value>;

/// A JSON-compatible value.
///
/// Numbers are `f64` on purpose. The reference implementation has only doubles, so `1.0` and
/// `1` are one value there; a separate integer variant would let them hash differently here.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    /// `null`
    #[default]
    Null,
    /// `true` / `false`
    Bool(bool),
    /// Any number.
    Num(f64),
    /// Text.
    Str(String),
    /// An ordered list.
    Arr(Vec<Value>),
    /// A string-keyed object.
    Obj(Map),
}

impl Value {
    /// Parse JSON text. A duplicated key keeps its last value, as `JSON.parse` does.
    /// What weighs more than [`MAX_WEIGHT`](crate::MAX_WEIGHT) is an error.
    pub fn from_json(text: &str) -> Result<Value, CoreError> {
        let room = RefCell::new(Ok(Room::full()));
        let mut from = serde_json::Deserializer::from_str(text);
        let read = Weighed(&room).deserialize(&mut from);
        let read = read.and_then(|value| from.end().map(|()| value));
        room.into_inner()?;
        read.map_err(|e| match e.to_string() {
            // It has no other way to tell.
            e if e.starts_with("recursion limit exceeded") => CoreError::TooDeep,
            e => CoreError::Json(e),
        })
    }

    /// Convert any serializable type.
    pub fn from_serialize<T: Serialize>(v: &T) -> Result<Value, CoreError> {
        let json = serde_json::to_value(v).map_err(|e| CoreError::Json(e.to_string()))?;
        Ok(json.into())
    }

    /// Read this value as a typed structure.
    pub fn to_typed<T: DeserializeOwned>(&self) -> Result<T, CoreError> {
        serde_json::from_value(self.into()).map_err(|e| CoreError::Json(e.to_string()))
    }

    /// The object map, if this is an object.
    pub fn as_obj(&self) -> Option<&Map> {
        match self {
            Value::Obj(m) => Some(m),
            _ => None,
        }
    }

    /// The text, if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The number as an integer, if it is one inside the safe range.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Num(n) if is_safe_integer(*n) => Some(*n as i64),
            _ => None,
        }
    }

    /// The boolean, if this is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Field `key` of an object; `None` for a missing key or a non-object.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_obj()?.get(key)
    }

    /// Text field `key` of an object.
    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }
}

/// Whether `n` is an integer within ±(2^53 - 1).
pub(crate) fn is_safe_integer(n: f64) -> bool {
    n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER
}

impl From<serde_json::Value> for Value {
    fn from(v: serde_json::Value) -> Self {
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(b),
            // Always present without serde_json's `arbitrary_precision`; NaN would be refused
            // downstream rather than hashed.
            serde_json::Value::Number(n) => Value::Num(n.as_f64().unwrap_or(f64::NAN)),
            serde_json::Value::String(s) => Value::Str(s),
            serde_json::Value::Array(a) => {
                let mut items: Vec<Value> = a.into_iter().map(Into::into).collect();
                // It takes over the memory of `a`, which may have room for twice as many.
                items.shrink_to_fit();
                Value::Arr(items)
            }
            serde_json::Value::Object(o) => {
                Value::Obj(o.into_iter().map(|(k, v)| (k, v.into())).collect())
            }
        }
    }
}

impl From<&Value> for serde_json::Value {
    fn from(v: &Value) -> Self {
        match v {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => (*b).into(),
            Value::Num(n) if is_safe_integer(*n) => (*n as i64).into(),
            Value::Num(n) => (*n).into(),
            Value::Str(s) => s.as_str().into(),
            Value::Arr(a) => a.iter().map(serde_json::Value::from).collect(),
            Value::Obj(o) => {
                serde_json::Value::Object(o.iter().map(|(k, v)| (k.clone(), v.into())).collect())
            }
        }
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        serde_json::Value::from(self).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(d).map(Into::into)
    }
}

/// Reads a value for as long as there is room for it.
#[derive(Clone, Copy)]
struct Weighed<'r>(&'r RefCell<Result<Room, CoreError>>);

impl Weighed<'_> {
    fn take<E: Error>(
        self,
        weight: impl FnOnce(&mut Room) -> Result<(), CoreError>,
    ) -> Result<(), E> {
        let mut room = self.0.borrow_mut();
        let taken = room.as_mut().map_err(|e| e.clone()).and_then(weight);
        taken.map_err(|e| {
            let error = E::custom(&e);
            *room = Err(e);
            error
        })
    }
}

impl<'de> DeserializeSeed<'de> for Weighed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, from: D) -> Result<Value, D::Error> {
        self.take(Room::value)?;
        from.deserialize_any(self)
    }
}

/// Reads the item of a list that has this number.
struct Item<'r>(Weighed<'r>, u64);

impl<'de> DeserializeSeed<'de> for Item<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, from: D) -> Result<Value, D::Error> {
        let Self(weighed, n) = self;
        weighed.take(|room| room.item(n))?;
        weighed.deserialize(from)
    }
}

impl<'de> Visitor<'de> for Weighed<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: Error>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }

    fn visit_i64<E: Error>(self, n: i64) -> Result<Value, E> {
        Ok(Value::Num(n as f64))
    }

    fn visit_u64<E: Error>(self, n: u64) -> Result<Value, E> {
        Ok(Value::Num(n as f64))
    }

    fn visit_f64<E: Error>(self, n: f64) -> Result<Value, E> {
        Ok(Value::Num(n))
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<Value, E> {
        self.take(Room::text)?;
        Ok(Value::Str(text.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = list.next_element_seed(Item(self, out.len() as u64))? {
            out.push(v);
        }
        Ok(Value::Arr(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        for n in 0.. {
            // The key weighs as much as the same text elsewhere.
            let Some(key) = map.next_key::<String>()? else {
                break;
            };
            self.take(|room| {
                room.entry(n)?;
                room.value()?;
                room.text()
            })?;
            out.insert(key, map.next_value_seed(self)?);
        }
        Ok(Value::Obj(out))
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(s.to_owned())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Str(s)
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}
