//! Work that goes on beside the base view, and the directories it goes on in.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use avcs_core::Value;
use avcs_repo::{
    SharedMode, SharedPath, Undoing, WriteError, Writer, check_out, drop_cache, landed_workspaces,
    project, share, shared_paths, unshare, workspace_names,
};
use avcs_store::{ObjectStore, is_repo, resolve_store_dir};

use crate::Output;
use crate::args::Args;
use crate::commands::{here, trunk_of};
use crate::error::CliError;
use crate::git;
use crate::open::{open, open_to_write};
use crate::plain::word;
use crate::purge::{Purged, other_git, settle_git};
use crate::setup::{ignore_caches, is_committed};
use crate::views::{Scope, fold, ready};
use crate::worktree::{explained, state_of, tell};

/// `avcs workspace`
pub fn workspace(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let named = |usage: &str| {
        let name = args.name(2);
        name.ok_or_else(|| CliError::told(format!("usage: avcs workspace {usage}")))
    };
    match args.word(1) {
        Some("project") => write_out(named("project <name> [--out <dir>]")?, args, output),
        Some("land") => land(named("land <name>")?, output),
        Some("list") => list(output),
        _ => Err(CliError::told(
            "usage: avcs workspace <project|land|list> ...",
        )),
    }
}

fn write_out(name: &str, args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let (out, view) = (args.needed_value("--out")?, args.needed_value("--view")?);
    let store = ready(output)?;
    ignore_caches(&store)?;
    let view = match view {
        Some(view) => view.to_owned(),
        None => base_of(&store)?,
    };
    let to = out.map_or_else(|| dir.clone(), |out| dir.join(out));
    let is_here = fs::canonicalize(&to).ok() == fs::canonicalize(&dir).ok();
    let reduction = fold(&store, &view, Some(name), output)?.reduction;
    let write = if is_here { check_out } else { project };
    let written = write(&store, &to, &reduction, args.has("--force")).map_err(explained)?;
    output.say(format!(
        "projected workspace {name} over {view}: {} file(s) to {}",
        written.files.len(),
        out.map_or_else(|| dir.display().to_string(), str::to_owned)
    ));
    for one in &written.shared {
        let (state, why) = state_of(one);
        let cache = one.cache.display();
        output.say(format!("shared: {} → {cache} ({state})", one.path));
        if !why.is_empty() {
            output.say(format!("  warning: {}", why.join("; ")));
        }
    }
    tell(&written, output);
    Ok(())
}

/// The view that workspaces are over: that of the trunk, if the trunk is a line.
fn base_of(store: &ObjectStore) -> Result<String, CliError> {
    if let Some(trunk) = trunk_of(store)?
        && store.get_ref(&format!("line:{trunk}"))?.is_some()
    {
        return Ok(trunk);
    }
    Ok("main".into())
}

fn land(name: &str, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was landed";
    let store = open_to_write(&here()?, nothing, output)?;
    match Writer::new(&store).land(name) {
        Err(e @ WriteError::NoWorkspace(_)) => Err(CliError::Lines(vec![
            format!("{nothing}: {e}"),
            "  `avcs workspace list` shows those that there are".into(),
        ])),
        done => {
            done?;
            output.say(format!("landed workspace {name}"));
            Ok(())
        }
    }
}

fn list(output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let landed = landed_workspaces(&store)?;
    let mut all: Vec<String> = workspace_names(&store)?.union(&landed).cloned().collect();
    all.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    if all.is_empty() {
        output.say("(no workspaces)");
    }
    for name in all {
        let state = match landed.contains(&name) {
            true => "landed   ",
            false => "in flight",
        };
        output.say(format!("{state}  {name}"));
    }
    Ok(())
}

