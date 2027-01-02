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
use std::fmt;
use std::rc::Rc;

use avcs_core::{Value, compute_oid, sha256};
use avcs_objects::record::{RecordError, known_kinds};
use avcs_objects::relations::check_relations;
use avcs_objects::verify::{Find, Record, check_signed, verify_record};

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

/// Whether other records are checked with one of this kind, such as the one with the key of a server.
/// So it has to be stored before those.
pub fn is_used_to_check(kind: &str) -> bool {
    matches!(
        kind,
        "server_key" | "owner_list" | "owner_request" | "owner_approval" | "owner_recovery"
    )
}

/// Whether `copy` is the record `oid`. A file can have another one in it, which may be right itself.
fn is_of(copy: &Value, oid: &str) -> bool {
    let kind = copy.str_field("type").unwrap_or_default();
    let found = copy.as_obj().map(|map| compute_oid(kind, map));
    matches!(found, Some(Ok(found)) if found == oid)
}

/// The records in the `refs` of `copy` that it may be checked with.
fn needs_of(copy: &Value) -> Vec<String> {
    let refs = copy.get("refs").and_then(Value::as_obj);
    let oids = refs.into_iter().flat_map(|refs| refs.keys());
    oids.filter(|oid| type_of(oid).is_some_and(is_used_to_check))
        .cloned()
        .collect()
}

/// Check `copy` with the records that `find` gives, which were checked themselves.
///
/// To keep a commit is not to follow it, so no rule is followed here. One that names a rule is kept
/// as what needs a newer version is.
fn check(copy: &Value, find: Find) -> Result<(), RecordError> {
    verify_record(copy, find, &[])?;
    match copy.str_field("type") {
        Some("owner_list") => check_relations(copy, find),
        _ => Ok(()),
    }
}

/// Why a copy of a record is not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// It is not right, or not signed by the key that it names. It never will be.
    Wrong(String),
    /// It takes the record with this oid to check it, such as the one with the key or an approval of
    /// an `owner_list`, and no right copy of that is here. It can be stored after that.
    Missing(String),
    /// It takes a newer version of avcs to check it, for the parts that are named.
    Newer(Vec<String>),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Wrong(reason) => f.write_str(reason),
            Self::Missing(oid) => RecordError::Missing(vec![oid.clone()]).fmt(f),
            Self::Newer(names) => RecordError::Newer(names.clone()).fmt(f),
        }
    }
}

/// What came of the copies of a record.
enum Found {
    /// One that is right, or that needs a newer version and is signed right.
    Right(Value),
    /// None of those, but one that needs a newer version for the parts that are named before
    /// anybody can tell.
    Unsure(Value, Vec<String>),
    /// What is wrong with the last one, or which record it takes to check one of them, with that one.
    Not(Refusal, Option<Value>),
}

/// The copies that were found to be right, by the hash of all of it.
pub(crate) type Believed = HashSet<[u8; 32]>;
/// How many of them are kept in mind.
const MOST: usize = 100_000;

/// A record that is being checked, with the copies of it that were not looked at yet.
struct Open {
    oid: String,
    copies: VecDeque<Value>,
    /// Those that are to be settled before the first of the copies is looked at again.
    needs: Vec<String>,
    /// The first one that only a newer version can check, and what for.
    unsure: Option<(Value, Vec<String>)>,
    /// Why the others do not count: a record that is missing, if there is one that may be right with
    /// it, or else what is wrong with the last one.
    refusal: Refusal,
    /// The one that may be right with the record that is missing.
    unchecked: Option<Value>,
}

/// The records in one call that others in it may need, by oid.
type Batch<'b> = HashMap<&'b str, Vec<&'b Value>>;

/// What is known of a copy that is not [`Believed`].
#[derive(Clone)]
enum Verdict {
    /// It needs a newer version, and is signed right.
    Right,
    Unsure(Vec<String>),
    Not(Refusal),
}

