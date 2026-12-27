//! Asking the `git` executable.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::message::{co_authors, is_space};
use crate::{Change, Commit, History, Person, SourceError};

/// How much git may print at once, and so how large a file may be.
const MOST: u64 = 1 << 28;

/// Why git gave no answer.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// There is no git.
    #[error("importing a git history needs a `git` executable on the PATH: {0}")]
    NoGit(io::Error),
    /// Git would take this for an option.
    #[error("the {what} may not start with `-`, as git would take {value:?} for an option")]
    Option {
        /// What it was given as.
        what: &'static str,
        /// The value.
        value: String,
    },
    /// It took too long.
    #[error("git {command} timed out after {} ms", .after.as_millis())]
    TimedOut {
        /// The command of git.
        command: String,
        /// The time it had.
        after: Duration,
    },
    /// It failed.
    #[error("git {command} failed: {why}")]
    Failed {
        /// The command of git.
        command: String,
        /// What it said.
        why: String,
    },
    /// It printed too much, such as a file that is too large.
    #[error("git {0} printed more than {MOST} bytes")]
    TooLong(String),
    /// It could not be run, or there was no place for a copy.
    #[error("git: {0}")]
    Io(#[from] io::Error),
}

/// Where a history is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitTarget {
    /// A directory with a repository, bare or not. It is read where it is.
    Dir(PathBuf),
    /// Something that git can clone.
    Url(String),
    /// A file that `git bundle` made.
    Bundle(PathBuf),
}

impl GitTarget {
    /// What somebody means by `text`: a URL, a file that ends in `.bundle`, or a directory that is
    /// there.
    pub fn guess(text: &str) -> Self {
        if is_url(text) {
            Self::Url(text.to_owned())
        } else if text.ends_with(".bundle") {
            Self::Bundle(text.into())
        } else if Path::new(text).exists() {
            Self::Dir(text.into())
        } else {
            Self::Url(text.to_owned())
        }
    }
}

/// `scheme://…` or `user@host:…`.
fn is_url(text: &str) -> bool {
    let is_scheme =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic() || b == b'+');
    if text.split_once("://").is_some_and(|(s, _)| is_scheme(s)) {
        return true;
    }
    let end = text.find(|c| c == '/' || is_space(c)).unwrap_or(text.len());
    let start = &text[..end];
    let at = start
        .match_indices('@')
        .map(|(at, _)| at)
        .find(|at| *at > 0);
    at.is_some_and(|at| start.rfind(':').is_some_and(|colon| colon > at + 1))
}

/// The commits of a git repository from the first one to a ref. Of a merge only the first parent is
/// followed, so it is what it changed there.
///
/// Every call of git has a time limit, follows no redirects and asks for no password.
pub struct GitCli {
    dir: PathBuf,
    timeout: Option<Duration>,
    /// Those that are left. Not known before the first one is asked for.
    shas: Option<VecDeque<String>>,
    reference: String,
    /// Is removed with this.
    _copy: Option<TempDir>,
}

impl GitCli {
    /// How long a call of git may take if nothing else is said.
    pub const TIMEOUT: Duration = Duration::from_secs(10 * 60);

