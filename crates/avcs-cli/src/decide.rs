//! Commands that settle the state of a view: decisions and checkpoints.

use avcs_objects::Decision;
use avcs_reducer::{Conflict, ConflictOption};
use avcs_repo::{RepoError, Trust, Writer};
use avcs_store::ObjectStore;

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::keys::{Keys, actor};
use crate::open::{open, open_to_write, tell_no_root};
use crate::plain::word;
use crate::views::{Scope, attributed, fold};

/// One side of a conflict, for a person to tell by.
struct Side {
    oid: String,
    actor: String,
    purpose: String,
}

impl Side {
    fn of(store: &ObjectStore, option: &ConflictOption) -> Self {
        let (actor, purpose) = attributed(store, option);
        Self {
            oid: option.op_oid.clone(),
            actor,
            purpose,
        }
    }

    fn who(&self) -> String {
        let actor = match self.actor.as_str() {
            "" => "(unknown actor)",
            actor => actor,
        };
        format!("{actor} :: {}", self.purpose)
    }
}

/// `avcs decide`
pub fn decide(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    open(&dir)?;
    let Some(id) = args.name(1) else {
        return Err(CliError::Lines(vec![
            "usage: avcs decide <conflict-id> [--choose <op-oid>] [--reason \"…\"] [--as <actor-id>] [--policy \"…\"]".into(),
            "  run `avcs conflicts` for the open conflicts and their options".into(),
        ]));
    };
    let store = open_to_write(&dir, "nothing was decided", output)?;
    let mut scope = match args.needed_value("--view")? {
        Some(view) => Scope {
            line: Some(view.to_owned()),
            workspace: None,
        },
        None => Scope::of(&store, &dir)?,
    };
    if let Some(workspace) = args.needed_value("--workspace")? {
        scope.workspace = Some(workspace.to_owned());
    }
    let view = scope.line.as_deref().unwrap_or("main");
    let conflicts = fold(&store, view, scope.workspace.as_deref(), output)?
        .reduction
        .conflicts;
    let conflict = find(&conflicts, id, &scope)?;

    let keys = Keys::of(&store)?;
    let who = keys.who(args.needed_value("--as")?)?.ok_or_else(|| {
        CliError::told(
            "no actor identity to decide as — pass --as <actor-id>, set AVCS_ACTOR, record `actorId` \
             in .avcs/config.json, or run `avcs key provision <actor-id>`",
        )
    })?;
    let signer = keys.signer(&who)?.ok_or_else(|| {
        CliError::Lines(vec![
            format!("no local signing key for {who} — run `avcs key provision {}`", word(&who)),
            "  an unsigned decision is dropped by the trust gate: the conflict would stay open with nothing to show for it".into(),
        ])
    })?;

    let sides: Vec<Side> = conflict
        .options
        .iter()
        .map(|o| Side::of(&store, o))
        .collect();
    let (chosen, rejected) = choose(conflict, sides, args.needed_value("--choose")?)?;
    let reason = match args.needed_value("--reason")? {
        Some(reason) => reason.to_owned(),
        None => {
            let whose = match chosen.actor.as_str() {
                "" => chosen.oid.get(..16).unwrap_or(&chosen.oid),
                actor => actor,
            };
            format!("{who} chose {whose}'s change: \"{}\"", chosen.purpose)
        }
    };
    let mut decision = Decision::new(&conflict.id, reason, actor(&who));
    decision.chosen_ops = vec![chosen.oid.clone()];
    // Those that are not named would go on contending.
    decision.rejected_ops = rejected.iter().map(|side| side.oid.clone()).collect();
    decision.future_policy = args.needed_value("--policy")?.map(str::to_owned);

    let mut to = Writer::new(&store).signed_by(signer);
    if let Some(role) = to.missing_role(decision.clone())? {
        return Err(CliError::Lines(vec![
            format!(
                "nothing was decided: the key of {who} does not go with the role of a {} or a higher one here, so the decision would not count",
                role.as_str()
            ),
            "  decide as somebody who has that role (--as <actor-id>), or get a membership from whoever runs the repo".into(),
        ]));
    }
    let oid = to.decision(decision)?;
    to.flush()?;
    output.say(format!(
        "{oid} recorded — {} @ {} settled by {who}",
        conflict.id, conflict.key
    ));
    output.say(format!("  chose  {}", chosen.who()));
    for side in &rejected {
        output.say(format!("  reject {}", side.who()));
    }
    output.part(format!(
        "run `avcs land --as {}` to land the work this conflict was blocking",
        word(&who)
    ));
    Ok(())
}