/// What was found out in one call. A record can be needed by many others, and there can be many
/// wrong copies of it, so nothing is looked at twice.
#[derive(Default)]
pub(crate) struct Known {
    /// The right copies of the records that others needed, with none if there is none.
    settled: HashMap<String, Option<Rc<Record>>>,
    /// Those of them that only a newer version can check, and what for. So it is with all that
    /// needs them.
    unsure: HashMap<String, Vec<String>>,
    /// The copies that were looked at, by the hash of all of it.
    copies: HashMap<[u8; 32], Verdict>,
}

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
        known: &mut Known,
    ) -> Result<Found, StoreError> {
        let open = |oid: &str, copies| Open {
            oid: oid.to_owned(),
            copies,
            needs: Vec::new(),
            unsure: None,
            refusal: Refusal::Wrong("no copy of it can be read".to_owned()),
            unchecked: None,
        };
        // Those in the stack.
        let mut waiting = HashSet::from([oid.to_owned()]);
        let mut stack = vec![open(oid, copies)];
        while let Some(top) = stack.last_mut() {
            if let Some(key) = top.needs.pop() {
                if !known.settled.contains_key(&key) && waiting.insert(key.clone()) {
                    let given = batch.get(key.as_str()).into_iter().flatten();
                    let mut copies: VecDeque<Value> = given.map(|copy| (*copy).clone()).collect();
                    copies.extend(self.copies_of(&key)?);
                    stack.push(open(&key, copies));
                }
                continue;
            }
            let found = if let Some(copy) = top.copies.front() {
                let verdict = match self.look_at(copy, &top.oid, known)? {
                    Ok(verdict) => verdict,
                    Err(key) if !waiting.contains(&key) => {
                        // All at once, so that it is not looked at again for each of them.
                        top.needs = needs_of(copy);
                        top.needs.push(key);
                        continue;
                    }
                    Err(key) => {
                        let reason = format!("it needs {key}, which needs it");
                        Verdict::Not(Refusal::Wrong(reason))
                    }
                };
                let Some(copy) = top.copies.pop_front() else {
                    break;
                };
                match verdict {
                    Verdict::Right => Found::Right(copy),
                    Verdict::Unsure(names) => {
                        top.unsure.get_or_insert((copy, names));
                        continue;
                    }
                    Verdict::Not(refusal) => {
                        if top.unchecked.is_none() {
                            let may_be_right = matches!(refusal, Refusal::Missing(_));
                            top.unchecked = may_be_right.then_some(copy);
                            top.refusal = refusal;
                        }
                        continue;
                    }
                }
            } else if let Some((copy, names)) = top.unsure.take() {
                Found::Unsure(copy, names)
            } else {
                Found::Not(top.refusal.clone(), top.unchecked.take())
            };
            let Some(done) = stack.pop() else { break };
            waiting.remove(&done.oid);
            if stack.is_empty() {
                // Of the first one not every copy was given, so only a right one tells something.
                if let Found::Right(copy) = &found
                    && type_of(oid).is_some_and(is_used_to_check)
                {
                    known
                        .settled
                        .insert(done.oid, Some(Rc::new(copy.clone().into())));
                }
                return Ok(found);
            }
            let copy = match found {
                Found::Right(copy) => Some(Rc::new(copy.into())),
                Found::Unsure(_, names) => {
                    known.unsure.insert(done.oid.clone(), names);
                    None
                }
                Found::Not(..) => None,
            };
            known.settled.insert(done.oid, copy);
        }
        let reason = "it was not looked at".to_owned();
        Ok(Found::Not(Refusal::Wrong(reason), None))
    }

    /// What is to be said of `copy`, which is to be the record `oid`, or the oid of a record that
    /// has to be settled before.
    fn look_at(
        &self,
        copy: &Value,
        oid: &str,
        known: &mut Known,
    ) -> Result<Result<Verdict, String>, StoreError> {
        if !is_of(copy, oid) {
            let reason = "it is another object".to_owned();
            return Ok(Ok(Verdict::Not(Refusal::Wrong(reason))));
        }
        let hash = hash_of(copy)?;
        if self.is_believed(&hash) {
            return Ok(Ok(Verdict::Right));
        }
        if let Some(verdict) = known.copies.get(&hash) {
            return Ok(Ok(verdict.clone()));
        }
        let find = |oid: &str| known.settled.get(oid).cloned().flatten();
        let checked = check(copy, &find);
        let names = match &checked {
            Ok(()) => {
                self.believe(hash);
                return Ok(Ok(Verdict::Right));
            }
            Err(RecordError::Missing(keys)) => {
                if let Some(key) = keys.iter().find(|key| !known.settled.contains_key(*key)) {
                    return Ok(Err(key.clone()));
                }
                keys.iter().find_map(|key| known.unsure.get(key).cloned())
            }
            Err(RecordError::Newer(names)) => Some(names.clone()),
            Err(_) => None,
        };
        let verdict = match (names, checked) {
            // One that is signed right is kept for the version that knows the rest of it.
            (Some(_), _) if matches!(check_signed(copy, &find), Ok(true)) => Verdict::Right,
            (Some(names), _) => Verdict::Unsure(names),
            (None, Err(e)) => Verdict::Not(match e {
                // The first is enough: the others are asked for once that is here.
                RecordError::Missing(ref keys) if !keys.is_empty() => {
                    Refusal::Missing(keys[0].clone())
                }
                e => Refusal::Wrong(e.to_string()),
            }),
            (None, Ok(())) => Verdict::Right,
        };
        known.copies.insert(hash, verdict.clone());
        Ok(Ok(verdict))
    }

    /// What is wrong with those of `objects` that are records and must not be stored, by their
    /// place. One that needs others to be checked, such as the record with the key, is right only if
    /// those are here, too, or among `objects`.
    pub(crate) fn refused<'p>(
        &self,
        objects: impl Iterator<Item = (usize, &'p Prepared)>,
    ) -> Result<HashMap<usize, Refusal>, StoreError> {
        let records: Vec<_> = objects.filter(|(_, p)| is_record(&p.oid)).collect();
        let mut batch = Batch::new();
        for (_, p) in &records {
            if type_of(&p.oid).is_some_and(is_used_to_check) {
                batch.entry(&p.oid).or_default().push(&p.value);
            }
        }
        let mut known = Known::default();
        let mut refused = HashMap::new();
        for (at, p) in records {
            let copy = VecDeque::from([p.value.clone()]);
            let refusal = match self.first_right(&p.oid, copy, &batch, &mut known)? {
                Found::Right(_) => continue,
                Found::Unsure(_, names) => Refusal::Newer(names),
                Found::Not(refusal, _) => refusal,
            };
            refused.insert(at, refusal);
        }
        Ok(refused)
    }

    /// Those of `oids` that are records of which every copy that can be read is not right, and why.
    /// Other objects, and records of which no copy can be read, are not among them.
    pub fn not_right<'o>(
        &self,
        oids: impl Iterator<Item = &'o String>,
    ) -> Result<Vec<(String, Refusal)>, StoreError> {
        let mut known = Known::default();
        let mut found = Vec::new();
        for oid in oids.filter(|oid| is_record(oid)) {
            let copies = self.copies_of(oid)?;
            if copies.is_empty() {
                continue;
            }
            if let Found::Not(refusal, _) =
                self.first_right(oid, copies, &Batch::new(), &mut known)?
            {
                found.push((oid.clone(), refusal));
            }
        }
        Ok(found)
    }

    /// Whether `raw` is a right copy of the record `oid`, as far as this version can tell. If only a
    /// newer one can, it is not. What is found out is kept in `known`.
    pub(crate) fn is_right(
        &self,
        oid: &str,
        raw: &[u8],
        known: &mut Known,
    ) -> Result<bool, StoreError> {
        let Ok(copy) = decode_object(raw, oid) else {
            return Ok(false);
        };
        let found = self.first_right(oid, VecDeque::from([copy]), &Batch::new(), known)?;
        Ok(matches!(found, Found::Right(_)))
    }

    /// The right copy of `oid`, if that is a record that is checked. If there are only others, that
    /// is an error as for a damaged object: another copy takes their place. One that only a newer
    /// version can check is not damaged, and is given if there is no right one.
    pub(crate) fn get_checked(&self, oid: &str) -> Result<Option<Value>, StoreError> {
        match self.look_for(oid, &mut Known::default())? {
            None => Ok(None),
            Some(Found::Right(copy) | Found::Unsure(copy, _)) => Ok(Some(copy)),
            Some(Found::Not(refusal, _)) => Err(not_right(oid, &refusal)),
        }
    }

    /// What comes of the copies of `oid`, if that is a record that is checked and one can be read. If
    /// not, whoever reads it says whether it is damaged or not there.
    fn look_for(&self, oid: &str, known: &mut Known) -> Result<Option<Found>, StoreError> {
        if !is_record(oid) {
            return Ok(None);
        }
        let copies = self.copies_of(oid)?;
        if copies.is_empty() {
            return Ok(None);
        }
        self.first_right(oid, copies, &Batch::new(), known)
            .map(Some)
    }

    /// Start reading many objects.
    pub fn reader(&self) -> Reader<'_> {
        Reader {
            store: self,
            known: Known::default(),
        }
    }
}

