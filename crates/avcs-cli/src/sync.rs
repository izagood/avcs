//! Between a store and git: what git commits is what a checkpoint has.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use avcs_core::canonical::sha256_hex;
use avcs_repo::{Capture, Captured, FoldOptions, check_out, files_of, fold_checkpoint, fold_view};
use avcs_store::{ObjectStore, find_repo_root, is_repo};
use serde::{Deserialize, Serialize};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::git::{self, Ignored};
use crate::open::{open, open_to_write};
use crate::setup::{config_of, is_committed, set_config, write_ignore};
use crate::views::{Scope, ready};
use crate::worktree::{By, explained, intent_of, list_changes, scope_of, tell, tell_contention};

/// `avcs git-mode`
pub fn git_mode(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let committed = match args.word(1).filter(|w| !w.is_empty()) {
        None => {
            output.say(format!("git mode: {}", mode_of(&store)?));
            return Ok(());
        }
        Some("sidecar") => false,
        Some("committed") => true,
        Some(_) => {
            return Err(CliError::told("usage: avcs git-mode [sidecar|committed]"));
        }
    };
    let mode = if committed { "committed" } else { "sidecar" };
    set_config(&store, "gitMode", Some(mode))?;
    write_ignore(&store, committed)?;
    output.say(format!(
        "git mode set to: {mode} (rewrote .avcs/.gitignore)"
    ));
    output.say(match committed {
        true => "  next: `git add .avcs` to start tracking AVCS history, then commit",
        false => "  .avcs/ is now git-ignored; `git rm -r --cached .avcs` to stop tracking already-committed history",
    });
    Ok(())
}

fn mode_of(store: &ObjectStore) -> Result<&'static str, CliError> {
    Ok(match is_committed(store)? {
        true => "committed",
        false => "sidecar",
    })
}

/// The directory whose store the working tree `dir` goes with: the closest one with a store, or the
/// main working tree of git. `dir` itself if there is none.
pub fn store_dir_for(dir: &Path) -> PathBuf {
    let owner = || git::main_checkout(dir).filter(|main| is_repo(main));
    find_repo_root(dir)
        .or_else(owner)
        .unwrap_or_else(|| dir.to_path_buf())
}

/// What a commit of git was made of, for the hooks that run after each other.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    pub checkpoint: String,
    pub tree_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
}

impl Provenance {
    /// Where that of the working tree `dir` is kept. The reference uses the same place.
    fn place(dir: &Path) -> String {
        let name = sha256_hex(dir.to_string_lossy().as_bytes());
        format!("pending/{}.json", &name[..16])
    }

    /// One that cannot be read is as good as none.
    pub fn read(store: &ObjectStore, dir: &Path) -> Result<Option<Self>, CliError> {
        let raw = store.read_aux(&Self::place(dir))?;
        Ok(raw.and_then(|raw| serde_json::from_slice(&raw).ok()))
    }

    pub fn write(&self, store: &ObjectStore, dir: &Path) -> Result<(), CliError> {
        let text = serde_json::to_string(self).expect("text can be written as JSON");
        Ok(store.write_aux(&Self::place(dir), format!("{text}\n").as_bytes())?)
    }

    pub fn clear(store: &ObjectStore, dir: &Path) -> Result<(), CliError> {
        let file = store.root().join(Self::place(dir));
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(CliError::at(file)(e)),
            _ => Ok(()),
        }
    }

    /// What the message of the commit says about it.
    pub fn trailer(&self) -> String {
        let mut text = format!(
            "AVCS-Checkpoint: {}\nAVCS-TreeHash: {}",
            self.checkpoint, self.tree_hash
        );
        if let Some(intent) = self.intent.as_ref().filter(|i| !i.is_empty()) {
            text.push_str(&format!("\nAVCS-Intent: {intent}"));
        }
        text
    }
}

/// Whether the messages of commits say what they were made of.
pub fn has_trailer(store: &ObjectStore) -> Result<bool, CliError> {
    let config = config_of(store)?;
    Ok(config.get("trailer").and_then(serde_json::Value::as_bool) != Some(false))
}

