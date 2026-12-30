//! Commands that write the files of a view, or take what somebody did with them.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use avcs_objects::Actor;
use avcs_repo::{
    Capture, CaptureError, Captured, CheckoutError, Concern, Conversation, Fold, Instead, Linked,
    Signer, WriteError, Writer, Written, check_out, contention, export, fold_checkpoint, get_view,
};
use avcs_store::ObjectStore;

use crate::Output;
use crate::args::Args;
use crate::commands::{here, trunk_of};
use crate::error::CliError;
use crate::git::{self, Ignored};
use crate::keys::Keys;
use crate::open::open_to_write;
use crate::plain::word;
use crate::setup::ignore_caches;
use crate::views::{Scope, fold, ready};

/// How many files are named, where there can be many.
const NAMED: usize = 10;

/// `avcs checkout`
pub fn checkout(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let at = args.needed_value("--at")?;
    let store = ready(output)?;
    ignore_caches(&store)?;
    let (written, what) = write_view(
        &store,
        &here()?,
        args.name(1),
        at,
        args.has("--force"),
        output,
    )?;
    output.say(format!(
        "checked out {} file(s) from {what}",
        written.files.len()
    ));
    tell_checkout(&written, &what, output);
    Ok(())
}

/// Write the files of `view`, or of the checkpoint `at`, into `dir`, the working directory of
/// `store`. Also returns what they are of.
pub fn write_view(
    store: &ObjectStore,
    dir: &Path,
    named: Option<&str>,
    at: Option<&str>,
    force: bool,
    output: &mut Output,
) -> Result<(Written, String), CliError> {
    let mut view = named.unwrap_or("main").to_owned();
    let (fold, what) = match at {
        None => (fold(store, &view, None, output)?, view.clone()),
        Some(at) => {
            let found = fold_checkpoint(store, at, &view)?;
            let (of, fold) = found.ok_or_else(|| {
                CliError::told(format!(
                    "nothing was written: what is here does not give the files that {at} was made of — \
                     pull again, or something was decided otherwise since"
                ))
            })?;
            if named.is_some() && of != view {
                return Err(CliError::told(format!(
                    "nothing was written: {at} is a checkpoint of {of}, not of {view}"
                )));
            }
            view = of;
            let short = at.get(..16).unwrap_or(at);
            (fold, format!("{view} at {short}…"))
        }
    };
    let written = check_out(store, dir, &fold.reduction, force).map_err(explained)?;
    Ok((written, what))
}

/// Tell what a person should know about the files that were written from `view`.
pub fn tell_checkout(written: &Written, view: &str, output: &mut Output) {
    tell(written, output);
    for one in &written.shared {
        let (state, why) = state_of(one);
        if state != READY || !one.missing.is_empty() {
            output.note(format!("shared: {} ({state})", one.path));
            why.iter().for_each(|why| output.note_more(why));
        }
    }
    if !written.kept.is_empty() {
        let kept = &written.kept;
        output.note(format!(
            "{} file(s) are not in {view}, but were changed since they were checked out, so they stay: {}",
            kept.len(),
            some(kept).join(", ")
        ));
    }
}

/// `avcs commit`
pub fn commit(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let message = args.value("-m").or(args.value("--message"));
    let message = message.ok_or_else(|| {
        CliError::told("usage: avcs commit -m <message> [--author <id>] [--line <line>] [--intent <oid>] [--allow-mass-delete]")
    })?;
    let store = open_to_write(&dir, NOTHING, output)?;
    let by = By::of(&store, args.needed_value("--author")?, output)?;
    let scope = scope_of(&store, &dir, args.needed_value("--line")?)?;
    let ignored = Ignored::of(&dir)?;
    catch_up(&store, &dir, &scope, &by, &|| false, output)?;
    let intent = intent_of(args)?;
    let what = Capture {
        intent: intent.as_deref(),
        all_gone: args.has("--allow-mass-delete"),
        ignored: &|path| ignored.has(path),
        ..by.capture(message, &scope)
    };
    let done = by.write(&store, &dir, what, output)?;
    if done.operations.is_empty() {
        output.say("nothing to commit (working tree matches the view)");
        return Ok(());
    }
    list_changes(&done, output);
    tell_contention(&store, &scope, &done, output);
    output.say(format!(
        "committed {} change(s) into {} as \"{message}\"",
        done.operations.len(),
        scope.label()
    ));
    Ok(())
}

