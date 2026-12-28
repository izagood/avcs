//! Records that count only if they are right and signed by the key that they name.
//!
//! An oid does not tell: it is that of the content without the signature, so anybody can make a
//! copy with another one. Such a copy is not stored, and one that is there already is as good as
//! none. Earlier versions stored records of these kinds without a look.

use std::collections::{HashMap, HashSet, VecDeque};

use avcs_core::{Value, sha256};
use avcs_objects::record::{RecordError, known_kinds};
use avcs_objects::verify::verify_record;

use crate::fsio::read_opt;
use crate::oid::type_of;
use crate::store::{Prepared, decode_object};
use crate::{ObjectStore, StoreError};

/// Whether `kind` is one of the kinds of records that are checked.
pub(crate) fn is_checked(kind: &str) -> bool {
    known_kinds().any(|known| known == kind)
}

/// Whether `oid` is that of such a record.
pub(crate) fn is_record(oid: &str) -> bool {
    type_of(oid).is_some_and(is_checked)
}

/// Whether other records are checked with one of this kind.
pub(crate) fn has_keys(kind: &str) -> bool {
    matches!(kind, "server_key" | "owner_list" | "owner_request")
}

/// The copies that were found to be right, by the hash of all of it.
pub(crate) type Believed = HashSet<[u8; 32]>;
/// How many of them are kept in mind.
const MOST: usize = 100_000;

/// A record that is being checked, with the copies of it that were not looked at yet.
struct Open {
    oid: String,
    copies: VecDeque<Value>,
    /// What is wrong with the last one that was.
    reason: String,
}

/// The records in one call that others in it may need, by oid.
type Batch<'b> = HashMap<&'b str, Vec<&'b Value>>;

fn hash_of(copy: &Value) -> Result<[u8; 32], StoreError> {
    Ok(sha256(&avcs_core::encode_cbor(copy)?))
}

impl ObjectStore {
    fn is_believed(&self, hash: &[u8; 32]) -> bool {
        let believed = self.believed.lock();
        believed.is_ok_and(|believed| believed.contains(hash))
    }

    fn believe(&self, hash: [u8; 32]) {
        if let Ok(mut believed) = self.believed.lock() {
            if believed.len() >= MOST {
                believed.clear();
            }
            believed.insert(hash);
        }
    }

    /// Every copy of the record `oid` that is stored, wherever it is, the one that is read first
    /// at the front. Those that cannot be read are left out.
    fn copies_of(&self, oid: &str) -> Result<VecDeque<Value>, StoreError> {
        let mut raws = Vec::new();
        raws.extend(read_opt(&self.path_for(oid)?)?);
        raws.extend(self.packed_bytes(oid)?.into_iter().rev());
        // Again, as it may have changed places with another one, or gone into a pack.
        raws.extend(read_opt(&self.path_for(oid)?)?);
        if let Some(former) = self.former_path_for(oid) {
            raws.extend(read_opt(&former)?);
        }
        let decoded = raws.iter().filter_map(|raw| decode_object(raw, oid).ok());
        Ok(decoded.collect())
    }

    /// The first of `copies` of the record `oid` that is right, or what is wrong with the last.
    ///
    /// A record can need the key in another one, and that one the key in a third. How far that
    /// goes is for whoever made them to say, so this does not call itself.
    fn first_right(
        &self,
        oid: &str,
        copies: VecDeque<Value>,
        batch: &Batch,
    ) -> Result<Result<Value, String>, StoreError> {
        let open = |oid: &str, copies| Open {
            oid: oid.to_owned(),
            copies,
            reason: "no copy of it can be read".to_owned(),
        };
        // Those with keys that were settled, with none if there is no right copy.
        let mut settled: HashMap<String, Option<Value>> = HashMap::new();
        let mut waiting = HashSet::from([oid.to_owned()]);
        let mut stack = vec![open(oid, copies)];
        while let Some(top) = stack.last_mut() {
            let found = match top.copies.front() {
                None => None,
                Some(copy) => {
                    let hash = hash_of(copy)?;
                    let find = |oid: &str| settled.get(oid).cloned().flatten();
                    let verdict = match self.is_believed(&hash) {
                        true => Ok(()),
                        false => verify_record(copy, &find),
                    };
                    match verdict {
                        Ok(()) => self.believe(hash),
                        // It is kept for the version that knows what it needs.
                        Err(RecordError::Newer(_)) => {}
                        Err(RecordError::Missing(key))
                            if !settled.contains_key(&key) && waiting.insert(key.clone()) =>
                        {
                            let given = batch.get(key.as_str()).into_iter().flatten();
                            let mut copies: VecDeque<Value> =
                                given.map(|copy| (*copy).clone()).collect();
                            copies.extend(self.copies_of(&key)?);
                            stack.push(open(&key, copies));
                            continue;
                        }
                        Err(e) => {
                            top.reason = e.to_string();
                            top.copies.pop_front();
                            continue;
                        }
                    }
                    top.copies.pop_front()
                }
            };
            let Some(done) = stack.pop() else { break };
            if stack.is_empty() {
                return Ok(found.ok_or(done.reason));
            }
            settled.insert(done.oid, found);
        }
        Ok(Err("it was not looked at".to_owned()))
    }

    /// What is wrong with those of `objects` that are records and must not be stored, by their
    /// place. One that needs a key is right only if the record with the key is here, too, or
    /// among `objects`.
    pub(crate) fn refused<'p>(
        &self,
        objects: impl Iterator<Item = (usize, &'p Prepared)>,
    ) -> Result<HashMap<usize, String>, StoreError> {
        let records: Vec<_> = objects.filter(|(_, p)| is_record(&p.oid)).collect();
        let mut batch = Batch::new();
        for (_, p) in &records {
            if type_of(&p.oid).is_some_and(has_keys) {
                batch.entry(&p.oid).or_default().push(&p.value);
            }
        }
        let mut refused = HashMap::new();
        for (at, p) in records {
            let copy = VecDeque::from([p.value.clone()]);
            if let Err(reason) = self.first_right(&p.oid, copy, &batch)? {
                refused.insert(at, reason);
            }
        }
        Ok(refused)
    }

    /// Whether `raw` is a right copy of the record `oid`.
    pub(crate) fn is_right(&self, oid: &str, raw: &[u8]) -> Result<bool, StoreError> {
        let Ok(copy) = decode_object(raw, oid) else {
            return Ok(false);
        };
        let found = self.first_right(oid, VecDeque::from([copy]), &Batch::new())?;
        Ok(found.is_ok())
    }

    /// The right copy of `oid`, if that is a record that is checked. If there are only others, that
    /// is an error as for a damaged object: another copy takes their place.
    pub(crate) fn get_checked(&self, oid: &str) -> Result<Option<Value>, StoreError> {
        if !is_record(oid) {
            return Ok(None);
        }
        let copies = self.copies_of(oid)?;
        if copies.is_empty() {
            // Not there, or damaged: whoever reads it says which.
            return Ok(None);
        }
        match self.first_right(oid, copies, &Batch::new())? {
            Ok(copy) => Ok(Some(copy)),
            Err(reason) => Err(StoreError::Corrupt {
                oid: oid.to_owned(),
                reason,
            }),
        }
    }
}
