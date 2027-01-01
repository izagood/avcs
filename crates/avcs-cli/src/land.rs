//! Commands that make a checkpoint the head of a view, here or on a hub.

use std::thread::sleep;
use std::time::Duration;

use avcs_core::identity::sign_message;
use avcs_hub::{Hub, Submission, lacking};
use avcs_objects::OperationStatus;
use avcs_repo::{Finalize, Fold, Refusal, Trust, Verdict, Writer, finalize, finalize_message};
use avcs_store::ObjectStore;
use serde_json::{Map, Value as Json, json};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::hub::{connect, known_url, pull_with, push_to, sync_with, url_of};
use crate::keys::{Keys, UNNAMED};
use crate::open::open_to_write;
use crate::views::fold;

fn text<'a>(from: &'a Json, key: &str) -> &'a str {
    from[key].as_str().unwrap_or_default()
}

/// The start of an oid. What stands for one that is not shown is a text, and not cut off.
fn short(oid: &str, length: usize) -> &str {
    match oid.contains(' ') {
        true => oid,
        false => oid.get(..length).unwrap_or(oid),
    }
}

fn who(store: &ObjectStore, args: &Args, what: &str) -> Result<String, CliError> {
    let id = Keys::of(store)?.worker(args.value("--as"))?;
    id.ok_or_else(|| {
        CliError::told(format!(
            "no actor identity to {what} as — pass --as <actor-id>, set AVCS_ACTOR, record `actorId` in .avcs/config.json, or run `avcs key provision <actor-id>`"
        ))
    })
}

/// Have the hub make a checkpoint the head. An older hub has no queue: there the head may move in
/// between, so it is tried a few times. The answer then has `legacy`.
pub fn integrate(
    store: &ObjectStore,
    hub: &Hub,
    asked: &Submission,
    output: &mut Output,
) -> Result<Map<String, Json>, CliError> {
    if hub.has_queue()? {
        push_to(store, hub, output)?;
        let answer = hub.integrate(asked)?;
        let lacks = lacking(store, &answer)?;
        if !lacks.is_empty() {
            pull_with(store, hub, lacks, output)?;
        }
        return Ok(answer);
    }
    let told = |verdict: &str, key: &str, value: &str| {
        let answer = json!({ "verdict": verdict, key: value, "legacy": true });
        answer.as_object().cloned().unwrap_or_default()
    };
    for _ in 0..3 {
        pull_with(store, hub, Vec::new(), output)?;
        let parent = store.get_ref(&format!("head:{}", asked.view))?;
        push_to(store, hub, output)?;
        let answer = Json::Object(hub.finalize(asked, parent.as_deref())?);
        if answer["finalized"] == true {
            let head = answer["head"].as_str().unwrap_or(asked.checkpoint);
            return Ok(told("advanced", "head", head));
        }
        let reason = text(&answer, "reason");
        if !reason.contains("head moved") {
            return Ok(told("rejected", "reason", reason));
        }
    }
    Ok(told(
        "rejected",
        "reason",
        "legacy hub: lost the finalize CAS race 3 times — retry, or upgrade the hub for queue semantics",
    ))
}

/// `avcs submit`
pub fn submit(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open_to_write(&here()?, "nothing was submitted", output)?;
    let view = args.value("--view").unwrap_or("main");
    let summary = format!("submit {view}");
    let summary = args.value("-m").unwrap_or(&summary);
    let checkpoint = Writer::new(&store).checkpoint(view, summary, None)?;
    let url = url_of(&store, args.value("--remote").unwrap_or("origin"))?;
    let by = who(&store, args, "integrate")?;
    let (hub, _) = connect(&store, &url, Some(&by), output)?;
    let asked = Submission {
        view,
        checkpoint: &checkpoint,
        by: &by,
        ticket: None,
    };
    let answer = Json::Object(integrate(&store, &hub, &asked, output)?);
    match text(&answer, "verdict") {
        "advanced" => {
            let legacy = match answer["legacy"] == true {
                true => "  [legacy hub fallback]",
                false => "",
            };
            let head = match short(text(&answer, "head"), 24) {
                "" => "the hub does not say what the head is now".to_owned(),
                head => format!("head is now {head}…"),
            };
            output.say(format!("✓ advanced — {head}{legacy}"));
        }
        "conflict" => {
            tell_packet(&answer["packet"], output);
            output.failed = true;
        }
        "needs_evidence" => {
            let checks = answer["requiredChecks"].as_array();
            let checks: Vec<&str> = checks
                .into_iter()
                .flatten()
                .filter_map(Json::as_str)
                .collect();
            let checks = match checks.is_empty() {
                true => "(none)".to_owned(),
                false => checks.join(", "),
            };
            output.say("… needs_evidence — run validation ONCE against the integrated tree, then resubmit the same ticket:");
            for (what, value) in [
                (
                    "integrated checkpoint",
                    text(&answer, "integratedCheckpoint"),
                ),
                ("treeHash             ", text(&answer, "treeHash")),
                ("required checks      ", &checks),
                ("ticketId             ", text(&answer, "ticketId")),
            ] {
                output.say(format!("  {what} : {value}"));
            }
        }
        "queued" => {
            let behind = match short(text(&answer, "behindTicket"), 16) {
                "" => "another ticket".to_owned(),
                ticket => format!("ticket {ticket}…"),
            };
            let after = match answer["retryAfterMs"].as_u64() {
                Some(after) => format!("after {after}ms"),
                None => "later".to_owned(),
            };
            output.say(format!("… queued behind {behind} — retry {after}"));
        }
        _ => {
            output.warn(format!("✗ rejected — {}", text(&answer, "reason")));
            output.failed = true;
        }
    }
    Ok(())
}

