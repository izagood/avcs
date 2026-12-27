//! The root keys that this device trusts, for each store:
//! `<config home>/roots/<hash of the store's path>/<fingerprint>.pem`.
//!
//! They are not in the store. Whoever picks the roots picks the admins, and what is in a store
//! may have come from a peer. A store that is moved has no roots until they are added again, and
//! then nothing in it that needs an admin counts.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use avcs_core::identity::PublicKey;
use avcs_core::{base64, sha256_hex};
use avcs_store::ObjectStore;
use avcs_store::keystore::config_home;

use crate::error::CliError;

/// A root key and the name a person tells it by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root(pub PublicKey);

impl Root {
    /// The SHA-256 of the key's DER, in hex: what
    /// `openssl pkey -pubin -outform DER | shasum -a 256` says.
    pub fn fingerprint(&self) -> String {
        let pem = self.0.to_pem();
        let body: String = pem.lines().filter(|l| !l.starts_with('-')).collect();
        sha256_hex(base64::decode_lenient(&body))
    }
}

/// The roots of one store.
#[derive(Debug)]
pub struct Roots {
    dir: PathBuf,
}

impl Roots {
    /// Those of `store`, which must exist.
    pub fn of(store: &ObjectStore) -> Result<Self, CliError> {
        let path = fs::canonicalize(store.root()).map_err(CliError::at(store.root()))?;
        let name = sha256_hex(path.as_os_str().as_encoded_bytes());
        Ok(Self {
            dir: config_home()?.join("roots").join(name),
        })
    }

    /// The registered roots, the one added last first. A file that is not a key is an error:
    /// going on without it would drop what only that root vouches for.
    pub fn list(&self) -> Result<Vec<Root>, CliError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(CliError::at(&self.dir)(e)),
        };
        let mut found: Vec<(SystemTime, String, Root)> = Vec::new();
        for entry in entries {
            let path = entry.map_err(CliError::at(&self.dir))?.path();
            if path.extension().is_none_or(|e| e != "pem") {
                continue;
            }
            let root = read_key(&path)?;
            let added = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map_err(CliError::at(&path))?;
            found.push((added, root.fingerprint(), root));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(found.into_iter().map(|(.., root)| root).collect())
    }

    /// The files of the registered roots, as [`list`](Self::list) orders them.
    pub fn files(&self) -> Result<Vec<PathBuf>, CliError> {
        Ok(self.list()?.iter().map(|root| self.path(root)).collect())
    }

    /// Register `root`. Returns whether it was not registered before.
    pub fn add(&self, root: &Root) -> Result<bool, CliError> {
        if self.list()?.contains(root) {
            return Ok(false);
        }
        create_private_dir(&self.dir).map_err(CliError::at(&self.dir))?;
        let path = self.path(root);
        // Never seen half written, as every command would fail on it.
        let new = path.with_extension(format!("new-{}", std::process::id()));
        let write = || {
            let mut file = fs::File::create(&new)?;
            file.write_all(root.0.to_pem().as_bytes())?;
            file.sync_all()?;
            fs::rename(&new, &path)
        };
        write().map_err(CliError::at(&path))?;
        Ok(true)
    }

    /// Forget `root`.
    pub fn remove(&self, root: &Root) -> Result<(), CliError> {
        let path = self.path(root);
        fs::remove_file(&path).map_err(CliError::at(&path))
    }

    fn path(&self, root: &Root) -> PathBuf {
        self.dir.join(format!("{}.pem", root.fingerprint()))
    }
}

/// Whether `path` is `dir` or something in it, wherever links lead. Both must exist.
pub fn is_inside(path: &Path, dir: &Path) -> Result<bool, CliError> {
    let full = |p: &Path| fs::canonicalize(p).map_err(CliError::at(p));
    Ok(full(path)?.starts_with(full(dir)?))
}

/// The public key in the file at `path`.
pub fn read_key(path: &Path) -> Result<Root, CliError> {
    let pem = fs::read_to_string(path).map_err(CliError::at(path))?;
    PublicKey::from_pem(&pem)
        .map(Root)
        .map_err(|e| CliError::told(format!("{}: {e}", path.display())))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}