/// `avcs undo`
pub fn undo(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was undone";
    let is_purge = args.has("--purge");
    let mut oids = Vec::new();
    let mut at = 1;
    while let Some(word) = args.word(at) {
        match word {
            "--reason" | "--author" | "--line" => at += 1,
            word if word.starts_with("--") => {}
            word => oids.push(word.to_owned()),
        }
        at += 1;
    }
    let is_last = args.has("--last");
    if is_last && !oids.is_empty() {
        return Err(CliError::told(
            "undo: pass either --last or explicit op oids, not both",
        ));
    }
    if !is_last && oids.is_empty() {
        return Err(CliError::told(
            "undo: nothing to undo (name the op oids, or pass --last)",
        ));
    }
    let (line, reason) = (args.needed_value("--line")?, args.needed_value("--reason")?);
    let by = args.needed_value("--author")?.unwrap_or("human:cli");
    let dir = here()?;
    let store = open_to_write(&dir, nothing, output)?;
    let scope = match line {
        Some("main") => Scope::default(),
        Some(line) => Scope {
            line: Some(line.to_owned()),
            workspace: None,
        },
        None => Scope::of(&store, &dir)?,
    };
    let view = scope.line.as_deref().unwrap_or("main");
    let what = match is_last {
        true => Undoing::Last {
            workspace: scope.workspace.as_deref(),
        },
        false => Undoing::Operations(&oids),
    };
    // What git calls the contents can only be asked while they are here.
    let elsewhere = other_git(&dir, &store);
    let mut known: HashMap<String, Vec<String>> = HashMap::new();
    let mut to = Writer::new(&store);
    let done = match is_purge {
        true => to.purge(view, what, by, reason, &mut |oid, content| {
            let path = store.get(oid).ok().and_then(|op| path_of(&op));
            let Some(path) = path else { return };
            let all = [Some(&dir), elsewhere.as_ref()].into_iter().flatten();
            let names = all.filter_map(|dir| git::name_of(dir, &path, content));
            known.entry(oid.to_owned()).or_default().extend(names);
        }),
        false => to.undo(view, what, by, reason),
    };
    let done = done.map_err(|e| {
        let then = match &e {
            WriteError::Pushed { .. } => "others may have them and build on them",
            WriteError::InOtherView { view, .. } => {
                return CliError::Lines(vec![
                    format!("{nothing}: {e}, which could not be shown without its content"),
                    format!("  undo it there first, with `--line {view}` and without --purge"),
                ]);
            }
            WriteError::NothingToUndo(_) => {
                "a commit of the base view is undone there, on its trunk or with `--line main`"
            }
            _ => return e.into(),
        };
        CliError::Lines(vec![format!("{nothing}: {e}"), format!("  {then}")])
    })?;
    let label = scope.label();
    let mut settle = |output: &mut Output| {
        let operations = [&done.excluded[..], &done.already].concat();
        let blobs = operations.iter().filter_map(|oid| store.get(oid).ok());
        let blobs = blobs.filter_map(|op| Some(op.get("body")?.str_field("blobOid")?.to_owned()));
        let blobs = blobs.filter(|blob| !done.retained.contains(blob)).collect();
        let purged = Purged {
            operations,
            blobs,
            known: std::mem::take(&mut known),
        };
        is_purge
            && settle_git(
                &dir,
                elsewhere.as_deref(),
                &store,
                &purged,
                args.has("--no-git"),
                output,
            )
    };
    let Some(undo) = &done.undo else {
        output.say(format!(
            "nothing to undo — {} op(s) were already undone in {label}",
            done.already.len()
        ));
        settle(output);
        return Ok(());
    };
    output.say(format!("undid {} op(s) in {label}", done.excluded.len()));
    for oid in &done.excluded {
        output.say(format!("  - {oid}"));
    }
    if !done.purged.is_empty() {
        output.say(format!(
            "purged {} blob(s) — bytes evicted, not recoverable",
            done.purged.len()
        ));
    }
    let is_told = settle(output);
    if !done.purged.is_empty() && !is_told {
        output.say("  The working tree is untouched, so the leaked file is still on disk and no longer in the view — fix or delete it before you commit again.");
    }
    if !done.retained.is_empty() {
        output.say(format!(
            "kept {} blob(s) a still-selected op references",
            done.retained.len()
        ));
    }
    if !is_purge {
        output.say("(reversible: the ops and their bytes remain; --purge evicts the bytes)");
    }
    output.say(format!("recorded as {undo}"));
    if !done.purged.is_empty() || is_told {
        return Ok(());
    }
    let of = match view {
        "main" => String::new(),
        view => format!(" {}", word(view)),
    };
    output.say(format!(
        "working tree not touched — run `avcs checkout{of}` to re-project {view}"
    ));
    Ok(())
}

