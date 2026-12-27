//! Taking contents out of git that were evicted from the repository.
//!
//! The same file is usually committed to both. It is taken out of git only if that is sure to lose
//! nothing else: the commits that have it are the last ones of the branch, are nowhere else, and
//! hold nothing but what was undone. Otherwise nothing changes, and the person is told what is left
//! to do.
//!
//! What a version of a file in git is, its content tells: it is what was evicted, or AVCS still has
//! it, or neither. The last is never taken away, and never passed over in silence.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use avcs_core::Value;
use avcs_objects::{AnyObject, Operation};
use avcs_repo::oid_of_content;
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
    /// The names that git has for the contents that went now, by operation.
    pub known: HashMap<String, Vec<String>>,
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
    /// The names that git has for the evicted contents, as far as they are known.
    names: HashSet<String>,
    /// The evicted blobs.
    evicted: HashSet<String>,
    /// Those of them that git may have under a name that is not known.
    unnamed: HashSet<String>,
}

impl Written {
    fn of(store: &ObjectStore, purged: &Purged) -> Result<Self, CliError> {
        let mut found = Self {
            files: BTreeSet::new(),
            all: BTreeSet::new(),
            names: purged.known.values().flatten().cloned().collect(),
            evicted: purged.blobs.iter().cloned().collect(),
            unnamed: HashSet::new(),
        };
        for oid in &purged.operations {
            let Ok(AnyObject::Operation(op)) = AnyObject::from_value(&store.get(oid)?) else {
                continue;
            };
            let Operation { body, target, .. } = *op;
            let entity = target.entity_id;
            let path = body.path.clone().unwrap_or_else(|| entity.clone());
            if let Some(blob) = body.blob_oid.filter(|b| purged.blobs.contains(b)) {
                found.files.insert(path.clone());
                if purged.known.get(oid).is_none_or(Vec::is_empty) {
                    found.unnamed.insert(blob);
                }
            }
            found.all.extend([path, entity]);
        }
        Ok(found)
    }
}

/// What a content in git is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// It was evicted.
    Evicted,
    /// AVCS has it as well, and did not undo it.
    Kept,
    /// AVCS does not have it. Whether what is secret is in it as well cannot be told.
    Other,
    /// AVCS does not have it either, but nothing is in it, so nothing secret is.
    Empty,
}

/// A file as a commit made it, or as it is staged.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Version {
    /// From the top of git's working tree.
    path: String,
    /// The name of the content.
    name: String,
}

/// What git still has once no commit that can be found has it, or it was taken away.
#[derive(Default)]
struct Left {
    /// The names of evicted contents.
    names: Vec<String>,
    /// How many contents of these files AVCS does not have.
    others: usize,
    /// Whether git may have a content that it was not asked for.
    is_open: bool,
}

/// The repository of git that `dir` belongs to, and what it has of the undone files.
struct Look<'a> {
    dir: &'a Path,
    store: &'a ObjectStore,
    written: Written,
    /// Where `dir` is in it.
    below: String,
    /// What the contents are that were looked at.
    kinds: HashMap<String, Kind>,
    /// The commits that a ref leads to and that changed one of the files, and what they made of them.
    commits: HashMap<String, Vec<Version>>,
    /// Those that have the evicted objects of AVCS itself.
    copies: Vec<String>,
    /// Where to look from: every ref, `HEAD` and every stash.
    from: Vec<String>,
    refs: Vec<String>,
    stashes: Vec<(String, String)>,
    head: Option<String>,
    has_tree: bool,
}