/// Tell what a hub says that has to be decided first.
fn tell_packet(packet: &Json, output: &mut Output) {
    let conflicts = list(packet, "conflicts");
    output.warn(format!(
        "✗ conflict — {} key(s) need a decision (repair packet below):",
        conflicts.len()
    ));
    for c in conflicts {
        tell_conflict(c, output);
        for o in list(c, "options") {
            let (op, actor) = (short(text(o, "op"), 24), text(o, "actor"));
            output.warn(format!("     - {op}… {actor} :: {}", text(o, "purpose")));
        }
        for d in list(c, "priorDecisions") {
            let (by, reason) = (text(d, "decidedBy"), text(d, "reason"));
            output.warn(format!("     ↩ precedent ({by}): {reason}"));
        }
    }
    for id in conflicts.iter().filter_map(id_of) {
        output.warn(format!(
            "  decide: avcs decide {id} --choose <op-oid> --reason \"…\""
        ));
    }
    output.warn("  …then resubmit.");
}

fn tell_conflict(conflict: &Json, output: &mut Output) {
    let key = match text(conflict, "key") {
        "" => "(the hub does not say what this is about)",
        key => key,
    };
    output.warn(format!("  ● {key} — {}", text(conflict, "reason")));
}

/// The id to decide a conflict by. It was made here, also if the hub found the conflict: what the
/// hub says never gets into a command that avcs recommends. One that the hub says no key of has none.
fn id_of(conflict: &Json) -> Option<&str> {
    conflict["id"].as_str()
}

fn list<'a>(from: &'a Json, key: &str) -> &'a [Json] {
    from[key].as_array().map_or(&[], Vec::as_slice)
}

/// How an attempt to land something ended.
pub enum Landing {
    Landed {
        head: String,
        tree_hash: String,
        via: &'static str,
        left_out: LeftOut,
    },
    /// The conflicts to decide, and what the hub says about them if it was the one to find them. Then
    /// the texts in both are marked as its own.
    Conflict {
        conflicts: Json,
        packet: Option<Json>,
    },
    NeedsEvidence(String),
    Rejected(String),
    /// Somebody else was first. That is worth another attempt.
    Again(String),
}

/// How many operations of the view are not in the head, because they do not count.
#[derive(Default)]
pub struct LeftOut {
    /// Those by whoever lands, or by nobody in particular.
    own: usize,
    others: usize,
}

impl LeftOut {
    /// What `fold` holds back, for `by` who lands it.
    fn of(store: &ObjectStore, fold: &Fold, by: &str) -> Result<Self, CliError> {
        let held = fold.reduction.statuses.iter();
        let held = held.filter(|(_, status)| **status == OperationStatus::Quarantined);
        let mut held = held.map(|(oid, _)| oid).peekable();
        let mut found = Self::default();
        if held.peek().is_none() {
            return Ok(found);
        }
        let trust = Trust::load(store)?;
        for oid in held {
            let op = store.get(oid)?;
            let actor = op.get("actor").and_then(|a| a.str_field("id"));
            let unnamed = actor.is_none_or(|id| id.is_empty() || id == UNNAMED);
            match unnamed || actor.is_some_and(|id| trust.same_person(id, by)) {
                true => found.own += 1,
                false => found.others += 1,
            }
        }
        Ok(found)
    }

    fn tell(&self, output: &mut Output) {
        let Self { own, others } = self;
        if own + others == 0 {
            return;
        }
        output.note(format!(
            "{} operation(s) do not count and are not in the head: {own} of yours, {others} of others",
            own + others
        ));
        output.note_more(
            "look at them with `avcs promote`; once a reviewer has promoted those that are fine, land again",
        );
    }
}

