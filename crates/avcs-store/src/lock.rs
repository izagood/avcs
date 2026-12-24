//! Cross-process advisory locks, sharing the protocol of `src/store/lock.ts`.
//!
//! A lock is a directory, because creating one is atomic: `<name>.lock/owner` holds
//! `<pid>:<unix ms>`. A holder that crashed stops refreshing that stamp, and a waiter then
//! reclaims the lock.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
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
    dir: PathBuf,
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
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// Publish the owner stamp by rename: a half-written one could parse as an ancient time and
/// get a live lock reclaimed.
fn stamp(dir: &Path) -> io::Result<()> {
    let pid = std::process::id();
    let tmp = dir.join(format!("owner.{pid}.tmp"));
    fs::write(&tmp, format!("{pid}:{}", now_ms()))?;
    fs::rename(tmp, dir.join("owner"))
}

/// Only a readable stamp that is genuinely old counts. A missing or garbled one means the
/// holder is still acquiring.
fn is_stale(dir: &Path, stale: Duration) -> bool {
    fs::read_to_string(dir.join("owner"))
        .ok()
        .and_then(|s| s.split(':').nth(1)?.trim().parse::<u128>().ok())
        .is_some_and(|ts| ts > 0 && now_ms().saturating_sub(ts) > stale.as_millis())
}

/// Acquire the lock `name` under `locks_dir`, waiting for another holder if need be.
pub fn acquire(locks_dir: &Path, name: &str, opts: &LockOptions) -> Result<LockGuard, StoreError> {
    let dir = locks_dir.join(format!("{}.lock", encode_segment(name)));
    let start = Instant::now();
    loop {
        match fs::create_dir(&dir).and_then(|()| stamp(&dir)) {
            Ok(()) => break,
            Err(e) if e.kind() == ErrorKind::NotFound => mkdir(locks_dir)?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if is_stale(&dir, opts.stale) {
                    match fs::remove_dir_all(&dir) {
                        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e).at(dir),
                        _ => continue,
                    }
                }
            }
            Err(e) => return Err(e).at(dir),
        }
        if start.elapsed() > opts.max_wait {
            return Err(StoreError::LockTimeout(name.to_owned()));
        }
        // Jitter, so that waiters do not retry in step.
        let jitter = now_ms() as u64 ^ u64::from(std::process::id());
        thread::sleep(Duration::from_millis(5 + jitter % 15));
    }
    let heartbeat = opts.heartbeat.map(|every| {
        let (stop, stopped) = mpsc::channel();
        let dir = dir.clone();
        let thread = thread::spawn(move || {
            while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                // Fails only if the lock was taken away; the holder cannot act on that here.
                let _ = stamp(&dir);
            }
        });
        (stop, thread)
    });
    Ok(LockGuard { dir, heartbeat })
}

impl ObjectStore {
    /// Acquire one of this store's named locks.
    pub fn lock(&self, name: &str, opts: &LockOptions) -> Result<LockGuard, StoreError> {
        acquire(&self.root.join("locks"), name, opts)
    }
}
