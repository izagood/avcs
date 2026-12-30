//! What reviewers and admins do: the rules of a head, letting the work of others count, and
//! evicting a content for good.

use std::collections::BTreeSet;

use avcs_objects::{EvidenceKind, IntegrationPolicy, Protection, RoleName};
use avcs_repo::{
    Eviction, Signer, Trust, WriteError, Writer, count_evicted, finish_redactions, pieces,
    rules_of, set_aside,
};
use avcs_store::ObjectStore;

use crate::Output;
use crate::args::Args;
use crate::commands::{here, text};
use crate::error::CliError;
use crate::keys::Keys;
use crate::open::{open, open_to_write, tell_no_root};
use crate::plain::word;

/// Who signs this, and with what.
fn signer(store: &ObjectStore, args: &Args) -> Result<(String, Option<Signer>), CliError> {
    let keys = Keys::of(store)?;
    let who = keys.who(args.needed_value("--as")?)?.ok_or_else(|| {
        CliError::told("no actor identity to sign as — pass --as <actor-id> or set AVCS_ACTOR")
    })?;
    let signer = keys.signer(&who)?;
    Ok((who, signer))
}

fn needed(who: &str, signer: Option<Signer>) -> Result<Signer, CliError> {
    signer.ok_or_else(|| {
        CliError::told(format!(
            "no local signing key for {who} — run `avcs key provision {}`",
            word(who)
        ))
    })
}

/// `e`, after what became of the command.
fn because(outcome: &str, e: WriteError) -> CliError {
    CliError::told(format!("{outcome}: {e}"))
}

/// `avcs protection`
pub fn protection(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let view = args.needed_value("--view")?.unwrap_or("main");
    match args.name(1) {
        None | Some("show") => {
            let store = open(&here()?)?;
            let Some(found) = rules_of(&store, view)? else {
                output.say(format!(
                    "{view} has no rules — set them with `avcs protection set --view {}`",
                    word(view)
                ));
                return Ok(());
            };
            output.say(format!("rules of {view}:"));
            for (name, value) in told(&found.rules) {
                output.say(format!("  {name}: {value}"));
            }
            if !found.is_confirmed {
                output.note(format!(
                    "it is not confirmed that an admin has signed these rules of {view}"
                ));
                tell_no_root(&store, output)?;
            }
            Ok(())
        }
        Some("set") => set(args, view, output),
        Some(other) => Err(CliError::told(format!(
            "unknown protection subcommand: {other} — use `avcs protection show` or `avcs protection set`"
        ))),
    }
}

fn yes_or_no(args: &Args, option: &str) -> Result<Option<bool>, CliError> {
    match args.needed_value(option)? {
        None => Ok(None),
        Some("yes") => Ok(Some(true)),
        Some("no") => Ok(Some(false)),
        Some(other) => Err(CliError::told(format!(
            "{option} is yes or no, not {other}"
        ))),
    }
}

fn number(args: &Args, option: &str) -> Result<Option<i64>, CliError> {
    let Some(text) = args.needed_value(option)? else {
        return Ok(None);
    };
    // A number that JSON keeps exactly.
    let number = text.parse().ok().filter(|n| (0..1 << 53).contains(n));
    number
        .map(Some)
        .ok_or_else(|| CliError::told(format!("{option} is a number from 0 on, not {text}")))
}

