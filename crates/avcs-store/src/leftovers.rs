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

/// What [`ObjectStore::remove_leftovers`] did, and what it had to leave.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[must_use = "it tells whether to call again"]
pub struct Leftovers {
    /// How many files are gone.
    pub removed: usize,
    /// Temporary files were left because they are not old enough. They may hold the original of
    /// a blob that was redacted since. After this long, the ones there are now will be old
    /// enough: call again then, with the same age. `None` if there are none.
    pub again_in: Option<Duration>,
    /// Copies that a pack had moved aside and that were left because this store was opened
    /// without root keys, so nobody could tell whether they are the better ones. Call again with
    /// [`with_roots`](ObjectStore::with_roots).
    pub undecided: usize,
}

/// How many copies that were moved aside are gone, and how many could not be decided about.
#[derive(Default)]
pub(crate) struct Settled {
    gone: usize,
    undecided: usize,
}

/// What came of a copy that was moved aside.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Gone,
    Undecided,
    /// Not known: the lock was lost before it was decided.
    LockLost,
}

/// Whether copies of this object can differ in who vouches for them, which the root keys tell.
fn needs_roots(oid: &str) -> bool {
    oid.starts_with("membership_") || oid.starts_with("redaction_")
}

impl ObjectStore {
    /// Remove the temporary files of writers that were killed, if they are at least `older_than`
    /// old, and finish what a killed [`pack`](Self::pack) had begun. Nothing else removes the
    /// files.
    ///
    /// Give the store its root keys first, by [`with_roots`](Self::with_roots). Without them, a
    /// copy that may be the better one is left where nobody reads it.
    ///
    /// A writer whose file is removed under it fails with an error and stores nothing, so choose
    /// the age by who else may be writing:
    ///
    /// - [`Duration::ZERO`] if nobody is, as when a server starts and does not take requests yet,
    ///   and the one it replaces has ended.
    /// - An hour otherwise, as in a command that a person runs next to others. Writing a file
    ///   takes moments.
    ///
    /// Call it after applying redactions, too. A redacted original can still be in a temporary
    /// file, so do not tell anybody that it is off this disk while [`Leftovers::again_in`] says
    /// to call again, or if this fails.
    ///
    /// The temporary files go first. The rest can take a minute and more, because a process that
    /// was killed may have taken a lock along that has to expire. If this fails, a signed
    /// revocation may still be out of sight. So a server must not take requests, and a command
    /// must not decide who is an admin, until it succeeds.
    pub fn remove_leftovers(&self, older_than: Duration) -> Result<Leftovers, StoreError> {
        let (removed, again_in) = self.remove_temporaries(older_than)?;
        let mut settled = Settled::default();
        // Without anything to decide there is no need to wait for the lock. Losing it on the way
        // takes a suspended process, so this ends.
        while !(self.asides()?.is_empty() && self.covering()?.is_empty()) {
            settled.undecided = 0;
            if self.settle_asides(&self.lock_copies_of_the_dead()?, &mut settled)? {
                break;
            }
        }
        Ok(Leftovers {
            removed: removed + settled.gone,
            again_in,
            undecided: settled.undecided,
        })
    }

    /// Remove the temporary files that are at least `older_than` old. Returns how many that were,
    /// and how long until the others are, too.
    fn remove_temporaries(
        &self,
        older_than: Duration,
    ) -> Result<(usize, Option<Duration>), StoreError> {
        let (mut removed, mut again_in) = (0, None);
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
                if age < older_than {
                    again_in = again_in.max(Some(older_than - age));
                } else if remove(&path)? {
                    removed += 1;
                }
            }
            if removed > before {
                self.disk.sync_dir(&dir)?;
            }
        }
        Ok((removed, again_in))
    }

    /// The copies that a pack moved aside: of which object, and where they are.
    pub(crate) fn asides(&self) -> Result<Vec<(String, PathBuf)>, StoreError> {
        let mut out = Vec::new();
        for shard in names(&self.objects_dir(), true)? {
            let dir = self.objects_dir().join(shard);
            for file in names(&dir, false)? {
                if let Some(oid) = aside_oid(&file) {
                    out.push((oid.to_owned(), dir.join(&file)));
                }
            }
        }
        Ok(out)
    }

    /// The objects with a loose copy that may shadow a better one in a pack.
    fn covering(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        for oid in self.loose_oids()? {
            if needs_roots(&oid) && self.is_packed(&oid)? {
                out.push(oid);
            }
        }
        Ok(out)
    }

    /// Decide about every copy that was moved aside, and about the loose ones that may shadow a
    /// better one: whoever was to look at those may be gone, too. Returns `false` if the lock was
    /// lost before all was done.
    pub(crate) fn settle_asides(
        &self,
        lock: &LockGuard,
        settled: &mut Settled,
    ) -> Result<bool, StoreError> {
        // The memberships first: they tell which copy of a redaction is the better one.
        let (members, others): (Vec<_>, Vec<_>) = self
            .asides()?
            .into_iter()
            .partition(|(oid, _)| oid.starts_with("membership_"));
        for (asides, last) in [(members, false), (others, true)] {
            for (oid, aside) in asides {
                match self.settle_aside_under(lock, &oid, &aside)? {
                    Fate::Gone => settled.gone += 1,
                    Fate::Undecided => settled.undecided += 1,
                    Fate::LockLost => return Ok(false),
                }
            }
            if !last && !self.uncover(lock, &self.covering()?)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Decide about a copy of `oid` that a pack moved to `aside`, and then could not or did not
    /// remove: put it back unless there is one that is as good.
    pub(crate) fn settle_aside(&self, oid: &str, aside: &Path) -> Result<(), StoreError> {
        // Losing the lock on the way takes a suspended process, so this ends.
        while self.settle_aside_under(&self.lock_copies()?, oid, aside)? == Fate::LockLost {}
        Ok(())
    }

    /// [`settle_aside`](Self::settle_aside), as far as `lock` lasts.
    fn settle_aside_under(
        &self,
        lock: &LockGuard,
        oid: &str,
        aside: &Path,
    ) -> Result<Fate, StoreError> {
        let path = self.path_for(oid)?;
        // If it is gone, somebody else has settled it, or this did and then lost the lock.
        if let Some(raw) = read_opt(aside)? {
            let (loose, packed) = (read_opt(&path)?, self.read_packed(oid)?);
            let there = loose.as_ref().or(packed.as_ref());
            // Without a root key, neither copy can be told to be the better one.
            if self.roots.is_empty() && needs_roots(oid) && there.is_some_and(|t| *t != raw) {
                return Ok(Fate::Undecided);
            }
            let back = match (&loose, &packed) {
                (Some(loose), _) => self.is_better(oid, &raw, loose)?,
                (None, Some(packed)) => raw != *packed && !self.is_better(oid, packed, &raw)?,
                (None, None) => true,
            };
            if back {
                if !lock.is_held() {
                    return Ok(Fate::LockLost);
                }
                fs::rename(aside, &path).at(&path)?;
                path.parent()
                    .map_or(Ok(()), |dir| self.disk.sync_dir(dir))?;
            } else {
                remove(aside)?;
            }
        }
        // It may have been in place for a while, or be now, while a better copy got packed.
        Ok(match self.uncover(lock, &[oid.to_owned()])? {
            true => Fate::Gone,
            false => Fate::LockLost,
        })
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
