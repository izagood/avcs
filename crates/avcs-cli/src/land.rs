//! Commands that make a checkpoint the head of a view, here or on a hub.

use std::thread::sleep;
use std::time::Duration;

use avcs_core::identity::sign_message;
use avcs_hub::{Hub, Submission, lacking};
use avcs_objects::OperationStatus;
use avcs_reducer::conflict_id_for;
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

/// The start of an oid.
fn short(oid: &str, length: usize) -> &str {
    oid.get(..length).unwrap_or(oid)
}

fn who(store: &ObjectStore, args: &Args, what: &str) -> Result<String, CliError> {
    let id = Keys::of(store)?.who(args.value("--as"))?;
    id.ok_or_else(|| {
        CliError::told(format!(
            "no actor identity to {what} as — pass --as <actor-id>, set AVCS_ACTOR, record `actorId` in .avcs/config.json, or run `avcs key provision <actor-id>`"
        ))
    })
}

/// Have the hub make a checkpoint the head. An older hub has no queue: there the head may move in
/// between, so it is tried a few times. The answer then has `legacy`.
fn integrate(
    store: &ObjectStore,
    hub: &Hub,
    asked: &Submission,
    output: &mut Output,
) -> Result<Map<String, Json>, CliError> {
    if hub.has_queue() {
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
    let (hub, _) = connect(&store, &url, Some(&by))?;
    let asked = Submission {
        view,
        checkpoint: &checkpoint,
        by: &by,
    };
    let answer = Json::Object(integrate(&store, &hub, &asked, output)?);
    match text(&answer, "verdict") {
        "advanced" => {
            let legacy = match answer["legacy"] == true {
                true => "  [legacy hub fallback]",
                false => "",
            };
            let head = short(text(&answer, "head"), 24);
            output.say(format!("✓ advanced — head is now {head}…{legacy}"));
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
        "queued" => output.say(format!(
            "… queued behind ticket {}… — retry after {}ms",
            short(text(&answer, "behindTicket"), 16),
            answer["retryAfterMs"]
        )),
        _ => {
            output.complain_as_is(&format!("✗ rejected — {}", text(&answer, "reason")));
            output.failed = true;
        }
    }
    Ok(())
}

/// Tell what a hub says that has to be decided first.
fn tell_packet(packet: &Json, output: &mut Output) {
    let conflicts = list(packet, "conflicts");
    output.complain_as_is(&format!(
        "✗ conflict — {} key(s) need a decision (repair packet below):",
        conflicts.len()
    ));
    for c in conflicts {
        output.complain_as_is(&format!("  ● {} — {}", text(c, "key"), text(c, "reason")));
        for o in list(c, "options") {
            let (op, actor) = (short(text(o, "op"), 24), text(o, "actor"));
            output.complain_as_is(&format!("     - {op}… {actor} :: {}", text(o, "purpose")));
        }
        for d in list(c, "priorDecisions") {
            let (by, reason) = (text(d, "decidedBy"), text(d, "reason"));
            output.complain_as_is(&format!("     ↩ precedent ({by}): {reason}"));
        }
    }
    for c in conflicts {
        output.complain_as_is(&format!(
            "  decide: avcs decide {} --choose <op-oid> --reason \"…\"",
            conflict_id_for(text(c, "key"))
        ));
    }
    output.complain_as_is("  …then resubmit.");
}

fn list<'a>(from: &'a Json, key: &str) -> &'a [Json] {
    from[key].as_array().map_or(&[], Vec::as_slice)
}

/// How an attempt to land something ended.
enum Landing {
    Landed {
        head: String,
        via: &'static str,
        left_out: LeftOut,
    },
    /// The conflicts to decide, each with its id, key and reason.
    Conflict(Vec<[String; 3]>),
    NeedsEvidence(String),
    Rejected(String),
    /// Somebody else was first. That is worth another attempt.
    Again(String),
}