fn set(args: &Args, view: &str, output: &mut Output) -> Result<(), CliError> {
    let nothing = "no rule was changed";
    // All of them are looked at before anything is opened.
    let approvals = number(args, "--approvals")?;
    let owner = yes_or_no(args, "--owner-approval")?;
    let checks = args.needed_value("--checks")?.map(|list| match list {
        "none" => Vec::new(),
        list => {
            let kinds: BTreeSet<&str> = list.split(',').map(str::trim).collect();
            kinds.into_iter().map(EvidenceKind::from).collect()
        }
    });
    let role = args.needed_value("--finalize-role")?.map(RoleName::from);
    let signed = yes_or_no(args, "--signed-ops")?;
    let up_to_date = yes_or_no(args, "--up-to-date")?;
    let force = yes_or_no(args, "--force-push")?;
    let bound = yes_or_no(args, "--bound-evidence")?;
    let mode = args.needed_value("--evidence-mode")?;
    if let Some(mode) = mode
        && !["fresh", "carry-disjoint", "carry-always"].contains(&mode)
    {
        return Err(CliError::told(format!(
            "--evidence-mode is fresh, carry-disjoint or carry-always, not {mode}"
        )));
    }
    let carry = yes_or_no(args, "--carry-approvals")?;
    let ttl = match args.needed_value("--reserve-ttl-ms")? {
        Some("default") => Some(None),
        _ => number(args, "--reserve-ttl-ms")?.map(Some),
    };
    let mut left = Vec::new();
    for (option, is_there) in [
        ("--approvals", approvals.is_some()),
        ("--owner-approval", owner.is_some()),
        ("--checks", checks.is_some()),
        ("--finalize-role", role.is_some()),
        ("--signed-ops", signed.is_some()),
        ("--up-to-date", up_to_date.is_some()),
        ("--force-push", force.is_some()),
        ("--bound-evidence", bound.is_some()),
        ("--evidence-mode", mode.is_some()),
        ("--carry-approvals", carry.is_some()),
        ("--reserve-ttl-ms", ttl.is_some()),
    ] {
        if !is_there {
            left.push(option);
        }
    }

    let store = open_to_write(&here()?, nothing, output)?;
    let mut writer = Writer::new(&store);
    let mut by = String::new();
    if Trust::load(&store)?.is_governed() {
        let (who, signer) = signer(&store, args)?;
        writer = writer.signed_by(needed(&who, signer)?);
        by = who;
    }
    let change = |rules: &mut Protection| {
        fn put<T>(to: &mut T, value: Option<T>) {
            if let Some(value) = value {
                *to = value;
            }
        }
        put(&mut rules.required_approvals, approvals);
        put(&mut rules.require_owner_approval, owner);
        put(&mut rules.required_checks, checks);
        put(&mut rules.finalize_role, role);
        put(&mut rules.require_signed_ops, signed);
        put(&mut rules.require_up_to_date, up_to_date);
        put(&mut rules.allow_force_push, force);
        rules.require_bound_evidence = bound.or(rules.require_bound_evidence);
        if mode.is_some() || carry.is_some() || ttl.is_some() {
            let policy = rules.integration.get_or_insert_with(|| IntegrationPolicy {
                evidence_mode: "carry-disjoint".into(),
                carry_approvals: None,
                reserve_ttl_ms: None,
                extra: Default::default(),
            });
            put(&mut policy.evidence_mode, mode.map(str::to_owned));
            policy.carry_approvals = carry.or(policy.carry_approvals);
            put(&mut policy.reserve_ttl_ms, ttl);
        }
    };
    let (before, after) =
        writer
            .protect(view, &by, left.is_empty(), change)
            .map_err(|e| match e {
                WriteError::Unconfirmed(rules) => unconfirmed(nothing, &rules, &left),
                e => because(nothing, e),
            })?;
    let old = before.as_ref().map(told);
    let mut changed = 0;
    output.say(format!("rules of {view}:"));
    for (i, (name, value)) in told(&after).into_iter().enumerate() {
        match old.as_ref().map(|old| &old[i].1) {
            Some(was) if *was != value => {
                changed += 1;
                output.say(format!("  {name}: {was} → {value}"));
            }
            _ => output.say(format!("  {name}: {value}")),
        }
    }
    if before.is_some() && changed == 0 {
        output.say("(they were like this before)");
    }
    Ok(())
}

/// No admin has signed `rules`, and the options `left` do not say what is to become of them.
fn unconfirmed(outcome: &str, rules: &Protection, left: &[&str]) -> CliError {
    let mut lines = vec![format!(
        "{outcome}: no admin has signed the rules that are there now, so those that you do not name \
         are not kept"
    )];
    let now = told(rules).into_iter();
    lines.extend(now.map(|(name, value)| format!("  {name}: {value}")));
    lines.push(format!("  to sign new ones, name also {}", left.join(" ")));
    CliError::Lines(lines)
}

