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
use std::sync::{Arc, Mutex, PoisonError, Weak};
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
        self.owner.release();
    }
}

impl LockGuard {
    /// Whether the lock is still this guard's. A process suspended for longer than `stale` may
    /// have lost it to a waiter. If that cannot be told because the stamp cannot be read, not even
    /// after a few tries, this is `false`: nobody may rely on the lock then. It can be `true` again
    /// later.
    pub fn is_held(&self) -> bool {
        self.owner.is_held()
    }

    /// Refresh the stamp, and tell whether that was done. If not, the lock may still be this
    /// guard's, but it expires no later than before; see [`is_held`](Self::is_held).
    pub fn renew(&self) -> bool {
        self.owner.renew(stamp)
    }
}

/// Whose lock it is, as far as a holder can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// The stamp is the one it wrote.
    Us,
    /// The stamp is another one, or gone.
    NotUs,
    /// The stamp cannot be read right now.
    Unknown,
}

/// How often to look at a stamp that cannot be read before giving up, and how long to wait in
/// between. Together that is far less than any lock takes to expire.
const LOOKS: u32 = 5;
const BETWEEN_LOOKS: Duration = Duration::from_millis(5);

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

    /// Look at the stamp once.
    fn look(&self, last: &str) -> Holder {
        match fs::read(self.dir.join("owner")) {
            Ok(now) if now == last.as_bytes() => Holder::Us,
            Ok(_) => Holder::NotUs,
            Err(e) if e.kind() == ErrorKind::NotFound => Holder::NotUs,
            Err(_) => Holder::Unknown,
        }
    }

    /// Look at the stamp, a few times if it cannot be read.
    fn holder(&self, last: &str) -> Holder {
        for _ in 1..LOOKS {
            match self.look(last) {
                Holder::Unknown => thread::sleep(BETWEEN_LOOKS),
                known => return known,
            }
        }
        self.look(last)
    }

    fn is_held(&self) -> bool {
        self.holder(&self.last()) == Holder::Us
    }

    /// Give the lock up, unless it is somebody else's.
    fn release(&self) {
        // Nobody else in this process may do the same meanwhile: the lock could be taken in between.
        let last = self.last();
        // Nothing useful to do on failure, or if the stamp cannot be read and may be somebody
        // else's: it goes stale and the lock is reclaimed.
        if self.holder(&last) == Holder::Us {
            let _ = fs::remove_dir_all(&self.dir);
        } else {
            // Empty, it is nobody's: whoever is about to stamp it will notice and try again.
            let _ = fs::remove_dir(&self.dir);
        }
    }

    /// Stamp the lock again if it is certainly still ours, and tell whether that was done.
    fn renew(&self, stamp: impl FnOnce(&Path) -> io::Result<String>) -> bool {
        self.keep(stamp) == Kept::Renewed
    }

    /// [`renew`](Self::renew), and tell whether to go on doing so.
    fn keep(&self, stamp: impl FnOnce(&Path) -> io::Result<String>) -> Kept {
        let mut last = self.last();
        match self.holder(&last) {
            Holder::Us => {}
            Holder::NotUs => return Kept::Lost,
            Holder::Unknown => return Kept::NotRenewed,
        }
        match stamp(&self.dir) {
            Ok(new) => {
                *last = new;
                Kept::Renewed
            }
            Err(_) => Kept::NotRenewed,
        }
    }

    /// Stamp the lock again and again, waiting by `wait` in between, until that returns `false` or
    /// the lock is somebody else's.
    fn keep_until(&self, every: Duration, mut wait: impl FnMut(Duration) -> bool) {
        let mut next = every;
        while wait(next) {
            next = match self.keep(stamp) {
                Kept::Renewed => every,
                // The stamp has aged by one turn already, so do not wait for a whole one.
                Kept::NotRenewed => every / 4,
                Kept::Lost => return,
            }
        }
    }
}

/// What came of refreshing a stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Renewed,
    /// Reading or writing the stamp failed. The old one stands, as far as anybody can tell, and
    /// the next attempt may work.
    NotRenewed,
    /// It is not our lock any more.
    Lost,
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

/// The locks that this process holds.
static HELD: Mutex<Vec<Weak<Owner>>> = Mutex::new(Vec::new());

