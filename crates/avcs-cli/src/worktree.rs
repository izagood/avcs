//! Commands that write the files of a view.

use std::path::Path;

use avcs_repo::{CheckoutError, Fold, Written, check_out, export};
use avcs_store::ObjectStore;
use serde_json::Value as Json;

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::views::{fold, ready};

/// How many files are named, where there can be many.
const NAMED: usize = 10;

/// `avcs checkout`
pub fn checkout(args: &Args, output: &mut Output) -> Result<(), CliError> {
    if args.has("--at") {
        return Err(CliError::told(
            "`avcs checkout --at` is not in the Rust version yet",
        ));
    }
    let store = ready(output)?;
    // Their files must not be mixed with what an install put there.
    if has_shared_paths(&store)? {
        return Err(CliError::told(
            "this repo has shared paths, which the Rust version does not know yet — nothing was written",
        ));
    }
    let view = args.name(1).unwrap_or("main");
    let fold = fold(&store, view, None, output)?;
    let written = check_out(&store, &here()?, &fold.reduction, args.has("--force"));
    let written = written.map_err(explained)?;
    output.say(format!(
        "checked out {} file(s) from {view}",
        written.files.len()
    ));
    tell(&written, output);
    if !written.kept.is_empty() {
        let kept = &written.kept;
        output.note(format!(
            "{} file(s) are not in {view}, but were changed since they were checked out, so they stay: {}",
            kept.len(),
            some(kept).join(", ")
        ));
    }
    Ok(())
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

/// Tell about files of the view that are not there. The command has failed then.
fn tell(written: &Written, output: &mut Output) {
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
}

/// `e`, with every file that it is about and what to do.
fn explained(e: CheckoutError) -> CliError {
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

fn has_shared_paths(store: &ObjectStore) -> Result<bool, CliError> {
    let Some(raw) = store.read_aux("shared-paths.json")? else {
        return Ok(false);
    };
    // The reference takes one that it cannot read for none. Here it is not known, so be careful.
    let all: Json = serde_json::from_slice(&raw).unwrap_or(Json::Bool(true));
    Ok(all["shared"].as_array().is_none_or(|all| !all.is_empty()))
}