    /// The history of `reference`, or of `HEAD`. A URL or a bundle is cloned to a temporary
    /// directory first. Without a `timeout` git may take as long as it wants.
    pub fn open(
        target: &GitTarget,
        reference: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<Self, GitError> {
        let mut version = Command::new("git");
        version.arg("--version");
        let is_there = version.stdin(Stdio::null()).output();
        is_there.map_err(GitError::NoGit)?;

        let reference = reference.unwrap_or("HEAD");
        let (what, source) = match target {
            GitTarget::Dir(dir) => ("directory", dir.as_os_str()),
            GitTarget::Url(url) => ("URL", OsStr::new(url)),
            GitTarget::Bundle(file) => ("bundle", file.as_os_str()),
        };
        for (what, value) in [(what, source), ("ref", OsStr::new(reference))] {
            if value.as_encoded_bytes().starts_with(b"-") {
                let value = value.to_string_lossy().into_owned();
                return Err(GitError::Option { what, value });
            }
        }
        let (dir, copy) = match target {
            GitTarget::Dir(dir) => (dir.clone(), None),
            GitTarget::Url(_) | GitTarget::Bundle(_) => {
                let copy = TempDir::new()?;
                let dir = copy.0.join("src.git");
                let args = ["clone", "--bare", "--quiet", "--"].map(OsString::from);
                let args = args.into_iter().chain([source.into(), dir.clone().into()]);
                run(args.collect(), "clone", timeout)?;
                (dir, Some(copy))
            }
        };
        Ok(Self {
            dir,
            timeout,
            shas: None,
            reference: reference.to_owned(),
            _copy: copy,
        })
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        let dir = [OsString::from("-C"), self.dir.clone().into()];
        let all = dir.into_iter().chain(args.iter().map(OsString::from));
        run(all.collect(), args[0], self.timeout)
    }

    fn text(&self, args: &[&str]) -> Result<String, GitError> {
        Ok(String::from_utf8_lossy(&self.git(args)?).into_owned())
    }

    fn commit(&self, sha: String) -> Result<Commit, GitError> {
        const FORMAT: &str = "--format=%an%x00%ae%x00%aI%x00%s%x00%B";
        let about = self.text(&["show", "-s", FORMAT, &sha])?;
        let mut fields = about.splitn(5, '\0').map(str::to_owned);
        let mut field = || fields.next().unwrap_or_default();
        let (name, email, author_date, subject) = (field(), field(), field(), field());
        let mut message = field();
        if message.ends_with('\n') {
            message.pop();
        }

        let parents = self.text(&["rev-list", "--parents", "-n", "1", &sha])?;
        let parent = format!("{sha}^");
        let mut args = vec!["diff-tree"];
        let is_first = parents.trim_matches(is_space).split(' ').count() < 2;
        if is_first {
            args.push("--root");
        }
        args.extend(["--no-renames", "-r", "-z", "--name-status"]);
        if !is_first {
            args.push(&parent);
        }
        args.push(&sha);
        let diff = self.text(&args)?;
        let mut fields = diff.split('\0').filter(|f| !f.is_empty()).peekable();
        // The first commit comes with its name.
        fields.next_if_eq(&sha.as_str());
        let mut changes = Vec::new();
        while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
            changes.push(match status.starts_with('D') {
                true => Change::Delete(path.to_owned()),
                false => Change::Write(path.to_owned()),
            });
        }
        Ok(Commit {
            co_authors: co_authors(&message),
            sha,
            subject,
            message,
            author: Person { name, email },
            author_date,
            changes,
        })
    }
}

impl History for GitCli {
    fn next_commit(&mut self) -> Result<Option<Commit>, SourceError> {
        let shas = match &mut self.shas {
            Some(shas) => shas,
            None => {
                let args = [
                    "rev-list",
                    "--first-parent",
                    "--reverse",
                    &self.reference,
                    "--",
                ];
                let all = self.text(&args)?;
                let all = all.split('\n').filter(|sha| !sha.is_empty());
                self.shas.insert(all.map(str::to_owned).collect())
            }
        };
        let next = shas.pop_front();
        Ok(next.map(|sha| self.commit(sha)).transpose()?)
    }

    fn read(&mut self, commit: &Commit, path: &str) -> Result<Vec<u8>, SourceError> {
        Ok(self.git(&["cat-file", "blob", &format!("{}:{path}", commit.sha)])?)
    }
}

