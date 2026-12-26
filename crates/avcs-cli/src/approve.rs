//! Looking at a checkpoint and approving it.

use avcs_objects::Approval;
use avcs_repo::{Files, Leaving, Writer, proposal};
use avcs_store::ObjectStore;

use crate::Output;
use crate::args::Args;
use crate::commands::{here, text};
use crate::error::CliError;
use crate::keys::Keys;
use crate::open::{open_to_write, tell_no_root};
use crate::plain::word;

/// What `--replaces` says if there was no head.
const NONE: &str = "none";

/// `avcs approve`: without `--replaces` it only shows what the checkpoint changes. The head that
/// was shown is named by the person, so that an approval never covers what they did not see.
pub fn approve(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let Some(checkpoint) = args.name(1) else {
        return Err(CliError::told(
            "usage: avcs approve <checkpoint> [--view <view>] [--replaces <head>] [--as <actor-id>] [--reason \"…\"] [--request-changes]",
        ));
    };
    let view = args.needed_value("--view")?.unwrap_or("main");
    let seen = args.needed_value("--replaces")?;
    let against = args.has("--request-changes");
    let store = open_to_write(&here()?, "nothing was approved", output)?;
    let summary = store.get(checkpoint)?;
    if summary.str_field("type") != Some("checkpoint") {
        return Err(CliError::told(format!("{checkpoint} is not a checkpoint")));
    }
    if against {
        return sign(&store, args, checkpoint, "request_changes", None, output);
    }
    let found = proposal(&store, view, checkpoint);
    if matches!(found, Err(avcs_repo::RepoError::NoRoot)) {
        tell_no_root(&store, output)?;
    }
    let (leaving, files) = found?.map_err(|refusal| {
        CliError::Lines(vec![
            format!("nothing was approved: {checkpoint} cannot become the head of {view}"),
            format!("  {refusal}"),
        ])
    })?;
    let Some(files) = files else {
        return Err(CliError::told(
            "nothing was approved: this repo has no members, so an approval would not count",
        ));
    };
    let head = leaving.head.as_deref().unwrap_or(NONE);
    match seen {
        Some(seen) if seen == head => sign(
            &store,
            args,
            checkpoint,
            "approve",
            leaving.head.clone(),
            output,
        ),
        Some(_) => Err(CliError::told(format!(
            "nothing was approved: the head of {view} is {head} now — look at the checkpoint again \
             with `avcs approve {checkpoint} --view {}`",
            word(view)
        ))),
        None => {
            output.say(format!("{checkpoint}  {}", text(&summary, "summary")));
            output.say(format!("  head of {view} now: {head}"));
            show(&store, &leaving, &files, output);
            output.part(format!(
                "nothing is approved yet. To approve: avcs approve {checkpoint} --view {} --replaces {head}",
                word(view)
            ));
            Ok(())
        }
    }
}

fn show(store: &ObjectStore, leaving: &Leaving, files: &Files, output: &mut Output) {
    output.part(format!("files that change ({}):", files.changed.len()));
    for (path, change) in &files.changed {
        let sign = match (&change.before, &change.after) {
            (None, _) => '+',
            (_, None) => '-',
            _ => '~',
        };
        output.say(format!("  {sign} {path}"));
    }
    if !files.head_is_as_it_was {
        output.say("  what the files of the head were cannot be told any more, so there may be other changes than these — look at all of the files");
    }
    let gone = &leaving.operations;
    if gone.is_empty() {
        return;
    }
    output.part(format!(
        "operations of the head that leave ({}):",
        gone.count
    ));
    for oid in &gone.first {
        // The oid is enough to go by, so one that cannot be read is no reason to stop.
        let op = store.get(oid).unwrap_or(avcs_core::Value::Null);
        let actor = op.get("actor").and_then(|a| a.str_field("id"));
        let path = op.get("body").and_then(|b| b.str_field("path"));
        output.say(format!(
            "  {oid}  {}  {} :: {}",
            path.unwrap_or("(unknown file)"),
            actor.unwrap_or("(unknown actor)"),
            text(&op, "declaredPurpose")
        ));
    }
    let more = gone.count - gone.first.len();
    if more > 0 {
        output.say(format!("  … and {more} more"));
    }
}

fn sign(
    store: &ObjectStore,
    args: &Args,
    checkpoint: &str,
    verdict: &str,
    replaces: Option<String>,
    output: &mut Output,
) -> Result<(), CliError> {
    let keys = Keys::of(store)?;
    let who = keys.who(args.needed_value("--as")?)?.ok_or_else(|| {
        CliError::told("no actor identity to approve as — pass --as <actor-id> or set AVCS_ACTOR")
    })?;
    let signer = keys.signer(&who)?.ok_or_else(|| {
        CliError::told(format!(
            "no local signing key for {who} — run `avcs key provision {}`",
            word(&who)
        ))
    })?;
    let mut approval = Approval::new(checkpoint, &who, verdict);
    approval.reason = args.needed_value("--reason")?.map(str::to_owned);
    approval.replaces = replaces;
    let mut to = Writer::new(store).signed_by(signer);
    let oid = to.approval(approval)?;
    to.flush()?;
    output.say(match verdict {
        "approve" => format!("{oid} recorded — {who} approves {checkpoint}"),
        _ => format!("{oid} recorded — {who} asks for changes to {checkpoint}"),
    });
    Ok(())
}
