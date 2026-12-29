//! What a process that was killed leaves behind: files it was still writing, and copies that a
//! pack had moved aside.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::error::AtPath;
use crate::fsio::{
    Staged, Swapped, is_taken, is_temporary, mkdir, names, put_new, random, read_opt,
};
use crate::lock::LockGuard;
use crate::membership::{counts_unsigned, is_signed};
use crate::oid::{has_type, is_oid, type_of};
use crate::store::{Judge, Prepared, decode_object};
use crate::{ObjectStore, StoreError};

/// Directories of the store root that hold no temporary files of this store: a lock takes its own
/// along, and what is shared between working trees belongs to other programs.
const NOT_OURS: [&str; 2] = ["locks", "shared"];

/// Where a copy of the object at `path` waits until it is decided about. `number` is that of a
/// pack, which no other has, or a random one, so nothing is there yet.
///
/// Whoever comes across such a file may move it to a name of their own, and only then decide.
/// Nobody but the one who made up a name removes the file there or lets it change places, so what
/// they read there is what they remove.
pub(crate) fn aside_path(path: &Path, number: u64) -> PathBuf {
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!("{ASIDE}{number}"));
    PathBuf::from(aside)
}

const ASIDE: &str = ".tmp.old-";

/// The oid of the copy that was moved aside to a file of this name.
fn aside_oid(file: &str) -> Option<&str> {
    let (object, number) = file.rsplit_once(ASIDE)?;
    number.parse::<u64>().ok()?;
    object.strip_suffix(".json").filter(|oid| is_oid(oid))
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
    /// How many files are gone. Packs that were never finished count, too: they are in `damaged/`
    /// in the store root now, for a person to delete.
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

/// What came of putting a copy in the place of another.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Supplanted {
    /// It is in place.
    Done,
    /// It was, but there was a copy that had not been looked at, or the lock was lost, and the
    /// better of the two is in place now. A pack may hold an even better one.
    Doubtful,
    /// It is not, and has to be compared again.
    No,
}

/// Whether copies of this object can differ in who vouches for them, which the root keys tell.
pub(crate) fn needs_roots(oid: &str) -> bool {
    needs_signature(oid) || type_of(oid).is_some_and(counts_unsigned)
}

/// Whether this object counts only with a signature. Of any other one, each copy that can be read
/// is good enough where another is damaged.
pub(crate) fn needs_signature(oid: &str) -> bool {
    type_of(oid).is_some_and(|kind| matches!(kind, "membership" | "redaction") || is_signed(kind))
}