/// How many operations of the view are not in the head, because they do not count.
#[derive(Default)]
struct LeftOut {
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

/// `avcs land`
pub fn land(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open_to_write(&here()?, "nothing was landed", output)?;
    let view = args.value("--view").unwrap_or("main");
    let summary = format!("land {view}");
    let summary = args.value("-m").unwrap_or(&summary);
    let most = args.value("--max-attempts").map(|n| {
        let n: Result<u32, _> = n.parse();
        n.map_err(|_| CliError::told("usage: avcs land [--max-attempts <n>]"))
    });
    let most = most.transpose()?.unwrap_or(5).max(1);
    let by = who(&store, args, "land")?;
    if let Some(workspace) = args.value("--workspace") {
        Writer::new(&store).land(workspace)?;
    }
    let remote = args.value("--remote").unwrap_or("origin");
    let hub = match known_url(&store, remote)? {
        Some(url) => Some(connect(&store, &url, Some(&by))?.0),
        None => None,
    };

    let mut last = String::new();
    for attempt in 1..=most {
        let landing = match &hub {
            Some(hub) => land_there(&store, view, summary, &by, remote, hub, output)?,
            None => land_here(&store, view, summary, &by, output)?,
        };
        let (what, detail, next): (_, _, &[&str]) = match &landing {
            Landing::Landed {
                head,
                via,
                left_out,
            } => {
                // Whoever reads only this line must not take it that everything is in.
                let what = match left_out.own {
                    0 => "✓ landed".to_owned(),
                    own => format!("✗ landed without {own} operation(s) of yours"),
                };
                output.say(format!(
                    "{what} — head is now {}… ({attempt} attempt(s), via {via})",
                    short(head, 24)
                ));
                left_out.tell(output);
                output.failed = left_out.own > 0;
                return Ok(());
            }
            Landing::Again(why) => {
                last.clone_from(why);
                let wait = (50 << (attempt - 1).min(4)).min(800) + u64::from(attempt % 3) * 17;
                sleep(Duration::from_millis(wait));
                continue;
            }
            Landing::Conflict(_) => ("conflict", "", &[]),
            Landing::NeedsEvidence(why) => (
                "needs_evidence",
                why.as_str(),
                &[
                    "avcs.validate.run",
                    "avcs.evidence.attach",
                    "avcs.sync.land (again, to advance the same ticket)",
                ],
            ),
            Landing::Rejected(why) => ("rejected", why.as_str(), recovery_for(why)),
        };
        tell_not_landed(what, attempt, detail, output);
        if let Landing::Conflict(open) = &landing {
            for [_, key, reason] in open {
                output.complain_as_is(&format!("  ● {key} — {reason}"));
            }
            output.complain_as_is("  next:");
            output.complain_as_is(
                "    - avcs conflicts    (the options on each conflict, and who wrote them)",
            );
            for [id, ..] in open {
                output.complain_as_is(&format!(
                    "    - avcs decide {id} --choose <op-oid> --reason \"…\""
                ));
            }
            output.complain_as_is(
                "    - avcs land …       (the same command again, once the decision is recorded)",
            );
        } else {
            tell_next(next, output);
        }
        return Ok(());
    }
    tell_not_landed("exhausted", most, &last, output);
    tell_next(
        &[
            "avcs.sync.land (retry — contention, not a defect)",
            "avcs.integration.status",
        ],
        output,
    );
    Ok(())
}

fn tell_not_landed(what: &str, attempts: u32, detail: &str, output: &mut Output) {
    let detail = match detail {
        "" => String::new(),
        some => format!(" — {some}"),
    };
    output.complain_as_is(&format!(
        "✗ not landed ({what}) after {attempts} attempt(s){detail}"
    ));
    output.failed = true;
}

fn tell_next(next: &[&str], output: &mut Output) {
    output.complain_as_is("  next:");
    for one in next {
        output.complain_as_is(&format!("    - {one}"));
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

/// The conflicts of a view, which nobody has to make a checkpoint of before they are decided.
fn conflicts(fold: Fold) -> Vec<[String; 3]> {
    let all = fold.reduction.conflicts.into_iter();
    all.map(|c| [c.id, c.key, c.reason]).collect()
}

fn land_here(
    store: &ObjectStore,
    view: &str,
    summary: &str,
    by: &str,
    output: &mut Output,
) -> Result<Landing, CliError> {
    let fold = fold(store, view, None, output)?;
    let left_out = LeftOut::of(store, &fold, by)?;
    let open = conflicts(fold);
    if !open.is_empty() {
        return Ok(Landing::Conflict(open));
    }
    let checkpoint = Writer::new(store).checkpoint(view, summary, None)?;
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
            via: "local",
            left_out,
        },
        Verdict::Refused(why @ Refusal::HeadMoved { .. }) => Landing::Again(why.to_string()),
        Verdict::Refused(why) => Landing::Rejected(why.to_string()),
    })
}

fn land_there(
    store: &ObjectStore,
    view: &str,
    summary: &str,
    by: &str,
    remote: &str,
    hub: &Hub,
    output: &mut Output,
) -> Result<Landing, CliError> {
    sync_with(store, remote, hub, output)?;
    let open = conflicts(fold(store, view, None, output)?);
    if !open.is_empty() {
        return Ok(Landing::Conflict(open));
    }
    let checkpoint = Writer::new(store).checkpoint(view, summary, None)?;
    let asked = Submission {
        view,
        checkpoint: &checkpoint,
        by,
    };
    let answer = Json::Object(integrate(store, hub, &asked, output)?);
    let reason = text(&answer, "reason");
    Ok(match text(&answer, "verdict") {
        "advanced" => Landing::Landed {
            head: answer["head"].as_str().unwrap_or(&checkpoint).to_owned(),
            via: match answer["legacy"] == true {
                true => "local",
                false => "hub",
            },
            left_out: LeftOut::default(),
        },
        "conflict" => {
            let packet = &answer["packet"];
            let open = list(packet, "conflicts").iter().map(|c| {
                let key = text(c, "key");
                [conflict_id_for(key), key.into(), text(c, "reason").into()]
            });
            Landing::Conflict(open.collect())
        }
        "needs_evidence" => Landing::NeedsEvidence(match reason {
            "" => "the integration queue requires fresh evidence for the reserved tree".into(),
            _ => reason.to_owned(),
        }),
        "queued" => Landing::Again("queued behind another submission".into()),
        _ => Landing::Rejected(reason.to_owned()),
    })
}
