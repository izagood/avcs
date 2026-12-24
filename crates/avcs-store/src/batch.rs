use std::collections::HashMap;

use avcs_core::Value;

use crate::logs::{OpLogReader, dedup, op_meta};
use crate::store::{Judge, Prepared, Standing};
use crate::{ObjectStore, OpLogEntry, StoreError};

/// Writes staged in memory and flushed together by [`commit`](Batch::commit).
///
/// Reads through the batch see what it has staged. Dropping it without committing leaves
/// nothing on disk, so a failure half way through authoring is a clean no-op.
#[must_use = "a batch writes nothing until it is committed"]
pub struct Batch<'a> {
    store: &'a ObjectStore,
    objects: Vec<Prepared>,
    at: HashMap<String, usize>,
    index: Vec<(String, String)>,
}

impl ObjectStore {
    /// Start staging writes.
    pub fn batch(&self) -> Batch<'_> {
        Batch {
            store: self,
            objects: Vec::new(),
            at: HashMap::new(),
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
        let judge = Judge::new(self.store);
        let standing = match self.at.get(&oid) {
            Some(&i) if judge.supersedes(&p, &self.objects[i].value)? => Standing::Wanted,
            Some(_) => Standing::Settled,
            None => self.store.standing(&p, &judge)?,
        };
        match standing {
            Standing::Wanted => {
                self.at.insert(oid.clone(), self.objects.len());
                self.objects.push(p);
            }
            // Who is an admin may change with the memberships staged here, so every copy of a
            // redaction is kept until they are stored.
            Standing::Settled if p.is_redaction() => self.objects.push(p),
            Standing::Settled => {}
            Standing::Unreadable => return Err(StoreError::Unreadable(oid)),
        }
        Ok(oid)
    }

    /// Stage an entity-index entry.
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

    /// Write everything that was staged. If a stored copy became unreadable since it was staged,
    /// the rest is written all the same before [`StoreError::Unreadable`] is returned.
    pub fn commit(self) -> Result<(), StoreError> {
        let puts = self.store.put_prepared(&self.objects, || ())?;
        self.store.append_entity_index_many(&self.index)?;
        match puts.into_iter().find(|p| p.unreadable) {
            Some(p) => Err(StoreError::Unreadable(p.oid)),
            None => Ok(()),
        }
    }
}
