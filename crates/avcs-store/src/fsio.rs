//! Durable file primitives.

use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::StoreError;
use crate::error::AtPath;

/// Makes temp names unique across every store this process has open.
static TMP: AtomicU64 = AtomicU64::new(0);

/// Tells the temp names of this process from those of any other, also one in another container
/// or on another machine, where process ids repeat.
static PROCESS: LazyLock<u64> = LazyLock::new(random);

/// A random number: the hash of nothing, under keys that the system picked at random.
pub(crate) fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

/// Whether writes wait for the disk. `AVCS_NO_FSYNC=1` trades durability for bulk speed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Durability {
    pub(crate) fsync: bool,
}

impl Durability {
    pub(crate) fn from_env() -> Self {
        Self {
            fsync: std::env::var_os("AVCS_NO_FSYNC").is_none_or(|v| v != "1"),
        }
    }

    /// Replace `path` atomically, without yet persisting the directory entry: a reader sees
    /// the old file or the complete new one, never a torn write.
    pub(crate) fn replace(self, path: &Path, data: &[u8]) -> Result<(), StoreError> {
        self.stage(path, data)?.publish()
    }

    /// Everything [`replace`](Self::replace) does except the last step, putting it in place.
    pub(crate) fn stage(self, path: &Path, data: &[u8]) -> Result<Staged, StoreError> {
        self.stage_with(path, data, OpenOptions::new().write(true))
    }

    /// [`stage`](Self::stage) a file that nobody but its owner can read at any time.
    pub(crate) fn stage_private(self, path: &Path, data: &[u8]) -> Result<Staged, StoreError> {
        let mut open = OpenOptions::new();
        open.write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        self.stage_with(path, data, &mut open)
    }

    fn stage_with(
        self,
        path: &Path,
        data: &[u8],
        open: &mut OpenOptions,
    ) -> Result<Staged, StoreError> {
        let (tmp, mut f) = create_beside(path, open, || TMP.fetch_add(1, Ordering::Relaxed))?;
        let staged = Staged {
            tmp,
            path: path.to_owned(),
        };
        f.write_all(data).at(&staged.tmp)?;
        if self.fsync {
            f.sync_all().at(&staged.tmp)?;
        }
        Ok(staged)
    }

    /// [`replace`](Self::replace), then persist the directory entry.
    pub(crate) fn write_atomic(self, path: &Path, data: &[u8]) -> Result<(), StoreError> {
        self.replace(path, data)?;
        self.sync_parent(path)
    }

    /// Append and persist.
    pub(crate) fn append(self, path: &Path, data: &str) -> Result<(), StoreError> {
        let mut f = OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .at(path)?;
        // One write call: O_APPEND keeps concurrent writers from interleaving records.
        f.write_all(data.as_bytes()).at(path)?;
        self.sync_file(&f, path)?;
        self.sync_parent(path)
    }

    /// Persist what was written to `file`, which is at `path`.
    pub(crate) fn sync_file(self, file: &File, path: &Path) -> Result<(), StoreError> {
        match self.fsync {
            true => file.sync_all().at(path),
            false => Ok(()),
        }
    }

    pub(crate) fn sync_parent(self, path: &Path) -> Result<(), StoreError> {
        path.parent().map_or(Ok(()), |dir| self.sync_dir(dir))
    }

    /// Persist a directory's entries. Platforms that refuse to fsync a directory rely on the
    /// ordering of the rename itself, so those refusals are not errors.
    pub(crate) fn sync_dir(self, dir: &Path) -> Result<(), StoreError> {
        if !self.fsync {
            return Ok(());
        }
        match File::open(dir).and_then(|d| d.sync_all()) {
            Err(e)
                if !matches!(
                    e.kind(),
                    ErrorKind::IsADirectory
                        | ErrorKind::PermissionDenied
                        | ErrorKind::InvalidInput
                        | ErrorKind::NotFound
                ) =>
            {
                Err(e).at(dir)
            }
            _ => Ok(()),
        }
    }
}

