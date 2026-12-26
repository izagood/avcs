//! What git knows about a directory. Without git, or outside of its repositories, nothing.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::CliError;

/// What `git <args>` prints in `dir`, if it succeeds.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let git = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    git.status.success().then_some(())?;
    String::from_utf8(git.stdout).ok()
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
