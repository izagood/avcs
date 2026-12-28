use std::collections::{HashMap, HashSet};

use avcs_core::Value;

use crate::logs::{OpLogReader, check_oids, dedup, op_meta};
use crate::store::{Judge, Prepared, Standing, evictions};
use crate::{ObjectStore, OpLogEntry, Put, StoreError};

/// Writes staged in memory and flushed together by [`commit`](Batch::commit).
///
/// Reads through the batch see what it has staged. Dropping it without committing leaves
/// nothing on disk, so a failure half way through authoring is a clean no-op.
#[must_use = "a batch writes nothing until it is committed"]
pub struct Batch<'a> {
    store: &'a ObjectStore,
    objects: Vec<Prepared>,
    at: HashMap<String, usize>,
    /// The blobs that the staged redactions and undos name.
    evicted: HashSet<String>,
    /// Tells which copy to read back. Committing looks at the admins again.
    judge: Judge<'a>,
    index: Vec<(String, String)>,
}

impl ObjectStore {
    /// Start staging writes.
    pub fn batch(&self) -> Batch<'_> {
        Batch {
            store: self,
            objects: Vec::new(),
            at: HashMap::new(),
            evicted: HashSet::new(),
            judge: Judge::new(self),
            index: Vec::new(),
        }
    }
}

impl Batch<'_> {
    /// Stage an object and return its oid. Fails with [`StoreError::Unreadable`] where
    /// [`ObjectStore::put`] does.
    pub fn put(&mut self, obj: &Value) -> Result<String, StoreError> {
        let p = ObjectStore::prepare(obj)?;
        let oid = p.oid.clone();
        self.evicted.extend(evictions([&p.value]));
        let standing = match self.at.get(&oid) {
            Some(&i) if self.judge.supersedes(&p, &self.objects[i].value)? => Standing::Wanted,
            Some(_) => Standing::Settled,
            None => self.store.standing(&p, &self.judge, &self.evicted)?,
        };
        match standing {
            Standing::Wanted => {
                self.at.insert(oid.clone(), self.objects.len());
                self.objects.push(p);
            }
            // Who is a member may change with the memberships staged here, so every copy that may
            // turn out to be the better one is kept until they are stored.
            Standing::Settled if p.may_be_better_later() => self.objects.push(p),
            Standing::Settled => {}
            Standing::Unreadable => return Err(StoreError::Unreadable(oid)),
        }
        Ok(oid)
    }

    /// Stage an entity-index entry. If `oid` is not an oid, [`commit`](Self::commit) fails and
    /// writes nothing.
    pub fn append_entity_index(&mut self, key: &str, oid: &str) {
        self.index.push((key.to_owned(), oid.to_owned()));
    }

    /// Read an object, staged or stored.
    pub fn get(&self, oid: &str) -> Result<Value, StoreError> {
        match self.at.get(oid) {
            Some(&i) => Ok(self.objects[i].value.clone()),
            None => self.store.get(oid),
        }
    }

    /// Whether an object is staged or stored.
    pub fn has(&self, oid: &str) -> Result<bool, StoreError> {
        Ok(self.at.contains_key(oid) || self.store.has(oid)?)
    }

    /// The op-log including staged operations.
    pub fn read_op_log(&self) -> Result<Vec<OpLogEntry>, StoreError> {
        let mut r = OpLogReader::default();
        self.store.read_op_log()?.into_iter().for_each(|e| r.add(e));
        for p in &self.objects {
            if p.value.str_field("type") == Some("operation") {
                r.add(OpLogEntry {
                    oid: p.oid.clone(),
                    meta: op_meta(&p.value),
                });
            }
        }
        Ok(r.entries)
    }

    /// The object log including staged objects.
    pub fn read_obj_log(&self) -> Result<Vec<String>, StoreError> {
        let staged = self.objects.iter().map(|p| p.oid.clone());
        Ok(dedup(self.store.read_obj_log()?.into_iter().chain(staged)))
    }

    /// The entity index including staged entries.
    pub fn read_entity_index(&self, key: &str) -> Result<Vec<String>, StoreError> {
        let staged = self.index.iter().filter(|(k, _)| k == key);
        let stored = self.store.read_entity_index(key)?;
        Ok(dedup(
            stored.into_iter().chain(staged.map(|(_, o)| o.clone())),
        ))
    }

    /// Write everything that was staged. If a stored copy cannot be read, and became so or was
    /// named by a redaction or an undo only after it was staged, the rest is written all the same
    /// before [`StoreError::Unreadable`] is returned. So it is with a record that is not stored
    /// because it is not right, and [`StoreError::Refused`].
    ///
    /// Returns what came of the objects, in the order they were staged. One that had nothing to
    /// add when it was staged is not among them.
    pub fn commit(self) -> Result<Vec<Put>, StoreError> {
        check_oids(self.index.iter().map(|(_, oid)| oid.as_str()))?;
        let puts = self.store.put_prepared(&self.objects, |_| ())?;
        self.store.append_entity_index_many(&self.index)?;
        let refused = |p: &Put| Some((p.oid.clone(), p.refused.clone()?));
        if let Some((oid, reason)) = puts.iter().find_map(refused) {
            return Err(StoreError::Refused { oid, reason });
        }
        match puts.iter().find(|p| p.unreadable) {
            Some(p) => Err(StoreError::Unreadable(p.oid.clone())),
            None => Ok(puts),
        }
    }
}