/// Where to commit to: the line `line`, or else what goes with the git branch of `dir`.
pub fn scope_of(store: &ObjectStore, dir: &Path, line: Option<&str>) -> Result<Scope, CliError> {
    match line {
        Some("main") => Ok(Scope::default()),
        Some(line) => {
            has_line(store, line)?;
            Ok(Scope {
                line: Some(line.to_owned()),
                workspace: None,
            })
        }
        None => Scope::of(store, dir),
    }
}

/// The intent that a commit is part of, if somebody said so.
pub fn intent_of(args: &Args) -> Result<Option<String>, CliError> {
    let set = std::env::var("AVCS_INTENT").ok().filter(|i| !i.is_empty());
    Ok(args.needed_value("--intent")?.map(str::to_owned).or(set))
}

/// Print which files were committed.
pub fn list_changes(done: &Captured, output: &mut Output) {
    for (mark, paths) in [
        ("A", &done.added),
        ("M", &done.modified),
        ("D", &done.removed),
    ] {
        for path in paths {
            output.say(format!("  {mark} {path}"));
        }
    }
    for (from, to) in &done.renamed {
        output.say(format!("  R {from} -> {to}"));
    }
}

/// `avcs import`
pub fn import(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let home = here()?;
    let from = args.word(1).filter(|w| !w.is_empty()).ok_or_else(|| {
        CliError::told("usage: avcs import <source-dir> [-m message] [--author id]")
    })?;
    let store = open_to_write(&home, NOTHING, output)?;
    let dir = home.join(from);
    let by = By::of(&store, args.needed_value("--author")?, output)?;
    let message = args.value("-m").or(args.value("--message"));
    let message = message.map_or_else(|| format!("import {from}"), str::to_owned);
    let ignored = Ignored::of(&dir)?;
    let base = Scope::default();
    let what = Capture {
        ignored: &|path| ignored.has(path),
        ..by.capture(&message, &base)
    };
    let done = by.write(&store, &dir, what, output)?;
    output.say(format!(
        "imported {} file(s) from {from} ({} new)",
        done.operations.len(),
        done.added.len()
    ));
    if !done.removed.is_empty() {
        output.note(format!(
            "{} file(s) are not in {from}, so they were deleted from the base view: {}",
            done.removed.len(),
            some(&done.removed).join(", ")
        ));
    }
    Ok(())
}

const NOTHING: &str = "nothing was committed";

/// Whose work it is, and what they sign with.
pub struct By {
    pub author: Actor,
    pub signer: Option<Signer>,
    /// Why it cannot be told who works here, and what to do. Empty if it can.
    unsure: Vec<String>,
    /// Whether a person was told so.
    is_told: Cell<bool>,
}

impl By {
    /// Whoever `named` is, or who works here. If this device has no key yet, one may be made.
    pub fn of(
        store: &ObjectStore,
        named: Option<&str>,
        output: &mut Output,
    ) -> Result<Self, CliError> {
        let keys = Keys::of(store)?;
        let (author, unsure) = keys.author(named, output)?;
        let signer = keys.signer(&author.id)?;
        Ok(Self {
            author,
            signer,
            unsure,
            is_told: Cell::new(false),
        })
    }

    pub fn capture<'a>(&self, message: &'a str, scope: &'a Scope) -> Capture<'a> {
        Capture {
            message,
            actor: self.author.clone(),
            line: scope.line.as_deref(),
            workspace: scope.workspace.as_deref(),
            intent: None,
            conversation: Conversation::of_process(),
            all_gone: false,
            without_evicted: false,
            ignored: &|_| false,
            stop: &|| false,
        }
    }