impl<'a> Look<'a> {
    /// `None` if `dir` belongs to no repository of git, or nothing was evicted.
    fn at(
        dir: &'a Path,
        store: &'a ObjectStore,
        purged: &Purged,
    ) -> Result<Option<Self>, CliError> {
        if line(dir, &["rev-parse", "--git-dir"]).is_none() {
            return match silent(dir) {
                Some(why) => Err(CliError::told(why)),
                None => Ok(None),
            };
        }
        let written = Written::of(store, purged)?;
        if written.files.is_empty() {
            return Ok(None);
        }
        let below = git::below(dir)
            .ok_or_else(|| CliError::told("git does not tell where its files are"))?;
        let head = line(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]);
        let refs = lines(dir, &["for-each-ref", "--format=%(refname)"])?;
        // Only the last of these has a ref.
        let mut stashes = Vec::new();
        if refs.iter().any(|r| r == "refs/stash") {
            let list = ["log", "-g", "--format=%gd %H", "refs/stash", "--"];
            let all = lines(dir, &list)?.into_iter();
            stashes.extend(all.filter_map(|stash| {
                let (name, commit) = stash.split_once(' ')?;
                Some((name.to_owned(), commit.to_owned()))
            }));
        }
        let mut from = vec!["--all".to_owned()];
        from.extend(head.is_some().then(|| "HEAD".to_owned()));
        from.extend(stashes.iter().map(|(_, commit)| commit.clone()));
        let mut look = Self {
            dir,
            store,
            written,
            below,
            kinds: HashMap::new(),
            commits: HashMap::new(),
            copies: Vec::new(),
            from,
            refs,
            stashes,
            head,
            has_tree: line(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true"),
        };
        let from: Vec<&str> = look.from.iter().map(String::as_str).collect();
        let commits = look.versions(&from, &look.files())?;
        let copies = look.versions(&from, &look.objects(purged))?;
        look.sort(commits.values().flatten())?;
        look.commits = commits;
        look.copies = copies.into_keys().collect();
        Ok(Some(look))
    }

    /// The undone files. Any name may be in it, so none is a pattern.
    fn files(&self) -> Vec<String> {
        let all = self.written.all.iter();
        all.map(|f| format!(":(top,literal){}{f}", self.below))
            .collect()
    }

    /// Where git has the evicted objects as well.
    fn objects(&self, purged: &Purged) -> Vec<String> {
        // What is a pattern here must not be one in the name of a directory.
        let below: String = self
            .below
            .chars()
            .flat_map(|c| {
                let escaped = ['*', '?', '[', ']', '\\'].contains(&c).then_some('\\');
                escaped.into_iter().chain([c])
            })
            .collect();
        let all = purged.blobs.iter();
        all.map(|b| format!(":(top,glob){below}.avcs/**/{b}.json"))
            .collect()
    }

    /// The commits that `from` leads to and that changed any of `specs`, and what they made of them.
    fn versions(
        &self,
        from: &[&str],
        specs: &[String],
    ) -> Result<HashMap<String, Vec<Version>>, CliError> {
        let mut found: HashMap<String, Vec<Version>> = HashMap::new();
        if specs.is_empty() {
            return Ok(found);
        }
        let mut args = vec![
            "-c",
            "log.follow=false",
            "-c",
            "log.diffMerges=separate",
            "log",
            "--full-history",
            "--no-show-signature",
            "--root",
            "-m",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "-z",
            "--format=%x01%H",
        ];
        args.extend(from);
        args.push("--");
        args.extend(specs.iter().map(String::as_str));
        let text = git(self.dir, &args)
            .ok_or_else(|| CliError::told("git does not tell which commits have a file"))?;
        let mut parts = text.split('\0');
        let mut commit = String::new();
        while let Some(part) = parts.next() {
            if let Some(next) = part.strip_prefix('\u{1}') {
                commit = next.to_owned();
                found.entry(commit.clone()).or_default();
            } else if let Some(change) = part.trim_start_matches('\n').strip_prefix(':') {
                let path = parts.next().unwrap_or_default().to_owned();
                let mut fields = change.split(' ');
                let (mode, name) = (fields.nth(1), fields.nth(1));
                // Neither one that is gone, nor another repository.
                if let (Some(mode), Some(name)) = (mode, name)
                    && !["000000", "160000"].contains(&mode)
                {
                    let version = Version {
                        path,
                        name: name.to_owned(),
                    };
                    found.entry(commit.clone()).or_default().push(version);
                }
            }
        }
        Ok(found)
    }

