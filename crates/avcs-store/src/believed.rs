//! Records that count only if they are right and signed by the key that they name.
//!
//! An oid does not tell: it is that of the content without the signature, so anybody can make a
//! copy with another one. Such a copy is not stored, and one that is there already is as good as
//! none. Earlier versions stored records of these kinds without a look.
//!
//! The list of the keys of an owner has no signature of its own, so it counts only if the owner
//! approved it. For that the approvals, what they approve and the list before have to be here.
//!
//! If only a newer version can check the signature of a record, it is not stored either: a wrong
//! copy would keep the right one out. One that is there already is read, as it is not damaged, but
//! nothing is believed because of it.

use std::collections::{HashMap, HashSet, VecDeque};

use avcs_core::{Value, sha256};
use avcs_objects::record::{RecordError, known_kinds};
use avcs_objects::relations::check_relations;
use avcs_objects::verify::{Find, check_signed, verify_record};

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
pub(crate) fn is_used_to_check(kind: &str) -> bool {
    matches!(
        kind,
        "server_key" | "owner_list" | "owner_request" | "owner_approval"
    )
}

/// Check `copy` with the records that `find` gives, which were checked themselves.
fn check(copy: &Value, find: Find) -> Result<(), RecordError> {
    verify_record(copy, find)?;
    match copy.str_field("type") {
        Some("owner_list") => check_relations(copy, find),
        _ => Ok(()),
    }
}

/// What came of the copies of a record.
enum Found {
    /// One that is right, or that needs a newer version and is signed right.
    Right(Value),
    /// None of those, but one that needs a newer version for the parts that are named before
    /// anybody can tell.
    Unsure(Value, Vec<String>),
    /// What is wrong with the last one.
    Wrong(String),
}

/// The copies that were found to be right, by the hash of all of it.
pub(crate) type Believed = HashSet<[u8; 32]>;
/// How many of them are kept in mind.
const MOST: usize = 100_000;

/// A record that is being checked, with the copies of it that were not looked at yet.
struct Open {
    oid: String,
    copies: VecDeque<Value>,
    /// The first one that only a newer version can check, and what for.
    unsure: Option<(Value, Vec<String>)>,
    /// What is wrong with the last one that was looked at.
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

    /// The first of `copies` of the record `oid` that is right, or what is to be said of the others.
    ///
    /// A record can need the key in another one, and that one the key in a third. How far that
    /// goes is for whoever made them to say, so this does not call itself.
    fn first_right(
        &self,
        oid: &str,
        copies: VecDeque<Value>,
        batch: &Batch,
    ) -> Result<Found, StoreError> {
        let open = |oid: &str, copies| Open {
            oid: oid.to_owned(),
            copies,
            unsure: None,
            reason: "no copy of it can be read".to_owned(),
        };
        // Those with keys that were settled, with none if there is no right copy.
        let mut settled: HashMap<String, Option<Value>> = HashMap::new();
        // Those that only a newer version can check, and what for. So it is with all that needs them.
        let mut unsure: HashMap<String, Vec<String>> = HashMap::new();
        let mut waiting = HashSet::from([oid.to_owned()]);
        let mut stack = vec![open(oid, copies)];
        while let Some(top) = stack.last_mut() {
            let found = if let Some(copy) = top.copies.front() {
                let hash = hash_of(copy)?;
                let find = |oid: &str| settled.get(oid).cloned().flatten();
                let verdict = match self.is_believed(&hash) {
                    true => Ok(()),
                    false => check(copy, &find),
                };
                if let Err(RecordError::Missing(key)) = &verdict
                    && !settled.contains_key(key)
                    && waiting.insert(key.clone())
                {
                    let given = batch.get(key.as_str()).into_iter().flatten();
                    let mut copies: VecDeque<Value> = given.map(|copy| (*copy).clone()).collect();
                    copies.extend(self.copies_of(key)?);
                    stack.push(open(key, copies));
                    continue;
                }
                let names = match &verdict {
                    Err(RecordError::Newer(names)) => Some(names.clone()),
                    Err(RecordError::Missing(key)) => unsure.get(key).cloned(),
                    _ => None,
                };
                // One that is signed right is kept for the version that knows the rest of it.
                let is_right = verdict.is_ok()
                    || (names.is_some() && matches!(check_signed(copy, &find), Ok(true)));
                let Some(copy) = top.copies.pop_front() else {
                    break;
                };
                match (verdict, names) {
                    (Ok(()), _) => self.believe(hash),
                    _ if is_right => {}
                    (_, Some(names)) => {
                        top.unsure.get_or_insert((copy, names));
                        continue;
                    }
                    (Err(e), None) => {
                        top.reason = e.to_string();
                        continue;
                    }
                }
                Found::Right(copy)
            } else if let Some((copy, names)) = top.unsure.take() {
                Found::Unsure(copy, names)
            } else {
                Found::Wrong(std::mem::take(&mut top.reason))
            };
            let Some(done) = stack.pop() else { break };
            if stack.is_empty() {
                return Ok(found);
            }
            let copy = match found {
                Found::Right(copy) => Some(copy),
                Found::Unsure(_, names) => {
                    unsure.insert(done.oid.clone(), names);
                    None
                }
                Found::Wrong(_) => None,
            };
            settled.insert(done.oid, copy);
        }
        Ok(Found::Wrong("it was not looked at".to_owned()))
    }

    /// What is wrong with those of `objects` that are records and must not be stored, by their
    /// place. One that needs others to be checked, such as the record with the key, is right only if
    /// those are here, too, or among `objects`.
    pub(crate) fn refused<'p>(
        &self,
        objects: impl Iterator<Item = (usize, &'p Prepared)>,
    ) -> Result<HashMap<usize, String>, StoreError> {
        let records: Vec<_> = objects.filter(|(_, p)| is_record(&p.oid)).collect();
        let mut batch = Batch::new();
        for (_, p) in &records {
            if type_of(&p.oid).is_some_and(is_used_to_check) {
                batch.entry(&p.oid).or_default().push(&p.value);
            }
        }
        let mut refused = HashMap::new();
        for (at, p) in records {
            let copy = VecDeque::from([p.value.clone()]);
            let reason = match self.first_right(&p.oid, copy, &batch)? {
                Found::Right(_) => continue,
                Found::Unsure(_, names) => RecordError::Newer(names).to_string(),
                Found::Wrong(reason) => reason,
            };
            refused.insert(at, reason);
        }
        Ok(refused)
    }

    /// Whether `raw` is a right copy of the record `oid`, as far as this version can tell. If only a
    /// newer one can, it is not.
    pub(crate) fn is_right(&self, oid: &str, raw: &[u8]) -> Result<bool, StoreError> {
        let Ok(copy) = decode_object(raw, oid) else {
            return Ok(false);
        };
        let found = self.first_right(oid, VecDeque::from([copy]), &Batch::new())?;
        Ok(matches!(found, Found::Right(_)))
    }

    /// The right copy of `oid`, if that is a record that is checked. If there are only others, that
    /// is an error as for a damaged object: another copy takes their place. One that only a newer
    /// version can check is not damaged, and is given if there is no right one.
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
            Found::Right(copy) | Found::Unsure(copy, _) => Ok(Some(copy)),
            Found::Wrong(reason) => Err(StoreError::Corrupt {
                oid: oid.to_owned(),
                reason,
            }),
        }
    }
}
