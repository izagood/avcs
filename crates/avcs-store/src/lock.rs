//! Cross-process advisory locks, sharing the protocol of `src/store/lock.ts`.
//!
//! A lock is a directory, because creating one is atomic: `<name>.lock/owner` holds
//! `<pid>:<unix ms>:<n>`, where `n` tells the locks of one process apart. A holder that crashed
//! stops refreshing that stamp, and a waiter then reclaims the lock. A holder that was only
//! suspended finds out by the stamp no longer being its own.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::AtPath;
use crate::fsio::{encode_segment, mkdir};
use crate::{ObjectStore, StoreError};

/// How to wait for and hold a lock.
#[derive(Debug, Clone)]
pub struct LockOptions {
    /// Give up acquiring after this long.
    pub max_wait: Duration,
    /// Treat a stamp older than this as abandoned.
    pub stale: Duration,
    /// Refresh the stamp this often. Needed when holding longer than other processes'
    /// `stale`, or a waiter would take the lock from a live holder.
    pub heartbeat: Option<Duration>,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            max_wait: Duration::from_secs(10),
            stale: Duration::from_secs(30),
            heartbeat: None,
        }
    }
}

/// A held lock; dropping it releases the lock.
#[derive(Debug)]
#[must_use = "the lock is released as soon as the guard is dropped"]
pub struct LockGuard {
    owner: Arc<Owner>,
    heartbeat: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Wait for the heartbeat first: a stamp landing during the removal would leave a
        // fresh-looking lock nobody holds.
        if let Some((stop, thread)) = self.heartbeat.take() {
            drop(stop);
            let _ = thread.join();
        }
        // Nothing useful to do on failure; the stamp goes stale and the lock is reclaimed.
        if self.is_held() {
            let _ = fs::remove_dir_all(&self.owner.dir);
        } else {
            // Empty, it is nobody's: whoever is about to stamp it will notice and try again.
            let _ = fs::remove_dir(&self.owner.dir);
        }
    }
}

impl LockGuard {
    /// Whether the lock is still this guard's. A process suspended for longer than `stale` may
    /// have lost it to a waiter.
    pub fn is_held(&self) -> bool {
        self.owner.is_held()
    }

    /// Refresh the stamp, and tell whether that was done. If not, the lock may still be this
    /// guard's, but it expires no later than before; see [`is_held`](Self::is_held).
    pub fn renew(&self) -> bool {
        self.owner.renew(stamp)
    }
}

/// The stamp a holder last wrote, by which it recognizes its own lock.
#[derive(Debug)]
struct Owner {
    dir: PathBuf,
    last: Mutex<String>,
}

impl Owner {
    fn last(&self) -> std::sync::MutexGuard<'_, String> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn holds(&self, last: &str) -> bool {
        fs::read_to_string(self.dir.join("owner")).is_ok_and(|now| now == last)
    }

    fn is_held(&self) -> bool {
        self.holds(&self.last())
    }

    /// Stamp the lock again unless somebody else has it by now, and tell whether that was done.
    fn renew(&self, stamp: impl FnOnce(&Path) -> io::Result<String>) -> bool {
        let mut last = self.last();
        if !self.holds(&last) {
            return false;
        }
        match stamp(&self.dir) {
            Ok(new) => {
                *last = new;
                true
            }
            Err(_) => false,
        }
    }

    /// [`renew`](Self::renew), and tell whether to go on doing so: if only the writing failed,
    /// the old stamp stands and the next attempt may work.
    fn keep(&self, stamp: impl FnOnce(&Path) -> io::Result<String>) -> bool {
        self.renew(stamp) || self.is_held()
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// Publish the owner stamp by rename: a half-written one could parse as an ancient time and
/// get a live lock reclaimed. Returns what was written; no two stamps are the same.
fn stamp(dir: &Path) -> io::Result<String> {
    static N: AtomicU64 = AtomicU64::new(0);
    let (pid, n) = (std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let tmp = dir.join(format!("owner.{pid}.{n}.tmp"));
    let owner = format!("{pid}:{}:{n}", now_ms());
    fs::write(&tmp, &owner)
        .and_then(|()| fs::rename(&tmp, dir.join("owner")))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
    Ok(owner)
}

/// Create the lock directory and stamp it. If it cannot be stamped, do not leave it behind,
/// unless it holds somebody else's stamp by now.
fn claim(dir: &Path, stamp: impl FnOnce(&Path) -> io::Result<String>) -> io::Result<String> {
    fs::create_dir(dir)?;
    stamp(dir).inspect_err(|_| {
        let _ = fs::remove_dir(dir);
    })
}

/// Whether an error only says that another process was reclaiming the lock at the same time.
/// macOS reports `InvalidInput` for a directory that is removed while it is being used.
fn is_contention(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::DirectoryNotEmpty | ErrorKind::InvalidInput
    )
}

/// Whether the holder is gone. Without a readable stamp the age of the directory counts: its
/// holder is either still acquiring or never got to write one.
fn is_stale(dir: &Path, stale: Duration) -> bool {
    let stamped = fs::read_to_string(dir.join("owner"))
        .ok()
        .and_then(|s| s.split(':').nth(1)?.trim().parse::<u128>().ok())
        .filter(|ts| *ts > 0);
    if let Some(ts) = stamped {
        return now_ms().saturating_sub(ts) > stale.as_millis();
    }
    fs::metadata(dir)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > stale))
}

