use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use avcs_core::identity::PublicKey;
use avcs_core::value::Map;
use avcs_core::{
    Value, assert_interop_safe, compute_oid, decode_cbor, encode_cbor, looks_like_cbor,
};

use crate::StoreError;
use crate::error::AtPath;
use crate::fsio::{Durability, mkdir, names, read_opt};
use crate::lock::{COPIES, LockGuard, LockOptions};
use crate::logs::op_log_line;
use crate::membership::endorsement;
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
}

/// The outcome of storing one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// The object's address.
    pub oid: String,
    /// It was already stored (or repeated within the same call), so it was not logged again.
    pub existed: bool,
}

/// An object checked, addressed and encoded, ready to write.
pub(crate) struct Prepared {
    pub(crate) oid: String,
    /// The payload with its `oid` filled in.
    pub(crate) value: Value,
}

/// What storing a chunk comes down to.
struct Choice<'a> {
    results: Vec<Put>,
    /// What to write, where, and as which bytes.
    fresh: Vec<(&'a Prepared, PathBuf, Vec<u8>)>,
    /// What the logs do not mention yet.
    logged: Vec<&'a Prepared>,
}

impl Prepared {
    fn is_membership(&self) -> bool {
        self.value.str_field("type") == Some("membership")
    }
}

impl ObjectStore {
    /// The store belonging to `repo_dir`. Touches no files; see [`init`](Self::init).
    pub fn new(repo_dir: impl AsRef<Path>) -> Self {
        Self {
            root: resolve_store_dir(repo_dir.as_ref()),
            disk: Durability::from_env(),
            packs: Mutex::new(None),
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
    /// that a membership signed by a root key replaces a copy that is not, and that a copy
    /// which can no longer be read is written again. A blob that a redaction or an undo names is
    /// left as it is: what was there may have been the mark of its eviction.
    pub fn put(&self, obj: &Value) -> Result<String, StoreError> {
        let p = Self::prepare(obj)?;
        let oid = p.oid.clone();
        self.write_chunk(&[&p])?;
        Ok(oid)
    }

    /// Store many objects, sharing the cost of making them durable.
    pub fn put_many(&self, objects: &[Value]) -> Result<Vec<Put>, StoreError> {
        let mut out = Vec::with_capacity(objects.len());
        for chunk in objects.chunks(CHUNK) {
            let prepared = chunk
                .iter()
                .map(Self::prepare)
                .collect::<Result<Vec<_>, _>>()?;
            out.extend(self.write_chunk(&prepared.iter().collect::<Vec<_>>())?);
        }
        Ok(out)
    }

    pub(crate) fn put_prepared(&self, objects: &[Prepared]) -> Result<(), StoreError> {
        for chunk in objects.chunks(CHUNK) {
            self.write_chunk(&chunk.iter().collect::<Vec<_>>())?;
        }
        Ok(())
    }

    /// Whether `new` should take the place of `old`, a copy with the same oid. A signature is
    /// not part of the oid, so copies of a membership can differ in who vouches for them.
    pub(crate) fn supersedes(&self, new: &Prepared, old: &Value) -> bool {
        let rank = |v| endorsement(&self.roots, &new.oid, v);
        new.is_membership()
            && match (rank(&new.value), rank(old)) {
                (Some(new), Some(old)) => new < old,
                (new, old) => new.is_some() && old.is_none(),
            }
    }

    /// Whether `p` has nothing to add to what is stored.
    pub(crate) fn is_settled(&self, p: &Prepared) -> Result<bool, StoreError> {
        if !self.has(&p.oid)? {
            return Ok(false);
        }
        match self.get(&p.oid) {
            Ok(old) => Ok(!self.supersedes(p, &old)),
            // A damaged copy is replaced. A damaged membership may have been one a root signed,
            // so only another of those takes its place.
            Err(StoreError::Corrupt { .. }) if p.is_membership() => {
                Ok(!self.supersedes(p, &Value::Null))
            }
            Err(StoreError::Corrupt { .. }) => {
                Ok(p.value.str_field("type") == Some("blob") && self.may_be_evicted(&p.oid)?)
            }
            // Deleted since it was found.
            Err(StoreError::NotFound(_)) => Ok(false),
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
                let purged = match record.get("purged") {
                    Some(Value::Arr(oids)) => oids.as_slice(),
                    _ => &[],
                };
                if record.str_field("blobOid") == Some(blob)
                    || purged.iter().any(|o| o.as_str() == Some(blob))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Compare a chunk with what is stored.
    fn choose<'a>(&self, chunk: &[&'a Prepared]) -> Result<Choice<'a>, StoreError> {
        let mut results = Vec::with_capacity(chunk.len());
        let mut fresh: Vec<(&Prepared, PathBuf, Vec<u8>)> = Vec::new();
        let mut logged: Vec<&Prepared> = Vec::new();
        let mut at: HashMap<&str, usize> = HashMap::new();
        for &p in chunk {
            let path = self.path_for(&p.oid)?;
            let staged = at.get(p.oid.as_str()).copied();
            let existed = staged.is_some() || self.has(&p.oid)?;
            results.push(Put {
                oid: p.oid.clone(),
                existed,
            });
            if let Some(i) = staged {
                if self.supersedes(p, &fresh[i].0.value) {
                    fresh[i] = (p, path, encode_cbor(&p.value)?);
                }
            } else if !existed || !self.is_settled(p)? {
                at.insert(&p.oid, fresh.len());
                fresh.push((p, path, encode_cbor(&p.value)?));
            }
            if !existed {
                logged.push(p);
            }
        }
        Ok(Choice {
            results,
            fresh,
            logged,
        })
    }

    /// Group commit. Order is the contract: readers trust every op-log line to resolve, so
    /// the logs are appended only once every body is durable.
    fn write_chunk(&self, chunk: &[&Prepared]) -> Result<Vec<Put>, StoreError> {
        self.write_chunk_then(chunk, || ())
    }

    /// [`write_chunk`](Self::write_chunk), calling `chosen` between choosing what to write and
    /// writing it.
    pub(crate) fn write_chunk_then(
        &self,
        chunk: &[&Prepared],
        mut chosen: impl FnMut(),
    ) -> Result<Vec<Put>, StoreError> {
        // Choosing between copies is a read and a write; `pack` moves copies in between.
        let locked = chunk.iter().any(|p| p.is_membership());
        let (
            _lock,
            Choice {
                results,
                fresh,
                logged,
            },
        ) = loop {
            let lock = locked.then(|| self.lock_copies()).transpose()?;
            let choice = self.choose(chunk)?;
            if choice.fresh.is_empty() {
                return Ok(choice.results);
            }
            chosen();
            // Whoever took the lock meanwhile may have stored a better copy.
            if lock.as_ref().is_none_or(LockGuard::renew) {
                break (lock, choice);
            }
        };

        let shards: HashSet<&Path> = fresh.iter().filter_map(|(_, p, _)| p.parent()).collect();
        for s in &shards {
            mkdir(s)?;
        }
        std::thread::scope(|scope| {
            let workers: Vec<_> = fresh
                .chunks(fresh.len().div_ceil(PARALLEL))
                .map(|part| {
                    scope.spawn(move || {
                        part.iter()
                            .try_for_each(|(_, path, bytes)| self.disk.replace(path, bytes))
                    })
                })
                .collect();
            workers.into_iter().try_for_each(|w| {
                w.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
        })?;
        for s in &shards {
            self.disk.sync_dir(s)?;
        }

        let ops: String = logged
            .iter()
            .filter(|p| p.value.str_field("type") == Some("operation"))
            .map(|p| op_log_line(&p.oid, &p.value))
            .collect();
        if !ops.is_empty() {
            self.disk.append(&self.root.join("oplog"), &ops)?;
        }
        let all: String = logged.iter().map(|p| format!("{}\n", p.oid)).collect();
        if !all.is_empty() {
            self.disk.append(&self.root.join("objlog"), &all)?;
        }
        Ok(results)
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

    /// Delete a loose object. For garbage collection of unreachable objects only.
    pub fn delete_object(&self, oid: &str) -> Result<(), StoreError> {
        let path = self.path_for(oid)?;
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e).at(path),
            _ => Ok(()),
        }
    }

    /// Read an object. A loose copy shadows a packed one.
    pub fn get(&self, oid: &str) -> Result<Value, StoreError> {
        decode_object(&self.read_raw(oid)?, oid)
    }

    /// The stored bytes of an object.
    pub(crate) fn read_raw(&self, oid: &str) -> Result<Vec<u8>, StoreError> {
        let path = self.path_for(oid)?;
        if let Some(raw) = read_opt(&path)? {
            return Ok(raw);
        }
        if let Some(raw) = self.read_packed(oid)? {
            return Ok(raw);
        }
        Err(StoreError::NotFound(oid.to_owned()))
    }

    /// Whether an object is stored.
    pub fn has(&self, oid: &str) -> Result<bool, StoreError> {
        Ok(self.path_for(oid)?.exists() || self.is_packed(oid)?)
    }

    /// Oids of the loose objects, by file name, without reading them.
    pub(crate) fn loose_oids(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        for shard in names(&self.objects_dir(), true)? {
            for file in names(&self.objects_dir().join(shard), false)? {
                out.extend(file.strip_suffix(".json").map(str::to_owned));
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
