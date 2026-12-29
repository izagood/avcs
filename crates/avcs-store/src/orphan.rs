//! Packs without an index. Nothing reads them.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::condition::{Condition, condition};
use crate::error::AtPath;
use crate::fsio::{Swapped, is_taken, mkdir, names, read_opt};
use crate::leftovers::{needs_roots, needs_signature, remove};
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

/// Tells the file at a path from another one that takes its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    /// Its device and number, where files have them.
    file: Option<(u64, u64)>,
    length: u64,
    written: Option<SystemTime>,
}

impl Identity {
    /// `None` if there is no file.
    pub(crate) fn of(path: &Path) -> Result<Option<Self>, StoreError> {
        let meta = match fs::metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            meta => meta.at(path)?,
        };
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::MetadataExt;
            Some((meta.dev(), meta.ino()))
        };
        #[cfg(not(unix))]
        let file = None;
        Ok(Some(Self {
            file,
            length: meta.len(),
            written: meta.modified().ok(),
        }))
    }
}

/// What came of [`ObjectStore::vacate`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Vacated {
    /// There is an empty file now, and what was there is here.
    Moved(PathBuf),
    /// Another file has come since, or none is there any more. It is as it was.
    Changed,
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
            if is_damaged && !needs_signature(oid) {
                continue;
            }
            if !self.roots.is_empty() && (is_damaged || judge.prefers(oid, raw, &there)?) {
                return Ok(Orphan::Unique);
            }
            if self.roots.is_empty() || needs_signature(oid) {
                all = Orphan::Undecided;
            }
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
                let Some(was) = Identity::of(&self.root.join("packs").join(&name))? else {
                    continue;
                };
                let age = |t| SystemTime::now().duration_since(t).unwrap_or_default();
                if was.written.is_some_and(|t| age(t) >= older_than)
                    && self.look_at_orphan(&judge, &name)? == Orphan::Repeated
                {
                    names.push((name, was));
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
        for (name, was) in repeated()? {
            // The next call goes on.
            if !lock.is_held() {
                break;
            }
            let pack = self.root.join("packs").join(&name);
            moved += usize::from(self.vacate(&pack, &was)? != Vacated::Changed);
            step::reached();
        }
        Ok(moved)
    }

    /// Move the file `pack` to `damaged/` and leave an empty one in its place, if it is still the
    /// one that `was` there. At no time is there none: the names of packs are taken for good, and
    /// the reference implementation counts the files to find the next one.
    ///
    /// Where files can change places, no other file that comes in between is lost, whoever holds
    /// the lock. Elsewhere it is looked at right before.
    pub(crate) fn vacate(&self, pack: &Path, was: &Identity) -> Result<Vacated, StoreError> {
        let name = pack.file_name().unwrap_or_default().to_string_lossy();
        let is_same = |path: &Path| Ok::<_, StoreError>(Identity::of(path)?.as_ref() == Some(was));
        let to = self.place_aside(&name)?;
        File::create_new(&to).at(&to)?;
        step::reached();
        match self.swaps.swap(&to, pack) {
            Swapped::Done => {
                step::reached();
                if !is_same(&to)? {
                    // Back at once. If yet another one came, that is kept here instead.
                    self.swaps.swap(&to, pack);
                    self.discard_empty(&to)?;
                    return Ok(Vacated::Changed);
                }
            }
            Swapped::Missing => {
                self.discard_empty(&to)?;
                return Ok(Vacated::Changed);
            }
            Swapped::Unsupported => {
                self.discard_empty(&to)?;
                return self.vacate_by_rename(pack, was, |from, to| fs::hard_link(from, to));
            }
        }
        self.sync_parents([&to, pack])?;
        Ok(Vacated::Moved(to))
    }

    /// [`vacate`](Self::vacate) where files cannot change places, given how to have a file under
    /// another name as well. If that cannot be done either, the content is copied.
    fn vacate_by_rename(
        &self,
        pack: &Path,
        was: &Identity,
        link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> Result<Vacated, StoreError> {
        let name = pack.file_name().unwrap_or_default().to_string_lossy();
        // Whoever did this before may have been killed right after.
        let mut to = self.root.join(DAMAGED).join(&*name);
        let is_kept = match Identity::of(&to)? {
            Some(kept) if kept == *was => true,
            Some(kept) if kept.length == was.length => read_opt(&to)? == read_opt(pack)?,
            _ => false,
        };
        if !is_kept {
            to = self.place_aside(&name)?;
            if link(pack, &to).is_err() {
                let Some(data) = read_opt(pack)? else {
                    return Ok(Vacated::Changed);
                };
                self.disk.write_atomic(&to, &data)?;
            }
        }
        self.sync_parents([&to])?;
        step::reached();
        let empty = self.disk.stage(pack, b"")?;
        if Identity::of(pack)?.as_ref() != Some(was) {
            return Ok(Vacated::Changed);
        }
        empty.publish()?;
        self.sync_parents([pack])?;
        Ok(Vacated::Moved(to))
    }

    /// Delete `file`, which this made, unless there is something in it.
    fn discard_empty(&self, file: &Path) -> Result<(), StoreError> {
        match size_of(file)? {
            0 => remove(file).map(|_| ()),
            _ => Ok(()),
        }
    }

    fn sync_parents<'p>(
        &self,
        files: impl IntoIterator<Item = &'p (impl AsRef<Path> + ?Sized + 'p)>,
    ) -> Result<(), StoreError> {
        let mut dirs = files.into_iter().filter_map(|file| file.as_ref().parent());
        dirs.try_for_each(|dir| self.disk.sync_dir(dir))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsio::{EXCHANGE, Exchange};

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store(name: &str) -> (Dir, ObjectStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("avcs-rs-{name}-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let pack = store.root().join("packs/pack-0.pack");
        mkdir(pack.parent().unwrap()).unwrap();
        fs::write(&pack, "one").unwrap();
        (Dir(dir), store, pack)
    }

    fn set_aside(store: &ObjectStore) -> Vec<(String, Vec<u8>)> {
        let dir = store.root().join(DAMAGED);
        let files = names(&dir, false).unwrap().into_iter();
        files
            .map(|name| (name.clone(), fs::read(dir.join(name)).unwrap()))
            .collect()
    }

    #[test]
    fn a_pack_that_comes_in_between_stays() {
        // Where it can come: before anything is done, or at any step on the way.
        for (how, points) in [(Exchange::Real, 2), (Exchange::Refused, 3)] {
            for point in 0..points {
                let (_dir, store, pack) = store(&format!("between-{how:?}-{point}"));
                let was = Identity::of(&pack).unwrap().unwrap();
                let (mut at, to) = (0, pack.clone());
                let mut come = move || {
                    if at == point {
                        let new = to.with_extension("new");
                        fs::write(&new, "two").unwrap();
                        fs::rename(new, &to).unwrap();
                    }
                    at += 1;
                };
                come();
                EXCHANGE.set(how);
                step::on(come);
                let done = store.vacate(&pack, &was);
                step::off();
                EXCHANGE.set(Exchange::Real);
                assert_eq!(done.unwrap(), Vacated::Changed, "{how:?} {point}");
                assert_eq!(fs::read(&pack).unwrap(), b"two", "{how:?} {point}");
            }
        }
    }

    #[test]
    fn a_pack_is_copied_where_it_cannot_have_two_names() {
        let (_dir, store, pack) = store("copied");
        let no_link = |_: &Path, _: &Path| Err(ErrorKind::Unsupported.into());
        // The second time it is as if it was stopped right after the copy.
        for before in [None, Some("one"), Some("other")] {
            let _ = fs::remove_dir_all(store.root().join(DAMAGED));
            mkdir(&store.root().join(DAMAGED)).unwrap();
            let first = store.root().join(DAMAGED).join("pack-0.pack");
            if let Some(before) = before {
                fs::write(first, before).unwrap();
            }
            fs::write(&pack, "one").unwrap();
            let was = Identity::of(&pack).unwrap().unwrap();
            let done = store.vacate_by_rename(&pack, &was, no_link).unwrap();
            let Vacated::Moved(to) = done else {
                panic!("{before:?}")
            };
            assert_eq!(fs::read(to).unwrap(), b"one");
            assert_eq!(fs::read(&pack).unwrap(), b"");
            let files = 1 + usize::from(before == Some("other"));
            assert_eq!(set_aside(&store).len(), files, "{before:?}");
        }
    }
}
