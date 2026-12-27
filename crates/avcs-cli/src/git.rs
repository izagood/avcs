//! What git knows about a directory. Without git, or outside of its repositories, nothing.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use crate::error::CliError;

/// Where git looks for a repository from.
enum Found {
    /// One that was named in the environment.
    Named,
    /// The closest directory with a `.git`.
    At(PathBuf),
    /// None, as git could take this other directory for one.
    Unclear(PathBuf),
}

/// The repository of git that `dir` belongs to: only a `.git` makes a directory one, not what else is
/// in it. If git could take another directory on the way there for a repository, there is none.
fn find(dir: &Path) -> Option<Found> {
    if env::var_os("GIT_DIR").is_some() {
        return Some(Found::Named);
    }
    let dir = fs::canonicalize(dir).ok()?;
    for at in dir.ancestors() {
        if is_like_a_git_dir(at) {
            return Some(Found::Unclear(at.to_path_buf()));
        }
        // Git goes on above a directory `.git` that is no repository.
        let git = at.join(".git");
        if git.is_file() || is_like_a_git_dir(&git) {
            return Some(Found::At(at.to_path_buf()));
        }
    }
    None
}

/// Whether git could take `dir` itself for a repository. More than it does, never less.
fn is_like_a_git_dir(dir: &Path) -> bool {
    let is_there = |name: &str| dir.join(name).symlink_metadata().is_ok();
    // Git takes a symbolic link for a HEAD even if it leads nowhere.
    let head = dir.join("HEAD").symlink_metadata();
    head.is_ok_and(|head| !head.is_dir()) && (is_there("refs") || is_there("commondir"))
}

/// Why git is not asked.
enum Refused {
    /// The directory belongs to no repository.
    NoRepo,
    /// Git could take this directory for one, which it is not.
    Unclear(PathBuf),
}

/// `git` in `dir`, unless it belongs to no repository. Every call has to start here.
fn command(dir: &Path) -> Result<Command, Refused> {
    let found = match find(dir).ok_or(Refused::NoRepo)? {
        Found::Unclear(other) => return Err(Refused::Unclear(other)),
        found => found,
    };
    let mut git = Command::new("git");
    // `find` is enough for a git that does not know this setting, which is any before 2.38.
    git.args(["-c", "safe.bareRepository=explicit"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Found::At(top) = found
        && let Some(above) = top.parent()
    {
        // Git does not look further up than we did.
        let set = env::var_os("GIT_CEILING_DIRECTORIES");
        let all = set.iter().flat_map(env::split_paths);
        match env::join_paths(all.chain([above.to_path_buf()])) {
            Ok(all) => {
                git.env("GIT_CEILING_DIRECTORIES", all);
            }
            // A name with a `:` can not be told to git. Then nothing may be there that it could take.
            Err(_) => {
                if let Some(other) = above.ancestors().find(|above| is_like_a_git_dir(above)) {
                    return Err(Refused::Unclear(other.to_path_buf()));
                }
            }
        }
    }
    Ok(git)
}

/// What `git <args>` prints in `dir`, if it succeeds.
pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    String::from_utf8(output(dir, args)?).ok()
}

/// [`git`], for what need not be text.
pub fn output(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let git = command(dir).ok()?.args(args).output().ok()?;
    git.status.success().then_some(git.stdout)
}

/// Run `git <args>` in `dir` for the person, who sees what it prints. Returns whether it succeeded.
pub fn run(dir: &Path, args: &[&str]) -> bool {
    let Ok(mut git) = command(dir) else {
        return false;
    };
    let git = git.args(args).stdin(Stdio::inherit());
    let done = git.stderr(Stdio::inherit()).status();
    done.is_ok_and(|status| status.success())
}

/// Stage what is at `paths` now, also if that is nothing.
pub fn stage(dir: &Path, paths: &[String]) -> bool {
    let list = ["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"];
    let Ok(mut git) = command(dir) else {
        return false;
    };
    let git = git
        .args(list)
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit());
    let Ok(mut git) = git.spawn() else {
        return false;
    };
    let text = paths.iter().map(|path| format!("{path}\0"));
    let text: String = text.collect();
    let fed = git.stdin.take().map(|mut to| to.write_all(text.as_bytes()));
    let done = git.wait();
    fed.is_some_and(|fed| fed.is_ok()) && done.is_ok_and(|status| status.success())
}

/// The names that `git <args>` prints, each with a NUL after it.
pub fn names(dir: &Path, args: &[&str]) -> Option<Vec<String>> {
    let text = git(dir, args)?;
    let names = text.split('\0').filter(|name| !name.is_empty());
    Some(names.map(str::to_owned).collect())
}

/// Where the hooks of the repository that `dir` belongs to are.
pub fn hooks(dir: &Path) -> Option<PathBuf> {
    Some(dir.join(line(dir, &["rev-parse", "--git-path", "hooks"])?))
}

