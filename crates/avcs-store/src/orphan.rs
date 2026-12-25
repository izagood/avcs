//! Packs without an index. Nothing reads them.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::condition::{Condition, condition};
use crate::error::AtPath;
use crate::fsio::{is_taken, names, read_opt};
use crate::leftovers::needs_roots;
use crate::oid::is_oid;
use crate::pack::records;
use crate::salvage::DAMAGED;
use crate::store::{Judge, decode_object};
use crate::{ObjectStore, StoreError};

/// How a pack without an index compares with the rest of the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Orphan {
    /// The store has all of it, as good for sure. A writer that was killed leaves such a pack.
    Repeated,
    /// The store has all of it, but nobody can tell whether a copy here is the better one.
    Undecided,
    /// It has, or may have, something that is nowhere else.
    Unique,
}

impl ObjectStore {
    /// The packs that have something in them but no index, by file name, oldest first. Those that
    /// [`salvage`](Self::salvage) was setting aside are not among them, as it goes on with them.
    pub(crate) fn orphans(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.root.join("packs");
        let mut out = Vec::new();
        for name in names(&dir, false)? {
            let index = Path::new(&name).with_extension("idx");
            if name.ends_with(".pack")
                && !is_taken(&self.root.join(DAMAGED).join(&index))
                && size_of(&dir.join(&name))? > 0
                // Last, as the index comes after the pack.
                && !is_taken(&dir.join(&index))
            {
                out.push(name);
            }
        }
        out.sort_by_key(|n| (n.len(), n.clone()));
        Ok(out)
    }

    /// Compare what is in the pack `name`, one of [`orphans`](Self::orphans), with what is read.
    pub(crate) fn look_at_orphan(&self, judge: &Judge, name: &str) -> Result<Orphan, StoreError> {
        let data = read_opt(&self.root.join("packs").join(name))?.unwrap_or_default();
        let (records, end) = records(&data);
        if end < data.len() {
            return Ok(Orphan::Unique);
        }
        let mut all = Orphan::Repeated;
        for r in &records {
            let raw = r.raw(&data);
            let Some(oid) = r.name.as_deref() else {
                return Ok(Orphan::Unique);
            };
            let here = condition(oid, raw);
            if !is_oid(oid) {
                match here {
                    Condition::Foreign(_) => continue,
                    _ => return Ok(Orphan::Unique),
                }
            }
            let there = match self.read_raw(oid) {
                Ok(there) => there,
                Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => {
                    return Ok(Orphan::Unique);
                }
                Err(e) => return Err(e),
            };
            if there == raw {
                continue;
            }
            if matches!(condition(oid, &there), Condition::Damaged(_)) {
                return Ok(Orphan::Unique);
            }
            if !needs_roots(oid) {
                continue;
            }
            if let Ok(value) = decode_object(&there, oid)
                && judge.confirms(oid, &value)?
            {
                continue;
            }
            let is_damaged = matches!(here, Condition::Damaged(_));
            if !self.roots.is_empty() && (is_damaged || judge.prefers(oid, raw, &there)?) {
                return Ok(Orphan::Unique);
            }
            all = Orphan::Undecided;
        }
        Ok(all)
    }

    /// Empty the packs without an index that only repeat what the store has, if they are at least
    /// `older_than` old. Returns how many that were.
    ///
    /// The files stay: their names are taken for good, and the reference implementation counts
    /// them to find the next one.
    pub(crate) fn empty_orphans(&self, older_than: Duration) -> Result<usize, StoreError> {
        let repeated = || {
            let judge = Judge::new(self);
            let mut names = Vec::new();
            for name in self.orphans()? {
                let written = fs::metadata(self.root.join("packs").join(&name));
                let written = written.and_then(|m| m.modified());
                let age = |t| SystemTime::now().duration_since(t).unwrap_or_default();
                if written.is_ok_and(|t| age(t) >= older_than)
                    && self.look_at_orphan(&judge, &name)? == Orphan::Repeated
                {
                    names.push(name);
                }
            }
            Ok::<_, StoreError>(names)
        };
        if repeated()?.is_empty() {
            return Ok(0);
        }
        // Whoever writes one holds the lock.
        let lock = self.lock_copies_of_the_dead()?;
        let mut emptied = 0;
        for name in repeated()? {
            // The next call goes on.
            if !lock.is_held() {
                break;
            }
            self.empty_pack(&self.root.join("packs").join(name))?;
            emptied += 1;
        }
        Ok(emptied)
    }

    /// See to it that the file `pack` is there, with nothing in it.
    pub(crate) fn empty_pack(&self, pack: &Path) -> Result<(), StoreError> {
        let mut file = OpenOptions::new();
        let file = file.write(true).create(true).truncate(true).open(pack);
        file.at(pack)?;
        pack.parent().map_or(Ok(()), |dir| self.disk.sync_dir(dir))
    }
}

/// How long a file is; one that is not there has nothing in it.
pub(crate) fn size_of(path: &Path) -> Result<u64, StoreError> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).at(path),
    }
}
