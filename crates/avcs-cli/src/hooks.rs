//! The hooks of git: a commit or a merge there is one here as well.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use avcs_repo::{Writer, workspace_names};
use avcs_store::lock::release_and_end;
use avcs_store::{ObjectStore, StoreError, is_repo};

use crate::Output;
use crate::args::Args;
use crate::commands::{here, trunk_of};
use crate::error::CliError;
use crate::git;
use crate::open::{open, open_to_write};
use crate::setup::is_committed;
use crate::sync::{Provenance, Sync, Synced, has_trailer, store_dir_for};
use crate::views;
use crate::workspace::attach;
use crate::worktree::{By, catch_up, scope_of, tell_contention};

const PHASES: [&str; 5] = [
    "pre-commit",
    "prepare-commit-msg",
    "post-commit",
    "post-merge",
    "post-checkout",
];
/// What makes a hook one of ours, also those that the reference installs.
const MARKER: &str = "# avcs-git-bridge-hook";

/// The hook `phase`, which runs the program at `avcs`.
fn script(phase: &str, avcs: &str) -> String {
    let avcs = format!("'{}'", avcs.replace('\'', r"'\''"));
    format!(
        "#!/bin/sh\n{MARKER} {phase}\n# Managed by `avcs install-hooks` (docs/14). Delete this file to disable.\nexec {avcs} git-hook {phase} \"$@\"\n"
    )
}

/// Write the hooks into `dir`. Returns those that were, and those that are somebody else's.
fn install(dir: &Path, force: bool) -> Result<(Vec<&'static str>, Vec<&'static str>), CliError> {
    let avcs = std::env::current_exe().map_err(CliError::at("avcs"))?;
    let avcs = avcs
        .to_str()
        .ok_or_else(|| CliError::told(format!("a hook cannot hold the path {}", avcs.display())))?;
    fs::create_dir_all(dir).map_err(CliError::at(dir))?;
    let (mut installed, mut skipped) = (Vec::new(), Vec::new());
    for phase in PHASES {
        let file = dir.join(phase);
        if file.exists() && !force {
            let text = fs::read(&file).map_err(CliError::at(&file))?;
            if !String::from_utf8_lossy(&text).contains(MARKER) {
                skipped.push(phase);
                continue;
            }
        }
        fs::write(&file, script(phase, avcs)).map_err(CliError::at(&file))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&file, mode).map_err(CliError::at(&file))?;
        }
        installed.push(phase);
    }
    Ok((installed, skipped))
}

/// `avcs install-hooks`
pub fn install_hooks(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    open(&dir)?;
    let Some(hooks) = git::hooks(&dir) else {
        output.warn("not a git repo — run `git init` first");
        output.failed = true;
        return Ok(());
    };
    let (installed, skipped) = install(&hooks, args.has("--force"))?;
    if !installed.is_empty() {
        output.say(format!("installed git hooks: {}", installed.join(", ")));
    }
    if !skipped.is_empty() {
        output.say(format!(
            "skipped (foreign hook present, use --force): {}",
            skipped.join(", ")
        ));
    }
    output.say("now `git commit` auto-runs avcs sync; `git pull`/`merge` auto-reprojects");
    Ok(())
}

/// Install the hooks for the new store at `dir`, if it is at the top of a working tree of git.
pub fn install_for(dir: &Path, output: &mut Output) -> Result<(), CliError> {
    let top = git::line(dir, &["rev-parse", "--show-toplevel"]);
    let (Some(hooks), Some(top)) = (git::hooks(dir), top) else {
        return Ok(());
    };
    // Hooks run at the top, where this store could not be found.
    if fs::canonicalize(&top).ok() != fs::canonicalize(dir).ok() {
        output.say(format!("  no git hooks installed: this store is below the root of the git repo at {top} — hooks there would fire for commits this store cannot see (issue #133)"));
        output.say(format!("    run `avcs init` in {top} to bridge that repo, or `avcs install-hooks` there once it has a store"));
        return Ok(());
    }
    let (installed, _) = install(&hooks, false)?;
    if !installed.is_empty() {
        output.say(format!(
            "  installed git hooks ({}) — `git commit` now auto-syncs AVCS (--no-hooks to skip)",
            installed.join(", ")
        ));
    }
    Ok(())
}