/// What to sync, and as whose.
pub struct Sync<'a> {
    pub store: &'a ObjectStore,
    /// The working tree.
    pub dir: &'a Path,
    pub scope: &'a Scope,
    pub by: &'a By,
    pub message: &'a str,
    pub intent: Option<&'a str>,
    /// Whether to leave the rest for the next time.
    pub stop: &'a dyn Fn() -> bool,
}

/// What came of it.
pub enum Synced {
    /// This had to stop. What was committed by then stays.
    Partly(Captured),
    /// So many conflicts are open.
    Open(Captured, usize),
    Done {
        captured: Captured,
        made: Provenance,
        /// How many files the working tree has.
        files: usize,
    },
}

impl Sync<'_> {
    /// Commit what is in the working tree, make a checkpoint of the view unless a conflict is open, and
    /// bring the working tree to the state of the view.
    pub fn run(&self, output: &mut Output) -> Result<Synced, CliError> {
        let (store, scope) = (self.store, self.scope);
        let ignored = Ignored::of(self.dir)?;
        let what = Capture {
            intent: self.intent,
            ignored: &|path| ignored.has(path),
            stop: self.stop,
            ..self.by.capture(self.message, scope)
        };
        let captured = self.by.write(store, self.dir, what, output)?;
        write_ignore(store, is_committed(store)?)?;
        if captured.remaining > 0 {
            return Ok(Synced::Partly(captured));
        }
        let view = scope.line.as_deref().unwrap_or("main");
        let options = FoldOptions {
            workspace: scope.workspace.clone(),
            ..FoldOptions::default()
        };
        // What it lacks was told before.
        let reduction = fold_view(store, view, &options)?.reduction;
        if !reduction.conflicts.is_empty() {
            return Ok(Synced::Open(captured, reduction.conflicts.len()));
        }
        let mut to = self.by.writer(store);
        let checkpoint = to.checkpoint(view, self.message, scope.workspace.as_deref())?;
        let written = check_out(store, self.dir, &reduction, false).map_err(explained)?;
        tell(&written, output);
        let made = Provenance {
            checkpoint,
            tree_hash: reduction.tree_hash,
            intent: captured.intent.clone(),
        };
        Ok(Synced::Done {
            captured,
            made,
            files: written.files.len(),
        })
    }
}

/// `avcs git-sync`
pub fn git_sync(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let store = open_to_write(&store_dir_for(&dir), "nothing was committed", output)?;
    let message = args.value("-m").or(args.value("--message"));
    let message = message.ok_or_else(|| {
        CliError::told("usage: avcs git-sync -m <message> [--commit] [--author <id>] [--line <line>] [--intent <oid>] [--no-add]")
    })?;
    let by = By::of(&store, args.needed_value("--author")?, output)?;
    let scope = scope_of(&store, &dir, args.needed_value("--line")?)?;
    let intent = intent_of(args)?;
    let sync = Sync {
        store: &store,
        dir: &dir,
        scope: &scope,
        by: &by,
        message,
        intent: intent.as_deref(),
        stop: &|| false,
    };
    let done = sync.run(output)?;
    let (Synced::Done { captured, .. } | Synced::Open(captured, _) | Synced::Partly(captured)) =
        &done;
    list_changes(captured, output);
    tell_contention(&store, &scope, captured, output);
    let (captured, made, files) = match &done {
        Synced::Done {
            captured,
            made,
            files,
        } => (captured, made, files),
        Synced::Open(_, count) => {
            output.warn("");
            output.warn(format!(
                "✗ {count} open conflict(s) need a human — refusing to stage a conflicted tree."
            ));
            output.warn(format!(
                "  run `avcs conflicts` to review (it inspects {}); resolve, then re-run git-sync.",
                scope.label()
            ));
            output.failed = true;
            return Ok(());
        }
        Synced::Partly(_) => unreachable!("nobody stops this"),
    };
    let short = |oid: &str, n: usize| oid.chars().take(n).collect::<String>();
    output.say(format!(
        "captured {} op(s) into {} · checkpoint {}… · treeHash {}…",
        captured.operations.len(),
        scope.label(),
        short(&made.checkpoint, 16),
        short(&made.tree_hash, 12)
    ));
    output.say(format!(
        "reprojected {files} file(s)  [git mode: {}]",
        mode_of(&store)?
    ));
    let is_commit = args.has("--commit");
    if args.has("--no-add") && !is_commit {
        return Ok(());
    }
    output.flush();
    let failed = |output: &mut Output| {
        output.warn("(git step failed — not a git repo? stage/commit manually, or pass --no-add)");
        output.failed = true;
        Ok(())
    };
    if !git::run(&dir, &["add", "-A"]) {
        return failed(output);
    }
    if !is_commit {
        output.say(
            "staged working tree (git add -A) — now run `git commit` (or re-run with --commit)",
        );
        return Ok(());
    }
    let text = match has_trailer(&store)? {
        true => format!("{message}\n\n{}", made.trailer()),
        false => message.to_owned(),
    };
    if !git::run(&dir, &["commit", "-m", &text]) {
        return failed(output);
    }
    let Some(sha) = git::line(&dir, &["rev-parse", "HEAD"]) else {
        return failed(output);
    };
    store.set_ref(&format!("git:{sha}"), &made.checkpoint)?;
    output.say(format!(
        "committed {} ↔ checkpoint {}…  (`avcs verify-git` to check)",
        short(&sha, 12),
        short(&made.checkpoint, 16)
    ));
    Ok(())
}

