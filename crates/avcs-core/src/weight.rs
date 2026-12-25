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

    /// What a map takes in addition for its entry number `n`, without key and value.
    pub fn entry(&mut self, n: u64) -> Result<(), CoreError> {
        match n % ENTRIES as u64 {
            0 => self.take(NODE),
            _ => Ok(()),
        }
    }
}

impl Value {
    /// About how many bytes this takes in memory, not counting the characters of texts: these are
    /// as long when they are encoded.
    pub fn weight(&self) -> usize {
        VALUE
            + match self {
                Value::Null | Value::Bool(_) | Value::Num(_) => 0,
                Value::Str(_) => TEXT,
                Value::Arr(items) => items.iter().map(Value::weight).sum(),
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
        // In each case the number of items with which the limit is reached or nearly so.
        let cases: [(&dyn Fn(usize) -> Value, usize); 4] = [
            (
                &|n| Value::Arr(vec![Value::Num(1.0); n]),
                MAX_WEIGHT / 32 - 1,
            ),
            (&texts, (MAX_WEIGHT - 32) / 48),
            (&maps, (MAX_WEIGHT - 32) / 752),
            (&wide, (MAX_WEIGHT - 32) / 1120 * 6),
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