/// Acquire the lock `name` under `locks_dir`, waiting for another holder if need be.
pub fn acquire(locks_dir: &Path, name: &str, opts: &LockOptions) -> Result<LockGuard, StoreError> {
    let dir = locks_dir.join(format!("{}.lock", encode_segment(name)));
    let start = Instant::now();
    let first = loop {
        match claim(&dir, stamp) {
            Ok(owner) => break owner,
            Err(e) if e.kind() == ErrorKind::NotFound => mkdir(locks_dir)?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if is_stale(&dir, opts.stale) {
                    match fs::remove_dir_all(&dir) {
                        Err(e) if is_contention(&e) => {}
                        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e).at(dir),
                        _ => continue,
                    }
                }
            }
            Err(e) if is_contention(&e) => {}
            Err(e) => return Err(e).at(dir),
        }
        if start.elapsed() > opts.max_wait {
            return Err(StoreError::LockTimeout(name.to_owned()));
        }
        // Jitter, so that waiters do not retry in step.
        let jitter = now_ms() as u64 ^ u64::from(std::process::id());
        thread::sleep(Duration::from_millis(5 + jitter % 15));
    };
    let owner = Arc::new(Owner {
        dir,
        last: Mutex::new(first),
    });
    let heartbeat = opts.heartbeat.map(|every| {
        let (stop, stopped) = mpsc::channel();
        let owner = Arc::clone(&owner);
        let thread = thread::spawn(move || {
            while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) && owner.keep(stamp)
            {
            }
        });
        (stop, thread)
    });
    Ok(LockGuard { owner, heartbeat })
}

impl ObjectStore {
    /// Acquire one of this store's named locks.
    pub fn lock(&self, name: &str, opts: &LockOptions) -> Result<LockGuard, StoreError> {
        acquire(&self.root.join("locks"), name, opts)
    }

    /// Keep other processes from moving or choosing between copies of an object. The work can
    /// take long in a large store, so the lock is kept fresh.
    pub(crate) fn lock_copies(&self) -> Result<LockGuard, StoreError> {
        self.lock("pack", &self.copies)
    }

    /// [`lock_copies`](Self::lock_copies) for whoever cleans up after a process that was killed:
    /// waits until a lock that it took along has expired, and for others that wait for the same.
    pub(crate) fn lock_copies_of_the_dead(&self) -> Result<LockGuard, StoreError> {
        let max_wait = self.copies.max_wait + 2 * self.copies.stale;
        let opts = LockOptions {
            max_wait,
            ..self.copies.clone()
        };
        self.lock("pack", &opts)
    }
}

/// How [`ObjectStore::lock_copies`] holds its lock.
pub(crate) const COPIES: LockOptions = LockOptions {
    max_wait: Duration::from_secs(10),
    stale: Duration::from_secs(30),
    heartbeat: Some(Duration::from_secs(5)),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_that_could_not_be_stamped_is_not_left_behind() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-claim-{}", std::process::id()));
        let refuse = |_: &Path| Err(io::Error::from(ErrorKind::PermissionDenied));
        assert!(claim(&dir, refuse).is_err());
        assert!(!dir.exists());
        claim(&dir, stamp).unwrap();
        assert!(dir.join("owner").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lock_that_could_not_be_refreshed_says_so_and_is_kept() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-renew-{}", std::process::id()));
        let guard = acquire(&dir, "l", &LockOptions::default()).unwrap();
        let refuse = |_: &Path| Err(io::Error::from(ErrorKind::PermissionDenied));
        assert!(!guard.owner.renew(refuse));
        assert!(guard.is_held() && guard.owner.keep(refuse));
        assert!(guard.renew() && guard.is_held());
        fs::write(guard.owner.dir.join("owner"), "1:1000").unwrap();
        assert!(!guard.renew() && !guard.owner.keep(stamp));
        drop(guard);
        fs::remove_dir_all(dir).unwrap();
    }
}
