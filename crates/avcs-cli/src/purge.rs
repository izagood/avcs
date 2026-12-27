//! Taking contents out of git that were evicted from the repository.
//!
//! The same file is usually committed to both. It is taken out of git only if that is sure to lose
//! nothing else: the commits that have it are the last ones of the branch, are nowhere else, and
//! hold nothing but what was undone. Otherwise nothing changes, and the person is told what is left
//! to do.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use avcs_objects::{AnyObject, Operation};
use avcs_store::ObjectStore;

use crate::Output;
use crate::error::CliError;
use crate::git::{self, git, line, silent};

/// What was evicted.
pub struct Purged {
    /// The operations that were undone.
    pub operations: Vec<String>,
    /// The blobs that went, now or before.
    pub blobs: Vec<String>,
    /// The names that git has for the contents that went now.
    pub known: HashSet<String>,
}

/// Why the contents stay in git.
struct Refusal {
    because: String,
    detail: Vec<String>,
    remedy: Vec<String>,
}

/// What to do in git.
enum Plan {
    /// Git does not have them.
    Nothing,
    /// The branch goes back to this commit, or away if there is none.
    Remove {
        branch: String,
        to: Option<String>,
        commits: Vec<String>,
    },
    Refuse(Refusal),
}

/// What the undone operations wrote.
struct Written {
    /// Files whose content was evicted.
    files: BTreeSet<String>,
    /// All files that they are about.
    all: BTreeSet<String>,
    /// Whether every content that git may have is among the known ones.
    is_known: bool,
    /// A file of `files` that another operation wrote as well.
    shared: Option<String>,
}

impl Written {
    fn of(store: &ObjectStore, purged: &Purged) -> Result<Self, CliError> {
        let mut found = Self {
            files: BTreeSet::new(),
            all: BTreeSet::new(),
            is_known: true,
            shared: None,
        };
        let mut others = BTreeSet::new();
        let mut contents = 0;
        for oid in store.list_oids(Some("operation"))? {
            let Ok(AnyObject::Operation(op)) = AnyObject::from_value(&store.get(&oid)?) else {
                continue;
            };
            let Operation { body, target, .. } = *op;
            let entity = target.entity_id;
            let path = body.path.clone().unwrap_or_else(|| entity.clone());
            if !purged.operations.contains(&oid) {
                others.insert(path);
                continue;
            }
            if body.blob_oid.is_some_and(|b| purged.blobs.contains(&b)) {
                found.files.insert(path.clone());
                contents += 1;
            }
            found.all.extend([path, entity]);
        }
        found.is_known = !purged.known.is_empty() && purged.known.len() >= contents;
        found.shared = found.files.intersection(&others).next().cloned();
        Ok(found)
    }
}

fn short(dir: &Path, commit: &str) -> String {
    let short = line(dir, &["rev-parse", "--short", commit]);
    short.unwrap_or_else(|| commit.get(..7).unwrap_or(commit).to_owned())
}

/// The lines that `git <args>` prints. Fails if git does, as nothing is known then.
fn lines(dir: &Path, args: &[&str]) -> Result<Vec<String>, CliError> {
    let text = git(dir, args)
        .ok_or_else(|| CliError::told(format!("git does not answer: git {}", args[0])))?;
    let all = text.lines().filter(|l| !l.is_empty());
    Ok(all.map(str::to_owned).collect())
}

/// Whether `commit` is among those that `from` leads to.
fn is_in(dir: &Path, commit: &str, from: &str) -> bool {
    git(dir, &["merge-base", "--is-ancestor", commit, from]).is_some()
}

/// The files that `commit` changed, from the top of git's working tree.
fn changed(dir: &Path, commit: &str) -> Result<Vec<String>, CliError> {
    let args = [
        "log",
        "-1",
        "--root",
        "-m",
        "--format=",
        "--name-only",
        "--no-renames",
        "-z",
        commit,
    ];
    let text = git(dir, &args)
        .ok_or_else(|| CliError::told(format!("git does not tell what {commit} changed")))?;
    let all = text.split('\0').map(|p| p.trim_start_matches('\n'));
    Ok(all.filter(|p| !p.is_empty()).map(str::to_owned).collect())
}

