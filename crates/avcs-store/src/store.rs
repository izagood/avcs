use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use avcs_core::identity::PublicKey;
use avcs_core::value::Map;
use avcs_core::{CoreError, MAX_WEIGHT, Value, assert_interop_safe, compute_oid, encode_cbor};

use crate::StoreError;
use crate::believed::{Believed, Refusal, is_checked, is_used_to_check};
use crate::condition::{Condition, condition, decode, object_in};
use crate::error::AtPath;
use crate::fsio::{Durability, Swaps, is_taken, is_temporary, mkdir, names, read_opt};
use crate::leftovers::{Supplanted, needs_roots, needs_signature, remove};
use crate::lock::{COPIES, LockGuard, LockOptions};
use crate::logs::op_log_line;
use crate::membership::{Admins, Backing, backing, counts_unsigned, endorsement, is_signed};
use crate::oid::{has_type, is_file_name, is_oid, is_type, type_of};
use crate::pack::PackIndex;

/// Objects per group commit; bounds what a crash between body and log can leave behind.
pub(crate) const CHUNK: usize = 128;
/// Bodies written at once: their fsyncs overlap in the device queue.
const PARALLEL: usize = 8;

/// An append-only, content-addressed object store.
#[derive(Debug)]
pub struct ObjectStore {
    pub(crate) root: PathBuf,
    pub(crate) disk: Durability,
    pub(crate) packs: Mutex<Option<PackIndex>>,
    pub(crate) roots: Vec<PublicKey>,
    pub(crate) copies: LockOptions,
    pub(crate) swaps: Swaps,
    pub(crate) believed: Mutex<Believed>,
}

/// The outcome of storing one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// The object's address.
    pub oid: String,
    /// It was already stored, or repeated within the same call.
    pub existed: bool,
    /// It was already stored, and now another copy is: one that is better vouched for, or that
    /// can be read. The oid is the same, and is in the object log once more, for whoever has the
    /// object already to learn of this.
    pub replaced: bool,
    /// The stored copy cannot be read and was left as it is, so the object is still missing.
    /// This is so for a blob that a redaction or an undo names, or might name because the
    /// record cannot be read, and for a membership when the new copy has no root signature.
    ///
    /// Nothing repairs this by itself: what was there may have been the mark of an eviction, and
    /// writing the blob would undo that. A person decides:
    ///
    /// - A record that cannot be read comes first. Store it again, from a copy with a signature,
    ///   then the blob.
    /// - If the blob was evicted rightly, it stays away. [`apply_redactions`] marks a redacted
    ///   one again.
    /// - Only if it was decided to bring the original back, [`delete_object`] what is there and
    ///   store the blob again.
    /// - A membership is replaced by a copy that a root signed.
    ///
    /// [`apply_redactions`]: crate::redaction::apply_redactions
    /// [`delete_object`]: ObjectStore::delete_object
    pub unreadable: bool,
    /// Why this copy was not stored, if it is a record that is not right or cannot be checked. What
    /// was stored before stays.
    pub refused: Option<Refusal>,
}

/// An object checked, addressed and encoded, ready to write.
pub(crate) struct Prepared {
    pub(crate) oid: String,
    /// The payload with its `oid` filled in.
    pub(crate) value: Value,
}

/// How an object compares with what is stored under its oid.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// It has to be written.
    Wanted,
    /// It has nothing to add.
    Settled,
    /// What is stored cannot be read, but this may not take its place.
    Unreadable,
}

/// An object to store, and its place in the chunk.
type Item<'a> = (usize, &'a Prepared);

/// An object to write, where, and as which bytes.
struct Fresh<'a> {
    object: &'a Prepared,
    path: PathBuf,
    bytes: Vec<u8>,
    /// The loose copy that it is better than, for objects with copies to choose from.
    old: Option<Vec<u8>>,
    /// Whether the object is stored already.
    exists: bool,
}

/// What storing some objects comes down to.
struct Choice<'a> {
    results: Vec<(usize, Put)>,
    /// What to write.
    fresh: Vec<Fresh<'a>>,
    /// What the logs do not mention yet.
    logged: Vec<Item<'a>>,
}

/// What one attempt at storing some objects came to.
struct Round<'a> {
    choice: Choice<'a>,
    /// Those of `choice.fresh` that are not in place.
    rest: HashSet<String>,
    /// The directories with new entries.
    shards: HashSet<PathBuf>,
    /// Those in place of which a better copy may have come and gone into a pack meanwhile, and
    /// would be shadowed now. Under the lock this is at most the last one, if the lock was gone by
    /// then or there was another copy than the one looked at.
    doubtful: Vec<String>,
    /// Why it stopped, if not for the lock.
    result: Result<(), StoreError>,
}

/// A point in storing objects with copies to choose from, for tests to step in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moment {
    /// The lock was refreshed.
    Renewed,
    /// The lock was still held, and the copy goes in place next.
    Placing,
    /// Objects go in place next, without the lock.
    PlacingFirst,
}

/// Whether an object of this type may have the signature of a member: it [needs one](is_signed), or
/// [counts without](counts_unsigned).
fn may_be_signed(kind: &str) -> bool {
    is_signed(kind) || counts_unsigned(kind)
}

/// The blobs whose content `record`, a redaction or an undo, says to evict.
fn evicted_by(record: &Value) -> impl Iterator<Item = &str> {
    let (blob, purged) = match record.str_field("type") {
        Some("redaction") => (record.str_field("blobOid"), None),
        Some("undo") => (None, record.get("purged")),
        _ => (None, None),
    };
    let purged = match purged {
        Some(Value::Arr(oids)) => oids.as_slice(),
        _ => &[],
    };
    blob.into_iter()
        .chain(purged.iter().filter_map(Value::as_str))
}

/// The blobs that the redactions and undos among `objects` name.
pub(crate) fn evictions<'v>(objects: impl IntoIterator<Item = &'v Value>) -> HashSet<String> {
    let named = objects.into_iter().flat_map(evicted_by);
    named.map(str::to_owned).collect()
}