/// Every rule by its name.
fn told(rules: &Protection) -> Vec<(&'static str, String)> {
    let yes = |is: bool| if is { "yes" } else { "no" }.to_owned();
    let checks: Vec<&str> = rules.required_checks.iter().map(|k| k.as_str()).collect();
    let policy = rules.integration.as_ref();
    let ttl = policy.and_then(|p| p.reserve_ttl_ms);
    vec![
        ("approvals", rules.required_approvals.to_string()),
        ("owner-approval", yes(rules.require_owner_approval)),
        (
            "checks",
            match checks.is_empty() {
                true => "none".into(),
                false => checks.join(","),
            },
        ),
        ("finalize-role", rules.finalize_role.to_string()),
        ("signed-ops", yes(rules.require_signed_ops)),
        ("up-to-date", yes(rules.require_up_to_date)),
        ("force-push", yes(rules.allow_force_push)),
        (
            "bound-evidence",
            yes(rules.require_bound_evidence == Some(true)),
        ),
        (
            "evidence-mode",
            policy.map_or("carry-disjoint".into(), |p| p.evidence_mode.clone()),
        ),
        (
            "carry-approvals",
            yes(policy.and_then(|p| p.carry_approvals) != Some(false)),
        ),
        (
            "reserve-ttl-ms",
            ttl.map_or("(default)".into(), |ms| ms.to_string()),
        ),
    ]
}

/// Say what the operation `oid` is.
fn tell(store: &ObjectStore, oid: &str, output: &mut Output) -> Result<(), CliError> {
    let op = store.get(oid)?;
    let body = op.get("body");
    let path = body.and_then(|b| b.str_field("path"));
    let actor = op.get("actor").and_then(|a| a.str_field("id"));
    output.say(format!(
        "  {oid}  {} {}",
        body.map_or("", |b| text(b, "kind")),
        path.unwrap_or("(no file)")
    ));
    output.say(format!(
        "    says it is by {} :: {}",
        actor.unwrap_or("(nobody)"),
        text(&op, "declaredPurpose")
    ));
    Ok(())
}

/// `avcs promote`: without an operation it lists those that could be.
pub fn promote(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was promoted";
    let store = open_to_write(&here()?, nothing, output)?;
    if !Trust::load(&store)?.is_governed() {
        return Err(CliError::told(format!(
            "{nothing}: this repo has no members, so every operation counts"
        )));
    }
    let mut asked: Vec<String> = Vec::new();
    for oid in args.names(1) {
        if !asked.iter().any(|a| a == oid) {
            asked.push(oid.to_owned());
        }
    }
    if asked.is_empty() {
        let found = set_aside(&store, &store.list_oids(Some("operation"))?)?;
        if found.is_empty() {
            output.say("(every operation counts)");
            return Ok(());
        }
        output.say(format!("operations that do not count ({}):", found.len()));
        for oid in &found {
            tell(&store, oid, output)?;
        }
        output.part(
            "look at each with `avcs show <oid>`, then let it count with `avcs promote <oid>…`",
        );
        return Ok(());
    }
    for oid in &asked {
        if store.get(oid)?.str_field("type") != Some("operation") {
            return Err(CliError::told(format!(
                "{nothing}: {oid} is not an operation"
            )));
        }
    }
    let found = set_aside(&store, &asked)?;
    let (new, before): (Vec<String>, Vec<String>) =
        asked.into_iter().partition(|oid| found.contains(oid));
    let below: Vec<&String> = found.iter().filter(|oid| !new.contains(oid)).collect();
    if !below.is_empty() {
        let mut lines = vec![format!(
            "{nothing}: these were built on {} operation(s) that do not count either",
            below.len()
        )];
        lines.extend(below.iter().map(|oid| format!("  {oid}")));
        lines.push(
            "  look at each with `avcs show <oid>`, and name them as well if they are fine".into(),
        );
        return Err(CliError::Lines(lines));
    }
    for oid in &before {
        output.say(format!("{oid} counts already"));
    }
    if new.is_empty() {
        return Ok(());
    }
    let (who, signer) = signer(&store, args)?;
    let mut writer = Writer::new(&store).signed_by(needed(&who, signer)?);
    let made = writer
        .promote(new.clone(), &who, args.needed_value("--reason")?)
        .and_then(|oid| writer.flush().map(|()| oid))
        .map_err(|e| because(nothing, e))?;
    output.say(format!(
        "{made} recorded — {who} answers for {} operation(s) from now on:",
        new.len()
    ));
    for oid in &new {
        tell(&store, oid, output)?;
    }
    Ok(())
}