    pub fn writer<'s>(&self, store: &'s ObjectStore) -> Writer<'s> {
        let to = Writer::new(store);
        match &self.signer {
            Some(signer) => to.signed_by(signer.clone()),
            None => to,
        }
    }

    /// Commit what is in `dir`, and tell about what is not.
    pub fn write(
        &self,
        store: &ObjectStore,
        dir: &Path,
        what: Capture,
        output: &mut Output,
    ) -> Result<Captured, CliError> {
        let view = what.line.unwrap_or("main");
        let fold = fold(store, view, what.workspace, output)?;
        let done = self.writer(store).capture(dir, &fold.reduction, what);
        let done = done.map_err(|e| self.why_not(e))?;
        if let [why, then] = &self.unsure[..]
            && !done.operations.is_empty()
            && !self.is_told.replace(true)
        {
            output.note(why);
            output.note_more(
                "so what was written now is not signed, and will be left out when it is pushed later",
            );
            output.note_more(then);
        }
        if done.unfinished {
            output.note("the last checkout did not come to its end — run `avcs checkout` again to get the rest of the files");
        }
        if !done.left_out.is_empty() {
            output.note(format!(
                "{} file(s) or directories were not committed: no file of a repo may have such a path: {}",
                done.left_out.len(),
                some(&done.left_out).join(", ")
            ));
            output.failed = true;
        }
        if !done.kept.is_empty() && !done.unfinished {
            output.note(format!(
                "{} file(s) of the view cannot be here, so that they are missing was not taken for a change: {}",
                done.kept.len(),
                some(&done.kept).join(", ")
            ));
        }
        Ok(done)
    }
}

impl By {
    /// Why nothing was committed, and what to do.
    fn why_not(&self, e: CaptureError) -> CliError {
        if let (CaptureError::Write(WriteError::Role { .. }), [why, then]) = (&e, &self.unsure[..])
        {
            return CliError::Signer(vec![
                format!("{NOTHING}: this repo has members, so it has to be signed, but {why}"),
                format!("  {then}"),
            ]);
        }
        let is_role = matches!(e, CaptureError::Write(WriteError::Role { .. }));
        match why_not(e) {
            CliError::Lines(mut lines) if is_role => {
                if self.signer.is_some() {
                    let id = word(&self.author.id);
                    lines.push(format!(
                        "  a membership needs the public key that `avcs key show {id}` prints. \
                         `avcs config actor <id>` sets who works here"
                    ));
                }
                CliError::Signer(lines)
            }
            e => e,
        }
    }
}

/// Why nothing was committed, and what to do.
fn why_not(e: CaptureError) -> CliError {
    let then = match &e {
        CaptureError::Evicted { .. } => {
            "change or delete the file. If it is in the view, `avcs checkout --force` gets what is there instead, and gives up every other change that is not committed"
        }
        CaptureError::AllGone { .. } => {
            "get the files with `avcs checkout`, or say that you mean it with --allow-mass-delete"
        }
        CaptureError::Intent(_) => {
            "check the oid that --intent or AVCS_INTENT has, or leave it out for a new intent"
        }
        CaptureError::Write(WriteError::Role { .. }) => {
            "it would not count — commit as somebody who has that role (--author <id>), or get a membership from whoever runs the repo"
        }
        _ => return e.into(),
    };
    CliError::Lines(vec![format!("{NOTHING}: {e}"), format!("  {then}")])
}

/// Make the line `name` if it is not there yet.
fn has_line(store: &ObjectStore, name: &str) -> Result<(), CliError> {
    if store.get_ref(&format!("view:{name}"))?.is_none() {
        Writer::new(store).line(name, "main", None)?;
    } else if get_view(store, name)?.query.line.as_deref() != Some(name) {
        // What is committed could not be seen there.
        return Err(WriteError::ViewExists(name.to_owned()).into());
    }
    Ok(())
}