/// What `git <args>` prints. `command` is what to call it if it fails: `args` may have a password.
fn run(args: Vec<OsString>, command: &str, timeout: Option<Duration>) -> Result<Vec<u8>, GitError> {
    let mut git = Command::new("git");
    git.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    // Whoever looked at a URL must not have git go elsewhere, and nobody is there to answer.
    let mut config = vec![
        ("http.followRedirects", "false".to_owned()),
        ("core.askPass", String::new()),
    ];
    if let Some(timeout) = timeout {
        // Git gives up by itself on a server that sends nothing. That also ends the processes that it
        // started, which killing it does not.
        let secs = timeout.as_millis().div_ceil(1000).max(1);
        config.push(("http.lowSpeedLimit", "1".to_owned()));
        config.push(("http.lowSpeedTime", secs.to_string()));
    }
    git.env("GIT_CONFIG_COUNT", config.len().to_string());
    for (i, (key, value)) in config.into_iter().enumerate() {
        git.env(format!("GIT_CONFIG_KEY_{i}"), key);
        git.env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }

    let mut git = git.spawn()?;
    let out = read_all(git.stdout.take().expect("it is piped"));
    let err = read_all(git.stderr.take().expect("it is piped"));
    // Only for what git does not end by itself.
    let until = timeout.map(|timeout| Instant::now() + timeout.mul_f64(1.5));
    let ended = finish(&mut git, &out, &err, until);
    if !matches!(ended, Ok(Some(_))) {
        let _ = git.kill();
        let _ = git.wait();
    }
    let command = command.to_owned();
    let Some((status, out, err)) = ended? else {
        let after = timeout.unwrap_or_default();
        return Err(GitError::TimedOut { command, after });
    };
    if out.len() as u64 > MOST {
        return Err(GitError::TooLong(command));
    }
    if !status.success() {
        let said = String::from_utf8_lossy(&err).trim().to_owned();
        let why = match said.is_empty() {
            true => status.to_string(),
            false => said,
        };
        return Err(GitError::Failed { command, why });
    }
    Ok(out)
}

type Output = Receiver<io::Result<Vec<u8>>>;

/// How a call ended, and what it printed to its two outputs.
type Ended = (ExitStatus, Vec<u8>, Vec<u8>);

/// What `git` came to and printed, or nothing if it is still running at `until`.
fn finish(
    git: &mut Child,
    out: &Output,
    err: &Output,
    until: Option<Instant>,
) -> io::Result<Option<Ended>> {
    let (Some(out), Some(err)) = (receive(out, until)?, receive(err, until)?) else {
        return Ok(None);
    };
    // It has closed what it prints to, so it is about to end.
    loop {
        if let Some(status) = git.try_wait()? {
            return Ok(Some((status, out, err)));
        }
        if until.is_some_and(|until| Instant::now() >= until) {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn receive(from: &Output, until: Option<Instant>) -> io::Result<Option<Vec<u8>>> {
    let got = match until {
        Some(until) => from.recv_timeout(until.saturating_duration_since(Instant::now())),
        None => from.recv().map_err(|_| RecvTimeoutError::Disconnected),
    };
    match got {
        Ok(read) => read.map(Some),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("its output was lost")),
    }
}

/// Read all of `from`, or one byte more than is allowed. Nobody waits for the thread: what git started
/// may keep `from` open after git is gone.
fn read_all(from: impl Read + Send + 'static) -> Output {
    let (to, output) = channel();
    thread::spawn(move || {
        let mut all = Vec::new();
        let read = from.take(MOST + 1).read_to_end(&mut all);
        let _ = to.send(read.map(|_| all));
    });
    output
}

/// A directory that only this user can read, and that is removed when this is dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let mut name = [0; 8];
        getrandom::fill(&mut name).map_err(io::Error::other)?;
        let name = u64::from_ne_bytes(name);
        let dir = std::env::temp_dir().join(format!("avcs-git-import-{name:016x}"));
        let mut new = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
        // Fails if it is there already.
        new.create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_told_from_paths() {
        for url in [
            "https://h/x",
            "HTTP://h",
            "git+ssh://h",
            "git@h:o/r.git",
            "a@b:",
            "@a@b:c",
            "a@b:c.bundle",
        ] {
            assert_eq!(GitTarget::guess(url), GitTarget::Url(url.into()));
        }
        for path in ["a/b@c:d", "@b:c", "a@:c", "a b@c:d", "1://x", "://x"] {
            assert!(!is_url(path), "{path}");
        }
        assert_eq!(
            GitTarget::guess("x.bundle"),
            GitTarget::Bundle("x.bundle".into())
        );
        assert_eq!(GitTarget::guess("."), GitTarget::Dir(".".into()));
        assert_eq!(
            GitTarget::guess("nowhere"),
            GitTarget::Url("nowhere".into())
        );
    }
}
