//! Durable file primitives.

use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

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
        let (tmp, mut f) = create_beside(path, || TMP.fetch_add(1, Ordering::Relaxed))?;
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

    fn sync_parent(self, path: &Path) -> Result<(), StoreError> {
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

/// Create a file that is to become `path`, under the first free one of the names that `next`
/// numbers.
fn create_beside(
    path: &Path,
    mut next: impl FnMut() -> u64,
) -> Result<(PathBuf, File), StoreError> {
    loop {
        let tmp = tmp_path(path, *PROCESS, next());
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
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

/// What came of [`swap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Swapped {
    Done,
    /// One of the two is not there, and nothing changed.
    Missing,
    /// It cannot be done here, and nothing changed.
    Unsupported,
}

#[cfg(test)]
thread_local! {
    /// Makes this thread behave as where files cannot change places.
    pub(crate) static NO_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Let two files of one directory change places in a single step. Unlike a rename, this keeps
/// what it displaces, so that it can be looked at.
pub(crate) fn swap(a: &Path, b: &Path) -> Swapped {
    #[cfg(test)]
    if NO_SWAP.get() {
        return Swapped::Unsupported;
    }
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
        let (tmp, mut f) = create_beside(&path, || numbers.next().unwrap()).unwrap();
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
    fn two_files_change_places_or_stay() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-swap-{}", std::process::id()));
        mkdir(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::write(&a, "a").unwrap();
        for (from, to) in [(&a, &b), (&b, &a)] {
            assert_ne!(swap(from, to), Swapped::Done);
            assert_eq!(fs::read(&a).unwrap(), b"a");
            assert!(!is_taken(&b));
        }
        fs::write(&b, "b").unwrap();
        let swapped = swap(&a, &b);
        // The systems this is tested on can do it.
        if cfg!(any(target_os = "linux", target_vendor = "apple")) {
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
