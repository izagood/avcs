use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use avcs_core::identity::PublicKey;
use avcs_core::value::Map;
use avcs_core::{
    Value, assert_interop_safe, compute_oid, decode_cbor, encode_cbor, looks_like_cbor,
};

use crate::StoreError;
use crate::fsio::{Durability, Swaps, is_taken, is_temporary, mkdir, names, read_opt};
use crate::leftovers::{Supplanted, remove};
use crate::lock::{COPIES, LockGuard, LockOptions};
use crate::logs::op_log_line;
use crate::membership::{Admins, backing, endorsement};
use crate::pack::PackIndex;

/// Objects per group commit; bounds what a crash between body and log can leave behind.
const CHUNK: usize = 128;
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
}

/// The outcome of storing one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// The object's address.
    pub oid: String,
    /// It was already stored (or repeated within the same call), so it was not logged again.
    pub existed: bool,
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
    /// How many of `choice.fresh` are in place, counted from the first.
    placed: usize,
    /// The directories with new entries.
    shards: HashSet<PathBuf>,
    /// The last one in place, if the lock was gone by then or there was another copy than the one
    /// looked at: a better copy may have come and gone into a pack since, and would be shadowed
    /// now.
    doubtful: Option<String>,
    /// Why it stopped, if not for the lock.
    result: Result<(), StoreError>,
}

/// A point in storing a membership or a redaction, for tests to step in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moment {
    /// The lock was refreshed.
    Renewed,
    /// The lock was still held, and the copy goes in place next.
    Placing,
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

/// The order to store objects of these types in, as chunks of their indices. What a membership
/// decides comes after it: a redaction must not get in when a revocation did not, and which copy
/// of it to keep depends on who is an admin.
fn write_order<'t>(types: impl Iterator<Item = Option<&'t str>>) -> Vec<Vec<usize>> {
    let [mut others, mut members, mut redactions] = [vec![], vec![], vec![]];
    for (at, kind) in types.enumerate() {
        match kind {
            Some("membership") => members.push(at),
            Some("redaction") => redactions.push(at),
            _ => others.push(at),
        }
    }
    [others, members, redactions]
        .iter()
        .flat_map(|part| part.chunks(CHUNK).map(<[usize]>::to_vec))
        .collect()
}