/// How long a hook may take, in milliseconds. 0 is as long as it needs.
fn time_limit() -> f64 {
    const DEFAULT: f64 = 30_000.0;
    let set = std::env::var("AVCS_HOOK_TIMEOUT_MS").unwrap_or_default();
    if set.is_empty() {
        return DEFAULT;
    }
    let ms = match set.trim() {
        "" => Ok(0.0),
        set => set.parse(),
    };
    ms.ok()
        .filter(|ms: &f64| ms.is_finite() && *ms >= 0.0)
        .unwrap_or(DEFAULT)
}

/// When to give up on work that was asked to stop after `ms`: it needs a moment for that.
fn hard_limit(ms: f64) -> f64 {
    ms + ms.min(15_000.0)
}

/// What `work` returns, unless it takes longer than `ms`. It goes on then, so the process has to end.
fn within<T: Send + 'static>(
    ms: f64,
    work: impl FnOnce() -> Result<T, CliError> + Send + 'static,
) -> Result<Option<T>, CliError> {
    if ms <= 0.0 {
        return work().map(Some);
    }
    let (send, receive) = channel();
    thread::spawn(move || send.send(work()));
    let limit = Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::MAX);
    match receive.recv_timeout(limit) {
        Ok(done) => done.map(Some),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(CliError::told("the hook crashed")),
    }
}

/// Let git go on without us, and end.
fn let_go(output: &mut Output, why: &str) -> ! {
    why.split('\n').for_each(|line| output.warn(line));
    output.flush();
    // The work may still go on, and would leave its lock behind.
    release_and_end(CHECKOUT);
    exit(0)
}

/// The lock on the files of the working trees.
const CHECKOUT: &str = "checkout";

/// Let git go on if `done` is that another process kept the files locked all the time: that is no
/// fault of this commit, and what was not committed here will be with the next one.
fn unless_locked<T>(
    done: Result<T, CliError>,
    phase: &str,
    output: &mut Output,
) -> Result<T, CliError> {
    // The error can be inside of several others, all of which say just what it does.
    let locked = StoreError::LockTimeout(CHECKOUT.to_owned()).to_string();
    match done {
        Err(e) if e.to_string() == locked => let_go(
            output,
            &format!(
                "avcs: another process keeps the working files locked — git proceeds without {phase}.\n  This commit carries no AVCS checkpoint or trailer. The next commit (or `avcs git-sync -m \"<message>\"`) takes up what is missing."
            ),
        ),
        done => done,
    }
}

/// `avcs git-hook`
pub fn git_hook(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let phase = args.word(1).unwrap_or_default();
    if phase == "post-checkout" {
        point_to_store(&dir, output);
        return Ok(());
    }
    let ms = time_limit();
    let at = store_dir_for(&dir);
    if !is_repo(&at) {
        let_go(
            output,
            &format!(
                "avcs: no AVCS repo at or above {} — skipping git-hook {phase} and letting git proceed. Run `avcs init` here to bridge this repo, or delete the avcs hooks in .git/hooks.",
                dir.display()
            ),
        );
    }
    match phase {
        "pre-commit" => pre_commit(dir, at, ms, output),
        "prepare-commit-msg" => match args.word(2).filter(|w| !w.is_empty()) {
            Some(file) => prepare_message(dir.clone(), &at, dir.join(file), ms, output),
            None => Ok(()),
        },
        "post-commit" => post_commit(dir, &at, ms, output),
        "post-merge" => post_merge(dir, at, ms, output),
        _ => {
            output.warn(format!("unknown git-hook phase: {phase}"));
            output.failed = true;
            Ok(())
        }
    }
}

