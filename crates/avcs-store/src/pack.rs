//! Packfiles: many small objects folded into one file plus an `oid offset length` index.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{MutexGuard, PoisonError};

use crate::error::AtPath;
use crate::fsio::{mkdir, names, read_text};
use crate::lock::LockOptions;
use crate::{ObjectStore, StoreError};

#[derive(Debug, Clone)]
struct Loc {
    file: PathBuf,
    offset: u64,
    length: u64,
}

/// The index files that were read and what they contain.
#[derive(Debug)]
pub(crate) struct PackIndex {
    files: Vec<String>,
    locs: BTreeMap<String, Loc>,
}

impl ObjectStore {
    /// Run `f` over an up-to-date index. The directory is re-listed each time because another
    /// process may pack — and delete the loose copies — while this store is open. An index
    /// file never changes once written, so its name is enough to tell.
    fn with_packs<T>(&self, f: impl FnOnce(&BTreeMap<String, Loc>) -> T) -> Result<T, StoreError> {
        let dir = self.root.join("packs");
        let mut files = names(&dir, false)?;
        files.retain(|n| n.ends_with(".idx"));
        // Oldest first, so that the newest copy of an oid wins below: pack-10 is after pack-9.
        files.sort_by_key(|n| (n.len(), n.clone()));
        let mut cache: MutexGuard<'_, Option<PackIndex>> =
            self.packs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = cache.as_ref().filter(|c| c.files == files) {
            return Ok(f(&index.locs));
        }
        let mut locs = BTreeMap::new();
        for name in &files {
            let file = dir.join(name).with_extension("pack");
            for line in read_text(&dir.join(name))?.lines() {
                let mut it = line.split(' ');
                let (oid, offset, length) = (it.next(), it.next(), it.next());
                let num = |s: Option<&str>| s.and_then(|s| s.parse::<u64>().ok());
                if let (Some(oid), Some(offset), Some(length)) = (oid, num(offset), num(length)) {
                    let file = file.clone();
                    locs.insert(
                        oid.to_owned(),
                        Loc {
                            file,
                            offset,
                            length,
                        },
                    );
                }
            }
        }
        Ok(f(&cache.insert(PackIndex { files, locs }).locs))
    }

    pub(crate) fn is_packed(&self, oid: &str) -> Result<bool, StoreError> {
        self.with_packs(|m| m.contains_key(oid))
    }

    pub(crate) fn packed_oids(&self) -> Result<Vec<String>, StoreError> {
        self.with_packs(|m| m.keys().cloned().collect())
    }

    pub(crate) fn read_packed(&self, oid: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(loc) = self.with_packs(|m| m.get(oid).cloned())? else {
            return Ok(None);
        };
        let mut f = File::open(&loc.file).at(&loc.file)?;
        f.seek(SeekFrom::Start(loc.offset)).at(&loc.file)?;
        let mut buf = Vec::new();
        f.take(loc.length).read_to_end(&mut buf).at(&loc.file)?;
        if buf.len() as u64 != loc.length {
            return Err(StoreError::Corrupt {
                oid: oid.to_owned(),
                reason: format!("packfile {} is cut short", loc.file.display()),
            });
        }
        Ok(Some(buf))
    }

    /// Fold every loose non-blob object into a new packfile; returns how many. Blobs stay
    /// loose so that redaction can always overwrite their bytes in place.
    pub fn pack(&self) -> Result<usize, StoreError> {
        let _lock = self.lock("pack", &LockOptions::default())?;
        let mut oids = self.loose_oids()?;
        oids.retain(|o| !o.starts_with("blob_"));
        oids.sort();
        if oids.is_empty() {
            return Ok(0);
        }
        let (mut data, mut index) = (Vec::new(), String::new());
        for oid in &oids {
            let raw = self.read_raw(oid)?;
            index.push_str(&format!("{oid} {} {}\n", data.len(), raw.len()));
            data.extend(raw);
        }
        let dir = self.root.join("packs");
        mkdir(&dir)?;
        let existing = names(&dir, false)?;
        let n = existing.iter().filter(|f| f.ends_with(".pack")).count();
        // Both files land before any loose copy goes: a crash leaves duplicates, never a loss.
        self.disk
            .write_atomic(&dir.join(format!("pack-{n}.pack")), &data)?;
        self.disk
            .write_atomic(&dir.join(format!("pack-{n}.idx")), index.as_bytes())?;
        for oid in &oids {
            let path = self.path_for(oid)?;
            match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e).at(path),
                _ => {}
            }
        }
        Ok(oids.len())
    }
}