/// Give up the locks `name` of this process, whichever thread holds them, for a process that is
/// about to end while others still work: a lock that it left would keep everybody waiting until it
/// is stale. No thread of this process gets a lock from then on.
pub fn release_and_end(name: &str) {
    let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let file = format!("{}.lock", encode_segment(name));
    for owner in held.iter().filter_map(Weak::upgrade) {
        if owner.dir.file_name().is_some_and(|n| n == file.as_str()) {
            owner.release();
        }
    }
    std::mem::forget(held);
}

/// Acquire the lock `name` under `locks_dir`, waiting for another holder if need be.
pub fn acquire(locks_dir: &Path, name: &str, opts: &LockOptions) -> Result<LockGuard, StoreError> {
    let dir = locks_dir.join(format!("{}.lock", encode_segment(name)));
    let start = Instant::now();
    let owner = loop {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        let claimed = claim(&dir, stamp);
        if let Ok(first) = claimed {
            let owner = Arc::new(Owner {
                dir,
                last: Mutex::new(first),
            });
            held.retain(|other| other.strong_count() > 0);
            held.push(Arc::downgrade(&owner));
            break owner;
        }
        drop(held);
        match claimed {
            Ok(_) => unreachable!("it was taken"),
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
    let heartbeat = opts.heartbeat.map(|every| {
        let (stop, stopped) = mpsc::channel();
        let owner = Arc::clone(&owner);
        let thread = thread::spawn(move || {
            owner.keep_until(every, |next| {
                stopped.recv_timeout(next) == Err(RecvTimeoutError::Timeout)
            });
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
        assert_eq!(guard.owner.keep(refuse), Kept::NotRenewed);
        assert!(guard.is_held());
        assert!(guard.renew() && guard.is_held());
        fs::write(guard.owner.dir.join("owner"), "1:1000").unwrap();
        assert!(!guard.renew() && !guard.is_held());
        assert_eq!(guard.owner.keep(stamp), Kept::Lost);
        fs::remove_file(guard.owner.dir.join("owner")).unwrap();
        assert_eq!(guard.owner.keep(stamp), Kept::Lost);
        drop(guard);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Make the stamp of `owner` unreadable. Returns what makes it readable again.
    fn hide_stamp(owner: &Owner) -> impl FnOnce() + use<> {
        // Nobody refreshes the stamp meanwhile.
        let _last = owner.last();
        let (path, kept) = (owner.dir.join("owner"), owner.dir.join("kept"));
        fs::rename(&path, &kept).unwrap();
        // There is something, but reading it fails.
        fs::create_dir(&path).unwrap();
        move || {
            fs::remove_dir(&path).unwrap();
            fs::rename(&kept, &path).unwrap();
        }
    }

    #[test]
    fn a_lock_whose_stamp_cannot_be_read_is_kept_but_not_relied_on() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-unknown-{}", std::process::id()));
        let guard = acquire(&dir, "l", &LockOptions::default()).unwrap();
        let show = hide_stamp(&guard.owner);
        assert!(!guard.is_held() && !guard.renew());
        assert_eq!(guard.owner.keep(stamp), Kept::NotRenewed);
        show();
        assert!(guard.is_held() && guard.renew());

        // Dropping it leaves what may be somebody else's.
        let _show = hide_stamp(&guard.owner);
        let lock = guard.owner.dir.clone();
        drop(guard);
        assert!(lock.join("kept").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_heartbeat_goes_on_until_the_lock_is_lost() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-beats-{}", std::process::id()));
        let guard = acquire(&dir, "l", &LockOptions::default()).unwrap();
        let every = Duration::from_secs(4);
        let owner = &guard.owner;
        let first = owner.last().clone();
        // No time passes here: what the heartbeat would wait for is what happens in between.
        let (mut turn, mut show) = (0, None);
        owner.keep_until(every, |next| {
            turn += 1;
            match turn {
                1 => assert_eq!(next, every),
                2 => {
                    assert_eq!(next, every);
                    assert_ne!(*owner.last(), first);
                    show = Some(hide_stamp(owner));
                }
                3..=9 => assert_eq!(next, every / 4),
                10 => show.take().unwrap()(),
                11 => {
                    assert_eq!(next, every);
                    assert!(owner.is_held());
                    fs::write(owner.dir.join("owner"), "1:1000").unwrap();
                }
                _ => panic!("it goes on without the lock"),
            }
            true
        });
        assert_eq!(turn, 11);
        drop(guard);
        fs::remove_dir_all(dir).unwrap();
    }
}