/// The order to store these objects in, as chunks of their indices. What a membership decides
/// comes after it: a redaction must not get in when a revocation did not, and which copy of it to
/// keep depends on who is an admin.
///
/// The records that others are checked with come first, so that none of those is there without. A
/// list of owners comes after them, as it is as good as damaged without what approved it.
///
/// The other signed objects keep their place, for the logs to have what an object refers to
/// before it. Those with a signature come once more after the memberships, to be compared again.
fn write_order<'v>(objects: impl Iterator<Item = &'v Value>) -> Vec<Vec<usize>> {
    let [mut keys, mut others, mut members, mut redactions, mut again] = [const { Vec::new() }; 5];
    let mut lists = Vec::new();
    for (at, object) in objects.enumerate() {
        match object.str_field("type") {
            Some("membership") => members.push(at),
            Some("redaction") => redactions.push(at),
            Some("owner_list") => lists.push((object.get("seq").and_then(Value::as_int), at)),
            Some(kind) if is_used_to_check(kind) => keys.push(at),
            kind => {
                others.push(at);
                if kind.is_some_and(may_be_signed) && object.get("sig").is_some() {
                    again.push(at);
                }
            }
        }
    }
    if members.is_empty() {
        again.clear();
    }
    // Each after the one before it.
    lists.sort_unstable();
    let lists = lists.into_iter().map(|(_, at)| at).collect();
    [keys, lists, others, members, redactions, again]
        .iter()
        .flat_map(|part| part.chunks(CHUNK).map(<[usize]>::to_vec))
        .collect()
}

/// Put results back in the order of the objects, one for each. Of several copies of one object
/// the last tells whether it can be read now, and any whether it took the place of another.
fn in_place(mut results: Vec<(usize, Put)>) -> Vec<Put> {
    let last = results.iter().map(|(_, p)| (p.oid.clone(), p.unreadable));
    let last: HashMap<String, bool> = last.collect();
    let replaced = results.iter().filter(|(_, p)| p.replaced);
    let replaced: HashSet<String> = replaced.map(|(_, p)| p.oid.clone()).collect();
    // Of the results for one object the first tells whether it was there before.
    results.sort_by_key(|(at, _)| *at);
    results.dedup_by_key(|(at, _)| *at);
    let mut puts: Vec<Put> = results.into_iter().map(|(_, put)| put).collect();
    for put in &mut puts {
        put.unreadable = put.unreadable && last[&put.oid];
        put.replaced = replaced.contains(&put.oid);
    }
    puts
}

/// Run `f` on parts of `items` at the same time.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<R, StoreError> + Sync,
) -> Result<Vec<R>, StoreError> {
    let f = &f;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(PARALLEL).max(1))
            .map(|part| scope.spawn(move || part.iter().map(f).collect::<Result<Vec<_>, _>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for w in workers {
            out.extend(
                w.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
            );
        }
        Ok(out)
    })
}

impl Prepared {
    pub(crate) fn is_redaction(&self) -> bool {
        self.value.str_field("type") == Some("redaction")
    }

    /// Whether even the first copy of the object is stored under the lock. What the others rest
    /// on is.
    fn needs_lock(&self) -> bool {
        self.is_redaction() || self.value.str_field("type") == Some("membership")
    }

    /// Whether copies of the object can differ in which member signed them; see [`may_be_signed`].
    fn may_be_signed(&self) -> bool {
        self.value.str_field("type").is_some_and(may_be_signed)
    }

    /// Whether this copy, which is no better than another one, could be once more memberships are
    /// stored.
    pub(crate) fn may_be_better_later(&self) -> bool {
        self.is_redaction() || self.may_be_signed() && self.value.get("sig").is_some()
    }
}

/// Compares copies of an object by who vouches for them. The admins are read when they are first
/// needed, and once.
pub(crate) struct Judge<'a> {
    store: &'a ObjectStore,
    admins: OnceCell<Option<Admins>>,
}

impl<'a> Judge<'a> {
    pub(crate) fn new(store: &'a ObjectStore) -> Self {
        Self {
            store,
            admins: OnceCell::new(),
        }
    }

    /// One for a store without the memberships `given_up`; see [`Admins::load_without`].
    pub(crate) fn without(
        store: &'a ObjectStore,
        given_up: &HashSet<&str>,
    ) -> Result<Self, StoreError> {
        let admins = match Admins::load_without(store, given_up) {
            Err(StoreError::Corrupt { .. }) => None,
            admins => Some(admins?),
        };
        Ok(Self {
            store,
            admins: OnceCell::from(admins),
        })
    }

    /// `None` if a membership cannot be read: it could be a revocation.
    pub(crate) fn admins(&self) -> Result<Option<&Admins>, StoreError> {
        if self.admins.get().is_none() {
            let admins = match Admins::load(self.store) {
                Ok(admins) => Some(admins),
                Err(StoreError::Corrupt { .. }) => None,
                Err(e) => return Err(e),
            };
            _ = self.admins.set(admins);
        }
        Ok(self.admins.get().and_then(Option::as_ref))
    }

    /// Whether `new` should take the place of `old`, a copy with the same oid.
    pub(crate) fn supersedes(&self, new: &Prepared, old: &Value) -> Result<bool, StoreError> {
        match new.value.str_field("type") {
            Some("membership") => {
                let rank = |v| endorsement(&self.store.roots, &new.oid, v);
                Ok(match (rank(&new.value), rank(old)) {
                    (Some(new), Some(old)) => new < old,
                    (new, old) => new.is_some() && old.is_none(),
                })
            }
            Some(kind) if kind == "redaction" || may_be_signed(kind) => {
                if new.value == *old || new.value.get("sig").is_none() {
                    return Ok(false);
                }
                let admins = self.admins()?;
                let rank = |v| backing(admins, kind, &new.oid, v);
                Ok(rank(&new.value) > rank(old))
            }
            _ => Ok(false),
        }
    }

    /// Whether `copy`, of an object that needs a signature, is signed by who may.
    pub(crate) fn confirms(&self, oid: &str, copy: &Value) -> Result<bool, StoreError> {
        Ok(match type_of(oid) {
            Some("membership") => endorsement(&self.store.roots, oid, copy).is_some(),
            Some(kind) => {
                let backing = backing(self.admins()?, kind, oid, copy);
                matches!(backing, Backing::Member { .. })
            }
            None => false,
        })
    }