/// `avcs verify-git`
pub fn verify_git(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let store = ready(output)?;
    let named = args.name(1).unwrap_or("HEAD");
    let Some(sha) = git::line(&dir, &["rev-parse", named]) else {
        output.warn("not a git repo (or bad ref) — verify-git needs a git commit");
        output.failed = true;
        return Ok(());
    };
    let short: String = sha.chars().take(12).collect();
    let linked = store.get_ref(&format!("git:{sha}"))?;
    let told = || {
        let message = git::output(&dir, &["log", "-1", "--format=%B", &sha])?;
        let message = String::from_utf8_lossy(&message).into_owned();
        let mut lines = message.lines();
        lines.find_map(|l| {
            l.strip_prefix("AVCS-Checkpoint:")?
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
    };
    let Some(checkpoint) = linked.or_else(told) else {
        output.warn(format!(
            "✗ no AVCS checkpoint linked to {short} (no back-link ref, no trailer)"
        ));
        output.failed = true;
        return Ok(());
    };
    let failed = || CliError::told(format!("git does not tell what is in {short}"));
    let listed = git::output(&dir, &["ls-tree", "-r", "--name-only", &sha]).ok_or_else(failed)?;
    let listed = String::from_utf8_lossy(&listed);
    let listed = listed.split('\n');
    let in_git: Vec<&str> = listed
        .filter(|path| !path.is_empty() && !path.starts_with(".avcs/"))
        .collect();
    let mut differences = Vec::new();
    let mut count = 0;
    if let Some((_, fold)) = fold_checkpoint(&store, &checkpoint, "main")? {
        let files = files_of(&store, &fold.reduction)?;
        count = files.len();
        let known: HashSet<&str> = in_git.iter().copied().collect();
        let only = in_git.iter().filter(|path| !files.contains_key(**path));
        differences.extend(only.map(|path| format!("  +git only: {path}")));
        let only = files.keys().filter(|path| !known.contains(path.as_str()));
        differences.extend(only.map(|path| format!("  -avcs only: {path}")));
        for path in in_git {
            let Some(content) = files.get(path) else {
                continue;
            };
            let there = git::output(&dir, &["show", &format!("{sha}:{path}")]);
            if &there.ok_or_else(failed)? != content {
                differences.push(format!("  ≠ content: {path}"));
            }
        }
    } else {
        // What it had cannot be told, so neither can what differs.
        differences.push("  ! checkpoint treeHash no longer reproduces from its frontier".into());
    }
    let of: String = checkpoint.chars().take(16).collect();
    if differences.is_empty() {
        output.say(format!(
            "✓ {short} is a faithful projection of checkpoint {of}… ({count} file(s) match)"
        ));
        return Ok(());
    }
    output.warn(format!(
        "✗ {short} does NOT match checkpoint {of}… ({} difference(s)):",
        differences.len()
    ));
    differences.iter().take(20).for_each(|d| output.warn(d));
    output.failed = true;
    Ok(())
}
