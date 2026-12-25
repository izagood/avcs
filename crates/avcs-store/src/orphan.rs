//! Packs without an index. Nothing reads them.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::condition::{Condition, condition};
use crate::error::AtPath;
use crate::fsio::{is_taken, mkdir, names, read_opt};
use crate::leftovers::needs_roots;
use crate::oid::is_oid;
use crate::pack::{pack_number, records};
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
    /// The packs that have something in them but no index, by file name, oldest first.
    /// [`salvage`](Self::salvage) may have been setting one aside, or a person has put it back;
    /// what is in it tells whether anything is left to do.
    pub(crate) fn orphans(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.root.join("packs");
        let mut out = Vec::new();
        for name in names(&dir, false)? {
            let index = Path::new(&name).with_extension("idx");
            if name.ends_with(".pack")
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

    /// Set the packs without an index aside that only repeat what the store has, if they are at
    /// least `older_than` old. Returns how many that were.
    ///
    /// Whoever was writing one may only have been suspended, and go on. So it is not deleted.
    pub(crate) fn set_orphans_aside(&self, older_than: Duration) -> Result<usize, StoreError> {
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
        let mut moved = 0;
        for name in repeated()? {
            // The next call goes on.
            if !lock.is_held() {
                break;
            }
            let pack = self.root.join("packs").join(&name);
            moved += usize::from(self.move_aside(&pack, &name)?.is_some());
            step::reached();
            self.take_name(&pack)?;
            step::reached();
        }
        Ok(moved)
    }

    /// See to it that the names of all packs that were set aside are still taken; whoever was doing
    /// that may have been killed.
    pub(crate) fn keep_names_taken(&self) -> Result<(), StoreError> {
        let free = || {
            let mut packs = Vec::new();
            for file in names(&self.root.join(DAMAGED), false)? {
                let name = Path::new(&file).with_extension("pack");
                let pack = self.root.join("packs").join(name);
                if pack_number(&file).is_some() && !is_taken(&pack) {
                    packs.push(pack);
                }
            }
            Ok::<_, StoreError>(packs)
        };
        if free()?.is_empty() {
            return Ok(());
        }
        let _lock = self.lock_copies_of_the_dead()?;
        free()?.iter().try_for_each(|pack| self.take_name(pack))
    }

    /// Put an empty file where the pack was, unless there is another one by now.
    ///
    /// The names of packs are taken for good, and the reference implementation counts the files to
    /// find the next one.
    pub(crate) fn take_name(&self, pack: &Path) -> Result<(), StoreError> {
        pack.parent().map_or(Ok(()), mkdir)?;
        match File::create_new(pack) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
            file => file.at(pack)?,
        };
        pack.parent().map_or(Ok(()), |dir| self.disk.sync_dir(dir))
    }

    /// Leave nothing in the file `pack`, which this wrote itself and nobody read.
    pub(crate) fn empty_pack(&self, pack: &Path) -> Result<(), StoreError> {
        File::create(pack).at(pack)?;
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

#[cfg(not(test))]
mod step {
    pub(super) fn reached() {}
}

#[cfg(test)]
use crate::leftovers::step;
