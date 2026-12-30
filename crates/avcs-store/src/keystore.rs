//! The machine-level private keystore: `<config home>/private/<actor id>.json`.
//!
//! Plain JSON, as in `src/api/keystore.ts`; protection is the file mode (0600 inside a 0700
//! directory).

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use avcs_core::identity::{PublicKey, generate_keypair, public_key_from_private};
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::error::AtPath;
use crate::fsio::{Durability, Staged, is_taken, names, read_opt};
use crate::lock::{LockGuard, LockOptions, acquire};

/// A key file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyFile {
    /// The actor this key signs as. Empty if the file does not say.
    #[serde(default)]
    pub actor_id: String,
    /// PKCS#8 PEM.
    pub private_key: String,
    /// `human`, `ai_agent` or `ci_bot`; absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_kind: Option<String>,
    /// Whether avcs made this key by itself, as nobody had one here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
}

impl KeyFile {
    /// A new key for whoever works on this device. Its name is `agent:` and the start of the
    /// [fingerprint](PublicKey::fingerprint) of its public half.
    pub fn automatic() -> Result<Self, StoreError> {
        let pair = generate_keypair()?;
        Ok(Self {
            actor_id: automatic_name(&PublicKey::from_pem(&pair.public_key)?),
            private_key: pair.private_key,
            actor_kind: Some("ai_agent".into()),
            auto: true,
        })
    }

    /// Whether avcs made this key by itself, and it is called what it has to be called then.
    fn is_automatic(&self, file: &str) -> bool {
        let public = || {
            let pem = public_key_from_private(&self.private_key).ok()?;
            PublicKey::from_pem(&pem).ok()
        };
        let name = |key: PublicKey| automatic_name(&key);
        self.auto && self.actor_id == file && public().map(name).as_deref() == Some(file)
    }
}

fn automatic_name(key: &PublicKey) -> String {
    format!("agent:{}", &key.fingerprint()[..8])
}

impl fmt::Debug for KeyFile {
    /// Leaves the private key out, so a key cannot leak through a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyFile")
            .field("actor_id", &self.actor_id)
            .field("actor_kind", &self.actor_kind)
            .field("auto", &self.auto)
            .finish_non_exhaustive()
    }
}

/// The config home: `$AVCS_CONFIG_HOME`, else `$XDG_CONFIG_HOME/avcs`, else `~/.avcs`.
pub fn config_home() -> Result<PathBuf, StoreError> {
    let var = |k| std::env::var_os(k).filter(|v| !v.is_empty());
    if let Some(p) = var("AVCS_CONFIG_HOME") {
        return Ok(p.into());
    }
    if let Some(p) = var("XDG_CONFIG_HOME") {
        return Ok(Path::new(&p).join("avcs"));
    }
    std::env::home_dir()
        .map(|h| h.join(".avcs"))
        .ok_or_else(|| {
            StoreError::Invalid(
                "no home directory; set AVCS_CONFIG_HOME to a directory outside of the repo".into(),
            )
        })
}

/// A keystore under an explicit config home, so that tests cannot reach the real one.
#[derive(Debug, Clone)]
pub struct Keystore {
    home: PathBuf,
    /// Whether `home` holds nothing that others may read.
    is_private: bool,
}