/// The `n`th name that `process` has for a file that is to become `path`. No other process uses
/// it, so a writer whose file was removed cannot put somebody else's in place. The reference
/// store names its own `<path>.tmp-<pid>-<n>` and writes over what is there, so these must
/// differ. A repository that keeps its store in git ignores `*.tmp*`.
fn tmp_path(path: &Path, process: u64, n: u64) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.new-{process:016x}-{n}"));
    PathBuf::from(tmp)
}

/// Whether a file name is one that [`tmp_path`] or the reference store gives to a file that is
/// not complete yet.
pub(crate) fn is_temporary(name: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let random =
        |s: &str| s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let ends_with = |mark: &str, is_process: &dyn Fn(&str) -> bool| {
        name.rsplit_once(mark)
            .and_then(|(_, end)| end.split_once('-'))
            .is_some_and(|(process, n)| is_process(process) && number(n))
    };
    ends_with(".tmp-", &number) || ends_with(".tmp.new-", &random)
}

/// Create a file that is to become `path` as `open` says, under the first free one of the names that
/// `next` numbers.
fn create_beside(
    path: &Path,
    open: &mut OpenOptions,
    mut next: impl FnMut() -> u64,
) -> Result<(PathBuf, File), StoreError> {
    loop {
        let tmp = tmp_path(path, *PROCESS, next());
        match open.create_new(true).open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            // Not made by this process. It may share its content with an object: leave it alone.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).at(tmp),
        }
    }
}

/// A complete file waiting to be put in place; dropping it instead discards it.
#[must_use = "a staged file is discarded unless it is published"]
pub(crate) struct Staged {
    tmp: PathBuf,
    path: PathBuf,
}

impl Staged {
    /// Put the file in place where there is none. Returns `false`, and leaves what is there, if
    /// there is one by now.
    pub(crate) fn publish_new(self) -> Result<bool, StoreError> {
        put_new(&self.tmp, &self.path).at(&self.path)
    }

    /// Put the file at another path instead, which is in the same directory.
    pub(crate) fn publish_as(self, path: &Path) -> Result<(), StoreError> {
        fs::rename(&self.tmp, path).at(path)
    }

    /// Put the file in place with a single rename.
    pub(crate) fn publish(self) -> Result<(), StoreError> {
        fs::rename(&self.tmp, &self.path).at(&self.path)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Already gone once published.
        let _ = fs::remove_file(&self.tmp);
    }
}

/// Put the file `from` at `to` if there is nothing. Returns `false`, and leaves what is there, if
/// there is something. Afterwards `from` may still be there.
pub(crate) fn put_new(from: &Path, to: &Path) -> io::Result<bool> {
    put_new_by(from, to, |from, to| fs::hard_link(from, to))
}

/// [`put_new`], given the step that fails if the target exists. Where a filesystem has no hard
/// links, looking first and renaming is the closest there is.
fn put_new_by(
    from: &Path,
    to: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<bool> {
    match link(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(_) if is_taken(to) => Ok(false),
        Err(_) => fs::rename(from, to).map(|()| true),
    }
}

/// What came of [`Swaps::swap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Swapped {
    Done,
    /// One of the two is not there, and nothing changed.
    Missing,
    /// It cannot be done here, and nothing changed.
    Unsupported,
}

/// How the files of this thread change places, for tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exchange {
    /// As the system does it.
    Real,
    /// Not at all.
    Refused,
    /// The system says so, but it was a rename.
    Pretended,
}