/// Put results back in the order of the objects. Of several copies of one object the last
/// tells whether it can be read now.
fn in_place(mut results: Vec<(usize, Put)>) -> Vec<Put> {
    results.sort_unstable_by_key(|(at, _)| *at);
    let mut puts: Vec<Put> = results.into_iter().map(|(_, put)| put).collect();
    let last = puts.iter().map(|p| (p.oid.clone(), p.unreadable));
    let last: HashMap<String, bool> = last.collect();
    for put in puts.iter_mut().filter(|p| p.unreadable) {
        put.unreadable = last[&put.oid];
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

    /// Whether it matters which copy of the object is kept: a signature is not part of the oid,
    /// so copies can differ in who vouches for them.
    fn has_copies(&self) -> bool {
        self.is_redaction() || self.value.str_field("type") == Some("membership")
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

    /// `None` if a membership cannot be read: it could be a revocation.
    fn admins(&self) -> Result<Option<&Admins>, StoreError> {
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
            Some("redaction") => {
                if new.value == *old || new.value.get("sig").is_none() {
                    return Ok(false);
                }
                let admins = self.admins()?;
                let rank = |v| backing(admins, "redaction", &new.oid, v);
                Ok(rank(&new.value) > rank(old))
            }
            _ => Ok(false),
        }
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

impl ObjectStore {
    /// The store belonging to `repo_dir`. Touches no files; see [`init`](Self::init).
    pub fn new(repo_dir: impl AsRef<Path>) -> Self {
        Self {
            root: resolve_store_dir(repo_dir.as_ref()),
            disk: Durability::from_env(),
            packs: Mutex::new(None),
            swaps: Swaps::default(),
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
        let one_segment = !oid.is_empty()
            && !oid.starts_with('.')
            && !oid.contains(|c: char| matches!(c, '/' | '\\' | ':') || c.is_control());
        // The shard is the first two characters after the type prefix.
        let hex = oid.split_once('_').map_or(oid, |(_, h)| h);
        let shard = hex
            .get(..2)
            .unwrap_or(if hex.is_empty() { "00" } else { hex });
        if !one_segment || shard.starts_with('.') {
            return Err(StoreError::InvalidOid(oid.to_owned()));
        }
        Ok(self.objects_dir().join(shard).join(format!("{oid}.json")))
    }

    /// Check, address and encode an object. This is the only way into the store, so the
    /// interop gate has no bypass.
    pub(crate) fn prepare(obj: &Value) -> Result<Prepared, StoreError> {
        let invalid = |m: &str| StoreError::Invalid(m.to_owned());
        let map = obj
            .as_obj()
            .ok_or_else(|| invalid("an object must be a JSON object"))?;
        let kind = obj
            .str_field("type")
            .ok_or_else(|| invalid("an object needs a string `type`"))?;
        let mut payload = map.clone();
        payload.remove("oid"); // recomputed: a forged oid lands at its own address
        let payload = Value::Obj(payload);
        assert_interop_safe(&payload, kind)?;
        let Value::Obj(payload) = payload else {
            return Err(invalid("an object must be a JSON object"));
        };
        let oid = compute_oid(kind, &payload)?;
        Ok(Prepared {
            value: with_oid(payload, &oid),
            oid,
        })
    }

    /// Store an object and return its oid. Storing the same content again is a no-op, except
    /// that a membership signed by a root key, or a redaction signed by an admin, replaces a copy
    /// that is not, and that a copy which can no longer be read is written again. A blob that a
    /// redaction or an undo names is left as it is: what was there may have been the mark of its
    /// eviction. If the object cannot be read after all this, the error is
    /// [`StoreError::Unreadable`]; [`Put::unreadable`] tells what to do then.
    pub fn put(&self, obj: &Value) -> Result<String, StoreError> {
        let p = Self::prepare(obj)?;
        let puts = self.write_chunk(&[&p], &HashSet::new(), &mut |_| ())?;
        match puts.into_iter().any(|r| r.unreadable) {
            true => Err(StoreError::Unreadable(p.oid)),
            false => Ok(p.oid),
        }
    }

    /// Store many objects, sharing the cost of making them durable. One that stays unreadable
    /// does not keep the others from being stored, so check [`Put::unreadable`].
    ///
    /// Memberships are stored after the rest, and redactions after those: if a membership cannot
    /// be stored, no redaction is.
    ///
    /// Until the memberships are there, nobody can tell which copy of a redaction an admin
    /// signed. The first one with a signature is kept then, and
    /// [`Redactions::refused`](crate::redaction::Redactions::refused) names those to get again.
    pub fn put_many(&self, objects: &[Value]) -> Result<Vec<Put>, StoreError> {
        let mut results = Vec::with_capacity(objects.len());
        let evicted = evictions(objects);
        for chunk in write_order(objects.iter().map(|o| o.str_field("type"))) {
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
        for chunk in write_order(objects.iter().map(|p| p.value.str_field("type"))) {
            let prepared: Vec<_> = chunk.iter().map(|&at| &objects[at]).collect();
            let puts = self.write_chunk(&prepared, &evicted, &mut at)?;
            results.extend(chunk.into_iter().zip(puts));
        }
        Ok(in_place(results))
    }

    /// Compare `p` with what is stored. `evicted` holds the blobs that the redactions and undos
    /// stored in the same call name.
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
        match self.get(&p.oid) {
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
    fn may_be_evicted(&self, blob: &str) -> Result<bool, StoreError> {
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

    /// Compare objects with what is stored.
    fn choose<'a>(
        &self,
        items: &[Item<'a>],
        evicted: &HashSet<String>,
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
                let old = match existed && p.has_copies() {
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
                    });
                }
                unreadable = standing == Standing::Unreadable;
            }
            results.push((
                at,
                Put {
                    oid: p.oid.clone(),
                    existed,
                    unreadable,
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

    /// Group commit of objects of which all have copies to choose from, or none; see
    /// [`Prepared::has_copies`]. Order is the contract: readers trust every op-log line to
    /// resolve, so the logs are appended only once every body is durable.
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
        while let Some((_, first)) = left.first() {
            let round = match first.has_copies() {
                true => self.place_copies(&left, evicted, at)?,
                false => self.place(&left, evicted)?,
            };
            // What is in place has to reach the logs before anything else is waited for: coming
            // again, it would count as logged.
            let rest: HashSet<&str> = round.choice.fresh[round.placed..]
                .iter()
                .map(|f| f.object.oid.as_str())
                .collect();
            let mut logged = round.choice.logged;
            logged.retain(|(_, p)| !rest.contains(p.oid.as_str()));
            self.log(&round.shards, &logged)?;
            round.result?;
            if let Some(oid) = round.doubtful {
                // If this lock is lost too, the next pack looks again.
                self.uncover(&self.lock_copies()?, &[oid])?;
            }
            for (at, put) in round.choice.results {
                results[at] = Some(put);
            }
            left.retain(|(_, p)| rest.contains(p.oid.as_str()));
        }
        Ok(results.into_iter().flatten().collect())
    }

    /// Append objects to the logs, after making their entries in `shards` durable.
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

    /// Put objects other than memberships and redactions in place.
    fn place<'a>(
        &self,
        items: &[Item<'a>],
        evicted: &HashSet<String>,
    ) -> Result<Round<'a>, StoreError> {
        let choice = self.choose(items, evicted)?;
        let shards = self.make_shards(&choice)?;
        in_parallel(&choice.fresh, |f| self.disk.replace(&f.path, &f.bytes))?;
        Ok(Round {
            placed: choice.fresh.len(),
            choice,
            shards,
            doubtful: None,
            result: Ok(()),
        })
    }

    /// Put memberships or redactions in place, as far as the lock lasts. Choosing between copies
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
        let choice = self.choose(items, evicted)?;
        let shards = self.make_shards(&choice)?;
        let staged = in_parallel(&choice.fresh, |f| {
            Ok((is_taken(&f.path), self.disk.stage(&f.path, &f.bytes)?))
        })?;
        let (mut placed, mut doubtful, mut result) = (0, None, Ok(()));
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
            let Fresh { object, old, .. } = &choice.fresh[placed];
            let put = match replaces {
                true => self.supplant(&lock, &object.oid, file, old.as_deref()),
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
                doubtful = Some(object.oid.clone());
                break;
            }
        }
        Ok(Round {
            choice,
            placed,
            shards,
            doubtful,
            result,
        })
    }

    /// Where a loose copy of one of `oids` shadows a better one in a pack, take it away. Only a
    /// writer that lost its lock leaves such a copy. Returns `false` if this lock was lost before
    /// all was done.
    pub(crate) fn uncover(&self, lock: &LockGuard, oids: &[String]) -> Result<bool, StoreError> {
        // The memberships first: they tell which copy of a redaction is the better one.
        for kind in ["membership_", "redaction_"] {
            let judge = Judge::new(self);
            for oid in oids.iter().filter(|oid| oid.starts_with(kind)) {
                let path = self.path_for(oid)?;
                let (Some(old), Some(raw)) = (read_opt(&path)?, self.read_packed(oid)?) else {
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
        remove(&self.path_for(oid)?).map(drop)
    }

    /// Read an object. A loose copy shadows a packed one.
    pub fn get(&self, oid: &str) -> Result<Value, StoreError> {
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
        self.read_packed(oid)?
            .ok_or_else(|| StoreError::NotFound(oid.to_owned()))
    }

    /// Whether an object is stored.
    pub fn has(&self, oid: &str) -> Result<bool, StoreError> {
        let path = self.path_for(oid)?;
        // Twice, for the same reason as in `read_raw`.
        Ok(path.exists() || self.is_packed(oid)? || path.exists())
    }

    /// Oids of the loose objects, by file name, without reading them. Hidden files are not ours:
    /// systems add some of their own, and no oid starts with a dot.
    pub(crate) fn loose_oids(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        for shard in names(&self.objects_dir(), true)? {
            for file in names(&self.objects_dir().join(shard), false)? {
                let oid = file.strip_suffix(".json").filter(|o| !o.starts_with('.'));
                out.extend(oid.map(str::to_owned));
            }
        }
        Ok(out)
    }

    /// Every stored oid, optionally of one type, without reading any object.
    pub fn list_oids(&self, object_type: Option<&str>) -> Result<Vec<String>, StoreError> {
        let mut out = self.loose_oids()?;
        let loose: HashSet<String> = out.iter().cloned().collect();
        out.extend(
            self.packed_oids()?
                .into_iter()
                .filter(|o| !loose.contains(o)),
        );
        if let Some(t) = object_type {
            out.retain(|o| o.strip_prefix(t).is_some_and(|r| r.starts_with('_')));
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

    /// Durably append to a log under the store.
    pub fn append_aux(&self, rel: &str, line: &str) -> Result<(), StoreError> {
        let p = self.aux_path(rel)?;
        p.parent().map_or(Ok(()), mkdir)?;
        self.disk.append(&p, line)
    }
}

fn with_oid(mut payload: Map, oid: &str) -> Value {
    payload.insert("oid".into(), oid.into());
    Value::Obj(payload)
}

/// Decode stored bytes: CBOR, or the JSON that older stores hold.
pub(crate) fn decode_object(raw: &[u8], oid: &str) -> Result<Value, StoreError> {
    let decoded = if looks_like_cbor(raw) {
        decode_cbor(raw)
    } else {
        Value::from_json(&String::from_utf8_lossy(raw))
    };
    decoded.map_err(|e| StoreError::Corrupt {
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
