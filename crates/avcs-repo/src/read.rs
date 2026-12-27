//! Reading what a repository's refs point at, and contents.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;

use avcs_core::base64::decode_lenient;
use avcs_core::weight::MIN_ITEMS;
use avcs_core::{Value, compute_oid};
use avcs_objects::{
    AnyObject, Blob, Checkpoint, Operation, OperationStatus, Policy, View, ViewQuery,
};
use avcs_reducer::policy::default_policy;
use avcs_reducer::{Limit, ReduceError};
use avcs_store::membership::Voucher;
use avcs_store::redaction::redacted_stub;
use avcs_store::{ObjectStore, StoreError};
use serde::de::DeserializeOwned;

use crate::memo::{self, Memo};
use crate::trust::Records;
use crate::{Absent, RepoError};

/// Where to read from, and whether to go on.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    store: &'a ObjectStore,
    stop: &'a dyn Fn() -> bool,
    memo: Option<&'a Memo>,
    /// The most bytes of [`Limit::ObjectBytes`], if that is less than usual.
    memory: u64,
}

impl<'a> Source<'a> {
    pub fn new(store: &'a ObjectStore) -> Self {
        Self::until(store, &|| false)
    }

    /// Fails with [`ReduceError::Stopped`] once `stop` returns true.
    pub fn until(store: &'a ObjectStore, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            store,
            stop,
            memo: None,
            memory: u64::MAX,
        }
    }

    /// The same, where each operation is [read](read_operation) from the store once, as far as
    /// `memo` has room.
    pub fn with(self, memo: &'a Memo) -> Self {
        let memo = Some(memo);
        Self { memo, ..self }
    }

    /// The same, but what is held of the objects may take up `memory` bytes at most.
    pub fn within(self, memory: u64) -> Self {
        Self { memory, ..self }
    }

    /// Counts what is held of the objects.
    pub fn held(self) -> Meter {
        let mut held = Meter::new(Limit::ObjectBytes);
        held.max = held.max.min(self.memory);
        held
    }

    pub fn stop(self) -> &'a dyn Fn() -> bool {
        self.stop
    }

    /// Called before everything that is read, as well as in work that reads nothing.
    pub fn go_on(self) -> Result<(), RepoError> {
        match (self.stop)() {
            true => Err(ReduceError::Stopped.into()),
            false => Ok(()),
        }
    }

    /// The oids of type `kind` in an order that does not depend on how they are stored. Where
    /// reading them exceeds a limit, the error is the same everywhere.
    pub fn oids(self, kind: &str) -> Result<Vec<String>, RepoError> {
        let mut oids = self.store.list_oids(Some(kind))?;
        oids.sort_unstable();
        Ok(oids)
    }

    /// Whether the object `oid` is stored. What is no oid is not.
    pub fn has(self, oid: &str) -> Result<bool, RepoError> {
        self.go_on()?;
        Ok(if_present(self.store.has(oid))?.unwrap_or(false))
    }
}

impl Deref for Source<'_> {
    type Target = ObjectStore;

    fn deref(&self) -> &ObjectStore {
        self.store
    }
}

/// `obj`, stored as `oid`, as the type it says it has.
///
/// Its oid does not cover the fields `oid` and `sig`, so they say nothing about whether the object
/// has the right form. If they do not have theirs, it is read as one without them. Whether
/// somebody signed it has to be told from `obj`.
pub(crate) fn typed<T: DeserializeOwned>(oid: &str, obj: &Value) -> Result<T, RepoError> {
    let read = obj.to_typed().or_else(|e| match obj {
        Value::Obj(fields) if UNCOVERED.iter().any(|f| fields.contains_key(*f)) => {
            let covered = fields
                .iter()
                .filter(|(k, _)| !UNCOVERED.contains(&k.as_str()));
            let covered = covered.map(|(k, v)| (k.clone(), v.clone())).collect();
            Value::Obj(covered).to_typed()
        }
        _ => Err(e),
    });
    read.map_err(|e| RepoError::malformed(oid, e))
}

/// The fields that [`compute_oid`] leaves out.
const UNCOVERED: [&str; 2] = ["oid", "sig"];

/// Read the object `oid`, which has to be of type `kind`.
pub(crate) fn read_typed<T: DeserializeOwned>(
    store: Source,
    oid: &str,
    kind: &str,
) -> Result<T, RepoError> {
    as_typed(oid, &read(store, oid)?, kind)
}