#[cfg(test)]
thread_local! {
    pub(crate) static EXCHANGE: std::cell::Cell<Exchange> =
        const { std::cell::Cell::new(Exchange::Real) };
    /// The next time this thread reads this file, it seems to be missing.
    pub(crate) static MISSED: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Lets files of one store change places, once it is known that they really do there.
#[derive(Debug, Default)]
pub(crate) struct Swaps {
    /// It was seen to work. Anything else is not remembered: a trial can also fail for a reason
    /// that passes.
    work: AtomicBool,
}

impl Swaps {
    /// Let two files of one directory change places in a single step. Unlike a rename, this keeps
    /// what it displaces, so that it can be looked at.
    pub(crate) fn swap(&self, a: &Path, b: &Path) -> Swapped {
        if !self.work.load(Ordering::Relaxed) {
            if !try_swap(b).unwrap_or(false) {
                return Swapped::Unsupported;
            }
            self.work.store(true, Ordering::Relaxed);
        }
        swap(a, b)
    }
}

/// Whether files really change places in the directory of `path`: some filesystems say that they
/// did when one has replaced the other. Tried with two files that nobody else uses. If this
/// process is killed on the way, they are temporary files like any other.
pub(crate) fn try_swap(path: &Path) -> Result<bool, StoreError> {
    // They are gone right after, so they need not reach the disk.
    let trial = |data| Durability { fsync: false }.stage(path, data);
    let (a, b) = (trial(b"a")?, trial(b"b")?);
    let holds = |file: &Staged, data| fs::read(&file.tmp).is_ok_and(|there| there == data);
    Ok(swap(&a.tmp, &b.tmp) == Swapped::Done && holds(&a, b"b") && holds(&b, b"a"))
}

fn swap(a: &Path, b: &Path) -> Swapped {
    #[cfg(test)]
    let exchange = |a: &Path, b: &Path| match EXCHANGE.get() {
        Exchange::Real => exchange(a, b),
        Exchange::Refused => Err(ErrorKind::Unsupported.into()),
        Exchange::Pretended => fs::symlink_metadata(b).and_then(|_| fs::rename(a, b)),
    };
    match exchange(a, b) {
        Ok(()) => Swapped::Done,
        Err(e) if e.kind() == ErrorKind::NotFound => Swapped::Missing,
        // Systems and filesystems have many ways to say so. If it is something else, whatever is
        // done instead fails, too, and tells.
        Err(_) => Swapped::Unsupported,
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn exchange(_: &Path, _: &Path) -> io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

/// Whether there is anything at `path`, even a link to nowhere.
pub(crate) fn is_taken(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Create a directory and its parents.
pub(crate) fn mkdir(dir: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(dir).at(dir)
}

/// Read a file, or `None` if it does not exist.
pub(crate) fn read_opt(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    #[cfg(test)]
    if MISSED.with_borrow_mut(|missed| missed.take_if(|m| m == path).is_some()) {
        return Ok(None);
    }
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).at(path),
    }
}

/// Read a file as text (invalid UTF-8 replaced, as Node does); a missing file is empty.
pub(crate) fn read_text(path: &Path) -> Result<String, StoreError> {
    Ok(read_opt(path)?.map_or_else(String::new, |b| String::from_utf8_lossy(&b).into_owned()))
}

/// Entry names in a directory, sorted; a missing directory is empty.
pub(crate) fn names(dir: &Path, want_dirs: bool) -> Result<Vec<String>, StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).at(dir),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.at(dir)?;
        if entry.file_type().at(entry.path())?.is_dir() == want_dirs {
            // Names this store writes are always UTF-8; anything else is not ours.
            out.extend(entry.file_name().into_string());
        }
    }
    out.sort();
    Ok(out)
}

/// Percent-encode a name that must stay a single path segment. `%` goes first, so that
/// `a/b` and the literal `a%2Fb` remain distinct.
pub(crate) fn encode_segment(name: &str) -> String {
    name.replace('%', "%25")
        .replace('/', "%2F")
        .replace('\\', "%5C")
}