/// Look at what git has, and decide. `store` is where the objects are.
fn plan(dir: &Path, store: &ObjectStore, purged: &Purged) -> Result<Plan, CliError> {
    if line(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return match silent(dir) {
            Some(why) => Err(CliError::told(why)),
            None => Ok(Plan::Nothing),
        };
    }
    let Some(head) = line(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]) else {
        return Ok(Plan::Nothing);
    };
    let written = Written::of(store, purged)?;
    if written.files.is_empty() {
        return Ok(Plan::Nothing);
    }
    let retry = format!("avcs undo --purge {}", purged.operations.join(" "));
    // Any name may be in it, so none is a pattern.
    let files: Vec<String> = written
        .files
        .iter()
        .map(|f| format!(":(literal){f}"))
        .collect();
    // Where git has the objects as well.
    let copies: Vec<String> = purged
        .blobs
        .iter()
        .map(|b| format!(":(glob).avcs/**/{b}.json"))
        .collect();
    let touching = |from: &[&str], specs: &[String]| {
        let mut args = vec!["log", "--full-history", "--format=%H"];
        args.extend(from);
        args.push("--");
        args.extend(specs.iter().map(String::as_str));
        lines(dir, &args)
    };
    let has = |commit: &str| {
        written.files.iter().any(|file| {
            let of = line(
                dir,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{commit}:./{file}"),
                ],
            );
            of.is_some_and(|of| purged.known.contains(&of))
        })
    };
    let everywhere: [&str; 2] = ["--all", "HEAD"];
    let mut leaking: Vec<String> = touching(&everywhere, &files)?;
    if written.is_known {
        leaking.retain(|commit| has(commit));
    }
    if !copies.is_empty() {
        leaking.extend(touching(&everywhere, &copies)?);
    }
    let leaking: HashSet<String> = leaking.into_iter().collect();
    let Some(any) = leaking.iter().min() else {
        return Ok(Plan::Nothing);
    };
    let named = written.files.iter().cloned().collect::<Vec<_>>().join(", ");
    let rewrite = [
        "    git filter-repo --replace-text <a file with the secret in it>   (keeps the files)",
        "    git filter-repo --invert-paths --path <the file>                (removes the file everywhere)",
        "  Then confirm it worked:  git log --all -S '<the secret>'",
    ]
    .map(str::to_owned);
    let refuse = |because: String, detail: String, remedy: Vec<String>| {
        Ok(Plan::Refuse(Refusal {
            because,
            detail: vec![format!("  {detail}")],
            remedy,
        }))
    };
    let harder = |why: String| {
        let first = "  Removing it is a genuine history rewrite rather than a reset — a different, harder job:";
        let remedy = [vec![first.to_owned()], rewrite.to_vec()].concat();
        refuse("the commit is not at the tip".into(), why, remedy)
    };

    // First what matters most: whoever fetched it has it.
    let refs = lines(dir, &["for-each-ref", "--format=%(refname)"])?;
    for remote in refs.iter().filter(|r| r.starts_with("refs/remotes/")) {
        if let Some(commit) = leaking.iter().find(|c| is_in(dir, c, remote)) {
            return refuse(
                "the commit is already on a remote".into(),
                format!(
                    "{} is reachable from {}",
                    short(dir, commit),
                    remote.trim_start_matches("refs/remotes/")
                ),
                [
                    "  ROTATE THE CREDENTIAL. It is published — anyone who fetched already has it, so rewriting",
                    "  history now cannot un-publish what was already served. avcs will not force-push for you.",
                    "  Cleaning the remote afterwards is your host's procedure, and costs every collaborator a re-clone.",
                ]
                .map(str::to_owned)
                .to_vec(),
            );
        }
    }
    if !written.is_known
        && let Some(file) = &written.shared
    {
        return refuse(
            "it cannot be told which commits have them".into(),
            format!("the bytes are gone here, and other operations wrote {file} as well"),
            [
                vec![
                    "  See whether git has the secret:  git log --all -S '<the secret>'".to_owned(),
                ],
                rewrite.to_vec(),
            ]
            .concat(),
        );
    }
    let Some(branch) = line(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]) else {
        return refuse(
            "HEAD is detached".into(),
            "there is no branch here for avcs to move".into(),
            vec![format!(
                "  Check out the branch that holds those commits, then re-run:  {retry}"
            )],
        );
    };

    // The commits that would go: from the last one back to the first that has any of it.
    let chain = lines(dir, &["rev-list", "--first-parent", "HEAD"])?;
    let depth = chain.iter().rposition(|c| leaking.contains(c));
    let window = &chain[..depth.map_or(0, |at| at + 1)];
    if let Some(aside) = leaking.iter().filter(|c| !window.contains(c)).min() {
        return harder(format!(
            "{} is not on the first-parent line of {branch}",
            short(dir, aside)
        ));
    }
    if !leaking.contains(&head) {
        let later = window.iter().take_while(|c| !leaking.contains(*c)).count();
        return harder(format!(
            "{} holds {named}, and {later} later commit(s) sit on top of it",
            short(dir, window.get(later).unwrap_or(any))
        ));
    }
    for commit in window {
        if line(
            dir,
            &["rev-parse", "--verify", "--quiet", &format!("{commit}^2")],
        )
        .is_some()
        {
            return harder("a merge commit is in the run that would have to be removed".into());
        }
    }

    let own = format!("refs/heads/{branch}");
    let mut others: Vec<(String, String)> = refs
        .iter()
        .filter(|r| **r != own && *r != "refs/stash")
        .map(|r| (r.clone(), r.clone()))
        .collect();
    // Only the last of these has a ref.
    for stash in lines(dir, &["stash", "list", "--format=%gd %H"])? {
        if let Some((name, commit)) = stash.split_once(' ') {
            others.push((name.to_owned(), commit.to_owned()));
        }
    }
    // And other working trees may have one checked out without a branch.
    let mut tree = PathBuf::new();
    for entry in lines(dir, &["worktree", "list", "--porcelain"])? {
        if let Some(path) = entry.strip_prefix("worktree ") {
            tree = path.into();
        } else if let Some(commit) = entry.strip_prefix("HEAD ").filter(|c| **c != *head) {
            others.push((
                format!("the working tree {}", tree.display()),
                commit.to_owned(),
            ));
        }
    }
    for (name, at) in &others {
        if let Some(commit) = window.iter().find(|c| is_in(dir, c, at)) {
            return refuse(
                "another ref still points into that history".into(),
                format!("{} is also reachable from {name}", short(dir, commit)),
                vec![
                    format!(
                        "  Moving `{branch}` alone would leave the bytes reachable, so the purge would not be one."
                    ),
                    format!("  Delete or move that ref yourself, then re-run:  {retry}"),
                ],
            );
        }
    }

    // Git names files from its own top.
    let below = git(dir, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    let below = below.trim_end_matches('\n');
    let is_store = |path: &str| {
        path.strip_prefix(below)
            .is_some_and(|p| p == ".avcs" || p.starts_with(".avcs/"))
    };
    let is_undone = |path: &str| {
        is_store(path)
            || path
                .strip_prefix(below)
                .is_some_and(|p| written.all.contains(p))
    };
    for commit in window {
        let changed = changed(dir, commit)?;
        let more: Vec<String> = changed.iter().filter(|p| !is_undone(p)).cloned().collect();
        let detail = if !more.is_empty() {
            format!("it changes {}, which no undone op covers", more.join(", "))
        } else if !leaking.contains(commit) && !changed.iter().all(|p| is_store(p))
            || changed.is_empty()
        {
            format!(
                "it does not hold the evicted bytes: {}",
                git::subject(dir, commit)
            )
        } else {
            continue;
        };
        let first = [
            "  Dropping that commit would drop that work with it, and you did not ask for that.",
            "  Either undo those ops too and re-run, or rewrite just the leaked content:",
        ]
        .map(str::to_owned);
        return refuse(
            format!("{} also carries work you did not undo", short(dir, commit)),
            detail,
            [first.to_vec(), rewrite.to_vec()].concat(),
        );
    }

    // A reset does not touch files that git does not know.
    let status = git(
        dir,
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--no-renames",
            "-z",
        ],
    )
    .ok_or_else(|| CliError::told("git does not tell what is not committed"))?;
    let dirty: Vec<&str> = status
        .split('\0')
        .filter(|l| l.get(3..).is_some_and(|path| !is_store(path)))
        .collect();
    if !dirty.is_empty() {
        return Ok(Plan::Refuse(Refusal {
            because: "the git tree is not clean".into(),
            detail: dirty.iter().take(5).map(|l| format!("  {l}")).collect(),
            remedy: vec![
                "  Moving HEAD out from under uncommitted work is how work gets lost, so avcs stops here.".into(),
                format!("  Commit those changes or set them aside, then re-run:  {retry}"),
            ],
        }));
    }
    Ok(Plan::Remove {
        branch,
        to: chain.get(window.len()).cloned(),
        commits: window.to_vec(),
    })
}