/// Give a new working tree the store of the main one.
fn point_to_store(dir: &Path, output: &mut Output) {
    let path = dir.join(".avcs");
    if path.exists() || !git::main_checkout(dir).is_some_and(|main| is_repo(&main)) {
        return;
    }
    match attach(dir, &path, None) {
        Ok(to) => output.say(format!("avcs: attached this working tree → {to}")),
        Err(e) => output.note(format!("could not attach this working tree ({e})")),
    }
}

/// The store at `at`, ready to be written to.
fn opened(phase: &str, at: PathBuf, ms: f64, output: &mut Output) -> Result<ObjectStore, CliError> {
    let done = within(ms, move || {
        let mut output = Output::default();
        let store = open_to_write(&at, "nothing was committed", &mut output)?;
        Ok((store, output))
    });
    let done = match unless_unsigned(done)? {
        Ok(done) => done,
        Err(why) => let_go(output, &not_written(phase, &why)),
    };
    let Some((store, told)) = done else {
        let_go(
            output,
            &format!(
                "avcs: opening the store exceeded {ms}ms — skipping git-hook {phase} and letting git proceed (#33).\n  Nothing was committed to it. Set AVCS_HOOK_TIMEOUT_MS=0 to wait, or a larger value to raise the bound."
            ),
        );
    };
    output.append(told);
    Ok(store)
}

/// The store at `at`, to finish what `pre-commit` began.
fn opened_again(phase: &str, at: &Path, output: &mut Output) -> Result<ObjectStore, CliError> {
    match unless_unsigned(open(at))? {
        Ok(store) => Ok(store),
        Err(why) => let_go(
            output,
            &format!("avcs: {phase} did nothing, and git proceeds — {why}"),
        ),
    }
}

fn author() -> Option<String> {
    std::env::var("AVCS_AUTHOR").ok().filter(|a| !a.is_empty())
}

fn message(or: &str) -> String {
    std::env::var("AVCS_COMMIT_MESSAGE").unwrap_or_else(|_| or.to_owned())
}

fn intent() -> Option<String> {
    std::env::var("AVCS_INTENT").ok().filter(|i| !i.is_empty())
}

/// Says when `ms` are over from now on.
fn timer(ms: f64) -> impl Fn() -> bool {
    let start = Instant::now();
    move || ms > 0.0 && start.elapsed().as_secs_f64() * 1000.0 >= ms
}

/// What to say when not all was committed in time.
fn partly(phase: &str, ms: f64, taken: usize, left: usize) -> String {
    format!(
        "avcs: {phase} exceeded {ms}ms and stopped at an op boundary — git proceeds; {taken} operation(s) were captured and are durable, {left} change(s) were not reached (#181).\n  This commit carries no AVCS checkpoint or trailer. The next commit (or `avcs git-sync -m \"<message>\"`) continues from here, not from zero.\n  AVCS_HOOK_TIMEOUT_MS=0 finishes in one go; a larger value raises the bound."
    )
}

/// `done`, or in the inner error why it cannot be signed as it has to be, or why the keys cannot be
/// read. That is no reason for git to stop.
fn unless_unsigned<T>(done: Result<T, CliError>) -> Result<Result<T, String>, CliError> {
    match done {
        Ok(done) => Ok(Ok(done)),
        Err(e @ (CliError::Signer(_) | CliError::Unread(_))) => Ok(Err(e.to_string())),
        Err(e) => Err(e),
    }
}

/// What to say when nothing was committed because of `why`.
fn not_written(phase: &str, why: &str) -> String {
    format!(
        "avcs: {phase} wrote nothing to AVCS, and git proceeds — {why}\n  This commit carries no AVCS checkpoint or trailer. Once that is settled, the next commit (or `avcs git-sync -m \"<message>\"`) takes up what is missing."
    )
}

/// What a hook does before git goes on.
enum Before {
    /// The trunk could not be committed in time.
    Behind(String),
    /// Nothing could be committed, as it cannot be signed as it has to be. So many conflicts are open.
    Unsigned(String, usize),
    Synced(Box<Synced>),
}