    /// Whether `new`, which is not a blob, should take the place of a copy that cannot be read.
    /// A damaged membership may have been one a root signed, so only another of those does.
    pub(crate) fn replaces_damaged(&self, new: &Prepared) -> Result<bool, StoreError> {
        match new.value.str_field("type") {
            Some("membership") => self.supersedes(new, &Value::Null),
            _ => Ok(true),
        }
    }
}

/// Make the file count as written now. Returns `false` if it is not there. Any other failure is let
/// be: the content is stored, also where this may only be read.
fn renew(path: &Path) -> bool {
    let file = fs::OpenOptions::new().write(true).open(path);
    match file.and_then(|file| file.set_modified(SystemTime::now())) {
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        Ok(()) => true,
    }
}

impl ObjectStore {
    /// The store belonging to `repo_dir`. Touches no files; see [`init`](Self::init).
    pub fn new(repo_dir: impl AsRef<Path>) -> Self {
        Self {
            root: resolve_store_dir(repo_dir.as_ref()),
            disk: Durability::from_env(),
            packs: Mutex::new(None),
            swaps: Swaps::default(),
            believed: Mutex::default(),
            roots: Vec::new(),
            copies: COPIES,
        }
    }

    /// Trust `roots`, the preferred one first. They decide who is an admin (see
    /// [`Admins`](crate::membership::Admins)) and which copy of a membership is kept, so set
    /// them before storing anything a peer sent.
    ///
    /// `roots` must come from this device's settings or from a person who checked the key,
    /// never from the store or a peer: whoever picks the roots picks the admins.
    #[must_use]
    pub fn with_roots(mut self, roots: impl IntoIterator<Item = PublicKey>) -> Self {
        self.roots = roots.into_iter().collect();
        self
    }

    /// Do not wait for the disk when writing through this value, whatever `AVCS_NO_FSYNC` says.
    /// Other values keep to that variable, also for the same directory.
    ///
    /// Only for a store that is thrown away: after a crash of the machine, what was written may
    /// be missing or torn.
    #[must_use]
    pub fn without_fsync(mut self) -> Self {
        self.disk = Durability { fsync: false };
        self
    }

    /// The root keys the store was given, the preferred one first.
    pub fn roots(&self) -> &[PublicKey] {
        &self.roots
    }

    /// Whether the store was given root keys; see [`with_roots`](Self::with_roots).
    pub fn has_roots(&self) -> bool {
        !self.roots.is_empty()
    }

    /// The `.avcs` directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create the directory layout. Safe to repeat.
    pub fn init(&self) -> Result<(), StoreError> {
        for d in ["objects", "refs", "locks", "indexes/entity"] {
            mkdir(&self.root.join(d))?;
        }
        if !self.root.join("HEAD").exists() {
            self.set_head("main")?;
        }
        Ok(())
    }

    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub(crate) fn path_for(&self, oid: &str) -> Result<PathBuf, StoreError> {
        if !is_file_name(oid) {
            return Err(StoreError::InvalidOid(oid.to_owned()));
        }
        // The shard is the first two digits of the hash. A type may contain `_`, a hash does not.
        let hex = oid.rsplit_once('_').map_or(oid, |(_, h)| h);
        Ok(self.in_shard(hex, oid))
    }

    fn in_shard(&self, hex: &str, oid: &str) -> PathBuf {
        let shard = hex
            .get(..2)
            .unwrap_or(if hex.is_empty() { "00" } else { hex });
        self.objects_dir().join(shard).join(format!("{oid}.json"))
    }

    /// Where earlier versions put `oid`, if that is another place than [`path_for`](Self::path_for):
    /// they took what follows the first `_`, which for a type that contains one is not the hash.
    /// Objects are still read from there, but nothing is written there any more.
    pub(crate) fn former_path_for(&self, oid: &str) -> Option<PathBuf> {
        let (_, hex) = oid.split_once('_').filter(|_| is_oid(oid))?;
        let former = self.in_shard(hex, oid);
        (self.path_for(oid).ok()? != former).then_some(former)
    }

    /// Where the loose copy of `oid` is that is read: in its place, or if there is none, where
    /// earlier versions put it. If there is none either, its place.
    pub(crate) fn loose_path(&self, oid: &str) -> Result<PathBuf, StoreError> {
        let path = self.path_for(oid)?;
        let former = self.former_path_for(oid).filter(|_| !is_taken(&path));
        Ok(former.filter(|former| is_taken(former)).unwrap_or(path))
    }

    /// Check, address and encode an object. This is the only way into the store, so the
    /// interop gate and the limit on the weight have no bypass.
    pub(crate) fn prepare(obj: &Value) -> Result<Prepared, StoreError> {
        let invalid = |m: &str| StoreError::Invalid(m.to_owned());
        let map = obj
            .as_obj()
            .ok_or_else(|| invalid("an object must be a JSON object"))?;
        let kind = obj
            .str_field("type")
            .ok_or_else(|| invalid("an object needs a string `type`"))?;
        if !is_type(kind) {
            return Err(StoreError::Invalid(format!(
                "an object type is 1 to 64 lowercase letters, digits, `_` and `-`, not {kind:?}"
            )));
        }
        let mut payload = map.clone();
        payload.remove("oid"); // recomputed: a forged oid lands at its own address
        let payload = Value::Obj(payload);
        assert_interop_safe(&payload, kind)?;
        let Value::Obj(payload) = payload else {
            return Err(invalid("an object must be a JSON object"));
        };
        let oid = compute_oid(kind, &payload)?;
        let value = with_oid(payload, &oid);
        if value.weight() > MAX_WEIGHT {
            return Err(CoreError::TooLarge.into());
        }
        Ok(Prepared { oid, value })
    }