/// `avcs redact`: without `--seen` it only shows what goes. The person names what was shown, so
/// that nothing goes that they did not see. What an admin signed before is brought to its end first.
pub fn redact(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was evicted";
    let Some(named) = args.name(1) else {
        return Err(CliError::told(
            "usage: avcs redact <blob-oid | op-oid> [--reason \"…\"] [--seen <name>] [--as <actor-id>]",
        ));
    };
    let store = open_to_write(&here()?, nothing, output)?;
    if !Trust::load(&store)?.is_governed() {
        return Err(CliError::told(format!(
            "{nothing}: this repo has no members, so there is no admin and a redaction would not \
             count — `avcs undo --purge` evicts what was not pushed yet"
        )));
    }
    let object = store.get(named)?;
    let blob = match object.str_field("type") {
        Some("operation") => object
            .get("body")
            .and_then(|b| b.str_field("blobOid"))
            .ok_or_else(|| CliError::told(format!("{nothing}: {named} has no content")))?,
        _ => named,
    };
    let Some(what) = finish(&store, blob, output)? else {
        return Ok(());
    };
    let nothing = match output.out.is_empty() {
        true => nothing,
        false => "nothing else was evicted",
    };
    let digest = what.digest();
    let reason = args.needed_value("--reason")?;
    let seen = args.needed_value("--seen")?;
    if seen != Some(digest.as_str()) {
        show(&what, output);
        if seen.is_some() {
            return Err(CliError::told(format!(
                "{nothing}: --seen does not name what is here now — look at it above. To evict it: {}",
                again(blob, reason, &digest)
            )));
        }
        if what.gone > 0 {
            return Err(CliError::told(format!(
                "{} of {} blobs of {blob} are still here, and nothing here that an admin signed \
                 evicts them. The reason stays for everybody to read. To evict them for good: {}",
                what.blobs.len(),
                what.gone + what.blobs.len(),
                again(blob, reason, &digest)
            )));
        }
        output.part("nothing is evicted yet, and it cannot be taken back afterwards. The reason stays for everybody to read, so do not repeat the content in it.");
        output.say(format!("To evict it: {}", again(blob, reason, &digest)));
        return Ok(());
    }
    let Some(reason) = reason else {
        return Err(CliError::told(format!(
            "{nothing}: --reason \"…\" is required"
        )));
    };
    let (who, signer) = signer(&store, args)?;
    let mut writer = Writer::new(&store).signed_by(needed(&who, signer)?);
    let made = writer
        .redact(&what, &who, reason)
        .map_err(|e| cut_short(&store, blob, &what.blobs, e))?;
    output.say(format!("evicted {blob} — signed by {who}"));
    for oid in made {
        output.say(format!("  {oid}"));
    }
    output.part("It is gone from this store only. Others lose it when they get the redaction. If it was a secret, replace it: whoever had it still knows it.");
    output.say("Files in working directories, and what git has, are as they were. Where a file of the view still holds it, `avcs checkout --force` replaces it, and gives up every change that is not committed.");
    Ok(())
}