impl Keystore {
    /// The keystore under `home`, usually [`config_home`].
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            is_private: true,
        }
    }

    /// The keys that only the store at `root` signs with: `<root>/private/<actor id>.json`.
    pub fn of_store(root: impl Into<PathBuf>) -> Self {
        Self {
            home: root.into(),
            is_private: false,
        }
    }

    /// The directory of the key files.
    pub fn dir(&self) -> PathBuf {
        self.home.join("private")
    }

    /// Where the key of `actor_id` is kept. Fails if the id cannot name a file.
    pub fn path(&self, actor_id: &str) -> Result<PathBuf, StoreError> {
        let bad = actor_id.is_empty()
            || actor_id == "."
            || actor_id == ".."
            || actor_id.starts_with('-')
            || actor_id.contains(['/', '\\', '\0']);
        if bad {
            return Err(StoreError::Invalid(format!(
                "invalid actor id for a key file: {actor_id:?} — it must be a single path segment"
            )));
        }
        Ok(self.dir().join(format!("{actor_id}.json")))
    }

    /// Write a key file, readable by its owner only, in place of the one that is there; returns its
    /// path. Whenever this stops, the file is the old one or the new one.
    pub fn save(&self, key: &KeyFile) -> Result<PathBuf, StoreError> {
        let (path, disk, staged) = self.stage(key)?;
        staged.publish()?;
        disk.sync_parent(&path)?;
        Ok(path)
    }

    /// [`save`](Self::save), but only if nothing is there. Otherwise returns `None`.
    pub fn save_new(&self, key: &KeyFile) -> Result<Option<PathBuf>, StoreError> {
        let (path, disk, staged) = self.stage(key)?;
        if !staged.publish_new()? {
            return Ok(None);
        }
        disk.sync_parent(&path)?;
        Ok(Some(path))
    }

    fn stage(&self, key: &KeyFile) -> Result<(PathBuf, Durability, Staged), StoreError> {
        let path = self.path(&key.actor_id)?;
        let dir = self.dir();
        create_private_dir(&dir).at(&dir)?;
        for d in [&self.home, &dir]
            .into_iter()
            .skip(usize::from(!self.is_private))
        {
            // May be someone else's directory (a shared $XDG_CONFIG_HOME); the mode of the
            // file itself still protects the key.
            let _ = set_mode(d, 0o700);
        }
        let json = serde_json::to_vec(key).map_err(|e| StoreError::Invalid(e.to_string()))?;
        // Bulk speed is no reason to lose a key.
        let disk = Durability { fsync: true };
        let staged = disk.stage_private(&path, &json)?;
        Ok((path, disk, staged))
    }

    /// Whether there is anything in the place of the key of `actor_id`, also if
    /// [`load`](Self::load) cannot make a key of it.
    pub fn is_taken(&self, actor_id: &str) -> Result<bool, StoreError> {
        Ok(is_taken(&self.path(actor_id)?))
    }

    /// The key held for `actor_id`. A file that cannot be parsed counts as absent: both mean
    /// "cannot sign". [`is_taken`](Self::is_taken) tells them apart.
    pub fn load(&self, actor_id: &str) -> Result<Option<KeyFile>, StoreError> {
        Ok(read_opt(&self.path(actor_id)?)?
            .and_then(|raw| serde_json::from_slice::<KeyFile>(&raw).ok())
            .filter(|k| !k.private_key.is_empty()))
    }

    /// Whether the key held for `actor_id` is one that avcs made by itself.
    pub fn is_automatic(&self, actor_id: &str) -> Result<bool, StoreError> {
        let key = self.load(actor_id)?;
        Ok(key.is_some_and(|key| key.is_automatic(actor_id)))
    }

    /// Hold the lock on making a key by itself, so that only one is made. Whoever holds it says so
    /// every second, so one that is a few seconds old was left by a process that was killed. Whoever
    /// comes next waits until then, and not until it gives up.
    pub fn lock(&self) -> Result<LockGuard, StoreError> {
        let options = LockOptions {
            stale: Duration::from_secs(3),
            heartbeat: Some(Duration::from_secs(1)),
            ..LockOptions::default()
        };
        acquire(&self.home.join("locks"), "key", &options)
    }

    /// Actor ids this machine can sign as. Never key material.
    pub fn list(&self) -> Result<Vec<String>, StoreError> {
        Ok(names(&self.dir(), false)?
            .iter()
            .filter_map(|f| f.strip_suffix(".json").map(str::to_owned))
            .collect())
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}