    /// Store an object and return its oid. Storing the same content again is a no-op, except
    /// that a membership signed by a root key, a redaction signed by an admin, or another object
    /// signed by the member it names replaces a copy that is not. So does an intent or a session
    /// that is signed by a member who may write, though they are stored without a signature, too.
    /// A copy which can no longer be read is written again. The loose copy of a blob counts as written now, see
    /// [`loose_age`](Self::loose_age). A blob that a redaction or an undo names is left as it is:
    /// what was there may have been the mark of its eviction. If the object cannot be read after
    /// all this, the error is [`StoreError::Unreadable`]; [`Put::unreadable`] tells what to do
    /// then.
    pub fn put(&self, obj: &Value) -> Result<String, StoreError> {
        let put = self.put_one(obj)?;
        match put {
            Put {
                refused: Some(reason),
                oid,
                ..
            } => Err(StoreError::Refused { oid, reason }),
            Put {
                unreadable: true,
                oid,
                ..
            } => Err(StoreError::Unreadable(oid)),
            put => Ok(put.oid),
        }
    }

    /// [`put`](Self::put), telling what came of it. An object that stays unreadable is not an
    /// error here, so check [`Put::unreadable`].
    pub fn put_one(&self, obj: &Value) -> Result<Put, StoreError> {
        let p = Self::prepare(obj)?;
        if let Some(reason) = self.refused([(0, &p)].into_iter())?.remove(&0) {
            return self.refusal(&p.oid, reason);
        }
        let mut puts = self.write_chunk(&[&p], &HashSet::new(), &mut |_| ())?;
        Ok(puts.remove(0))
    }

    /// The outcome for an object that is not stored because of `reason`.
    fn refusal(&self, oid: &str, reason: Refusal) -> Result<Put, StoreError> {
        Ok(Put {
            oid: oid.to_owned(),
            existed: self.has(oid)?,
            replaced: false,
            unreadable: false,
            refused: Some(reason),
        })
    }

    /// Store many objects, sharing the cost of making them durable. One that stays unreadable
    /// does not keep the others from being stored, so check [`Put::unreadable`].
    ///
    /// Memberships are stored after the rest, and redactions after those: if a membership cannot
    /// be stored, no redaction is. Then the copies of other signed objects, such as operations and
    /// decisions, are compared again.
    ///
    /// Until the memberships are there, nobody can tell which copy of a signed object is signed by
    /// who it names. The first one with a signature is kept then, so get those that do not count
    /// again when memberships were added. For redactions,
    /// [`Redactions::refused`](crate::redaction::Redactions::refused) names them.
    pub fn put_many(&self, objects: &[Value]) -> Result<Vec<Put>, StoreError> {
        let mut results = Vec::with_capacity(objects.len());
        let evicted = evictions(objects);
        // Only the records are looked at, and all at once: one can have the key of another.
        let records: Vec<(usize, Prepared)> = (objects.iter().enumerate())
            .filter(|(_, object)| object.str_field("type").is_some_and(is_checked))
            .map(|(at, object)| Ok((at, Self::prepare(object)?)))
            .collect::<Result<_, StoreError>>()?;
        let refused = self.refused(records.iter().map(|(at, p)| (*at, p)))?;
        for (at, p) in &records {
            if let Some(reason) = refused.get(at) {
                results.push((*at, self.refusal(&p.oid, reason.clone())?));
            }
        }
        drop(records);
        for mut chunk in write_order(objects.iter()) {
            chunk.retain(|at| !refused.contains_key(at));
            let prepared = chunk
                .iter()
                .map(|&at| Self::prepare(&objects[at]))
                .collect::<Result<Vec<_>, _>>()?;
            let puts =
                self.write_chunk(&prepared.iter().collect::<Vec<_>>(), &evicted, &mut |_| ())?;
            results.extend(chunk.into_iter().zip(puts));
        }
        Ok(in_place(results))
    }

    /// [`put_many`](Self::put_many) for prepared objects, calling `at` on the way.
    pub(crate) fn put_prepared(
        &self,
        objects: &[Prepared],
        mut at: impl FnMut(Moment),
    ) -> Result<Vec<Put>, StoreError> {
        let mut results = Vec::with_capacity(objects.len());
        let evicted = evictions(objects.iter().map(|p| &p.value));
        let refused = self.refused(objects.iter().enumerate())?;
        for (&at, reason) in &refused {
            results.push((at, self.refusal(&objects[at].oid, reason.clone())?));
        }
        for mut chunk in write_order(objects.iter().map(|p| &p.value)) {
            chunk.retain(|at| !refused.contains_key(at));
            let prepared: Vec<_> = chunk.iter().map(|&at| &objects[at]).collect();
            let puts = self.write_chunk(&prepared, &evicted, &mut at)?;
            results.extend(chunk.into_iter().zip(puts));
        }
        Ok(in_place(results))
    }

    /// Compare `p` with what is stored. If that is the same blob, it counts as written now. `evicted`
    /// holds the blobs that the redactions and undos stored in the same call name.
    pub(crate) fn standing(
        &self,
        p: &Prepared,
        judge: &Judge,
        evicted: &HashSet<String>,
    ) -> Result<Standing, StoreError> {
        let wanted_if = |wanted, otherwise| if wanted { Standing::Wanted } else { otherwise };
        if !self.has(&p.oid)? {
            return Ok(Standing::Wanted);
        }
        // This copy is right, and one right copy is as good as another.
        match self.get_checked(&p.oid) {
            Ok(None) => {}
            Ok(Some(_)) => return Ok(Standing::Settled),
            Err(StoreError::Corrupt { .. }) => return Ok(Standing::Wanted),
            Err(e) => return Err(e),
        }
        let old = self
            .read_raw(&p.oid)
            .and_then(|raw| match decode_object(&raw, &p.oid)? {
                // Only what is not the object has other content.
                old if !same_content(&p.value, &old) => match condition(&p.oid, &raw) {
                    Condition::Damaged(reason) => Err(StoreError::Corrupt {
                        oid: p.oid.clone(),
                        reason,
                    }),
                    _ => Ok(old),
                },
                old => Ok(old),
            });
        match old {
            // Nothing may name this content yet, and it is about to be used.
            Ok(_) if p.value.str_field("type") == Some("blob") => {
                let stays = renew(&self.path_for(&p.oid)?) || self.has(&p.oid)?;
                Ok(wanted_if(!stays, Standing::Settled))
            }
            Ok(old) => Ok(wanted_if(judge.supersedes(p, &old)?, Standing::Settled)),
            Err(StoreError::Corrupt { .. }) => {
                let replace = match p.value.str_field("type") {
                    Some("blob") => !evicted.contains(&p.oid) && !self.may_be_evicted(&p.oid)?,
                    _ => judge.replaces_damaged(p)?,
                };
                Ok(wanted_if(replace, Standing::Unreadable))
            }
            // Deleted since it was found.
            Err(StoreError::NotFound(_)) => Ok(Standing::Wanted),
            Err(e) => Err(e),
        }
    }