/// Take `commits` off `branch`, and out of git. The files stay as they are. Returns whether it went.
fn remove(
    dir: &Path,
    branch: &str,
    to: Option<&str>,
    commits: &[String],
    output: &mut Output,
) -> bool {
    let names: Vec<String> = commits
        .iter()
        .map(|c| format!("{} {}", short(dir, c), git::subject(dir, c)))
        .collect();
    let own = format!("refs/heads/{branch}");
    let moved = match to {
        Some(to) => git(dir, &["reset", "--quiet", "--mixed", to]),
        None => git(dir, &["update-ref", "-d", &own, &commits[0]]),
    };
    if moved.is_none() {
        output.say(format!(
            "git: could NOT move `{branch}` off those commits, so git still holds the bytes."
        ));
        output.say("  Nothing was pruned. Check `git status` and `git log`, then re-run once git is happy.");
        output.failed = true;
        return false;
    }
    if to.is_none() {
        git(dir, &["rm", "-r", "--cached", "-q", "--", ":/"]);
    }
    git(dir, &["update-ref", "-d", "ORIG_HEAD"]);
    // Never of the stashes: the older ones are nowhere but in their log.
    match to {
        Some(_) => git(
            dir,
            &["reflog", "expire", "--expire-unreachable=now", "HEAD", &own],
        ),
        // Git does not find the log of a `HEAD` without a commit by its name. Set like this, and not
        // by an option, the time does not count for the stashes.
        None => git(
            dir,
            &[
                "-c",
                "gc.reflogExpire=never",
                "-c",
                "gc.reflogExpireUnreachable=now",
                "reflog",
                "expire",
                "--all",
            ],
        ),
    };
    git(dir, &["gc", "--prune=now", "--quiet"]);

    let left: Vec<String> = commits
        .iter()
        .filter(|c| git(dir, &["cat-file", "-e", &format!("{c}^{{commit}}")]).is_some())
        .map(|c| short(dir, c))
        .collect();
    let pruned = match left.is_empty() {
        true => ", and pruned the objects",
        false => "",
    };
    output.say(format!(
        "git: removed {} commit(s) holding those bytes from `{branch}`{pruned}.",
        commits.len()
    ));
    names
        .iter()
        .for_each(|name| output.say(format!("  - {name}")));
    output.say(match to {
        Some(to) => format!("  {branch} is now at {}.", short(dir, to)),
        None => format!("  {branch} is unborn now — that run was its whole history."),
    });
    output.say("  The working tree is untouched, so the leaked file is still on disk and no longer tracked — fix it before you commit again.");
    if !left.is_empty() {
        output.say(format!(
            "  WARNING: git can still read {} — something else holds it.",
            left.join(", ")
        ));
        output.say("  Check `git fsck --lost-found`, other worktrees, and `git reflog --all`, then re-check with `git log --all -S '<the secret>'`.");
        output.failed = true;
    }
    true
}