fn pre_commit(dir: PathBuf, at: PathBuf, ms: f64, output: &mut Output) -> Result<(), CliError> {
    let store = opened("pre-commit", at, ms, output)?;
    let work = {
        let (dir, stop) = (dir.clone(), timer(ms));
        move || {
            let mut output = Output::default();
            let scope = scope_of(&store, &dir, None)?;
            // Conflicts stop git, whoever can sign. If they cannot be told, that is no reason to.
            let unsigned = |why| {
                let view = scope.line.as_deref().unwrap_or("main");
                let told = &mut Output::default();
                let fold = views::fold(&store, view, scope.workspace.as_deref(), told);
                let count = fold.map_or(0, |fold| fold.reduction.conflicts.len());
                Before::Unsigned(why, count)
            };
            let by = match unless_unsigned(By::of(&store, author().as_deref(), &mut output))? {
                Ok(by) => by,
                Err(why) => {
                    let done = unsigned(why);
                    return Ok((store, output, done));
                }
            };
            let behind = catch_up(&store, &dir, &scope, &by, &stop, &mut output);
            match unless_unsigned(behind)? {
                Ok(None) => (),
                Ok(Some(why)) => return Ok((store, output, Before::Behind(why))),
                Err(why) => {
                    let done = unsigned(why);
                    return Ok((store, output, done));
                }
            }
            let intent = intent();
            let sync = Sync {
                store: &store,
                dir: &dir,
                scope: &scope,
                by: &by,
                message: &message("git commit"),
                intent: intent.as_deref(),
                stop: &stop,
            };
            let done = match unless_unsigned(sync.run(&mut output))? {
                Ok(done) => done,
                Err(why) => {
                    let done = unsigned(why);
                    return Ok((store, output, done));
                }
            };
            if let Synced::Done { captured, .. } | Synced::Open(captured, _) = &done {
                tell_contention(&store, &scope, captured, &mut output);
            }
            Ok((store, output, Before::Synced(Box::new(done))))
        }
    };
    let Some((store, told, done)) =
        unless_locked(within(hard_limit(ms), work), "pre-commit", output)?
    else {
        let_go(
            output,
            &format!(
                "avcs: pre-commit exceeded {ms}ms and could not stop cleanly — git proceeds, but this commit carries no AVCS checkpoint or trailer (#33).\n  Nothing from this capture is on disk: a capture stages its writes and flushes at the end, and the end was not reached.\n  Bring the store level again with:  avcs git-sync -m \"<message>\"\n  AVCS_HOOK_TIMEOUT_MS=0 waits instead of giving up; a larger value raises the bound."
            ),
        );
    };
    output.append(told);
    // What was told is no reason for git to stop.
    output.failed = false;
    let done = match done {
        Before::Behind(why) => let_go(output, &format!("avcs: {why}")),
        Before::Unsigned(why, 0) => let_go(output, &not_written("pre-commit", &why)),
        Before::Unsigned(why, count) => {
            output.note(format!("nothing was written to AVCS — {why}"));
            stop_for_conflicts(count, output);
            return Ok(());
        }
        Before::Synced(done) => *done,
    };
    let made = match done {
        Synced::Partly(captured) => {
            let taken = captured.operations.len();
            let_go(output, &partly("pre-commit", ms, taken, captured.remaining))
        }
        Synced::Open(_, count) => {
            stop_for_conflicts(count, output);
            return Ok(());
        }
        Synced::Done { made, .. } => made,
    };
    // Only what is staged already: the rest is not part of this commit.
    let failed = || CliError::told("git does not tell what is staged");
    let staged = git::names(&dir, &["diff", "--cached", "--name-only", "-z"]);
    let mut staged = staged.ok_or_else(failed)?;
    let there = git::names(&dir, &["ls-files", "-z"]).ok_or_else(failed)?;
    let there: HashSet<String> = there.into_iter().collect();
    staged.retain(|path| there.contains(path));
    output.flush();
    if !staged.is_empty() && !git::stage(&dir, &staged) {
        return Err(CliError::told("git could not stage the files again"));
    }
    made.write(&store, &dir)
}