/// The one of `conflicts` whose id starts with `id`.
fn find<'c>(conflicts: &'c [Conflict], id: &str, scope: &Scope) -> Result<&'c Conflict, CliError> {
    let found: Vec<&Conflict> = conflicts.iter().filter(|c| c.id.starts_with(id)).collect();
    if let [conflict] = found.as_slice() {
        return Ok(conflict);
    }
    let what = match found.is_empty() {
        true => format!("no open conflict '{id}'"),
        false => format!("ambiguous conflict id '{id}'"),
    };
    let mut lines = vec![
        format!("{what} in {}", scope.label()),
        "open conflicts:".into(),
    ];
    lines.extend(conflicts.iter().map(|c| format!("  {}  @ {}", c.id, c.key)));
    if conflicts.is_empty() {
        lines.push("  (none — nothing in this view needs a human)".into());
    }
    Err(CliError::Lines(lines))
}

/// The one of `sides` whose oid starts with `oid`, and the others.
fn choose(
    conflict: &Conflict,
    sides: Vec<Side>,
    oid: Option<&str>,
) -> Result<(Side, Vec<Side>), CliError> {
    let Some(oid) = oid else {
        let mut lines = vec![format!(
            "--choose is required: name the operation that wins {}",
            conflict.key
        )];
        for side in &sides {
            lines.push(format!("   - {}", side.oid));
            lines.push(format!("     {}", side.who()));
            lines.push(format!(
                "     avcs decide {} --choose {} --reason \"…\"",
                conflict.id, side.oid
            ));
        }
        if let Some(op) = &conflict.recommended_op {
            lines.push(format!("  → policy's provisional recommendation: {op}"));
        }
        return Err(CliError::Lines(lines));
    };
    let hits = sides.iter().filter(|s| s.oid.starts_with(oid)).count();
    if hits != 1 {
        let mut lines = vec![match hits {
            0 => format!("no option of {} matches --choose '{oid}'", conflict.id),
            _ => format!("ambiguous --choose '{oid}'"),
        }];
        for side in &sides {
            lines.push(format!("   - {}", side.oid));
            lines.push(format!("     {}", side.who()));
        }
        return Err(CliError::Lines(lines));
    }
    let (mut chosen, rejected): (Vec<Side>, Vec<Side>) =
        sides.into_iter().partition(|s| s.oid.starts_with(oid));
    Ok((chosen.remove(0), rejected))
}

/// `avcs checkpoint`
pub fn checkpoint(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open_to_write(&here()?, "no checkpoint was written", output)?;
    // Before anything is written.
    if let Err(e) = Trust::load(&store) {
        if matches!(e, RepoError::NoRoot) {
            tell_no_root(&store, output)?;
        }
        return Err(e.into());
    }
    let view = args.name(1).unwrap_or("main");
    let summary = args.value("-m").unwrap_or("checkpoint");
    let oid = Writer::new(&store).checkpoint(view, summary, None)?;
    if store.get(&oid)?.str_field("status") == Some("draft") {
        output.note(format!(
            "this checkpoint is a draft: something in {view} waits for a decision or could not be merged — see `avcs conflicts`"
        ));
    }
    output.say(oid);
    Ok(())
}