/// `avcs shared`
pub fn shared(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was changed";
    match args.word(1) {
        None | Some("ls") => {
            let all = shared_paths(&open(&here()?)?)?;
            if all.is_empty() {
                output.say("(no shared paths — `avcs shared add <path> --key-from <file>`)");
            }
            for one in all {
                let key = match one.key_from.is_empty() {
                    true => "(unkeyed — one cache for every workspace)".to_owned(),
                    false => one.key_from.join(","),
                };
                let mode = mode_name(one.mode);
                output.say(format!("{}  mode={mode}  key-from={key}", one.path));
            }
        }
        Some("add") => {
            let path = args.name(2).ok_or_else(|| {
                CliError::told("usage: avcs shared add <path> [--key-from <file>[,<file>...]] [--mode symlink|copy]")
            })?;
            let files = args.needed_value("--key-from")?.unwrap_or_default();
            let files = files.split(',').map(str::trim).filter(|f| !f.is_empty());
            let files: Vec<String> = files.map(str::to_owned).collect();
            let mode = match args.needed_value("--mode")? {
                None | Some("symlink") => SharedMode::Symlink,
                Some("copy") => SharedMode::Copy,
                Some(other) => {
                    let what = format!("--mode must be symlink or copy: {other}");
                    return Err(CliError::told(what));
                }
            };
            let new = SharedPath::new(path, files.clone(), mode)?;
            share(&open_to_write(&here()?, nothing, output)?, new)?;
            let key = match files.is_empty() {
                true => "(unkeyed)".to_owned(),
                false => files.join(","),
            };
            output.say(format!(
                "shared: {path} (mode={}, key-from={key})",
                mode_name(mode)
            ));
            if files.is_empty() {
                output.say("  warning: no --key-from, so EVERY workspace shares one cache regardless of its lockfiles (docs/21 §3.2)");
            }
        }
        Some("rm") => {
            let key = args.needed_value("--cache")?;
            let usage = "usage: avcs shared rm <path> | avcs shared rm --cache <key>";
            let path = args.name(2);
            if key.is_none() && path.is_none() {
                return Err(CliError::told(usage));
            }
            let store = open_to_write(&here()?, nothing, output)?;
            if let Some(key) = key {
                let dropped = drop_cache(&store, key)?
                    .ok_or_else(|| CliError::told(format!("not a shared cache key: {key:?}")))?;
                output.say(match dropped {
                    true => format!("dropped shared cache {key}"),
                    false => format!("no shared cache {key}"),
                });
            } else if let Some(path) = path {
                output.say(match unshare(&store, path)? {
                    true => format!(
                        "removed shared path {path} (its cache is kept — use `avcs gc --shared`)"
                    ),
                    false => format!("no shared path {path}"),
                });
            }
        }
        _ => return Err(CliError::told("usage: avcs shared <ls|add|rm> ...")),
    }
    Ok(())
}

fn mode_name(mode: SharedMode) -> &'static str {
    match mode {
        SharedMode::Symlink => "symlink",
        SharedMode::Copy => "copy",
    }
}

/// The file that the operation `op` writes.
fn path_of(op: &Value) -> Option<String> {
    let path = op.get("body").and_then(|body| body.str_field("path"));
    let path = path.or_else(|| op.get("target")?.str_field("entityId"));
    path.map(str::to_owned)
}