/// Inverse of [`encode_segment`].
pub(crate) fn decode_segment(file: &str) -> String {
    file.replace("%2F", "/")
        .replace("%5C", "\\")
        .replace("%25", "%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ci() -> bool {
        std::env::var_os("CI").is_some()
    }

    #[test]
    fn a_temporary_file_that_was_left_behind_is_not_written_to() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-left-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, "stored").unwrap();
        let left = [0, 1].map(|n| tmp_path(&path, *PROCESS, n));
        for tmp in &left {
            if fs::hard_link(&path, tmp).is_err() {
                fs::copy(&path, tmp).unwrap();
            }
        }
        let mut numbers = 0..;
        let (tmp, mut f) = create_beside(&path, OpenOptions::new().write(true), || {
            numbers.next().unwrap()
        })
        .unwrap();
        f.write_all(b"other").unwrap();
        assert_eq!(tmp, tmp_path(&path, *PROCESS, 2));
        assert!(!tmp.to_string_lossy().contains(".tmp-"));
        for kept in left.iter().chain([&path]) {
            assert_eq!(fs::read(kept).unwrap(), b"stored");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_names_of_temporary_files_are_taken_for_one() {
        let ours = [0, *PROCESS, u64::MAX].map(|process| tmp_path(Path::new("f"), process, 3));
        for name in &ours {
            let name = name.to_str().unwrap();
            assert!(is_temporary(name), "{name}");
            // Repositories that keep the store in git ignore `*.tmp*`.
            assert!(name.contains(".tmp"), "{name}");
        }
        for name in [
            "f.tmp.new-0123456789abcdef-12",
            "f.tmp-12-3",
            "view:a.tmp-1-2.tmp-3-4",
        ] {
            assert!(is_temporary(name), "{name}");
        }
        for name in [
            "f",
            "f.tmp",
            "f.tmp-1",
            "f.tmp-1-",
            "f.tmp-a-1",
            "f.tmp-1-2.json",
            "f.tmp.new-0123456789abcdef",
            "f.tmp.new-0123456789abcdef-",
            "f.tmp.new-0123456789abcdeg-1",
            "f.tmp.new-0123456789ABCDEF-1",
            "f.tmp.new-0123456789abcde-1",
            "f.tmp-0123456789abcdef-1",
        ] {
            assert!(!is_temporary(name), "{name}");
        }
    }

    #[test]
    fn processes_name_their_temporary_files_differently() {
        assert_ne!(random(), random());
        let path = Path::new("f");
        assert_ne!(tmp_path(path, 1, 7), tmp_path(path, 2, 7));
        // Run this test in another process, which tells its number.
        const ASKED: &str = "AVCS_TEST_TELL_PROCESS";
        if std::env::var_os(ASKED).is_some() {
            println!("process={:016x}", *PROCESS);
            return;
        }
        let other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("fsio::tests::processes_name_their_temporary_files_differently")
            .env(ASKED, "1")
            .output()
            .unwrap();
        let told = String::from_utf8(other.stdout).unwrap();
        assert!(told.contains("process="), "{told}");
        assert!(!told.contains(&format!("process={:016x}", *PROCESS)));
    }

    #[test]
    fn a_store_waits_for_the_disk_unless_it_or_the_environment_says_not_to() {
        // Run this test in another process for each environment: this one's may be either.
        const ASKED: &str = "AVCS_TEST_TELL_FSYNC";
        if std::env::var_os(ASKED).is_some() {
            let without = crate::ObjectStore::new("unused").without_fsync();
            // Made afterwards, for the same directory.
            let usual = crate::ObjectStore::new("unused");
            println!("fsync={},{}", usual.disk.fsync, without.disk.fsync);
            return;
        }
        for (variable, expected) in [
            (None, "fsync=true,false"),
            (Some("0"), "fsync=true,false"),
            (Some("1"), "fsync=false,false"),
        ] {
            let mut test = std::process::Command::new(std::env::current_exe().unwrap());
            test.args(["--exact", "--nocapture"])
                .arg("fsio::tests::a_store_waits_for_the_disk_unless_it_or_the_environment_says_not_to")
                .env(ASKED, "1")
                .env_remove("AVCS_NO_FSYNC");
            if let Some(value) = variable {
                test.env("AVCS_NO_FSYNC", value);
            }
            let told = String::from_utf8(test.output().unwrap().stdout).unwrap();
            assert!(told.contains(expected), "{variable:?}: {told}");
        }
    }

    #[test]
    fn two_files_change_places_or_stay() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-swap-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let swaps = Swaps::default();
        fs::write(&a, "a").unwrap();
        for (from, to) in [(&a, &b), (&b, &a)] {
            assert_ne!(swaps.swap(from, to), Swapped::Done);
            assert_eq!(fs::read(&a).unwrap(), b"a");
            assert!(!is_taken(&b));
        }
        fs::write(&b, "b").unwrap();
        let swapped = swaps.swap(&a, &b);
        // CI and Macs can do it. Elsewhere it depends on what is mounted.
        if cfg!(target_vendor = "apple") || (cfg!(target_os = "linux") && ci()) {
            assert_eq!(swapped, Swapped::Done);
        }
        let expected: [&[u8]; 2] = match swapped {
            Swapped::Done => [b"b", b"a"],
            _ => [b"a", b"b"],
        };
        assert_eq!([&a, &b].map(|p| fs::read(p).unwrap()), expected);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_change_places_only_where_that_was_seen_to_work() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-trial-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let swaps = Swaps::default();
        let there = || [&a, &b].map(|p| fs::read(p).unwrap());
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        for how in [Exchange::Pretended, Exchange::Refused] {
            EXCHANGE.set(how);
            for _ in 0..2 {
                assert_eq!(swaps.swap(&a, &b), Swapped::Unsupported, "{how:?}");
                assert_eq!(there(), [b"a", b"b"]);
            }
        }
        EXCHANGE.set(Exchange::Real);
        // Nor where it cannot be tried.
        let nowhere = dir.join("none/b");
        assert_eq!(swaps.swap(&a, &nowhere), Swapped::Unsupported);
        assert_eq!(names(&dir, false).unwrap(), ["a", "b"], "no trial is left");
        // A trial that failed is not the last one.
        if try_swap(&b).unwrap() {
            assert_eq!(swaps.swap(&a, &b), Swapped::Done);
            assert_eq!(there(), [b"b", b"a"]);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trials_at_the_same_time_or_cut_short_do_no_harm() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-trials-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let path = dir.join("f");
        fs::write(&path, "stored").unwrap();
        let works = try_swap(&path).unwrap();
        // The file of one that was killed is there, and does not get in the way.
        let killed = Durability { fsync: false }.stage(&path, b"a").unwrap();
        let left = killed.tmp.clone();
        std::mem::forget(killed);
        assert!(is_temporary(left.file_name().unwrap().to_str().unwrap()));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        assert_eq!(try_swap(&path).unwrap(), works);
                    }
                });
            }
        });
        // Where somebody clears the files away meanwhile, it may fail, but never be wrong.
        EXCHANGE.set(Exchange::Pretended);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    for name in names(&dir, false).unwrap() {
                        if is_temporary(&name) {
                            let _ = fs::remove_file(dir.join(name));
                        }
                    }
                }
            });
            for _ in 0..200 {
                assert!(!try_swap(&path).unwrap_or(false));
            }
            done.store(true, Ordering::Relaxed);
        });
        EXCHANGE.set(Exchange::Real);
        assert_eq!(fs::read(&path).unwrap(), b"stored");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_file_never_replaces_one_that_is_there() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-fsio-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let path = dir.join("f");
        let disk = Durability { fsync: false };
        let no_links = |_: &Path, _: &Path| Err(ErrorKind::Unsupported.into());
        for links in [true, false] {
            let put = |data: &str| {
                let staged = disk.stage(&path, data.as_bytes()).unwrap();
                match links {
                    true => staged.publish_new().unwrap(),
                    false => put_new_by(&staged.tmp, &path, no_links).unwrap(),
                }
            };
            assert!(put("first"));
            assert!(!put("second"));
            assert_eq!(fs::read(&path).unwrap(), b"first");
            let mut left = names(&dir, false).unwrap();
            left.retain(|name| !name.starts_with('.'));
            assert_eq!(left, ["f"], "no temporary file is left");
            fs::remove_file(&path).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