/// Take what was purged out of git too, or tell what is left there. Returns whether the person was
/// told that the file is still on disk.
pub fn settle_git(
    dir: &Path,
    store: &ObjectStore,
    purged: &Purged,
    is_kept: bool,
    output: &mut Output,
) -> bool {
    let refusal = match plan(dir, store, purged) {
        Ok(Plan::Nothing) => return false,
        Ok(_) if is_kept => {
            output.say("git: --no-git — git still holds its own copy of those bytes, and clearing it is on you.");
            output.say(format!(
                "  When you want avcs to try:  avcs undo --purge {}",
                purged.operations.join(" ")
            ));
            return false;
        }
        Ok(Plan::Remove {
            branch,
            to,
            commits,
        }) => {
            return remove(dir, &branch, to.as_deref(), &commits, output);
        }
        Ok(Plan::Refuse(refusal)) => refusal,
        // The rest is done, so this must not look as if it was not.
        Err(e) => Refusal {
            because: "what git has could not be told".into(),
            detail: vec![format!("  {e}")],
            remedy: vec!["  Look for it yourself:  git log --all -S '<the secret>'".into()],
        },
    };
    output.say(format!(
        "git: those bytes may be in git too, and avcs did NOT remove them — {}.",
        refusal.because
    ));
    refusal
        .detail
        .iter()
        .chain(&refusal.remedy)
        .for_each(|l| output.say(l));
    false
}