    /// Whether a redaction or an undo names this blob. One that cannot be read might.
    pub(crate) fn may_be_evicted(&self, blob: &str) -> Result<bool, StoreError> {
        for kind in ["redaction", "undo"] {
            for record in self.list(Some(kind))? {
                let record = match record {
                    Ok(v) => v,
                    Err(StoreError::Corrupt { .. }) => return Ok(true),
                    Err(StoreError::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                if evicted_by(&record).any(|oid| oid == blob) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Compare objects with what is stored. Only when `locked` may a copy take the place of
    /// another one that was chosen by who vouches for it.
    fn choose<'a>(
        &self,
        items: &[Item<'a>],
        evicted: &HashSet<String>,
        locked: bool,
    ) -> Result<Choice<'a>, StoreError> {
        let mut results = Vec::with_capacity(items.len());
        let mut fresh: Vec<Fresh> = Vec::new();
        let mut logged = Vec::new();
        let mut staged: HashMap<&str, usize> = HashMap::new();
        let judge = Judge::new(self);
        for &(at, p) in items {
            let path = self.path_for(&p.oid)?;
            let again = staged.get(p.oid.as_str()).copied();
            let existed = again.is_some() || self.has(&p.oid)?;
            let mut unreadable = false;
            if let Some(i) = again {
                if judge.supersedes(p, &fresh[i].object.value)? {
                    fresh[i].object = p;
                    fresh[i].bytes = encode_cbor(&p.value)?;
                }
            } else {
                // Read before comparing: if another copy comes in between, that one is compared,
                // and it is no worse than this. One that was not there is not compared at all.
                let old = match existed && locked {
                    true => read_opt(&path)?,
                    false => None,
                };
                let standing = match existed {
                    true => self.standing(p, &judge, evicted)?,
                    false => Standing::Wanted,
                };
                if standing == Standing::Wanted {
                    staged.insert(&p.oid, fresh.len());
                    fresh.push(Fresh {
                        object: p,
                        path,
                        bytes: encode_cbor(&p.value)?,
                        old,
                        exists: existed,
                    });
                }
                unreadable = standing == Standing::Unreadable;
            }
            results.push((
                at,
                Put {
                    oid: p.oid.clone(),
                    existed,
                    replaced: false,
                    unreadable,
                    refused: None,
                },
            ));
            if !existed {
                logged.push((at, p));
            }
        }
        Ok(Choice {
            results,
            fresh,
            logged,
        })
    }

    /// Group commit of objects of one part of [`write_order`]. Order is the contract: readers
    /// trust every op-log line to resolve, so the logs are appended only once every body is
    /// durable.
    ///
    /// `evicted` holds the blobs that the redactions and undos of the whole call name.
    fn write_chunk(
        &self,
        chunk: &[&Prepared],
        evicted: &HashSet<String>,
        at: &mut impl FnMut(Moment),
    ) -> Result<Vec<Put>, StoreError> {
        let mut results = vec![None; chunk.len()];
        let mut left: Vec<Item> = chunk.iter().copied().enumerate().collect();
        let mut replaced: HashSet<String> = HashSet::new();
        let mut locked = false;
        while let Some((_, first)) = left.first() {
            let round = match first.needs_lock() || locked {
                true => self.place_copies(&left, evicted, at)?,
                false => self.place(&left, evicted, at)?,
            };
            // What the first round leaves are better copies of objects that are stored.
            locked = true;
            // What is in place has to reach the logs before anything else is waited for: coming
            // again, it would count as logged.
            let rest = round.rest;
            let placed = round.choice.fresh.iter().filter(|f| f.exists);
            let placed = placed.map(|f| &f.object.oid);
            let placed: Vec<&String> = placed.filter(|oid| !rest.contains(*oid)).collect();
            let mut logged = round.choice.logged;
            logged.retain(|(_, p)| !rest.contains(&p.oid));
            self.log(&round.shards, &logged)?;
            // Where there are copies to choose from, this is done as each goes in place.
            let repaired = placed.iter().filter(|oid| !needs_roots(oid));
            self.log_again(repaired.map(|oid| oid.as_str()))?;
            replaced.extend(placed.into_iter().cloned());
            round.result?;
            if !round.doubtful.is_empty() {
                // If this lock is lost too, the next pack looks again.
                self.uncover(&self.lock_copies()?, &round.doubtful)?;
            }
            for (at, put) in round.choice.results {
                results[at] = Some(put);
            }
            left.retain(|(_, p)| rest.contains(&p.oid));
        }
        let mut results: Vec<Put> = results.into_iter().flatten().collect();
        for put in &mut results {
            put.replaced = replaced.contains(&put.oid);
        }
        Ok(results)
    }

    /// Append objects that were not stored before to the logs, after making their entries in `shards` durable.
    fn log(&self, shards: &HashSet<PathBuf>, objects: &[Item]) -> Result<(), StoreError> {
        for s in shards {
            self.disk.sync_dir(s)?;
        }
        let ops: String = objects
            .iter()
            .filter(|(_, p)| p.value.str_field("type") == Some("operation"))
            .map(|(_, p)| op_log_line(&p.oid, &p.value))
            .collect();
        if !ops.is_empty() {
            self.disk.append(&self.root.join("oplog"), &ops)?;
        }
        let all: String = objects
            .iter()
            .map(|(_, p)| format!("{}\n", p.oid))
            .collect();
        if !all.is_empty() {
            self.disk.append(&self.root.join("objlog"), &all)?;
        }
        Ok(())
    }

    /// Put objects other than memberships and redactions in place, without the lock. Of the signed
    /// ones only those that are not stored yet, which need not wait for a pack then: the others are
    /// left to [`place_copies`](Self::place_copies) if they are better than what is there.
    ///
    /// A signed one only goes where there is no copy. There is none if the object was never
    /// stored, or if it is in a pack, because nothing takes a loose copy away before a pack has
    /// one. So looking for it in the packs afterwards tells whether this one may shadow a better
    /// one.
    fn place<'a>(
        &self,
        items: &[Item<'a>],
        evicted: &HashSet<String>,
        at: &mut impl FnMut(Moment),
    ) -> Result<Round<'a>, StoreError> {
        let choice = self.choose(items, evicted, false)?;
        let shards = self.make_shards(&choice)?;
        at(Moment::PlacingFirst);
        let placed = in_parallel(&choice.fresh, |f| match f.object.may_be_signed() {
            true => Ok(!f.exists && self.disk.stage(&f.path, &f.bytes)?.publish_new()?),
            false => self.disk.replace(&f.path, &f.bytes).map(|()| true),
        })?;
        let (mut rest, mut new) = (HashSet::new(), Vec::new());
        for (f, placed) in choice.fresh.iter().zip(placed) {
            match placed {
                true if f.object.may_be_signed() => new.push(f.object.oid.clone()),
                true => {}
                false => _ = rest.insert(f.object.oid.clone()),
            }
        }
        // What is in place has to reach the logs even if this fails.
        let (doubtful, result) = match self.packed_among(new) {
            Ok(oids) => (oids, Ok(())),
            Err(e) => (Vec::new(), Err(e)),
        };
        Ok(Round {
            choice,
            rest,
            shards,
            doubtful,
            result,
        })
    }

    /// Put copies of signed objects in place, as far as the lock lasts. Choosing between copies
    /// is a read and a write, and `pack` moves copies in between, so it takes the lock; and as
    /// others may take the lock from a process that was suspended, each copy goes in place right
    /// after a look at it. Whoever took it may have stored better copies of the rest, which are
    /// chosen again. The first copy of an object only goes where there is none, and any other
    /// changes places with the one there, so neither can destroy one that came after the last
    /// look.
    fn place_copies<'a>(
        &self,
        items: &[Item<'a>],
        evicted: &HashSet<String>,
        at: &mut impl FnMut(Moment),
    ) -> Result<Round<'a>, StoreError> {
        let lock = self.lock_copies()?;
        let choice = self.choose(items, evicted, true)?;
        let shards = self.make_shards(&choice)?;
        let staged = in_parallel(&choice.fresh, |f| {
            Ok((is_taken(&f.path), self.disk.stage(&f.path, &f.bytes)?))
        })?;
        let (mut placed, mut doubtful, mut result) = (0, Vec::new(), Ok(()));
        for (replaces, file) in staged {
            if !lock.renew() {
                break;
            }
            at(Moment::Renewed);
            // Refreshing takes a while itself.
            if !lock.is_held() {
                break;
            }
            at(Moment::Placing);
            let Fresh {
                object,
                old,
                exists,
                ..
            } = &choice.fresh[placed];
            let put = match replaces {
                true => self.supplant(&lock, &object.oid, file, old.as_deref()),
                false if *exists => self.cover(&object.oid, file),
                false => file.publish_new().map(|new| match new {
                    true => Supplanted::Done,
                    false => Supplanted::No,
                }),
            };
            let put = match put {
                Ok(Supplanted::No) => break,
                Ok(put) => put,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            placed += 1;
            // Still held, it was held all along, and nobody packed anything.
            if put == Supplanted::Doubtful || !lock.is_held() {
                doubtful.push(object.oid.clone());
                break;
            }
        }
        let rest = choice.fresh[placed..].iter();
        Ok(Round {
            rest: rest.map(|f| f.object.oid.clone()).collect(),
            choice,
            shards,
            doubtful,
            result,
        })
    }

    /// Where a loose copy of one of `oids` shadows a better one in a pack, take it away. Only a
    /// writer that lost its lock leaves such a copy. Returns `false` if this lock was lost before
    /// all was done.
    pub(crate) fn uncover(&self, lock: &LockGuard, oids: &[String]) -> Result<bool, StoreError> {
        let oids = oids.iter().filter(|oid| needs_roots(oid)).cloned();
        let oids = self.packed_among(oids.collect())?;
        // The memberships first: they tell which copy of the others is the better one.
        let (members, others): (Vec<_>, Vec<_>) = oids
            .into_iter()
            .partition(|oid| has_type(oid, "membership"));
        for part in [members, others] {
            let judge = Judge::new(self);
            for oid in &part {
                let path = self.path_for(oid)?;
                let (Some(old), Some(raw)) = (read_opt(&path)?, self.packed_copy(oid)?) else {
                    continue;
                };
                // What to do about a copy that cannot be read is decided when it is stored again.
                let (Ok(loose), Ok(value)) = (decode_object(&old, oid), decode_object(&raw, oid))
                else {
                    continue;
                };
                let better = Prepared {
                    oid: oid.clone(),
                    value,
                };
                if !judge.supersedes(&better, &loose)? {
                    continue;
                }
                // Without a confirmed signature in its place, nothing would tell of the damage.
                if needs_signature(oid)
                    && self.is_lost(oid, &old)
                    && !judge.confirms(oid, &better.value)?
                {
                    continue;
                }
                // Without the lock, whoever has it now may have stored or packed another copy.
                if !lock.is_held() || !self.withdraw(lock, oid, &old)? || !lock.is_held() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Create the directories that `choice` writes to.
    fn make_shards(&self, choice: &Choice) -> Result<HashSet<PathBuf>, StoreError> {
        let mut shards = HashSet::new();
        for dir in choice.fresh.iter().filter_map(|f| f.path.parent()) {
            if shards.insert(dir.to_owned()) {
                mkdir(dir)?;
            }
        }
        Ok(shards)
    }

    /// Replace the content stored at `oid` with content that does not hash to it. The one
    /// exception to content addressing, reserved for evicting redacted or purged bytes.
    pub fn overwrite_at(&self, oid: &str, obj: &Value) -> Result<(), StoreError> {
        let path = self.path_for(oid)?;
        let map = obj
            .as_obj()
            .ok_or_else(|| StoreError::Invalid("an object must be a JSON object".into()))?;
        if let Some(dir) = path.parent() {
            mkdir(dir)?; // a fresh clone may never have received the original
        }
        self.disk
            .write_atomic(&path, &encode_cbor(&with_oid(map.clone(), oid))?)
    }

    /// Delete a loose object: garbage collection of an unreachable one, or a copy that cannot be
    /// read and that a person decided to replace (see [`Put::unreadable`]).
    pub fn delete_object(&self, oid: &str) -> Result<(), StoreError> {
        if let Some(former) = self.former_path_for(oid) {
            remove(&former)?;
        }
        remove(&self.path_for(oid)?).map(drop)
    }

    /// How long ago the loose copy of `oid` was written, if there is one. For a blob that is when it
    /// was last stored, also if it was there already, as far as the time of the file could be set. A
    /// time in the future counts as now.
    pub fn loose_age(&self, oid: &str) -> Result<Option<Duration>, StoreError> {
        let path = self.loose_path(oid)?;
        match fs::symlink_metadata(&path).and_then(|found| found.modified()) {
            Ok(written) => Ok(Some(written.elapsed().unwrap_or_default())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).at(path),
        }
    }

    /// Read an object. A loose copy shadows a packed one.
    ///
    /// A record that counts only if it is signed by the key that it names is read from any place
    /// that has a right copy. If there are only others, that is an error as for a damaged object.
    /// One that needs a newer version of avcs is given even if nobody can tell who signed it:
    /// [`check_signed`](avcs_objects::verify::check_signed) does, before anything is made of it.
    pub fn get(&self, oid: &str) -> Result<Value, StoreError> {
        if let Some(record) = self.get_checked(oid)? {
            return Ok(record);
        }
        self.get_unchecked(oid)
    }

    /// Read an object that is not a record that is checked, or of which no copy can be read.
    pub(crate) fn get_unchecked(&self, oid: &str) -> Result<Value, StoreError> {
        decode_object(&self.read_raw(oid)?, oid)
    }

    /// The stored bytes of an object.
    pub(crate) fn read_raw(&self, oid: &str) -> Result<Vec<u8>, StoreError> {
        let path = self.path_for(oid)?;
        // On macOS a file can seem to be missing for a moment while it changes places with
        // another. So look twice before turning to the packs, whose copy may be a worse one.
        for _ in 0..2 {
            if let Some(raw) = read_opt(&path)? {
                return Ok(raw);
            }
        }
        if let Some(raw) = self.read_packed(oid)? {
            return Ok(raw);
        }
        let former = self.former_path_for(oid);
        let raw = former.map_or(Ok(None), |former| read_opt(&former))?;
        raw.ok_or_else(|| StoreError::NotFound(oid.to_owned()))
    }

    /// Whether an object is stored.
    pub fn has(&self, oid: &str) -> Result<bool, StoreError> {
        let path = self.path_for(oid)?;
        // Twice, for the same reason as in `read_raw`.
        let former = self.former_path_for(oid);
        Ok(path.exists()
            || self.is_packed(oid)?
            || path.exists()
            || former.is_some_and(|former| former.exists()))
    }

    /// Oids of the loose objects, by file name. A file that is not named like an object, or is not
    /// where that object is looked for, is not one; see [`strays`](Self::strays).
    pub(crate) fn loose_oids(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        for shard in names(&self.objects_dir(), true)? {
            out.extend(self.sort_dir(&self.objects_dir().join(shard))?.0);
        }
        Ok(out)
    }

    /// The oids of the objects that are stored in `dir`, and the names of the other files there
    /// that look like objects, without the extension. A copy that earlier versions put there and
    /// that is not read any more, because there is one in its place or in a pack, is neither.
    ///
    /// What counts is whether the object is found under its oid. The file system may take names
    /// for the same that are written differently, and then keeps the one that was there first.
    fn sort_dir(&self, dir: &Path) -> Result<(Vec<String>, Vec<String>), StoreError> {
        let (mut oids, mut others) = (Vec::new(), Vec::new());
        let files = names(dir, false)?;
        for name in files.iter().filter_map(|f| f.strip_suffix(".json")) {
            if self.is_superseded(name, dir)? {
                continue;
            }
            let oid = match is_oid(name) {
                true => Some(name.to_owned()).filter(|oid| self.belongs(oid, dir)),
                false => self.oid_of_alias(name, dir, &files)?,
            };
            match oid {
                Some(oid) => oids.push(oid),
                None => others.push(name.to_owned()),
            }
        }
        Ok((oids, others))
    }

    /// Whether `dir` is where earlier versions put the object `oid`, and there is a copy in its
    /// place or in a pack now.
    fn is_superseded(&self, oid: &str, dir: &Path) -> Result<bool, StoreError> {
        let former = self.former_path_for(oid);
        if former.is_none_or(|former| former.parent() != Some(dir)) {
            return Ok(false);
        }
        Ok(is_taken(&self.path_for(oid)?) || self.is_packed(oid)?)
    }

    /// Whether `dir` is where the loose copy of `oid` that is read is, under whatever name.
    fn belongs(&self, oid: &str, dir: &Path) -> bool {
        let path = self.loose_path(oid).ok();
        path.as_deref().and_then(Path::parent).is_some_and(|own| {
            let real = |dir: &Path| fs::canonicalize(dir).ok();
            own == dir || real(own).is_some_and(|own| real(dir) == Some(own))
        })
    }

    /// The object in the file `name` of `dir`, which is not named by an oid, if it is found under
    /// its oid nevertheless. `files` is what there is in `dir`.
    fn oid_of_alias(
        &self,
        name: &str,
        dir: &Path,
        files: &[String],
    ) -> Result<Option<String>, StoreError> {
        // Twice, for the same reason as in `read_raw`.
        let exists = |path: &Path| path.exists() || path.exists();
        // Saves reading the file where a name has one form only.
        if name.starts_with('.') || !exists(&dir.join(format!("{name}.json").to_uppercase())) {
            return Ok(None);
        }
        let path = dir.join(format!("{name}.json"));
        let raw = match read_opt(&path)? {
            None => read_opt(&path)?,
            raw => raw,
        };
        let Some(oid) = raw.and_then(|raw| object_in(&raw)) else {
            return Ok(None);
        };
        // If there is no file of this name and it is found, it is this one.
        let found = self.belongs(&oid, dir)
            && !files.contains(&format!("{oid}.json"))
            && exists(&self.loose_path(&oid)?);
        Ok(found.then_some(oid))
    }

    /// Files that look like objects but are not among the [`loose_oids`](Self::loose_oids): where
    /// they are under the objects directory, without the extension. Hidden files are not ours:
    /// systems add some of their own.
    pub(crate) fn strays(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        let mut dirs = vec![(self.objects_dir(), String::new())];
        while let Some((dir, prefix)) = dirs.pop() {
            for sub in names(&dir, true)? {
                dirs.push((dir.join(&sub), format!("{prefix}{sub}/")));
            }
            let others = self.sort_dir(&dir)?.1.into_iter();
            let others = others.filter(|name| !name.starts_with('.'));
            out.extend(others.map(|name| format!("{prefix}{name}")));
        }
        out.sort();
        Ok(out)
    }

    /// Every stored oid, optionally of one type.
    pub fn list_oids(&self, object_type: Option<&str>) -> Result<Vec<String>, StoreError> {
        let mut out = self.loose_oids()?;
        let loose: HashSet<String> = out.iter().cloned().collect();
        out.extend(
            self.packed_oids()?
                .into_iter()
                .filter(|o| !loose.contains(o)),
        );
        if let Some(t) = object_type {
            out.retain(|o| has_type(o, t));
        }
        Ok(out)
    }

    /// Read every object, optionally of one type, one at a time.
    pub fn list(
        &self,
        object_type: Option<&str>,
    ) -> Result<impl Iterator<Item = Result<Value, StoreError>> + '_, StoreError> {
        Ok(self
            .list_oids(object_type)?
            .into_iter()
            .map(|oid| self.get(&oid)))
    }

    /// Resolve a path inside the store for an auxiliary file.
    fn aux_path(&self, rel: &str) -> Result<PathBuf, StoreError> {
        let inside = Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        if rel.is_empty() || !inside {
            return Err(StoreError::Invalid(format!(
                "auxiliary path must stay inside the store: {rel:?}"
            )));
        }
        if is_temporary(rel) {
            return Err(StoreError::Invalid(format!(
                "auxiliary path is named like a temporary file: {rel:?}"
            )));
        }
        Ok(self.root.join(rel))
    }

    /// Atomically write a derived file (a cache, a snapshot) under the store.
    pub fn write_aux(&self, rel: &str, data: &[u8]) -> Result<(), StoreError> {
        let p = self.aux_path(rel)?;
        p.parent().map_or(Ok(()), mkdir)?;
        self.disk.write_atomic(&p, data)
    }

    /// Read a file written by [`write_aux`](Self::write_aux), or `None`.
    pub fn read_aux(&self, rel: &str) -> Result<Option<Vec<u8>>, StoreError> {
        read_opt(&self.aux_path(rel)?)
    }

    /// Remove a file written by [`write_aux`](Self::write_aux), if it is there.
    pub fn remove_aux(&self, rel: &str) -> Result<(), StoreError> {
        let p = self.aux_path(rel)?;
        match fs::remove_file(&p) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            done => done.at(&p),
        }
    }

    /// Durably append to a log under the store.
    pub fn append_aux(&self, rel: &str, line: &str) -> Result<(), StoreError> {
        let p = self.aux_path(rel)?;
        p.parent().map_or(Ok(()), mkdir)?;
        self.disk.append(&p, line)
    }
}

/// Whether two objects are the same but for what the oid does not cover.
fn same_content(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_obj(), b.as_obj()) else {
        return false;
    };
    let content = |map: &'_ Map| {
        map.len()
            - ["oid", "sig"]
                .map(|k| map.contains_key(k))
                .iter()
                .filter(|x| **x)
                .count()
    };
    content(a) == content(b)
        && a.iter()
            .all(|(k, v)| matches!(k.as_str(), "oid" | "sig") || b.get(k) == Some(v))
}

fn with_oid(mut payload: Map, oid: &str) -> Value {
    payload.insert("oid".into(), oid.into());
    Value::Obj(payload)
}

/// Decode stored bytes: CBOR, or the JSON that older stores hold.
pub(crate) fn decode_object(raw: &[u8], oid: &str) -> Result<Value, StoreError> {
    decode(raw).map_err(|e| StoreError::Corrupt {
        oid: oid.to_owned(),
        reason: e.to_string(),
    })
}

/// Where a repository's store lives: `<repo_dir>/.avcs`, or the directory named by an
/// `avcsdir: <path>` line when `.avcs` is a pointer file shared by linked working trees.
pub fn resolve_store_dir(repo_dir: &Path) -> PathBuf {
    let here = repo_dir.join(".avcs");
    if !here.is_file() {
        return here;
    }
    let Ok(raw) = fs::read(&here) else {
        return here;
    };
    let text = String::from_utf8_lossy(&raw);
    let target = text
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .filter_map(|l| l.strip_prefix("avcsdir:"))
        .map(|p| p.trim_matches([' ', '\t']))
        .find(|p| !p.is_empty());
    match target {
        // `join` keeps an absolute target as it is.
        Some(t) => normalize(&repo_dir.join(t)),
        None => here,
    }
}

/// Resolve `.` and `..` by text alone, as Node's `path.resolve` does. Letting the OS resolve
/// them instead would follow symlinks and could open a different store.
fn normalize(p: &Path) -> PathBuf {
    let absolute = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in absolute.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether `dir` holds (or points to) an initialized store.
pub fn is_repo(dir: &Path) -> bool {
    resolve_store_dir(dir).join("objects").exists()
}

/// The closest ancestor of `start`, itself included, that is a repository.
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    normalize(start)
        .ancestors()
        .find(|d| is_repo(d))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_written_after_what_approved_it() {
        let made = |text: &str| Value::from_json(text).unwrap();
        let objects = [
            made(r#"{"type":"grant"}"#),
            made(r#"{"type":"owner_list","seq":1}"#),
            made(r#"{"type":"owner_list","seq":2}"#),
            made(r#"{"type":"owner_list","seq":0}"#),
            made(r#"{"type":"owner_recovery"}"#),
            made(r#"{"type":"owner_approval"}"#),
            made(r#"{"type":"owner_request"}"#),
        ];
        let order = write_order(objects.iter()).concat();
        assert_eq!(order, [4, 5, 6, 3, 1, 2, 0]);
    }
}