    /// Find out what these contents are.
    fn sort<'v>(&mut self, all: impl Iterator<Item = &'v Version>) -> Result<(), CliError> {
        let mut new: BTreeSet<&str> = BTreeSet::new();
        for Version { name, .. } in all {
            if self.written.names.contains(name) {
                self.kinds.insert(name.clone(), Kind::Evicted);
            } else if !self.kinds.contains_key(name) {
                new.insert(name);
            }
        }
        let names: Vec<&str> = new.into_iter().collect();
        let mut failed = None;
        let (written, kinds) = (&mut self.written, &mut self.kinds);
        git::contents(self.dir, &names, |name, content| {
            let kind = match kind_of(self.store, written, content) {
                Ok(kind) => kind,
                Err(e) => {
                    failed = Some(e);
                    return;
                }
            };
            if kind == Kind::Evicted {
                written.names.insert(name.to_owned());
            }
            kinds.insert(name.to_owned(), kind);
        })
        .ok_or_else(|| CliError::told("git does not tell what is in its files"))?;
        // Git does not have what a commit names, so there is nothing to read.
        for name in names {
            kinds.entry(name.to_owned()).or_insert(Kind::Other);
        }
        failed.map_or(Ok(()), Err)
    }

    fn is(&self, version: &Version, kind: Kind) -> bool {
        self.kinds.get(&version.name) == Some(&kind)
    }

    /// Whether this is one of the files whose content was evicted.
    fn is_evicted_file(&self, version: &Version) -> bool {
        let path = version.path.strip_prefix(&self.below);
        path.is_some_and(|path| self.written.files.contains(path))
    }

    /// What git still has. That is looked for in the index and in what only a reflog leads to as well,
    /// and by name in all that git has. Commits that were taken away since `at` do not matter: they
    /// had no version that AVCS does not have.
    fn left(&mut self, purged: &Purged) -> Result<Left, CliError> {
        let mut seen: Vec<Version> = self.commits.values().flatten().cloned().collect();
        let mut old = vec!["--reflog", "--not"];
        old.extend(self.from.iter().map(String::as_str));
        if line(self.dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_none() {
            old.retain(|from| *from != "HEAD");
        }
        let staged = |specs: &[String]| {
            let mut args = vec!["ls-files", "-s", "-z", "--full-name", "--"];
            args.extend(specs.iter().map(String::as_str));
            let text = git(self.dir, &args)
                .ok_or_else(|| CliError::told("git does not tell what is staged"))?;
            let all = text.split('\0').filter_map(|entry| {
                let (info, path) = entry.split_once('\t')?;
                let mut fields = info.split(' ');
                let (mode, name) = (fields.next()?, fields.next()?);
                (mode != "160000").then(|| Version {
                    path: path.to_owned(),
                    name: name.to_owned(),
                })
            });
            Ok::<Vec<_>, CliError>(all.collect())
        };
        let files = self.files();
        seen.extend(self.versions(&old, &files)?.into_values().flatten());
        seen.extend(staged(&files)?);
        let objects = self.objects(purged);
        let mut copies: Vec<Version> = Vec::new();
        copies.extend(self.versions(&old, &objects)?.into_values().flatten());
        copies.extend(staged(&objects)?);
        self.sort(seen.iter())?;

        // What took the place of an evicted object is fine there.
        let copies: BTreeSet<&str> = copies.iter().map(|c| c.name.as_str()).collect();
        let copies: Vec<&str> = copies.into_iter().collect();
        git::contents(self.dir, &copies, |name, content| {
            let object = match avcs_core::looks_like_cbor(content) {
                true => avcs_core::decode_cbor(content).ok(),
                false => serde_json::from_slice(content).ok(),
            };
            let is_stub = object.is_some_and(|o: Value| is_evicted(&o));
            if !is_stub {
                self.written.names.insert(name.to_owned());
            }
        })
        .ok_or_else(|| CliError::told("git does not tell what is in its files"))?;

        let mut names: Vec<&str> = self.written.names.iter().map(String::as_str).collect();
        names.sort_unstable();
        let others: HashSet<&str> = seen
            .iter()
            .filter(|v| self.is(v, Kind::Other) && self.is_evicted_file(v))
            .map(|v| v.name.as_str())
            .collect();
        Ok(Left {
            names: git::present(self.dir, &names)
                .ok_or_else(|| CliError::told("git does not tell what it has"))?,
            others: others.len(),
            is_open: !self.written.unnamed.is_empty(),
        })
    }

    /// The files whose content was evicted, for the person.
    fn named(&self) -> String {
        let all: Vec<&str> = self.written.files.iter().map(String::as_str).collect();
        all.join(", ")
    }
}

/// Whether this is what took the place of a blob.
fn is_evicted(blob: &Value) -> bool {
    blob.get("redacted").and_then(Value::as_bool) == Some(true)
}