impl ObjectStore {
    /// Remove the temporary files of writers that were killed, if they are at least `older_than`
    /// old, and finish what a killed [`pack`](Self::pack) had begun. Nothing else removes the
    /// files. A pack of that age that never got an index is moved to `damaged/` if the store has all
    /// that is in it; otherwise [`fsck`](Self::fsck) tells about it.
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
        self.keep_names_taken()?;
        let moved = self.set_orphans_aside(older_than)?;
        Ok(Leftovers {
            removed: removed + settled.gone + moved,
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
    pub(crate) fn covering(&self) -> Result<Vec<String>, StoreError> {
        let mut loose = self.loose_oids()?;
        loose.retain(|oid| needs_roots(oid));
        self.packed_among(loose)
    }

    /// Decide about every copy that was moved aside, and about the loose ones that may shadow a
    /// better one: whoever was to look at those may be gone, too. Returns `false` if the lock was
    /// lost before all was done.
    pub(crate) fn settle_asides(
        &self,
        lock: &LockGuard,
        settled: &mut Settled,
    ) -> Result<bool, StoreError> {
        // The memberships first: they tell which copy of the others is the better one.
        let (members, others): (Vec<_>, Vec<_>) = self
            .asides()?
            .into_iter()
            .partition(|(oid, _)| has_type(oid, "membership"));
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
        let own = self.take(oid, aside)?;
        // Losing the lock on the way takes a suspended process, so this ends.
        while self.settle_own(&self.lock_copies()?, oid, own.as_deref())? == Fate::LockLost {}
        Ok(())
    }

    /// [`settle_aside`](Self::settle_aside), as far as `lock` lasts.
    fn settle_aside_under(
        &self,
        lock: &LockGuard,
        oid: &str,
        aside: &Path,
    ) -> Result<Fate, StoreError> {
        let own = self.take(oid, aside)?;
        self.settle_own(lock, oid, own.as_deref())
    }

    /// Move the copy of `oid` at `from` to a name that only the caller uses; see [`aside_path`].
    /// `None` if it is gone.
    fn take(&self, oid: &str, from: &Path) -> Result<Option<PathBuf>, StoreError> {
        let path = self.path_for(oid)?;
        // The copy may come from another directory, on a disk where that was the same.
        path.parent().map_or(Ok(()), mkdir)?;
        let own = aside_path(&path, random());
        match fs::rename(from, &own) {
            Ok(()) => Ok(Some(own)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).at(from),
        }
    }

    fn settle_own(
        &self,
        lock: &LockGuard,
        oid: &str,
        own: Option<&Path>,
    ) -> Result<Fate, StoreError> {
        // If it is gone, somebody else settles it, or this did and then lost the lock.
        if let Some(own) = own {
            match self.put_back(lock, oid, own)? {
                Fate::Gone => {}
                fate => return Ok(fate),
            }
        }
        // It may have been in place for a while, or be now, while a better copy got packed.
        Ok(match self.uncover(lock, &[oid.to_owned()])? {
            true => Fate::Gone,
            false => Fate::LockLost,
        })
    }

    /// Put the copy of `oid` at `own`, a name that only the caller uses, in place unless there is
    /// one that is as good, and remove the other.
    ///
    /// No step of this relies on the lock where files can change places, so a copy that comes
    /// between looking and acting is not lost. Elsewhere the lock is looked at right before.
    fn put_back(&self, lock: &LockGuard, oid: &str, own: &Path) -> Result<Fate, StoreError> {
        let path = self.path_for(oid)?;
        let mut placed = false;
        // Each round removes what is at `own` or changes what is in place for something better.
        loop {
            let Some(raw) = read_opt(own)? else {
                if placed {
                    self.log_again([oid])?;
                }
                // It may be a link to nowhere that was in place.
                remove(own)?;
                return Ok(Fate::Gone);
            };
            let (loose, packed) = (read_opt(&path)?, self.packed_copy(oid)?);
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
            if !back {
                // Whoever put the loose one in place, or this one back, may not have got to this.
                // Only if a pack took in just what it moved here, nothing changed.
                if loose.is_some() || there.is_some_and(|t| *t != raw) {
                    self.log_again([oid])?;
                }
                remove(own)?;
                return Ok(Fate::Gone);
            }
            let alone = loose.is_none() && !is_taken(&path);
            step::reached();
            // Where nothing is left at `own` to tell of the change, it is logged before and after.
            if alone {
                self.log_again([oid])?;
                match put_new(own, &path) {
                    // Somebody else has it now.
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    put => placed |= put.at(&path)?,
                }
            } else if self.swaps.swap(own, &path) == Swapped::Unsupported {
                if !lock.is_held() {
                    return Ok(Fate::LockLost);
                }
                self.log_again([oid])?;
                step::reached();
                fs::rename(own, &path).at(&path)?;
                placed = true;
            }
            // Before anything is removed.
            self.sync_shard(&path)?;
            step::reached();
        }
    }

    /// Put `file`, a copy of `oid`, in the place of `old`, the bytes of one that it is better
    /// than, and log the object again.
    ///
    /// The displaced copy goes last. If this process is killed before, `remove_leftovers` finds it
    /// next to another one and logs the object.
    pub(crate) fn supplant(
        &self,
        lock: &LockGuard,
        oid: &str,
        file: Staged,
        old: Option<&[u8]>,
    ) -> Result<Supplanted, StoreError> {
        let path = self.path_for(oid)?;
        // What gets displaced must be found if this process is killed right after.
        let own = aside_path(&path, random());
        file.publish_as(&own)?;
        step::reached();
        match self.swaps.swap(&own, &path) {
            Swapped::Done => {}
            Swapped::Missing => {
                remove(&own)?;
                return Ok(Supplanted::No);
            }
            Swapped::Unsupported if lock.is_held() => {
                // Nothing is left to tell of the change, so it is logged before, too.
                self.log_again([oid])?;
                step::reached();
                fs::rename(&own, &path).at(&path)?;
                self.sync_shard(&path)?;
                self.log_again([oid])?;
                return Ok(Supplanted::Done);
            }
            Swapped::Unsupported => {
                remove(&own)?;
                return Ok(Supplanted::No);
            }
        }
        self.sync_shard(&path)?;
        step::reached();
        self.log_again([oid])?;
        if read_opt(&own)?.as_deref() == old && self.still_holds(lock) {
            remove(&own)?;
            return Ok(Supplanted::Done);
        }
        // Whatever cannot be decided now waits for `remove_leftovers`.
        self.put_back(lock, oid, &own)?;
        Ok(Supplanted::Doubtful)
    }

    /// Put `file`, a copy of `oid` that is better than the packed one, where there is no loose one,
    /// and log the object again.
    ///
    /// Until then the packed copy lies next to it, as a displaced one does in
    /// [`supplant`](Self::supplant).
    pub(crate) fn cover(&self, oid: &str, file: Staged) -> Result<Supplanted, StoreError> {
        let path = self.path_for(oid)?;
        let own = aside_path(&path, random());
        // Otherwise it was deleted since it was found, or cannot be read at all.
        if let Some(packed) = self.packed_copy(oid)? {
            self.disk.stage(&path, &packed)?.publish_as(&own)?;
            self.sync_shard(&path)?;
        }
        let new = file.publish_new()?;
        if new {
            self.sync_shard(&path)?;
            step::reached();
            self.log_again([oid])?;
        }
        remove(&own)?;
        Ok(match new {
            true => Supplanted::Done,
            false => Supplanted::No,
        })
    }

    /// Take the loose copy of `oid` away, for the one in a pack to be seen, and log the object
    /// again. It was `old`; if it is
    /// not any more, or the lock was lost, the better one stays, and this returns `false`: it has
    /// to be compared with the packed one again.
    pub(crate) fn withdraw(
        &self,
        lock: &LockGuard,
        oid: &str,
        old: &[u8],
    ) -> Result<bool, StoreError> {
        let path = self.path_for(oid)?;
        step::reached();
        let Some(own) = self.take(oid, &path)? else {
            return Ok(true);
        };
        step::reached();
        self.log_again([oid])?;
        if read_opt(&own)?.is_some_and(|copy| copy != old || !self.still_holds(lock)) {
            // Back at once if that is possible. Which copy stays is decided next.
            let _ = fs::hard_link(&own, &path);
            self.put_back(lock, oid, &own)?;
            return Ok(false);
        }
        remove(&own)?;
        self.sync_shard(&path)?;
        Ok(true)
    }

    /// Whether a choice between copies that was made under `lock` still holds. Look after the copy
    /// was moved out of the way, and before it is removed. Memberships are stored under the lock,
    /// so nobody's role changed as long as it is held. Without a root key there are no roles.
    pub(crate) fn still_holds(&self, lock: &LockGuard) -> bool {
        self.roots.is_empty() || lock.is_held()
    }

    fn sync_shard(&self, path: &Path) -> Result<(), StoreError> {
        path.parent().map_or(Ok(()), |dir| self.disk.sync_dir(dir))
    }

    /// Whether the stored bytes `new` should take the place of `old`, by the rules for an object
    /// that is stored again.
    pub(crate) fn is_better(&self, oid: &str, new: &[u8], old: &[u8]) -> Result<bool, StoreError> {
        Judge::new(self).prefers(oid, new, old)
    }
}

impl Judge<'_> {
    /// [`ObjectStore::is_better`], for several objects.
    pub(crate) fn prefers(&self, oid: &str, new: &[u8], old: &[u8]) -> Result<bool, StoreError> {
        let Ok(value) = decode_object(new, oid) else {
            return Ok(false);
        };
        let new = Prepared {
            oid: oid.to_owned(),
            value,
        };
        match decode_object(old, oid) {
            Ok(old) => self.supersedes(&new, &old),
            Err(_) => self.replaces_damaged(&new),
        }
    }
}

#[cfg(not(test))]
mod step {
    pub(super) fn reached() {}
}

/// Lets a test step in right before and after a copy changes its place.
#[cfg(test)]
pub(crate) mod step {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Call `hook` each time this thread gets there, but not from within itself.
    pub(crate) fn on(hook: impl FnMut() + 'static) {
        HOOK.set(Some(Box::new(hook)));
    }

    pub(crate) fn off() {
        HOOK.set(None);
    }

    pub(crate) fn reached() {
        if let Some(mut hook) = HOOK.take() {
            hook();
            HOOK.set(Some(hook));
        }
    }
}