/// What is to become the head of a view.
pub struct Land<'a> {
    pub view: &'a str,
    pub summary: &'a str,
    pub by: &'a str,
    pub remote: &'a str,
    /// Let this workspace join the base first.
    pub workspace: Option<&'a str>,
    /// How often to try.
    pub attempts: u32,
}

/// Try to land something until it is clear how that ends. Returns also how often it was tried. If
/// that was not often enough, it is still [`Landing::Again`].
pub fn try_to_land(
    store: &ObjectStore,
    asked: &Land,
    output: &mut Output,
) -> Result<(u32, Landing), CliError> {
    if let Some(workspace) = asked.workspace {
        Writer::new(store).land(workspace)?;
    }
    let hub = match known_url(store, asked.remote)? {
        Some(url) => Some(connect(store, &url, Some(asked.by), output)?.0),
        None => None,
    };
    let most = asked.attempts.max(1);
    let mut attempt = 1;
    loop {
        let landing = match &hub {
            Some(hub) => land_there(store, asked, hub, output)?,
            None => land_here(store, asked, output)?,
        };
        if !matches!(landing, Landing::Again(_)) {
            return Ok((attempt, landing));
        }
        let wait = (50 << (attempt - 1).min(4)).min(800) + u64::from(attempt % 3) * 17;
        sleep(Duration::from_millis(wait));
        if attempt == most {
            return Ok((attempt, landing));
        }
        attempt += 1;
    }
}

/// What to call an ending that is not [`Landing::Landed`], why it came to that, and what an agent
/// can do next.
pub fn explain(landing: &Landing) -> (&'static str, &str, &'static [&'static str]) {
    match landing {
        Landing::Landed { .. } => ("landed", "", &[]),
        Landing::Conflict { .. } => (
            "conflict",
            "",
            &[
                "avcs.conflict.list",
                "present the options to a human, then avcs.decision.record",
                "avcs.sync.land (again, once the decision is recorded)",
            ],
        ),
        Landing::NeedsEvidence(why) => (
            "needs_evidence",
            why,
            &[
                "avcs.validate.run",
                "avcs.evidence.attach",
                "avcs.sync.land (again, to advance the same ticket)",
            ],
        ),
        Landing::Rejected(why) => ("rejected", why, recovery_for(why)),
        Landing::Again(why) => (
            "exhausted",
            why,
            &[
                "avcs.sync.land (retry — contention, not a defect)",
                "avcs.integration.status",
            ],
        ),
    }
}

/// `avcs land`
pub fn land(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open_to_write(&here()?, "nothing was landed", output)?;
    let view = args.value("--view").unwrap_or("main");
    let summary = format!("land {view}");
    let most = args.value("--max-attempts").map(|n| {
        let n: Result<u32, _> = n.parse();
        n.map_err(|_| CliError::told("usage: avcs land [--max-attempts <n>]"))
    });
    let by = who(&store, args, "land")?;
    let asked = Land {
        view,
        summary: args.value("-m").unwrap_or(&summary),
        by: &by,
        remote: args.value("--remote").unwrap_or("origin"),
        workspace: args.value("--workspace"),
        attempts: most.transpose()?.unwrap_or(5),
    };
    let (attempts, landing) = try_to_land(&store, &asked, output)?;
    let (what, detail, next) = explain(&landing);
    match &landing {
        Landing::Landed {
            head,
            via,
            left_out,
            ..
        } => {
            // Whoever reads only this line must not take it that everything is in.
            let what = match left_out.own {
                0 => "✓ landed".to_owned(),
                own => format!("✗ landed without {own} operation(s) of yours"),
            };
            output.say(format!(
                "{what} — head is now {}… ({attempts} attempt(s), via {via})",
                short(head, 24)
            ));
            left_out.tell(output);
            output.failed = left_out.own > 0;
        }
        Landing::Conflict { conflicts, packet } => {
            tell_not_landed(what, attempts, detail, output);
            let open = conflicts.as_array().filter(|open| !open.is_empty());
            let open = open.map(Vec::as_slice);
            let open = open.or(packet.as_ref().map(|packet| list(packet, "conflicts")));
            let open = open.unwrap_or_default();
            for c in open {
                tell_conflict(c, output);
            }
            output.warn("  next:");
            output
                .warn("    - avcs conflicts    (the options on each conflict, and who wrote them)");
            for id in open.iter().filter_map(id_of) {
                output.warn(format!(
                    "    - avcs decide {id} --choose <op-oid> --reason \"…\""
                ));
            }
            output.warn(
                "    - avcs land …       (the same command again, once the decision is recorded)",
            );
        }
        _ => {
            tell_not_landed(what, attempts, detail, output);
            tell_next(next, output);
        }
    }
    Ok(())
}

fn tell_not_landed(what: &str, attempts: u32, detail: &str, output: &mut Output) {
    let detail = match detail {
        "" => String::new(),
        some => format!(" — {some}"),
    };
    output.warn(format!(
        "✗ not landed ({what}) after {attempts} attempt(s){detail}"
    ));
    output.failed = true;
}

fn tell_next(next: &[&str], output: &mut Output) {
    output.warn("  next:");
    for one in next {
        output.warn(format!("    - {one}"));
    }
}

fn recovery_for(reason: &str) -> &'static [&'static str] {
    let reason = reason.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| reason.contains(w));
    if has(&["evidence", "check"]) {
        &["avcs.validate.run", "avcs.evidence.attach"]
    } else if has(&["role", "approval", "permission"]) {
        &["avcs.metrics", "ask a maintainer to approve the checkpoint"]
    } else {
        &["avcs.view.materialize", "avcs.conflict.list"]
    }
}

