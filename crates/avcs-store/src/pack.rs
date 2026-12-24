//! Packfiles: many small objects folded into one file plus an `oid offset length` index.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{MutexGuard, PoisonError};

use crate::error::AtPath;
use crate::fsio::{mkdir, names, read_opt, read_text};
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
        self.pack_then(|| ())
    }

    /// [`pack`](Self::pack), calling `written` between writing the pack and removing the loose
    /// copies.
    fn pack_then(&self, written: impl FnOnce()) -> Result<usize, StoreError> {
        let _lock = self.lock_copies()?;
        let mut oids = self.loose_oids()?;
        oids.retain(|o| !o.starts_with("blob_"));
        oids.sort();
        if oids.is_empty() {
            return Ok(0);
        }
        let (mut data, mut index) = (Vec::new(), String::new());
        let mut packed = Vec::with_capacity(oids.len());
        for oid in &oids {
            let raw = self.read_raw(oid)?;
            index.push_str(&format!("{oid} {} {}\n", data.len(), raw.len()));
            let start = data.len();
            data.extend(raw);
            packed.push((oid, start..data.len()));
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
        written();
        for (oid, range) in packed {
            let path = self.path_for(oid)?;
            // Only what is in the pack may go. Anything else stays and shadows it.
            if read_opt(&path)?.is_none_or(|loose| loose != data[range]) {
                continue;
            }
            match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e).at(path),
                _ => {}
            }
        }
        Ok(oids.len())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    use avcs_core::identity::{Keypair, PublicKey, generate_keypair, sign_message};
    use avcs_core::{Value, compute_oid};

    use super::*;
    use crate::lock::LockOptions;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("avcs-rs-pack-{name}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &Path, root: &Keypair) -> ObjectStore {
        let root = PublicKey::from_pem(&root.public_key).unwrap();
        let mut store = ObjectStore::new(dir).with_roots([root]);
        store.copies = LockOptions {
            max_wait: Duration::from_secs(20),
            stale: Duration::from_millis(500),
            heartbeat: Some(Duration::from_millis(50)),
        };
        store.init().unwrap();
        store
    }

    /// A membership without a signature, and the same one signed by `root`.
    fn copies(root: &Keypair) -> (Value, Value) {
        let json = r#"{"type":"membership","actorId":"a","publicKey":"k","revokedAt":"t"}"#;
        let plain = Value::from_json(json).unwrap();
        let mut signed = plain.clone();
        if let Value::Obj(m) = &mut signed {
            let oid = compute_oid("membership", m).unwrap();
            let sig = sign_message(&root.private_key, &oid).unwrap();
            let sig = Value::from_json(&format!(r#"{{"sig":"{sig}"}}"#)).unwrap();
            m.insert("sig".into(), sig);
        }
        (plain, signed)
    }

    #[test]
    fn a_copy_that_is_not_in_the_pack_is_kept() {
        let (dir, root) = (Scratch::new("kept"), generate_keypair().unwrap());
        let (a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let oid = a.put(&plain).unwrap();
        let packed = a.pack_then(|| {
            fs::remove_dir_all(a.root().join("locks/pack.lock")).unwrap();
            b.put(&signed).unwrap();
        });
        assert_eq!(packed.unwrap(), 1);
        for store in [&a, &b] {
            assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
        a.pack().unwrap();
        assert_eq!(a.get(&oid).unwrap().get("sig"), signed.get("sig"));
        assert!(!a.path_for(&oid).unwrap().exists());
    }

    #[test]
    fn a_membership_waits_for_a_pack_that_takes_long() {
        let (dir, root) = (Scratch::new("waits"), generate_keypair().unwrap());
        let (a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let oid = a.put(&plain).unwrap();
        thread::scope(|scope| {
            let mut writer = None;
            a.pack_then(|| {
                let put = scope.spawn(|| b.put(&signed).unwrap());
                thread::sleep(b.copies.stale * 3);
                assert!(!put.is_finished());
                writer = Some(put);
            })
            .unwrap();
            assert_eq!(writer.unwrap().join().unwrap(), oid);
        });
        assert_eq!(a.get(&oid).unwrap().get("sig"), signed.get("sig"));
    }

    #[test]
    fn the_lock_on_copies_is_refreshed_well_before_it_expires() {
        let opts = ObjectStore::new("unused").copies;
        assert!(opts.heartbeat.is_some_and(|every| every * 3 <= opts.stale));
        // Other processes judge the lock by the default.
        assert!(opts.stale <= LockOptions::default().stale);
    }
}