/// Evict what redactions here name that an admin signed before, and tell about it. Returns what is
/// left of the content `blob` then, if any.
fn finish(
    store: &ObjectStore,
    blob: &str,
    output: &mut Output,
) -> Result<Option<Eviction>, CliError> {
    let nothing = "nothing was evicted";
    let of_it = pieces(store, blob).map_err(|e| because(nothing, e))?;
    let before = count_evicted(store, &of_it).map_err(|e| because(nothing, e))?;
    let done = finish_redactions(store).map_err(|e| cut_short(store, blob, &of_it, e))?;
    let now = count_evicted(store, &of_it).map_err(|e| cut_short(store, blob, &of_it, e))?;
    if now > before {
        output.say(format!(
            "{before} of {} blobs of {blob} were evicted here before, and now {} more are, as an \
             admin had signed that already",
            of_it.len(),
            now - before
        ));
    }
    let others = done.evicted.saturating_sub(now - before);
    if others > 0 {
        output.say(format!(
            "{others} other blob(s) are evicted now, as an admin had signed that already"
        ));
    }
    match Eviction::of(store, blob) {
        Err(WriteError::Evicted(_)) if now > before && now < of_it.len() => {
            let mut lines = vec![format!(
                "{} of {} blobs of {blob} are still here, and nothing here that an admin signed \
                 evicts them:",
                of_it.len() - now,
                of_it.len()
            )];
            for oid in &of_it {
                if count_evicted(store, std::slice::from_ref(oid))? == 0 {
                    lines.push(format!("  {oid}"));
                }
            }
            lines.push("  look at each with `avcs redact <blob-oid>`".into());
            Err(CliError::Lines(lines))
        }
        // What its parts were cannot be told any more, unless it was there until now.
        Err(WriteError::Evicted(_)) if now == before && !done.left.is_empty() => {
            let mut lines = vec![format!(
                "{blob} was evicted here before. {} blob(s) are still here although redactions name \
                 them, as no admin has signed those. They may be parts of it:",
                done.left.len()
            )];
            lines.extend(done.left.iter().map(|oid| format!("  {oid}")));
            lines.push("  look at each with `avcs redact <blob-oid>`".into());
            Err(CliError::Lines(lines))
        }
        Err(e @ WriteError::Evicted(_)) if done.evicted > 0 => {
            if now == before {
                output.say(e.to_string());
            }
            Ok(None)
        }
        what => what.map(Some).map_err(|e| match done.evicted {
            0 => because(nothing, e),
            _ => because("nothing else was evicted", e),
        }),
    }
}

/// `e` came while `blobs`, of the content `blob`, were being evicted.
fn cut_short(store: &ObjectStore, blob: &str, blobs: &[String], e: WriteError) -> CliError {
    let count = blobs.len();
    let gone = count_evicted(store, blobs).map_or("an unknown number".into(), |n| n.to_string());
    CliError::Lines(vec![
        format!("the content was not evicted, or not all of it: {e}"),
        format!("  {gone} of {count} blob(s) are gone. See what is left with `avcs redact {blob}`"),
    ])
}

fn again(blob: &str, reason: Option<&str>, digest: &str) -> String {
    let reason = reason.map_or("\"…\"".into(), word);
    format!("avcs redact {blob} --reason {reason} --seen {digest}")
}

fn show(what: &Eviction, output: &mut Output) {
    output.say(format!("{}  {} byte(s)", what.blob, what.length));
    if what.gone > 0 {
        output.say(format!(
            "  left in {} blobs, all of which go. {} are gone already",
            what.blobs.len(),
            what.gone
        ));
    } else if what.blobs.len() > 1 {
        output.say(format!(
            "  stored in {} blobs, all of which go",
            what.blobs.len()
        ));
    }
    let count: usize = what.operations.values().map(BTreeSet::len).sum();
    output.part(format!("operations that lose their content ({count}):"));
    for (path, oids) in &what.operations {
        output.say(format!("  {path}"));
        for oid in oids {
            output.say(format!("    {oid}"));
        }
    }
    if what.others > 0 {
        output.say(format!("  and {} other object(s) name it", what.others));
    }
    if !what.broken.is_empty() {
        output.part(format!(
            "other contents that share a part with it and cannot be read any more afterwards ({}):",
            what.broken.len()
        ));
        for oid in &what.broken {
            output.say(format!("  {oid}"));
        }
    }
    if !what.staying.is_empty() {
        output.part(
            "other contents of the same files, which stay — see whether they hold the same text:",
        );
        for (path, oids) in &what.staying {
            output.say(format!("  {path}"));
            for oid in oids {
                output.say(format!("    {oid}"));
            }
        }
    }
}