/// The conflicts of a view, if it has any. Nobody has to make a checkpoint of it before they are
/// decided.
fn undecided(fold: &Fold, view: &str) -> Result<Option<Landing>, CliError> {
    if fold.reduction.conflicts.is_empty() {
        return Ok(None);
    }
    let conflicts = serde_json::to_value(&fold.reduction.conflicts)
        .map_err(|e| CliError::told(format!("{view}: {e}")))?;
    Ok(Some(Landing::Conflict {
        conflicts,
        packet: None,
    }))
}

fn land_here(store: &ObjectStore, asked: &Land, output: &mut Output) -> Result<Landing, CliError> {
    let (view, by) = (asked.view, asked.by);
    let fold = fold(store, view, None, output)?;
    let left_out = LeftOut::of(store, &fold, by)?;
    if let Some(open) = undecided(&fold, view)? {
        return Ok(open);
    }
    let checkpoint = Writer::new(store).checkpoint(view, asked.summary, None)?;
    let parent = store.get_ref(&format!("head:{view}"))?;
    let message = finalize_message(view, &checkpoint, parent.as_deref());
    let signer = Keys::of(store)?.signer(by)?;
    let signature = signer.map(|s| sign_message(&s.private_key, &message));
    let signature = signature
        .transpose()
        .map_err(avcs_store::StoreError::from)?;
    let asked = Finalize {
        view,
        checkpoint: &checkpoint,
        parent: parent.as_deref(),
        by,
        signature: signature.as_deref(),
    };
    Ok(match finalize(store, &asked)? {
        Verdict::Finalized => Landing::Landed {
            head: checkpoint,
            tree_hash: fold.reduction.tree_hash,
            via: "local",
            left_out,
        },
        Verdict::Refused(why @ Refusal::HeadMoved { .. }) => Landing::Again(why.to_string()),
        Verdict::Refused(why) => Landing::Rejected(why.to_string()),
    })
}

fn land_there(
    store: &ObjectStore,
    asked: &Land,
    hub: &Hub,
    output: &mut Output,
) -> Result<Landing, CliError> {
    sync_with(store, asked.remote, hub, output)?;
    let fold = fold(store, asked.view, None, output)?;
    if let Some(open) = undecided(&fold, asked.view)? {
        return Ok(open);
    }
    let checkpoint = Writer::new(store).checkpoint(asked.view, asked.summary, None)?;
    let asked = Submission {
        view: asked.view,
        checkpoint: &checkpoint,
        by: asked.by,
        ticket: None,
    };
    let answer = Json::Object(integrate(store, hub, &asked, output)?);
    let reason = text(&answer, "reason");
    Ok(match text(&answer, "verdict") {
        "advanced" => Landing::Landed {
            head: answer["head"].as_str().unwrap_or(&checkpoint).to_owned(),
            tree_hash: fold.reduction.tree_hash,
            via: match answer["legacy"] == true {
                true => "local",
                false => "hub",
            },
            left_out: LeftOut::default(),
        },
        "conflict" => Landing::Conflict {
            conflicts: match &answer["conflicts"] {
                Json::Null => json!([]),
                open => open.clone(),
            },
            packet: Some(answer["packet"].clone()),
        },
        "needs_evidence" => Landing::NeedsEvidence(match reason {
            "" => "the integration queue requires fresh evidence for the reserved tree".into(),
            _ => reason.to_owned(),
        }),
        "queued" => Landing::Again("queued behind another submission".into()),
        _ => Landing::Rejected(reason.to_owned()),
    })
}