fn not_right(oid: &str, refusal: &Refusal) -> StoreError {
    StoreError::Corrupt {
        oid: oid.to_owned(),
        reason: refusal.to_string(),
    }
}

/// Reads objects as [`ObjectStore::get`] does, and looks only once at the records that others are
/// checked with.
///
/// What it found out about them it does not look at again, so use it only while nothing is stored
/// that matters here, and start another one after that.
pub struct Reader<'a> {
    store: &'a ObjectStore,
    known: Known,
}

/// An object that was read.
#[derive(Debug, Clone, PartialEq)]
pub enum Stored {
    /// What [`ObjectStore::get`] gives.
    Whole(Value),
    /// A record that cannot be checked here, as there is no right copy of the one with this oid. It
    /// has the content that its oid stands for, but **nothing tells who signed it**. A store that
    /// has the other one can tell when this is stored there.
    Unchecked(Value, String),
}

impl Reader<'_> {
    /// Read an object, also a record that cannot be checked here.
    pub fn read(&mut self, oid: &str) -> Result<Stored, StoreError> {
        match self.store.look_for(oid, &mut self.known)? {
            None => self.store.get_unchecked(oid).map(Stored::Whole),
            Some(Found::Right(copy) | Found::Unsure(copy, _)) => Ok(Stored::Whole(copy)),
            Some(Found::Not(Refusal::Missing(key), Some(copy))) => Ok(Stored::Unchecked(copy, key)),
            Some(Found::Not(refusal, _)) => Err(not_right(oid, &refusal)),
        }
    }
}