/// What is at `.avcs`.
enum Pointer {
    Nothing,
    /// A store of its own.
    Store,
    /// A file that names the store.
    To(PathBuf),
    /// Something that this command did not write.
    Other,
}

impl Pointer {
    fn at(path: &Path, dir: &Path) -> Result<Self, CliError> {
        let found = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Nothing),
            found => found.map_err(CliError::at(path))?,
        };
        if path.is_dir() {
            return Ok(Self::Store);
        }
        let to = resolve_store_dir(dir);
        Ok(match found.is_file() && to != path {
            true => Self::To(to),
            false => Self::Other,
        })
    }
}

/// `avcs worktree`
pub fn worktree(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let path = dir.join(".avcs");
    let pointer = Pointer::at(&path, &dir)?;
    let shown = path.display();
    let other = || {
        CliError::told(format!(
            "{shown} does not point to a store, so something else made it — move it away first"
        ))
    };
    match (args.word(1), pointer) {
        (Some("status"), Pointer::Nothing) => {
            output.say("not an AVCS working tree (no .avcs here)");
        }
        (Some("status"), Pointer::Store) => output.say(format!("own store: {shown}")),
        (Some("status"), Pointer::To(to)) => output.say(format!("attached → {}", to.display())),
        (Some("detach"), Pointer::Nothing) => output.say("nothing to detach"),
        (Some("detach"), Pointer::Store) => {
            return Err(CliError::told(format!(
                "{shown} is a real store, not a pointer — refusing to remove it"
            )));
        }
        (Some("detach"), Pointer::To(_)) => {
            fs::remove_file(&path).map_err(CliError::at(&path))?;
            output.say("detached (pointer removed)");
        }
        (Some("attach"), Pointer::Store) => {
            return Err(CliError::told(format!(
                "{} already has its own store ({shown}) — move or remove it deliberately before attaching",
                dir.display()
            )));
        }
        (Some("attach"), Pointer::Nothing | Pointer::To(_)) => {
            let to = attach(&dir, &path, args.needed_value("--to")?)?;
            output.say(format!("attached → {to}"));
        }
        (Some("status" | "detach" | "attach"), Pointer::Other) => return Err(other()),
        _ => {
            return Err(CliError::told(
                "usage: avcs worktree attach [--to <dir>] | detach | status",
            ));
        }
    }
    Ok(())
}

/// Make `path`, the `.avcs` of `dir`, point to the store of `to`, or of the main working tree.
pub fn attach(dir: &Path, path: &Path, to: Option<&str>) -> Result<String, CliError> {
    let owner = match to {
        Some(to) => dir.join(to),
        None => git::main_checkout(dir).ok_or_else(|| {
            CliError::told(
                "could not find a main checkout to attach to — pass `--to <dir>` (the directory holding .avcs). \
                 Outside a linked git working tree there is nothing to infer from.",
            )
        })?,
    };
    if !is_repo(&owner) {
        let named = to.map_or_else(|| owner.display().to_string(), str::to_owned);
        return Err(CliError::told(format!(
            "{named} is not an AVCS repo (no .avcs/objects)"
        )));
    }
    let store = resolve_store_dir(&owner);
    let store = fs::canonicalize(&store).map_err(CliError::at(&store))?;
    // Git would write the store where the pointer is.
    if is_committed(&ObjectStore::new(&owner))? {
        return Err(CliError::told(
            "this repo is in committed git mode — git already delivers .avcs to every working tree, so attaching would fight it",
        ));
    }
    let line = store
        .to_str()
        .filter(|s| !s.contains(['\n', '\r', '\u{2028}', '\u{2029}']) && !s.ends_with([' ', '\t']));
    let line = line.ok_or_else(|| {
        CliError::told(format!(
            "a pointer cannot hold the path of this store: {}",
            store.display()
        ))
    })?;
    fs::write(path, format!("avcsdir: {line}\n")).map_err(CliError::at(path))?;
    git::exclude(dir, "/.avcs", "AVCS store pointer in linked working trees")?;
    Ok(line.to_owned())
}