/// The line that `git <args>` prints in `dir`, unless it is empty.
pub fn line(dir: &Path, args: &[&str]) -> Option<String> {
    let text = git(dir, args)?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Run `git <args>` in `dir` with `input`, and let `read` have what it prints.
fn feed<T>(
    dir: &Path,
    args: &[&str],
    input: &[u8],
    read: impl FnOnce(&mut dyn BufRead) -> Option<T>,
) -> Option<T> {
    let mut git = command(dir)
        .ok()?
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let (to, from) = (git.stdin.take(), git.stdout.take());
    // At the same time, as git may print before it has read everything.
    let (is_fed, found) = thread::scope(|scope| {
        let feeding = scope.spawn(move || to.is_some_and(|mut to| to.write_all(input).is_ok()));
        let found = from.and_then(|from| read(&mut BufReader::new(from)));
        (feeding.join().unwrap_or(false), found)
    });
    let is_done = git.wait().is_ok_and(|status| status.success());
    found.filter(|_| is_fed && is_done)
}

/// The name that git has for `content` as the file `path` of `dir`.
pub fn name_of(dir: &Path, path: &str, content: &[u8]) -> Option<String> {
    let args = ["hash-object", "--stdin", "--path", path];
    let mut name = String::new();
    feed(dir, &args, content, |from| {
        from.read_to_string(&mut name).ok()
    })?;
    Some(name.trim().to_owned())
}

/// Those of the objects `names` that git still has and that are not empty. Whether anything leads to
/// them does not matter.
pub fn present(dir: &Path, names: &[&str]) -> Option<Vec<String>> {
    if names.is_empty() {
        return Some(Vec::new());
    }
    let input = names.join("\n") + "\n";
    let mut text = String::new();
    feed(
        dir,
        &["cat-file", "--batch-check"],
        input.as_bytes(),
        |from| from.read_to_string(&mut text).ok(),
    )?;
    let there = text.lines().filter_map(|line| {
        let (name, rest) = line.split_once(' ')?;
        (rest != "missing" && !rest.ends_with(" 0")).then(|| name.to_owned())
    });
    Some(there.collect())
}

/// Give `each` the objects `names` and their contents, as far as git has them.
pub fn contents(dir: &Path, names: &[&str], mut each: impl FnMut(&str, &[u8])) -> Option<()> {
    if names.is_empty() {
        return Some(());
    }
    let input = names.join("\n") + "\n";
    feed(dir, &["cat-file", "--batch"], input.as_bytes(), |from| {
        let (mut line, mut content) = (String::new(), Vec::new());
        for name in names {
            line.clear();
            from.read_line(&mut line).ok()?;
            let (_, rest) = line.trim_end().split_once(' ')?;
            if rest == "missing" {
                continue;
            }
            let size: usize = rest.rsplit(' ').next()?.parse().ok()?;
            // And the end of the line after it.
            content.resize(size + 1, 0);
            from.read_exact(&mut content).ok()?;
            each(name, &content[..size]);
        }
        Some(())
    })
}

/// The directory that all working trees of the repository that `dir` belongs to have in common.
pub fn common_dir(dir: &Path) -> Option<PathBuf> {
    let common = line(dir, &["rev-parse", "--git-common-dir"])?;
    fs::canonicalize(dir.join(common)).ok()
}

/// Where `dir` is in the repository that it belongs to: empty, or a path that ends in `/`.
pub fn below(dir: &Path) -> Option<String> {
    if line(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true") {
        let below = git(dir, &["rev-parse", "--show-prefix"])?;
        return Some(below.trim_end_matches('\n').to_owned());
    }
    // Git does not tell without a working tree.
    let Some(Found::At(top)) = find(dir) else {
        return None;
    };
    let dir = fs::canonicalize(dir).ok()?;
    let below = dir.strip_prefix(top).ok()?.to_str()?;
    Some(match below.is_empty() {
        true => String::new(),
        false => format!("{below}/"),
    })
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

/// The main working tree of the repository that `dir` belongs to, unless it is `dir`.
pub fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let main = common_dir(dir)?.parent()?.to_path_buf();
    (fs::canonicalize(dir).ok()? != main).then_some(main)
}

/// Keep `path`, which begins with `/`, out of git in every working tree of the repository that `dir`
/// belongs to, if there is one.
pub fn exclude(dir: &Path, path: &str, why: &str) -> Result<(), CliError> {
    let Some(common) = line(dir, &["rev-parse", "--git-common-dir"]) else {
        return Ok(());
    };
    let info = dir.join(common).join("info");
    let file = info.join("exclude");
    let mut text = match fs::read(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        found => found.map_err(CliError::at(&file))?,
    };
    if text.split(|b| *b == b'\n').any(|l| l == path.as_bytes()) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend(format!("\n# {why}\n{path}\n").bytes());
    fs::create_dir_all(&info).map_err(CliError::at(&info))?;
    fs::write(&file, text).map_err(CliError::at(&file))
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
            .map_err(|_| failed())?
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

/// Why git tells nothing about `dir`, although there is a `.git`.
pub fn silent(dir: &Path) -> Option<String> {
    let is_there = dir.ancestors().any(|above| above.join(".git").exists());
    if !is_there || line(dir, &["rev-parse", "--git-dir"]).is_some() {
        return None;
    }
    Some(match command(dir) {
        Err(Refused::Unclear(other)) => format!(
            "{} has a HEAD and refs or commondir, so git could take it for a repository — rename one \
             of them, or move it",
            other.display()
        ),
        _ => "there is a .git, but git does not take it for a repository".to_owned(),
    })
}

/// What git ignores below `dir`.
pub struct Ignored(HashSet<String>);

impl Ignored {
    /// Nothing outside of the repositories of git. Fails if there is one and git does not answer,
    /// since everything in it would be taken for the user's work.
    pub fn of(dir: &Path) -> Result<Self, CliError> {
        let inside = line(dir, &["rev-parse", "--is-inside-work-tree"]);
        if inside.as_deref() != Some("true") {
            return match inside.is_none().then(|| silent(dir)).flatten() {
                Some(why) => Err(CliError::told(format!(
                    "git does not tell which files it ignores: {why}"
                ))),
                None => Ok(Self(HashSet::new())),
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
