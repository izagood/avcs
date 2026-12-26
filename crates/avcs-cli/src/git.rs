//! What git knows about a directory. Without git, or outside of its repositories, nothing.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::CliError;

/// `git` in `dir`. Every call has to start here: only a `.git` makes a directory a repository, not
/// what else is in it. Git before 2.38 does not know this setting and ignores it.
fn command(dir: &Path) -> Command {
    let mut git = Command::new("git");
    git.args(["-c", "safe.bareRepository=explicit"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    git
}

/// What `git <args>` prints in `dir`, if it succeeds.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    String::from_utf8(output(dir, args)?).ok()
}

fn output(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let git = command(dir).args(args).output().ok()?;
    git.status.success().then_some(git.stdout)
}

/// The line that `git <args>` prints in `dir`, unless it is empty.
fn line(dir: &Path, args: &[&str]) -> Option<String> {
    let text = git(dir, args)?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The branch that is checked out.
pub fn branch(dir: &Path) -> Option<String> {
    line(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
}

/// The default branch of `origin`.
pub fn default_branch(dir: &Path) -> Option<String> {
    let head = line(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )?;
    head.strip_prefix("origin/").map(str::to_owned)
}

/// Whether `dir` belongs to a repository of git.
pub fn is_in_repo(dir: &Path) -> bool {
    line(dir, &["rev-parse", "--show-toplevel"]).is_some()
}

/// The main working tree of the repository that `dir` belongs to, unless it is `dir`.
pub fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let common = line(dir, &["rev-parse", "--git-common-dir"])?;
    let main = fs::canonicalize(dir.join(common)).ok()?;
    let main = main.parent()?.to_path_buf();
    (fs::canonicalize(dir).ok()? != main).then_some(main)
}

/// The commit that the branch of `dir` left the first of `trunks` at that is here.
pub fn fork_of(dir: &Path, trunks: &[String]) -> Option<(String, String)> {
    let is_here = |trunk: &&String| {
        let name = format!("refs/heads/{trunk}");
        line(dir, &["rev-parse", "--verify", "--quiet", &name]).is_some()
    };
    let trunk = format!("refs/heads/{}", trunks.iter().find(is_here)?);
    Some((line(dir, &["merge-base", &trunk, "HEAD"])?, trunk))
}

/// The commits of `branch` that `commit` does not have.
pub fn since(dir: &Path, commit: &str, branch: &str) -> Vec<String> {
    let range = format!("{commit}..{branch}");
    let all = git(dir, &["rev-list", &range]).unwrap_or_default();
    all.lines().map(str::to_owned).collect()
}

/// The first line of what `commit` says.
pub fn subject(dir: &Path, commit: &str) -> String {
    line(dir, &["log", "-1", "--format=%s", commit]).unwrap_or_default()
}

/// Write the files that `commit` has for `dir` below `to`, an empty directory, as git would check
/// them out. Returns where they are.
pub fn write_files(dir: &Path, commit: &str, to: &Path) -> Result<PathBuf, CliError> {
    let failed = || CliError::told(format!("git could not write the files of {commit}"));
    // Where `dir` is in the working tree, ending in `/` unless it is all of it.
    let below = git(dir, &["rev-parse", "--show-prefix"]).ok_or_else(failed)?;
    let files = to.join("files").join(below.trim_end_matches('\n'));
    fs::create_dir_all(&files).map_err(CliError::at(&files))?;
    let mut prefix = std::ffi::OsString::from("--prefix=");
    prefix.push(to.join("files"));
    prefix.push("/");
    let steps: [&[&std::ffi::OsStr]; 2] = [
        &["read-tree".as_ref(), commit.as_ref()],
        &["checkout-index".as_ref(), "-a".as_ref(), prefix.as_ref()],
    ];
    for step in steps {
        let done = command(dir)
            .args(step)
            .env("GIT_INDEX_FILE", to.join("index"))
            .stdout(Stdio::null())
            .status();
        if !done.is_ok_and(|status| status.success()) {
            return Err(failed());
        }
    }
    Ok(files)
}

/// What git ignores below `dir`.
pub struct Ignored(HashSet<String>);

impl Ignored {
    /// Nothing outside of the repositories of git. Fails if there is one and git does not answer,
    /// since everything in it would be taken for the user's work.
    pub fn of(dir: &Path) -> Result<Self, CliError> {
        let inside = line(dir, &["rev-parse", "--is-inside-work-tree"]);
        if inside.as_deref() != Some("true") {
            let is_there = dir.ancestors().any(|above| above.join(".git").exists());
            return match inside.is_none() && is_there {
                true => Err(CliError::told(
                    "this is a working tree of git, but git does not tell which files it ignores",
                )),
                false => Ok(Self(HashSet::new())),
            };
        }
        let list = [
            "ls-files",
            "-i",
            "-o",
            "--exclude-standard",
            "--directory",
            "-z",
        ];
        let listed = output(dir, &list).ok_or_else(|| {
            CliError::told("git does not tell which files it ignores — nothing was read")
        })?;
        // A directory that is ignored as a whole has a `/` at its end.
        let listed = String::from_utf8_lossy(&listed);
        let paths = listed.split('\0').map(|path| path.trim_end_matches('/'));
        Ok(Self(paths.map(str::to_owned).collect()))
    }

    /// Whether this file or directory is ignored. What is in a directory that is, is not asked for.
    pub fn has(&self, path: &str) -> bool {
        self.0.contains(path)
    }
}

/// How many files there are below `dir` that are neither git's nor AVCS's own, nor ignored by git.
pub fn count_files(dir: &Path) -> Result<usize, CliError> {
    let list = [
        "ls-files",
        "-i",
        "-o",
        "--exclude-standard",
        "--directory",
        "-z",
    ];
    let ignored = git(dir, &list).unwrap_or_default();
    // A directory that is ignored as a whole has a `/` at its end.
    let ignored: HashSet<&str> = ignored
        .split('\0')
        .map(|path| path.trim_end_matches('/'))
        .collect();
    let (mut count, mut left) = (0, vec![(dir.to_path_buf(), String::new())]);
    while let Some((dir, prefix)) = left.pop() {
        for entry in fs::read_dir(&dir).map_err(CliError::at(&dir))? {
            let entry = entry.map_err(CliError::at(&dir))?;
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if path.starts_with(".avcs") || path == ".git" || ignored.contains(path.as_str()) {
                continue;
            }
            // Of the link itself, so that nothing outside is counted.
            let kind = entry.file_type().map_err(CliError::at(entry.path()))?;
            if kind.is_dir() {
                left.push((entry.path(), format!("{path}/")));
            } else if kind.is_file() {
                count += 1;
            }
        }
    }
    Ok(count)
}