/// What `content` is, which git has.
fn kind_of(store: &ObjectStore, written: &mut Written, content: &[u8]) -> Result<Kind, CliError> {
    // Git may have changed the ends of the lines.
    let with_cr = (!content.contains(&b'\r')).then(|| {
        let bytes = content.iter().copied();
        let all = bytes.flat_map(|b| (b == b'\n').then_some(b'\r').into_iter().chain([b]));
        all.collect::<Vec<u8>>()
    });
    let mut kind = match content.is_empty() {
        true => Kind::Empty,
        false => Kind::Other,
    };
    for content in [Some(content), with_cr.as_deref()].into_iter().flatten() {
        let blob = oid_of_content(content)?;
        if written.evicted.contains(&blob) {
            written.unnamed.remove(&blob);
            return Ok(Kind::Evicted);
        }
        if store.has(&blob)? {
            kind = match is_evicted(&store.get(&blob)?) {
                true => kind,
                false => Kind::Kept,
            };
        }
    }
    Ok(kind)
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

/// Decide what to do about what git has.
fn plan(look: &Look, purged: &Purged) -> Result<Plan, CliError> {
    let Look { dir, written, .. } = look;
    let mut leaking: HashSet<String> = look.copies.iter().cloned().collect();
    for (commit, versions) in &look.commits {
        if versions.iter().any(|v| look.is(v, Kind::Evicted)) {
            leaking.insert(commit.clone());
        }
    }
    let Some(any) = leaking.iter().min() else {
        return Ok(Plan::Nothing);
    };
    let retry = format!("avcs undo --purge {}", purged.operations.join(" "));
    let named = look.named();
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
    let refs = &look.refs;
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
    if !look.has_tree {
        return refuse(
            "this repository of git has no working tree".into(),
            format!("{} holds {named}", short(dir, any)),
            rewrite.to_vec(),
        );
    }
    let Some(head) = look.head.clone() else {
        return refuse(
            "the branch here has no commit yet".into(),
            format!("{} holds {named}, on another branch", short(dir, any)),
            vec![format!(
                "  Check out the branch that holds those commits, then re-run:  {retry}"
            )],
        );
    };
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
    others.extend(look.stashes.iter().cloned());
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

    let below = look.below.as_str();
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
        } else if let Some(other) = look.commits.get(commit).and_then(|all| {
            all.iter()
                .find(|v| look.is(v, Kind::Other) || look.is(v, Kind::Empty))
        }) {
            format!("it has a version of {} that avcs does not have", other.path)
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
    named: &str,
    left_by: &mut dyn FnMut() -> Result<Left, CliError>,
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

    let still = left_by();
    let mut left: Vec<String> = commits
        .iter()
        .filter(|c| git(dir, &["cat-file", "-e", &format!("{c}^{{commit}}")]).is_some())
        .map(|c| short(dir, c))
        .collect();
    if let Ok(still) = &still {
        left.extend(still.names.iter().map(|name| short(dir, name)));
    }
    let pruned = match left.is_empty() && still.is_ok() {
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
    match still {
        Ok(still) => tell_unsure(&still, named, output),
        Err(e) => {
            output.say(format!(
                "  WARNING: whether git still has them could not be told: {e}"
            ));
            output.say(LOOK);
            output.failed = true;
        }
    }
    true
}

/// How to look for it without AVCS.
const LOOK: &str = "  Look for it yourself:  git log --all --reflog -S '<the secret>'";

/// Tell what git may still have, if that is not sure.
fn tell_unsure(left: &Left, named: &str, output: &mut Output) {
    if left.others > 0 {
        output.say(format!(
            "git: {} version(s) of {named} in git are not in avcs, so whether they hold the secret as well could not be told.",
            left.others
        ));
    }
    if left.is_open {
        output.say(format!(
            "git: the bytes are gone here, so git was only asked about {named} — whether it has them elsewhere could not be told."
        ));
    }
    if left.others > 0 || left.is_open {
        output.say(LOOK);
    }
}

/// The directory of the store, if that belongs to another repository of git than `dir`.
pub fn other_git(dir: &Path, store: &ObjectStore) -> Option<PathBuf> {
    let home = store.root().parent()?;
    let is_same = git::common_dir(home) == git::common_dir(dir);
    // One that does not answer may be another one.
    let is_silent =
        || silent(home).is_some() && home.canonicalize().ok() != dir.canonicalize().ok();
    (!is_same || is_silent()).then(|| home.to_path_buf())
}

/// Tell what the repository of git at `home` has. Nothing is changed there.
fn tell_elsewhere(home: &Path, store: &ObjectStore, purged: &Purged, output: &mut Output) {
    let shown = home.display();
    let found = Look::at(home, store, purged).and_then(|look| {
        let Some(mut look) = look else {
            return Ok(None);
        };
        let has_commit = !matches!(plan(&look, purged)?, Plan::Nothing);
        let left = look.left(purged)?;
        Ok(Some((has_commit, left, look.named())))
    });
    let (has_commit, left, named) = match found {
        Ok(None) => return,
        Ok(Some(found)) => found,
        Err(e) => {
            output.say(format!(
                "git: the store is in {shown}, and whether git has those bytes there could not be told: {e}"
            ));
            output.say(LOOK);
            return;
        }
    };
    if has_commit || !left.names.is_empty() {
        output.say(format!(
            "git: the store is in {shown}, and git still has those bytes there. avcs did NOT remove them."
        ));
        output.say(format!(
            "  Go there, then run:  avcs undo --purge {}",
            purged.operations.join(" ")
        ));
    } else if left.others > 0 || left.is_open {
        output.say(format!(
            "git: the store is in {shown}, which has a git of its own:"
        ));
        tell_unsure(&left, &named, output);
    }
}

/// Take what was purged out of git too, or tell what is left there. `elsewhere` is what
/// [`other_git`] found. Returns whether the person was told that the file is still on disk.
pub fn settle_git(
    dir: &Path,
    elsewhere: Option<&Path>,
    store: &ObjectStore,
    purged: &Purged,
    is_kept: bool,
    output: &mut Output,
) -> bool {
    let is_told = settle_here(dir, store, purged, is_kept, output);
    if let Some(home) = elsewhere {
        tell_elsewhere(home, store, purged, output);
    }
    is_told
}

fn settle_here(
    dir: &Path,
    store: &ObjectStore,
    purged: &Purged,
    is_kept: bool,
    output: &mut Output,
) -> bool {
    let kept = |output: &mut Output| {
        output.say("git: --no-git — git still holds its own copy of those bytes, and clearing it is on you.");
        output.say(format!(
            "  When you want avcs to try:  avcs undo --purge {}",
            purged.operations.join(" ")
        ));
        false
    };
    let found = Look::at(dir, store, purged).and_then(|look| {
        let Some(mut look) = look else {
            return Ok(None);
        };
        let plan = plan(&look, purged)?;
        let left = match plan {
            Plan::Nothing => look.left(purged)?,
            _ => Left::default(),
        };
        Ok(Some((look, plan, left)))
    });
    let refusal = match found {
        Ok(None) => return false,
        Ok(Some((look, Plan::Nothing, left))) => {
            let named = look.named();
            if !left.names.is_empty() && is_kept {
                kept(output);
            } else if !left.names.is_empty() {
                let names: Vec<String> = left.names.iter().map(|name| short(dir, name)).collect();
                output.say("git: git still has those bytes, and avcs did NOT remove them — no branch, tag or stash has them in these files.");
                output.say(format!("  They are {}: staged, in a commit that only a reflog leads to, in another file, or not in use.", names.join(", ")));
                output.say("  Unstage them if `git status` shows them. If you need no old commit of the reflog, let git forget those:");
                output.say("    git reflog expire --expire-unreachable=now HEAD <the branch> && git gc --prune=now");
                output.say(format!(
                    "  Then confirm it worked, as this must fail:  git cat-file -e {}",
                    left.names[0]
                ));
            }
            tell_unsure(&left, &named, output);
            return false;
        }
        Ok(Some(_)) if is_kept => return kept(output),
        Ok(Some((
            mut look,
            Plan::Remove {
                branch,
                to,
                commits,
            },
            _,
        ))) => {
            let named = look.named();
            let mut left = || look.left(purged);
            return remove(
                dir,
                &branch,
                to.as_deref(),
                &commits,
                &named,
                &mut left,
                output,
            );
        }
        Ok(Some((_, Plan::Refuse(refusal), _))) => refusal,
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