/// A directory that goes away with this.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, CliError> {
        let name = format!("avcs-trunk-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).map_err(CliError::at(&dir))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Commit to the base view what the trunk had when this branch left it, if that was not done yet.
/// Otherwise it would be taken for the work of this branch.
///
/// If `stop` says so before all of it was, this returns what to tell. Nothing may be committed to the
/// workspace then.
pub fn catch_up(
    store: &ObjectStore,
    dir: &Path,
    scope: &Scope,
    by: &By,
    stop: &dyn Fn() -> bool,
    output: &mut Output,
) -> Result<Option<String>, CliError> {
    let Some(workspace) = &scope.workspace else {
        return Ok(None);
    };
    let trunks = match trunk_of(store)? {
        Some(trunk) => vec![trunk],
        None => vec!["main".to_owned(), "master".to_owned()],
    };
    let Some((fork, trunk)) = git::fork_of(dir, &trunks) else {
        return Ok(None);
    };
    // If the base view has a later commit, this would take it back.
    for commit in [vec![fork.clone()], git::since(dir, &fork, &trunk)].concat() {
        if store.get_ref(&format!("git:{commit}"))?.is_some() {
            return Ok(None);
        }
    }
    let scratch = Scratch::new()?;
    let files = git::write_files(dir, &fork, &scratch.0)?;
    let short = fork.get(..7).unwrap_or(&fork);
    let message = format!("trunk catch-up: {short} {}", git::subject(dir, &fork));
    let base = Scope::default();
    let what = Capture {
        // Nobody can change what this commit has.
        without_evicted: true,
        stop,
        ..by.capture(message.trim(), &base)
    };
    let done = by.write(store, &files, what, output)?;
    if done.remaining > 0 {
        return Ok(Some(format!(
            "base is catching up to trunk {short} — {} op(s) captured, {} remaining; this branch itself was NOT captured this time and will be once base is level",
            done.operations.len(),
            done.remaining
        )));
    }
    if !done.evicted.is_empty() {
        output.note(format!(
            "{} file(s) of trunk {short} were left out of the base view, since their content was evicted from this repo: {}",
            done.evicted.len(),
            some(&done.evicted).join(", ")
        ));
    }
    if fold(store, "main", None, output)?
        .reduction
        .conflicts
        .is_empty()
    {
        let made = by.writer(store).checkpoint("main", message.trim(), None)?;
        store.set_ref(&format!("git:{fork}"), &made)?;
    }
    output.note(format!(
        "base caught up to trunk {short} ({} op(s)) before capturing {workspace} — trunk had advanced outside avcs",
        done.operations.len()
    ));
    Ok(None)
}

/// Tell who else works on what was committed. That it was is not changed by that.
pub fn tell_contention(store: &ObjectStore, scope: &Scope, done: &Captured, output: &mut Output) {
    let asked = Concern {
        session: done.session.as_deref(),
        line: scope.line.as_deref(),
        across_lines: true,
        ..Concern::default()
    };
    let warnings = match contention(store, &asked) {
        Ok(warnings) => warnings,
        Err(e) => return output.note(format!("who else works on these files is not known: {e}")),
    };
    for warning in warnings {
        let file = warning.key.strip_prefix("file:").unwrap_or(&warning.key);
        for op in &warning.theirs {
            output.note(format!(
                "contention on {file} — {} has live concurrent work on line '{}' ({}: {}). Not blocking; coordinate before you land.",
                who(&op.actor, op.other_name.as_deref(), op.other_conversation),
                op.line.as_deref().unwrap_or("main"),
                op.op.get(..16).unwrap_or(&op.op),
                op.purpose
            ));
        }
        for lease in &warning.lease_holders {
            output.note(format!(
                "contention on {file} — {} holds a lease over '{}' until {}. Not blocking; coordinate before you land.",
                who(&lease.actor, lease.other_name.as_deref(), lease.other_conversation),
                lease.scope,
                lease.expires_at
            ));
        }
    }
}

/// How to call `actor`, who may only be somebody else in that they gave another name or work in another
/// conversation.
pub fn who(actor: &str, other_name: Option<&str>, other_conversation: bool) -> String {
    match (other_name, other_conversation) {
        (Some(name), _) => format!("{name} ({actor})"),
        (None, true) => format!("another conversation with the same name ({actor})"),
        (None, false) => actor.to_owned(),
    }
}

/// `avcs materialize --out`
pub fn export_to(
    store: &ObjectStore,
    out: &str,
    fold: &Fold,
    output: &mut Output,
) -> Result<(), CliError> {
    let written = export(store, Path::new(out), &fold.reduction).map_err(explained)?;
    output.say(format!("wrote {} files to {out}", written.files.len()));
    tell(&written, output);
    Ok(())
}

/// Tell about files of the view that are not there, for which the command has failed, and about
/// those that still hold what was redacted.
pub fn tell(written: &Written, output: &mut Output) {
    let mut say = |paths: &[String], why: &str| {
        if !paths.is_empty() {
            let (n, names) = (paths.len(), some(paths).join(", "));
            output.note(format!("{n} file(s) were not written: {why}: {names}"));
            output.failed = true;
        }
    };
    say(&written.unsafe_paths, "no file may have such a path here");
    say(
        &written.same_place,
        "this file system takes the path for that of another file of the view",
    );
    if !written.redacted.is_empty() {
        output.note(format!(
            "{} file(s) still hold content that was redacted, and were left as they are: {}",
            written.redacted.len(),
            some(&written.redacted).join(", ")
        ));
        output.note_more("--force replaces them with what the repo has now.");
    }
    if let Some(first) = written.in_shared.first() {
        output.note(format!(
            "{} recorded file(s) live inside a shared path and were NOT written (e.g. {first}).",
            written.in_shared.len()
        ));
        output.note_more(
            "that history predates this shared-path rule; capture can no longer add to it.",
        );
    }
}

pub const READY: &str = "ready";

/// What a shared path is good for, and what the user should know about it.
pub fn state_of(one: &Linked) -> (&'static str, Vec<String>) {
    let state = match (&one.instead, one.populated) {
        (Some(_), _) => "NOT LINKED",
        (None, true) => READY,
        (None, false) => "EMPTY — run your install once",
    };
    let mut why = Vec::new();
    if one.unkeyed {
        why.push("no keyFrom, so every workspace shares this one cache".to_owned());
    }
    if !one.missing.is_empty() {
        let missing = one.missing.join(", ");
        why.push(format!(
            "keyFrom absent from the view, hashed as empty: {missing}"
        ));
    }
    let path = &one.path;
    match &one.instead {
        Some(Instead::Link(to)) => why.push(format!(
            "{path} is a symlink to {}, outside this store's cache — left alone",
            to.display()
        )),
        Some(Instead::Other) => why.push(format!(
            "{path} exists and is not a link to the cache — left alone (your data)"
        )),
        None => (),
    }
    (state, why)
}

/// `e`, with every file that it is about and what to do.
pub fn explained(e: CheckoutError) -> CliError {
    let (paths, what, then) = match &e {
        CheckoutError::Changed(paths) => (
            paths,
            "nothing was written: these files have changes that are not committed",
            "commit them, or give them up with --force",
        ),
        CheckoutError::Blocked(paths) => (
            paths,
            "nothing was written: something else is where these files belong",
            "move away the directory, the file or the symbolic link that is in the way",
        ),
        _ => return e.into(),
    };
    let mut lines = vec![what.to_owned()];
    lines.extend(some(paths).iter().map(|p| format!("  {p}")));
    lines.push(then.to_owned());
    CliError::Lines(lines)
}

/// The first of `paths`, and how many more there are.
fn some(paths: &[String]) -> Vec<String> {
    let mut some: Vec<String> = paths.iter().take(NAMED).cloned().collect();
    if paths.len() > NAMED {
        some.push(format!("… and {} more", paths.len() - NAMED));
    }
    some
}