/// Read the object `oid`. One that is stored in a form that is not read here is
/// [malformed](RepoError::Malformed): it is the same wherever it is stored.
pub(crate) fn read(store: Source, oid: &str) -> Result<Value, RepoError> {
    store.go_on()?;
    get(store, oid)
}

fn get(store: Source, oid: &str) -> Result<Value, RepoError> {
    match store.get(oid) {
        Err(e @ StoreError::Corrupt { .. }) => Err(match store.unread(oid)? {
            Some(reason) => RepoError::malformed(oid, reason),
            None => e.into(),
        }),
        got => Ok(got?),
    }
}

/// [`read`] what an operation or a checkpoint names as an operation.
pub(crate) fn read_operation(store: Source, oid: &str) -> Result<memo::Operation, RepoError> {
    store.go_on()?;
    memo::Operation::read(store.memo, oid, || get(store, oid))
}

/// `obj`, stored as `oid`, which has to be of type `kind`.
pub(crate) fn as_typed<T: DeserializeOwned>(
    oid: &str,
    obj: &Value,
    kind: &str,
) -> Result<T, RepoError> {
    if obj.str_field("type") != Some(kind) {
        return Err(RepoError::malformed(oid, format!("not a {kind}")));
    }
    typed(oid, obj)
}

/// `None` in place of an object that is not there, or cannot be because `oid` is not one.
pub(crate) fn if_present<T>(got: Result<T, impl Into<RepoError>>) -> Result<Option<T>, RepoError> {
    match got.map_err(Into::into) {
        Ok(found) => Ok(Some(found)),
        Err(RepoError::Store(StoreError::NotFound(_) | StoreError::InvalidOid(_))) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The view `name`. Every repository has `main`, also before it is stored; nothing is written.
pub fn get_view(store: &ObjectStore, name: &str) -> Result<View, RepoError> {
    if let Some(oid) = store.get_ref(&format!("view:{name}"))? {
        return read_typed(Source::new(store), &oid, "view");
    }
    if name != "main" {
        return Err(RepoError::NoSuchView(name.to_owned()));
    }
    Ok(View {
        name: name.to_owned(),
        query: ViewQuery {
            include_statuses: vec![OperationStatus::Accepted],
            intent_oids: None,
            session_oids: None,
            exclude_ops: None,
            line: None,
            extra: Default::default(),
        },
        created_at: String::new(),
        base_view_oid: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    })
}

/// The policy in force: the one the repository has set, or the default.
pub fn active_policy(store: &ObjectStore) -> Result<Policy, RepoError> {
    match store.get_ref("policy")? {
        Some(oid) => read_typed(Source::new(store), &oid, "policy"),
        None => Ok(default_policy("")),
    }
}

/// The ref to the names of the landed workspaces, and the lock for changing it.
pub(crate) const LANDED: &str = "workspaces.landed";

/// The workspaces whose operations have joined their line.
pub fn landed_workspaces(store: &ObjectStore) -> Result<BTreeSet<String>, RepoError> {
    landed(Source::new(store))
}

/// The workspaces that operations were made in. There is nothing else that a workspace is stored as.
pub fn workspace_names(store: &ObjectStore) -> Result<BTreeSet<String>, RepoError> {
    let mut names = BTreeSet::new();
    for op in store.list(Some("operation"))? {
        let op = op?;
        let name = op.str_field("workspace").filter(|n| !n.is_empty());
        names.extend(name.map(str::to_owned));
    }
    Ok(names)
}

/// [`landed_workspaces`], as far as `store` goes on.
pub(crate) fn landed(store: Source) -> Result<BTreeSet<String>, RepoError> {
    let Some(oid) = store.get_ref(LANDED)? else {
        return Ok(BTreeSet::new());
    };
    let (content, _) = Contents::default().read(store, &oid, |_| Ok(()))?;
    serde_json::from_slice(&content).map_err(|e| RepoError::malformed(&oid, e))
}

/// Whether `oid` can be that of an object of type `kind`.
pub(crate) fn is_oid_of(kind: &str, oid: &str) -> bool {
    let hex = oid.strip_prefix(kind).and_then(|o| o.strip_prefix('_'));
    hex.is_some_and(|h| h.len() == 32 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Fail unless `obj` is what `oid` stands for.
pub(crate) fn check_oid(oid: &str, obj: &Value) -> Result<(), RepoError> {
    let kind = obj.str_field("type").unwrap_or_default();
    match obj.as_obj().map(|m| compute_oid(kind, m)) {
        Some(Ok(actual)) if actual == oid => Ok(()),
        _ => Err(RepoError::Mismatch(oid.to_owned())),
    }
}

/// The operations that `heads` were built on, and `heads` themselves, as far as they are stored.
/// Only operations are built on something, so whatever else is named is left out. If `checked`,
/// each has to be what its oid stands for. The operations in `known`, a result of this function,
/// are left out.
pub(crate) fn closure(
    store: Source,
    heads: impl IntoIterator<Item = String>,
    checked: bool,
    known: &HashSet<String>,
) -> Result<HashSet<String>, RepoError> {
    let mut seen = HashSet::new();
    let mut todo: Vec<String> = Vec::new();
    // Most operations name what others do, so what is known is not even copied.
    let mut look = |oid: &str, todo: &mut Vec<String>| {
        if is_oid_of("operation", oid) && !seen.contains(oid) && !known.contains(oid) {
            seen.insert(oid.to_owned());
            todo.push(oid.to_owned());
        }
    };
    heads.into_iter().for_each(|oid| look(&oid, &mut todo));
    while let Some(oid) = todo.pop() {
        if let Some(op) = if_present(read_operation(store, &oid))? {
            if checked {
                op.check(&oid)?;
            }
            deps(&op).for_each(|dep| look(dep, &mut todo));
        }
    }
    Ok(seen)
}

/// Every operation that is part of the protected head of `view`, and every other one that is part
/// of the head of another view. If `head` is given, it is taken for the former. With `unusable`,
/// what cannot be read of the latter is added there instead of being an error.
pub(crate) fn protected(
    store: Source,
    view: &str,
    head: Option<&HashSet<String>>,
    mut unusable: Option<&mut Vec<Absent>>,
) -> Result<[HashSet<String>; 2], RepoError> {
    let (mut own, mut others) = (Vec::new(), Vec::new());
    for (name, oid) in store.list_refs()? {
        if let Some(of) = name.strip_prefix("head:") {
            if of == view {
                if head.is_none() {
                    own.extend(checkpoint(store, &oid)?.head_ops);
                }
                continue;
            }
            match (checkpoint(store, &oid), &mut unusable) {
                (Err(e), Some(unusable)) if is_unusable(&e) => {
                    unusable.push(Absent {
                        named_by: name,
                        oid,
                    });
                }
                (head, _) => others.push((oid, head?.head_ops)),
            }
        }
    }
    let own = match head {
        Some(head) => head.clone(),
        None => closure(store, own, true, &HashSet::new())?,
    };
    let others = match unusable {
        Some(unusable) => usable_closure(store, others, &own, unusable)?,
        None => {
            let ops = others.into_iter().flat_map(|(_, ops)| ops);
            closure(store, ops, true, &own)?
        }
    };
    Ok([own, others])
}

/// [`closure`] of `heads`, checkpoints with their operations, where each operation has to be what its
/// oid stands for. One that is not, or that cannot be read, is added to `unusable` and not
/// followed.
fn usable_closure(
    store: Source,
    heads: Vec<(String, Vec<String>)>,
    known: &HashSet<String>,
    unusable: &mut Vec<Absent>,
) -> Result<HashSet<String>, RepoError> {
    let mut seen = HashSet::new();
    // Each with what names it.
    let mut todo: Vec<(Rc<str>, String)> = Vec::new();
    let mut look = |by: &Rc<str>, oid: &str, todo: &mut Vec<_>| {
        if is_oid_of("operation", oid) && !seen.contains(oid) && !known.contains(oid) {
            seen.insert(oid.to_owned());
            todo.push((by.clone(), oid.to_owned()));
        }
    };
    for (head, ops) in heads {
        let by: Rc<str> = head.into();
        ops.iter().for_each(|op| look(&by, op, &mut todo));
    }
    while let Some((by, oid)) = todo.pop() {
        let op = if_present(read_operation(store, &oid)).and_then(|op| {
            op.iter().try_for_each(|op| op.check(&oid))?;
            Ok(op)
        });
        match op {
            Err(e) if is_unusable(&e) => unusable.push(Absent {
                named_by: by.to_string(),
                oid,
            }),
            op => {
                if let Some(op) = op? {
                    let by: Rc<str> = oid.into();
                    deps(&op).for_each(|dep| look(&by, dep, &mut todo));
                }
            }
        }
    }
    Ok(seen)
}

/// Whether `e` says that an object is not here, or that nothing can be done with this copy of it.
pub(crate) fn is_unusable(e: &RepoError) -> bool {
    use StoreError::{Corrupt, InvalidOid, NotFound};
    match e {
        RepoError::Malformed { .. } | RepoError::Mismatch(_) => true,
        RepoError::Store(e) => matches!(e, NotFound(_) | InvalidOid(_) | Corrupt { .. }),
        _ => false,
    }
}

/// The checkpoint `oid`, which has to be what its oid stands for.
pub(crate) fn checkpoint(store: Source, oid: &str) -> Result<Checkpoint, RepoError> {
    let obj = read(store, oid)?;
    check_oid(oid, &obj)?;
    as_typed(oid, &obj, "checkpoint")
}

/// The operations that `op` was built on.
pub(crate) fn deps(op: &Value) -> impl Iterator<Item = &str> {
    let deps = match op.get("causalDeps") {
        Some(Value::Arr(deps)) => deps.as_slice(),
        _ => &[],
    };
    deps.iter().filter_map(Value::as_str)
}

/// About how many bytes the list `names` takes up, with what it takes to work with it: 96 for the oid
/// of an operation.
pub(crate) fn size_of_names(names: &[String]) -> u64 {
    const EACH: usize = size_of::<String>() + 30;
    names.iter().map(|n| (EACH + n.len()) as u64).sum()
}

/// About how many bytes a text of `len` bytes takes up besides the [`String`] itself. Whatever is
/// allocated takes a few bytes more than were asked for, and no less than 32.
fn text(len: usize) -> u64 {
    match len {
        0 => 0,
        len => (len as u64 + 8).next_multiple_of(16).max(32),
    }
}

/// About how many bytes `v` takes up in memory. Encoded it can be hundreds of times smaller.
pub(crate) fn footprint(v: &Value) -> u64 {
    const VALUE: u64 = size_of::<Value>() as u64;
    /// The least a map with entries takes, and the most it takes for each once there are many.
    const NODE: u64 = 640;
    const ENTRY: u64 = 128;
    VALUE
        + match v {
            Value::Null | Value::Bool(_) | Value::Num(_) => 0,
            Value::Str(s) => text(s.len()),
            Value::Arr(items) if items.is_empty() => 0,
            Value::Arr(items) => {
                let spare = MIN_ITEMS.saturating_sub(items.len()) as u64;
                spare * VALUE + items.iter().map(footprint).sum::<u64>()
            }
            Value::Obj(map) if map.is_empty() => 0,
            Value::Obj(map) => {
                let entries = map.iter().map(|(k, v)| text(k.len()) + footprint(v));
                NODE.max(ENTRY * map.len() as u64) + entries.sum::<u64>()
            }
        }
}

/// Counts something against a limit.
pub(crate) struct Meter {
    limit: Limit,
    pub max: u64,
    sum: u64,
}

/// The most that is allowed.
#[cfg(not(test))]
pub(crate) fn max_of(limit: Limit) -> u64 {
    limit.max()
}

#[cfg(test)]
thread_local! {
    /// A limit that is another one in the tests of this thread.
    pub(crate) static OTHER_MAX: std::cell::Cell<Option<(Limit, u64)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn max_of(limit: Limit) -> u64 {
    let other = OTHER_MAX.get().filter(|(other, _)| *other == limit);
    other.map_or(limit.max(), |(_, max)| max)
}

impl Meter {
    pub fn new(limit: Limit) -> Self {
        Self {
            limit,
            max: max_of(limit),
            sum: 0,
        }
    }

    /// Whether [`add`](Self::add) would fail.
    pub fn is_over_with(&self, more: u64) -> bool {
        self.sum.saturating_add(more) > self.max
    }

    /// How much it was so far.
    pub fn sum(&self) -> u64 {
        self.sum
    }

    pub fn add(&mut self, more: u64) -> Result<(), RepoError> {
        self.sum = self.sum.saturating_add(more);
        let (limit, max, actual) = (self.limit, self.max, self.sum);
        if actual > max {
            return Err(ReduceError::LimitExceeded { limit, max, actual }.into());
        }
        Ok(())
    }
}

/// Contents read so far, by the oid of the blob.
pub(crate) struct Contents {
    pub blobs: HashMap<String, Vec<u8>>,
    /// About how many bytes each of them takes up.
    sizes: HashMap<String, u64>,
    /// The blobs that are malformed, or have a part that is.
    malformed: HashSet<String>,
    /// The blobs that have not arrived, or have a part that has not, and which blob that is.
    missing: HashMap<String, String>,
    read: Meter,
}

/// What became of the contents that an operation names.
pub(crate) enum Reading {
    /// They were read.
    Read,
    /// One is malformed.
    Malformed,
    /// One has not arrived, for lack of this blob.
    Missing(String),
}

/// The least that reading one part of a content counts for. Parts are 64 KiB, except for the last,
/// but a few objects can name a small one any number of times.
const LEAST_PART: u64 = 16 << 10;
/// What a content takes up besides its bytes: its places in the tables here and in those of the
/// reduction, with the oid.
const CONTENT: u64 = 512;
/// A content that is put together gets room for one part in so many of what it has already, so
/// that it is not moved for each part of its own.
const GROWTH: usize = 8;
/// What a blob may hold besides its data before that counts.
const BLOB_FIELDS: u64 = 4 << 10;

impl Default for Contents {
    fn default() -> Self {
        Self {
            blobs: HashMap::new(),
            sizes: HashMap::new(),
            malformed: HashSet::new(),
            missing: HashMap::new(),
            read: Meter::new(Limit::ReadBytes),
        }
    }
}

impl Contents {
    /// Read the contents that `op` names, up to the first that is malformed or has not arrived.
    /// What is kept counts as held by `records`, for `by`, who signed `op`.
    pub fn add<'a>(
        &mut self,
        records: &mut Records<'a>,
        op: &Operation,
        by: Option<Voucher<'a>>,
    ) -> Result<Reading, RepoError> {
        let store = records.store;
        for oid in [&op.body.blob_oid, &op.body.base_blob_oid] {
            let Some(oid) = oid.as_ref().filter(|oid| !oid.is_empty()) else {
                continue;
            };
            if self.malformed.contains(oid) {
                return Ok(Reading::Malformed);
            }
            if let Some(blob) = self.missing.get(oid) {
                return Ok(Reading::Missing(blob.clone()));
            }
            if let Some(&size) = self.sizes.get(oid) {
                records.hold_content(oid, size, false, by)?;
                continue;
            }
            // Nothing is counted until all of it is here, except to say whose it is that is too
            // much.
            let read = self.read(store, oid, |size| match records.held.is_over_with(size) {
                true => records.hold_content(oid, size, true, by),
                false => Ok(()),
            });
            match read {
                Ok((content, size)) => {
                    records.hold_content(oid, size, true, by)?;
                    self.sizes.insert(oid.clone(), size);
                    self.blobs.insert(oid.clone(), content);
                }
                Err(RepoError::Malformed { .. }) => {
                    self.malformed.insert(oid.clone());
                    return Ok(Reading::Malformed);
                }
                Err(RepoError::Store(StoreError::NotFound(blob))) => {
                    self.missing.insert(oid.clone(), blob.clone());
                    return Ok(Reading::Missing(blob));
                }
                Err(e @ (RepoError::Reduce(_) | RepoError::TooMuch { .. })) => return Err(e),
                Err(e) => {
                    return Err(RepoError::Content {
                        operation: op.oid.clone().unwrap_or_default(),
                        source: e.into(),
                    });
                }
            }
        }
        Ok(Reading::Read)
    }

    /// Read one content, which is not kept.
    pub fn content(&mut self, store: Source, oid: &str) -> Result<Vec<u8>, RepoError> {
        Ok(self.read(store, oid, |_| Ok(()))?.0)
    }

    /// Read the content `oid`, of at most `max` bytes, to hand it out. Each blob has to be what its
    /// oid stands for. Little more than `max` is read to find out that there is more.
    pub fn exactly(store: Source, oid: &str, max: u64) -> Result<Vec<u8>, RepoError> {
        let mut reading = Self::default();
        // The list of the parts counts too, and so does a small part for more than it is.
        let more = max.saturating_add(max / 256 + 2 * LEAST_PART);
        reading.read.max = reading.read.max.min(more);
        let whole = reading.sound(store, oid, false)?;
        let mut out = Vec::new();
        match parts(&whole) {
            None => out = decode_lenient(&whole.data),
            Some(parts) => {
                for part in parts {
                    out.extend(decode_lenient(&reading.sound(store, part, true)?.data));
                }
            }
        }
        no_longer_than(max, &out)?;
        Ok(out)
    }

    /// [`blob`](Self::blob), if this copy is what `oid` stands for.
    fn sound(&mut self, store: Source, oid: &str, part: bool) -> Result<Blob, RepoError> {
        let obj = self.object(store, oid, part)?;
        if check_oid(oid, &obj).is_err() {
            return Err(match is_redacted(store, oid, &obj)? {
                true => RepoError::Redacted(oid.to_owned()),
                false => RepoError::Mismatch(oid.to_owned()),
            });
        }
        as_blob(oid, &obj, part)
    }

    /// Read one content. Also returns about how many bytes it takes up. As soon as more of that is
    /// known, and before the memory is used, `room` is asked whether there is so much.
    fn read(
        &mut self,
        store: Source,
        oid: &str,
        mut room: impl FnMut(u64) -> Result<(), RepoError>,
    ) -> Result<(Vec<u8>, u64), RepoError> {
        let decoded = |blob: &Blob| (blob.data.len() / 4 * 3 + 3) as u64;
        let whole = self.blob(store, oid, false)?;
        let mut size = CONTENT;
        let Some(parts) = parts(&whole) else {
            size += decoded(&whole);
            room(size)?;
            let mut content = decode_lenient(&whole.data);
            content.shrink_to_fit();
            return Ok((content, size));
        };
        let mut out = Vec::new();
        for oid in parts {
            let part = self.blob(store, oid, true)?;
            size += decoded(&part);
            room(size)?;
            let part = decode_lenient(&part.data);
            if out.capacity() - out.len() < part.len() {
                out.reserve_exact(part.len().max(out.len() / GROWTH));
            }
            out.extend(part);
        }
        out.shrink_to_fit();
        Ok((out, size))
    }

    /// Read one blob, which counts for the size of its data, or of everything else in it if that
    /// is larger. A part of a content counts for [`LEAST_PART`] or more.
    ///
    /// It is malformed only if it was stored like that, which is the same wherever it is read. If
    /// it is not what its oid stands for either, this copy is damaged: [`RepoError::Mismatch`].
    fn blob(&mut self, store: Source, oid: &str, part: bool) -> Result<Blob, RepoError> {
        let obj = self.object(store, oid, part)?;
        let blob = as_blob(oid, &obj, part);
        if blob.is_err() {
            check_oid(oid, &obj)?;
        }
        blob
    }

    /// Read and count the object `oid`, which should be a blob.
    fn object(&mut self, store: Source, oid: &str, part: bool) -> Result<Value, RepoError> {
        // Such a blob will never arrive.
        if !is_oid_of("blob", oid) {
            return Err(RepoError::malformed(oid, "not the oid of a blob"));
        }
        let obj = read(store, oid)?;
        let data = obj.str_field("data").unwrap_or_default().len() as u64;
        let rest = footprint(&obj) - data;
        let bytes = (data / 4 * 3).max(rest.saturating_sub(BLOB_FIELDS));
        self.read
            .add(bytes.max(if part { LEAST_PART } else { 0 }))?;
        Ok(obj)
    }
}

fn as_blob(oid: &str, obj: &Value, part: bool) -> Result<Blob, RepoError> {
    let blob: Blob = as_typed(oid, obj, "blob")?;
    // Nothing writes such a content, and each level would multiply the parts to read.
    if part && blob.chunked == Some(true) {
        return Err(RepoError::malformed(oid, "a part that has parts itself"));
    }
    Ok(blob)
}

/// Fail if `content` has more than `max` bytes.
pub(crate) fn no_longer_than(max: u64, content: &[u8]) -> Result<(), RepoError> {
    let mut length = Meter::new(Limit::ReadBytes);
    length.max = length.max.min(max);
    length.add(content.len() as u64)
}

/// What is stored of a content. The greatest of several says how it is with all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Condition {
    /// What it was stored as, or a redaction took its place.
    Sound,
    /// It has not arrived.
    Missing,
    /// It does not have the form of a content, and never will.
    Malformed,
    /// It is not what its oid stands for.
    Damaged,
}

/// Compares contents with their oids. Each blob is read once and not kept.
#[derive(Default)]
pub(crate) struct Inspection {
    contents: HashMap<String, Condition>,
    /// The blobs that are parts, and whether they have parts themselves.
    parts: HashMap<String, (Condition, bool)>,
}

impl Inspection {
    /// Look at the content `oid` with all its parts.
    pub fn content(&mut self, store: Source, oid: &str) -> Result<Condition, RepoError> {
        if let Some(&seen) = self.contents.get(oid) {
            return Ok(seen);
        }
        let (mut condition, parts) = inspect(store, oid)?;
        for part in parts.into_iter().flatten() {
            let (of_part, nested) = match self.parts.get(&part) {
                Some(&seen) => seen,
                None => {
                    let (of_part, parts) = inspect(store, &part)?;
                    let seen = (of_part, parts.is_some());
                    self.parts.insert(part, seen);
                    seen
                }
            };
            condition = condition.max(of_part);
            if nested {
                condition = condition.max(Condition::Malformed);
            }
        }
        self.contents.insert(oid.to_owned(), condition);
        Ok(condition)
    }
}

/// Look at one blob. Also returns its parts, if it has any.
fn inspect(store: Source, oid: &str) -> Result<(Condition, Option<Vec<String>>), RepoError> {
    if !is_oid_of("blob", oid) {
        return Ok((Condition::Malformed, None));
    }
    let obj = match if_present(read(store, oid)) {
        Err(RepoError::Malformed { .. }) => return Ok((Condition::Malformed, None)),
        obj => obj?,
    };
    let Some(obj) = obj else {
        return Ok((Condition::Missing, None));
    };
    if check_oid(oid, &obj).is_err() {
        let redacted = is_redacted(store, oid, &obj)?;
        let condition = if redacted {
            Condition::Sound
        } else {
            Condition::Damaged
        };
        return Ok((condition, None));
    }
    Ok(match as_typed::<Blob>(oid, &obj, "blob") {
        Ok(blob) => (Condition::Sound, parts(&blob).map(<[String]>::to_vec)),
        Err(_) => (Condition::Malformed, None),
    })
}

/// Whether `obj` is what a stored redaction of the blob `oid` puts in its place. That it says so
/// itself is not enough. Who signed the redaction was checked when it was applied; their key may
/// have been revoked since.
fn is_redacted(store: Source, oid: &str, obj: &Value) -> Result<bool, RepoError> {
    let by = obj.str_field("redactionOid").unwrap_or_default();
    if !is_oid_of("redaction", by) {
        return Ok(false);
    }
    let Some(redaction) = if_present(read(store, by))? else {
        return Ok(false);
    };
    let reason = redaction.str_field("reason");
    let (Some(reason), Some(obj)) = (reason, obj.as_obj()) else {
        return Ok(false);
    };
    if redaction.str_field("blobOid") != Some(oid) || check_oid(by, &redaction).is_err() {
        return Ok(false);
    }
    let stub = AnyObject::from(redacted_stub(reason, by)).to_value();
    let stub = stub.map_err(|e| RepoError::malformed(by, e))?;
    let same = |stub| matches!((compute_oid("blob", stub), compute_oid("blob", obj)), (Ok(a), Ok(b)) if a == b);
    Ok(stub.as_obj().is_some_and(same))
}

/// The parts of a content that is stored in parts.
fn parts(blob: &Blob) -> Option<&[String]> {
    let parts = blob.chunks.as_deref();
    parts.filter(|_| blob.chunked == Some(true))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn store(name: &str) -> (std::path::PathBuf, ObjectStore) {
        let dir = format!("avcs-repo-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        (dir, store)
    }

    fn put(store: &ObjectStore, data: &str) -> String {
        let blob = json!({ "type": "blob", "data": data, "encoding": "base64" });
        store.put(&blob.into()).unwrap()
    }

    fn whole(store: &ObjectStore, parts: &[&String]) -> String {
        let blob = json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
            "chunks": parts });
        store.put(&blob.into()).unwrap()
    }

    fn within(max: u64) -> Contents {
        let mut contents = Contents::default();
        contents.read.max = max;
        contents
    }

    #[test]
    fn a_content_counts_each_time_it_is_held() {
        let (dir, store) = store("content");
        // As large as parts are.
        let part = put(&store, &"YWJj".repeat(20_000));
        let twice = whole(&store, &[&part, &part]);
        let content = within(120_000)
            .read(Source::new(&store), &twice, |_| Ok(()))
            .unwrap()
            .0;
        assert_eq!(content, b"abc".repeat(40_000));
        let err = within(119_999)
            .read(Source::new(&store), &twice, |_| Ok(()))
            .unwrap_err();
        assert_eq!(err.limit(), Some(Limit::ReadBytes));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_counts_for_a_least_size() {
        let (dir, store) = store("part");
        let part = put(&store, "YWJj");
        let twice = whole(&store, &[&part, &part]);
        let max = 2 * LEAST_PART;
        assert_eq!(
            within(max)
                .read(Source::new(&store), &twice, |_| Ok(()))
                .unwrap()
                .0,
            b"abcabc"
        );
        let err = within(max - 1)
            .read(Source::new(&store), &twice, |_| Ok(()))
            .unwrap_err();
        assert_eq!(err.limit(), Some(Limit::ReadBytes));
        // A content that is not in parts counts as it is.
        assert_eq!(
            within(3)
                .read(Source::new(&store), &part, |_| Ok(()))
                .unwrap()
                .0,
            b"abc"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parts_have_no_parts() {
        let (dir, store) = store("parts");
        let part = whole(&store, &[&put(&store, "YWJj")]);
        let whole = whole(&store, &[&part]);
        let err = Contents::default().read(Source::new(&store), &whole, |_| Ok(()));
        assert!(matches!(err, Err(RepoError::Malformed { oid, .. }) if oid == part));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_blob_holds_besides_its_data_counts() {
        let (dir, store) = store("fields");
        let blob = json!({ "type": "blob", "data": "YWJj", "encoding": "base64",
            "more": vec![0; 1000] });
        let blob = store.put(&blob.into()).unwrap();
        let err = within(20_000)
            .read(Source::new(&store), &blob, |_| Ok(()))
            .unwrap_err();
        assert_eq!(err.limit(), Some(Limit::ReadBytes));
        assert_eq!(
            within(40_000)
                .read(Source::new(&store), &blob, |_| Ok(()))
                .unwrap()
                .0,
            b"abc"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_meter_allows_its_maximum_and_no_more() {
        let mut meter = Meter::new(Limit::ObjectBytes);
        meter.max = 5;
        meter.add(5).unwrap();
        let err = meter.add(1).unwrap_err();
        assert_eq!(err.limit(), Some(Limit::ObjectBytes));
    }

    #[test]
    fn a_short_text_takes_more_than_its_length() {
        let texts = |n: usize| Value::Arr(vec![Value::Str("x".repeat(n)); 100]);
        let each = |n: usize| (footprint(&texts(n)) - footprint(&texts(0))) / 100;
        assert_eq!([1, 24, 25, 40, 41].map(each), [32, 32, 48, 48, 64]);
        let key = |n: usize| footprint(&json!({ "k".repeat(n): 0 }).into());
        assert_eq!(key(41) - key(1), 32);
    }

    #[test]
    fn what_is_put_together_has_no_room_to_spare() {
        let (dir, store) = store("spare");
        let part = put(&store, &"YWJj".repeat(20_000));
        for oid in [&part, &whole(&store, &[&part; 21])] {
            let mut most = 0;
            let room = |size| {
                most = size;
                Ok(())
            };
            let (content, size) = Contents::default()
                .read(Source::new(&store), oid, room)
                .unwrap();
            assert_eq!(content.capacity(), content.len());
            assert_eq!(size, most);
            assert!(size >= CONTENT + content.len() as u64);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_list_takes_as_much_as_the_core_says() {
        for len in 0..10 {
            let mut v = Value::Arr(vec![Value::Null; len]);
            for _ in 0..5 {
                assert_eq!(footprint(&v), v.weight() as u64);
                v = Value::Arr(vec![v]);
            }
        }
        // Where it counts: many short lists in a record that is kept.
        let lists = json!({ "type": "evidence", "more": vec![[0]; 1000] });
        assert!(footprint(&lists.into()) > 1000 * 5 * size_of::<Value>() as u64);
    }
}