fn stop_for_conflicts(count: usize, output: &mut Output) {
    output.note(format!(
        "{count} open conflict(s) — resolve via `avcs conflicts` before committing."
    ));
    output.failed = true;
}

fn prepare_message(
    dir: PathBuf,
    at: &Path,
    file: PathBuf,
    ms: f64,
    output: &mut Output,
) -> Result<(), CliError> {
    let store = opened_again("prepare-commit-msg", at, output)?;
    let done = within(ms, move || {
        let Some(made) = Provenance::read(&store, &dir)? else {
            return Ok(());
        };
        if !has_trailer(&store)? {
            return Ok(());
        }
        let mut text = fs::read(&file).map_err(CliError::at(&file))?;
        if String::from_utf8_lossy(&text).contains("AVCS-Checkpoint:") {
            return Ok(());
        }
        while text.last() == Some(&b'\n') {
            text.pop();
        }
        text.extend(format!("\n\n{}\n", made.trailer()).bytes());
        fs::write(&file, text).map_err(CliError::at(&file))
    })?;
    if done.is_none() {
        let_go(
            output,
            &format!("avcs: prepare-commit-msg exceeded {ms}ms — commit trailer skipped (#33)."),
        );
    }
    Ok(())
}

fn post_commit(dir: PathBuf, at: &Path, ms: f64, output: &mut Output) -> Result<(), CliError> {
    let store = opened_again("post-commit", at, output)?;
    let commit = git::line(&dir, &["rev-parse", "HEAD"]);
    let commit = commit.ok_or_else(|| CliError::told("git does not tell which commit this is"))?;
    let done = within(ms, move || {
        if let Some(made) = Provenance::read(&store, &dir)? {
            store.set_ref(&format!("git:{commit}"), &made.checkpoint)?;
            Provenance::clear(&store, &dir)?;
        }
        Ok(())
    })?;
    if done.is_none() {
        let_go(
            output,
            &format!(
                "avcs: post-commit bookkeeping exceeded {ms}ms — commit↔checkpoint link deferred (#33)."
            ),
        );
    }
    Ok(())
}

fn post_merge(dir: PathBuf, at: PathBuf, ms: f64, output: &mut Output) -> Result<(), CliError> {
    let store = opened("post-merge", at, ms, output)?;
    let stop = timer(ms);
    let done = within(hard_limit(ms), move || {
        let mut output = Output::default();
        // Git may have brought operations.
        if is_committed(&store)? {
            views::index(&store, &mut output)?;
        }
        // First, or what was merged would be committed once more.
        let landed = land_merged(&store, &dir)?;
        let scope = scope_of(&store, &dir, None)?;
        let by = match unless_unsigned(By::of(&store, author().as_deref(), &mut output))? {
            Ok(by) => by,
            Err(why) => return Ok((output, landed, scope, Err(why))),
        };
        let intent = intent();
        let sync = Sync {
            store: &store,
            dir: &dir,
            scope: &scope,
            by: &by,
            message: &message("git merge"),
            intent: intent.as_deref(),
            stop: &stop,
        };
        let done = unless_unsigned(sync.run(&mut output))?;
        if let Ok(Synced::Done { captured, .. } | Synced::Open(captured, _)) = &done {
            tell_contention(&store, &scope, captured, &mut output);
        }
        Ok((output, landed, scope, done))
    });
    let done = unless_locked(done, "post-merge", output)?;
    let Some((told, landed, scope, done)) = done else {
        let_go(
            output,
            &format!(
                "avcs: post-merge sync exceeded {ms}ms and could not stop cleanly — skipped; run `avcs git-sync -m \"post-merge\" --no-add` if the store looks stale (#33)."
            ),
        );
    };
    if let Ok(Synced::Partly(captured)) = &done {
        output.append(told);
        let taken = captured.operations.len();
        let_go(output, &partly("post-merge", ms, taken, captured.remaining));
    }
    match landed {
        Landed::Yes(name) => output.say(format!(
            "avcs: landed workspace {name} — its ops are now part of the base view"
        )),
        Landed::Unclear(why) => {
            output.note(format!("landed NOTHING — {why}."));
            output.note_more("a squash merge leaves no merge commit to read, so this can be normal; confirm it by hand with `avcs workspace land <workspace>` (`avcs workspace list` shows what has landed).");
        }
        Landed::No(why) => output.say(format!("avcs: nothing to land — {why}")),
    }
    output.append(told);
    output.failed = false;
    if let Err(why) = &done {
        let_go(output, &not_written("post-merge", why));
    }
    if let Ok(Synced::Open(_, count)) = done {
        output.note(format!(
            "{count} open conflict(s) after merge — run `avcs conflicts {}`.",
            crate::plain::word(scope.line.as_deref().unwrap_or("main"))
        ));
    }
    Ok(())
}

