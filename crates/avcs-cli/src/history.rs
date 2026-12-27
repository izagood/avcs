//! Who a file is by, and releases.

use avcs_repo::{Released, Writer, history_of};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::open::open_to_write;
use crate::views::{fold, ready};

/// `avcs blame`
pub fn blame(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = ready(output)?;
    let named = args
        .word(1)
        .filter(|w| !w.is_empty())
        .ok_or_else(|| CliError::told("usage: avcs blame <path | file:path | symbol:path#name>"))?;
    let has_kind = has_kind(named);
    let file = format!("file:{named}");
    let is_file = !has_kind && !history_of(&store, &file)?.is_empty();
    let key = if is_file { &file } else { named };
    let view = args.value("--line").unwrap_or("main");
    let fold = fold(&store, view, None, output)?;
    let Some(by) = avcs_repo::blame(&store, &fold.reduction, key)? else {
        if !is_file && !has_kind {
            return Err(CliError::told(format!(
                "no entity '{named}' — did you mean 'file:{named}'?"
            )));
        }
        output.say("no owner (entity not present)");
        return Ok(());
    };
    let operation = by.operation.get(..16).unwrap_or(&by.operation);
    output.say(format!("{}  {operation}", by.actor.id));
    let intent = by.intent.filter(|title| !title.is_empty());
    let intent = intent.map_or(String::new(), |title| format!("  [intent: {title}]"));
    output.say(format!("  why: {}{intent}", by.purpose));
    output.say(format!("  at:  {}", by.at));
    Ok(())
}

/// Whether `key` says what kind of thing it names, as in `file:a.txt`.
fn has_kind(key: &str) -> bool {
    key.split_once(':').is_some_and(|(kind, _)| {
        kind.starts_with(|c: char| c.is_ascii_alphabetic())
            && kind
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

/// `avcs release`
pub fn release(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open_to_write(&here()?, "nothing was released", output)?;
    let view = args.name(1).unwrap_or("main");
    let summary = args.value("-m");
    let summary = summary.map_or_else(|| format!("release of {view}"), str::to_owned);
    // Tells what the view lacks.
    fold(&store, view, None, output)?;
    let (oid, release) =
        match Writer::new(&store).release(view, &summary, Vec::new(), Vec::new())? {
            Released::Done(oid, release) => (oid, release),
            Released::Refused(why) => {
                output.warn(format!("cannot release: {why}"));
                output.failed = true;
                return Ok(());
            }
        };
    let evidence = serde_json::to_string(&release.evidence)
        .map_err(|e| CliError::told(format!("{oid}: {e}")))?;
    output.say(format!("released {oid}"));
    output.say(format!("  treeHash : {}", release.tree_hash));
    output.say(format!(
        "  sbom     : {} components",
        release.sbom.components.len()
    ));
    output.say(format!("  evidence : {evidence}"));
    Ok(())
}
