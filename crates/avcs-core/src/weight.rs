//! How much memory a [`Value`] takes, by an estimate that can be made while it is decoded.

use crate::{CoreError, Value};

/// The most that a stored object may weigh, in bytes; see [`Value::weight`].
///
/// The length of a record does not tell how much memory it takes. Decoding stops at this limit, and the store takes nothing
/// that is over it, so what is stored can be read. Whoever takes objects from others has to
/// refuse at a lower limit by the same estimate, or pass on the error that storing them gives.
/// The largest AVCS objects weigh a small part of this.
pub const MAX_WEIGHT: usize = 40 << 20;

/// One value, wherever it is.
const VALUE: usize = 32;
/// The text of a string lies elsewhere.
const TEXT: usize = 16;
/// A list that has anything in it has room for at least so many values.
pub const MIN_ITEMS: usize = 4;
/// A node of a map. It has room for eleven entries, and about half of that is used.
const NODE: usize = 640;
const ENTRIES: usize = 6;

/// What decoding may still use up.
pub(crate) struct Room(usize);

impl Room {
    pub fn full() -> Self {
        Self(MAX_WEIGHT)
    }

    fn take(&mut self, weight: usize) -> Result<(), CoreError> {
        self.0 = self.0.checked_sub(weight).ok_or(CoreError::TooLarge)?;
        Ok(())
    }

    /// Any value, without what is in it.
    pub fn value(&mut self) -> Result<(), CoreError> {
        self.take(VALUE)
    }

    /// What a text takes in addition.
    pub fn text(&mut self) -> Result<(), CoreError> {
        self.take(TEXT)
    }

    /// What a list takes in addition for its item number `n`, which comes next and is itself a
    /// [value](Self::value).
    pub fn item(&mut self, n: u64) -> Result<(), CoreError> {
        match n {
            0 => self.take((MIN_ITEMS - 1) * VALUE)?,
            // The first one made room for it.
            n if n < MIN_ITEMS as u64 => self.0 += VALUE,
            _ => {}
        }
        Ok(())
    }

    /// What a map takes in addition for its entry number `n`, without key and value.
    pub fn entry(&mut self, n: u64) -> Result<(), CoreError> {
        match n % ENTRIES as u64 {
            0 => self.take(NODE),
            _ => Ok(()),
        }
    }
}

/// What a map weighs more with its entry number `n`, counted from 0, than without, not counting
/// the value.
pub fn of_entry(n: usize) -> usize {
    let node = if n.is_multiple_of(ENTRIES) { NODE } else { 0 };
    node + VALUE + TEXT
}

impl Value {
    /// About how many bytes this takes in memory, not counting the characters of texts: these are
    /// as long when they are encoded.
    pub fn weight(&self) -> usize {
        VALUE
            + match self {
                Value::Null | Value::Bool(_) | Value::Num(_) => 0,
                Value::Str(_) => TEXT,
                Value::Arr(items) => {
                    let spare = match items.len() {
                        0 => 0,
                        n => MIN_ITEMS.saturating_sub(n),
                    };
                    spare * VALUE + items.iter().map(Value::weight).sum::<usize>()
                }
                Value::Obj(map) => {
                    let entries = map.values().map(|v| VALUE + TEXT + v.weight());
                    map.len().div_ceil(ENTRIES) * NODE + entries.sum::<usize>()
                }
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Map;
    use crate::{decode_cbor, encode_cbor};

    #[test]
    fn both_forms_are_decoded_up_to_the_same_weight() {
        let texts = |n: usize| Value::Arr(vec![Value::Str("a longer text".into()); n]);
        let maps =
            |n: usize| Value::Arr(vec![Value::Obj([(String::new(), Value::Null)].into()); n]);
        let wide = |n: usize| {
            let entries = (0..n).map(|i| (format!("{i:07}"), Value::Bool(true)));
            Value::Obj(entries.collect())
        };
        let lists = |n: usize, len: usize| Value::Arr(vec![Value::Arr(vec![Value::Null; len]); n]);
        // In each case the number of items with which the limit is reached or nearly so.
        let cases: [(&dyn Fn(usize) -> Value, usize); 9] = [
            (
                &|n| Value::Arr(vec![Value::Num(1.0); n]),
                MAX_WEIGHT / 32 - 1,
            ),
            (&texts, (MAX_WEIGHT - 32) / 48),
            (&maps, (MAX_WEIGHT - 32) / 752),
            (&wide, (MAX_WEIGHT - 32) / 1120 * 6),
            (&|n| lists(n, 0), (MAX_WEIGHT - 32) / 32),
            (&|n| lists(n, 1), (MAX_WEIGHT - 32) / 160),
            (&|n| lists(n, 3), (MAX_WEIGHT - 32) / 160),
            (&|n| lists(n, 4), (MAX_WEIGHT - 32) / 160),
            (&|n| lists(n, 5), (MAX_WEIGHT - 32) / 192),
        ];
        for (make, most) in cases {
            let good = make(most);
            assert!(good.weight() <= MAX_WEIGHT);
            assert_eq!(
                decode_cbor(&encode_cbor(&good).unwrap()).as_ref(),
                Ok(&good)
            );
            let json = serde_json::to_string(&good).unwrap();
            assert_eq!(Value::from_json(&json).as_ref(), Ok(&good));
            let over = make(most + 6);
            assert!(over.weight() > MAX_WEIGHT);
            let read = decode_cbor(&encode_cbor(&over).unwrap());
            assert_eq!(read, Err(CoreError::TooLarge));
            let json = serde_json::to_string(&over).unwrap();
            assert_eq!(Value::from_json(&json), Err(CoreError::TooLarge));
        }
    }

    #[test]
    fn a_list_weighs_no_less_than_what_it_has_room_for_at_first() {
        let mut nested = Value::Null;
        for levels in 1..100 {
            nested = Value::Arr(vec![nested]);
            assert_eq!(nested.weight(), VALUE + levels * MIN_ITEMS * VALUE);
        }
        let mut list = Vec::new();
        for n in 0..10 {
            let room = if n == 0 { 0 } else { MIN_ITEMS.max(n) };
            assert_eq!(Value::Arr(list.clone()).weight(), (1 + room) * VALUE);
            list.push(Value::Null);
            assert!(list.capacity() >= MIN_ITEMS);
        }
        let mut map = Map::new();
        for n in 0..20 {
            let before = Value::Obj(map.clone()).weight();
            map.insert(format!("{n}"), nested.clone());
            let more = Value::Obj(map.clone()).weight() - before;
            assert_eq!(more, of_entry(n) + nested.weight());
        }
    }

    #[test]
    fn a_long_text_weighs_little() {
        let long = Value::Str("x".repeat(MAX_WEIGHT + 1));
        assert_eq!(long.weight(), 48);
        assert_eq!(
            decode_cbor(&encode_cbor(&long).unwrap()).as_ref(),
            Ok(&long)
        );
        let json = serde_json::to_string(&long).unwrap();
        assert_eq!(Value::from_json(&json), Ok(long));
    }
}
