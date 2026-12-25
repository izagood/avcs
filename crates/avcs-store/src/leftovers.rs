//! What a process that was killed leaves behind: files it was still writing, and copies that a
//! pack had moved aside.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::error::AtPath;
use crate::fsio::{is_temporary, names, read_opt};
use crate::lock::LockGuard;
use crate::store::{Judge, Prepared, decode_object};
use crate::{ObjectStore, StoreError};

/// Directories of the store root that hold no temporary files of this store: a lock takes its own
/// along, and what is shared between working trees belongs to other programs.
const NOT_OURS: [&str; 2] = ["locks", "shared"];

/// Where pack number `pack` moves the loose copy at `path` before removing it. No pack has the
/// number of another, so nothing is there yet.
pub(crate) fn aside_path(path: &Path, pack: u64) -> PathBuf {
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!("{ASIDE}{pack}"));
    PathBuf::from(aside)
}

const ASIDE: &str = ".tmp.old-";

/// The oid of the copy that was moved aside to a file of this name.
fn aside_oid(file: &str) -> Option<&str> {
    let (object, pack) = file.rsplit_once(ASIDE)?;
    pack.parse::<u64>().ok()?;
    object.strip_suffix(".json")
}

/// Delete a file; one that is gone already is fine. Tells whether it was there.
pub(crate) fn remove(path: &Path) -> Result<bool, StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).at(path),
    }
}

impl ObjectStore {
    /// Remove the temporary files of writers that were killed, if they are at least `older_than`
    /// old, and finish what a killed [`pack`](Self::pack) had begun; returns how many files that
    /// were. Nothing else removes them.
    ///
    /// A writer whose file is removed under it fails with an error and stores nothing, so choose
    /// the age by who else may be writing:
    ///
    /// - [`Duration::ZERO`] if nobody is, as when a server starts and does not take requests yet.
    /// - An hour otherwise, as in a command that a person runs next to others. Writing a file
    ///   takes moments. Call it after applying redactions, too.
    pub fn remove_leftovers(&self, older_than: Duration) -> Result<usize, StoreError> {
        let mut removed = 0;
        for shard in names(&self.objects_dir(), true)? {
            let dir = self.objects_dir().join(shard);
            for file in names(&dir, false)? {
                if let Some(oid) = aside_oid(&file) {
                    self.settle_aside(oid, &dir.join(&file))?;
                    removed += 1;
                }
            }
        }
        let now = SystemTime::now();
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for sub in names(&dir, true)? {
                if dir != self.root || !NOT_OURS.contains(&sub.as_str()) {
                    dirs.push(dir.join(sub));
                }
            }
            let before = removed;
            for file in names(&dir, false)?.iter().filter(|f| is_temporary(f)) {
                let path = dir.join(file);
                let written = match fs::symlink_metadata(&path).and_then(|m| m.modified()) {
                    Ok(t) => t,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e).at(path),
                };
                // A time in the future counts as now.
                let age = now.duration_since(written).unwrap_or_default();
                if age >= older_than && remove(&path)? {
                    removed += 1;
                }
            }
            if removed > before {
                self.disk.sync_dir(&dir)?;
            }
        }
        Ok(removed)
    }

    /// Decide about a copy of `oid` that a pack moved to `aside`, and then could not or did not
    /// remove: put it back unless there is one that is as good.
    pub(crate) fn settle_aside(&self, oid: &str, aside: &Path) -> Result<(), StoreError> {
        // Losing the lock on the way takes a suspended process, so this ends.
        while !self.settle_aside_under(&self.lock_copies()?, oid, aside)? {}
        Ok(())
    }

    /// [`settle_aside`](Self::settle_aside); returns `false` if the lock was lost before it was
    /// decided.
    fn settle_aside_under(
        &self,
        lock: &LockGuard,
        oid: &str,
        aside: &Path,
    ) -> Result<bool, StoreError> {
        let path = self.path_for(oid)?;
        // Whoever else looked at it has settled it.
        let Some(raw) = read_opt(aside)? else {
            return Ok(true);
        };
        let back = match (read_opt(&path)?, self.read_packed(oid)?) {
            (Some(loose), _) => self.is_better(oid, &raw, &loose)?,
            (None, Some(packed)) => raw != packed && !self.is_better(oid, &packed, &raw)?,
            (None, None) => true,
        };
        if back {
            if !lock.is_held() {
                return Ok(false);
            }
            fs::rename(aside, &path).at(&path)?;
            path.parent()
                .map_or(Ok(()), |dir| self.disk.sync_dir(dir))?;
        } else {
            remove(aside)?;
        }
        // It may have been in place for a while, or be now, while a better copy got packed.
        self.uncover(lock, &[oid.to_owned()])
    }

    /// Whether the stored bytes `new` should take the place of `old`, by the rules for an object
    /// that is stored again.
    fn is_better(&self, oid: &str, new: &[u8], old: &[u8]) -> Result<bool, StoreError> {
        let Ok(value) = decode_object(new, oid) else {
            return Ok(false);
        };
        let new = Prepared {
            oid: oid.to_owned(),
            value,
        };
        match decode_object(old, oid) {
            Ok(old) => Judge::new(self).supersedes(&new, &old),
            Err(_) => Judge::new(self).replaces_damaged(&new),
        }
    }
}