/// Whether what git merged joined the base view.
enum Landed {
    Yes(String),
    /// There was nothing to land.
    No(String),
    /// A person has to say.
    Unclear(String),
}

/// Land the workspace of the branch that git merged last. That cannot be taken back, so only if there
/// is no doubt which one it was.
fn land_merged(store: &ObjectStore, dir: &Path) -> Result<Landed, CliError> {
    let subject = git::line(dir, &["reflog", "-1", "--format=%gs"]);
    let Some(branch) = subject.as_deref().and_then(merged_branch) else {
        return Ok(Landed::Unclear(format!(
            "git's reflog names no single merged branch (`{}`)",
            subject.as_deref().unwrap_or("?")
        )));
    };
    let is_trunk = match trunk_of(store)? {
        Some(trunk) => trunk == branch,
        None => branch == "main" || branch == "master",
    };
    if is_trunk {
        return Ok(Landed::No(format!("`{branch}` is trunk — nothing to land")));
    }
    if store.get_ref(&format!("line:{branch}"))?.is_some() {
        return Ok(Landed::No(format!(
            "`{branch}` is an avcs line, not a workspace — lines are ported, not landed"
        )));
    }
    if !workspace_names(store)?.contains(branch) {
        return Ok(Landed::Unclear(format!(
            "no operation is tagged workspace `{branch}`"
        )));
    }
    Writer::new(store).land(branch)?;
    Ok(Landed::Yes(branch.to_owned()))
}

/// The one branch that was merged, by what git writes about it: `merge topic: Fast-forward` or
/// `pull origin topic: Fast-forward`.
fn merged_branch(subject: &str) -> Option<&str> {
    let head = subject.trim().split(": ").next()?;
    let words = head.split_whitespace().filter(|w| !w.starts_with('-'));
    let words: Vec<&str> = words.collect();
    let name = match words[..] {
        ["merge", name] | ["pull", _, name] => name,
        _ => return None,
    };
    (name != "HEAD").then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_merged_branch_is_a_name() {
        for (subject, name) in [
            (
                "merge topic: Merge made by the 'ort' strategy.",
                Some("topic"),
            ),
            ("merge --no-ff a/b: Fast-forward", Some("a/b")),
            ("pull origin topic: Fast-forward", Some("topic")),
            ("pull --rebase origin topic: x", Some("topic")),
            ("merge a b: Merge made by the 'octopus' strategy.", None),
            ("pull: Fast-forward", None),
            ("pull origin HEAD: Fast-forward", None),
            ("commit: x", None),
            ("", None),
        ] {
            assert_eq!(merged_branch(subject), name, "{subject}");
        }
    }

    #[test]
    fn a_hook_runs_a_program_with_any_name() {
        let text = script("pre-commit", "/a b/$x/it's");
        assert!(text.contains(r#"exec '/a b/$x/it'\''s' git-hook pre-commit "$@""#));
    }
}
