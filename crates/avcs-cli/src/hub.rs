//! Commands that exchange objects with a hub, or with another repository here.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use avcs_hub::{
    Address, Hub, PullOptions, Pulled, PushOptions, Pushed, Signer, Withheld, token_from_env,
    token_origin_from_env,
};
use avcs_repo::{Writer, iso};
use avcs_store::redaction::Redactions;
use avcs_store::{Listed, ObjectStore, is_repo};
use serde_json::{Map, Value as Json, json};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::keys::Keys;
use crate::open::{LEFT_BEHIND, open, open_to_write, settle_and_tell, tell_no_root};
use crate::views::ready_in;
use crate::watch::watch;
use crate::worktree::{tell_checkout, write_view};

/// The hubs by name. The reference uses the same file, and the next one.
const REMOTES: &str = "remotes.json";
/// When this repo last synced with each of them.
const LAST_SYNC: &str = "last-sync.json";
const NOT_PUSHED: &str = "nothing was pushed";

fn is_url(text: &str) -> bool {
    text.starts_with("https://") || text.starts_with("http://")
}

fn without_slash(url: &str) -> &str {
    url.strip_suffix('/').unwrap_or(url)
}

/// What `file` keeps by name. One that cannot be read counts as empty, like in the reference.
fn kept(store: &ObjectStore, file: &str) -> Result<Map<String, Json>, CliError> {
    let raw = store.read_aux(file)?;
    let kept = raw.and_then(|raw| serde_json::from_slice(&raw).ok());
    Ok(kept.unwrap_or_default())
}

fn keep(store: &ObjectStore, file: &str, all: Map<String, Json>) -> Result<(), CliError> {
    let text = format!("{:#}\n", Json::Object(all));
    Ok(store.write_aux(file, text.as_bytes())?)
}

/// The address that `name` stands for, which may be one itself.
pub fn url_of(store: &ObjectStore, name: &str) -> Result<String, CliError> {
    if is_url(name) {
        return Ok(without_slash(name).to_owned());
    }
    known_url(store, name)?.ok_or_else(|| {
        CliError::told(format!(
            "unknown remote: {name} (run `avcs remote add {name} <url>`)"
        ))
    })
}

/// Like [`url_of`], but `None` if there is no such remote.
pub fn known_url(store: &ObjectStore, name: &str) -> Result<Option<String>, CliError> {
    if is_url(name) {
        return Ok(Some(without_slash(name).to_owned()));
    }
    let remotes = kept(store, REMOTES)?;
    let url = remotes.get(name).and_then(|r| r["url"].as_str());
    Ok(url.map(str::to_owned))
}

fn add_remote(store: &ObjectStore, name: &str, url: &str, more: Json) -> Result<(), CliError> {
    if !is_url(url) {
        return Err(CliError::told(format!("remote url must be http(s): {url}")));
    }
    let mut remote = Map::from_iter([("url".to_owned(), without_slash(url).into())]);
    if let Json::Object(more) = more {
        remote.extend(more);
    }
    let mut remotes = kept(store, REMOTES)?;
    remotes.insert(name.to_owned(), remote.into());
    keep(store, REMOTES, remotes)
}

/// A hub, with the key and the token that this device has for it. Also returns who signs. A key that
/// avcs made by itself may not be known there, so what only reads has the token if there is one
/// for this hub.
pub fn connect(
    store: &ObjectStore,
    url: &str,
    named: Option<&str>,
    output: &mut Output,
) -> Result<(Hub, Option<String>), CliError> {
    let address = Address::parse(url)?;
    let token_origin = token_origin_from_env()?;
    let keys = Keys::of(store)?;
    let signer = match keys.worker(named)? {
        Some(id) => keys.signer(&id)?,
        None => None,
    };
    let id = signer.as_ref().map(|s| s.key_id.clone());
    let signer = signer.map(|s| Signer::new(s.key_id, s.private_key));
    let mut hub = Hub::new(address, signer.transpose()?)
        .with_token_for(token_from_env().as_deref(), token_origin.as_ref());
    match hub.withheld_token() {
        Some(Withheld::ForAnother(other)) => output.note(format!(
            "the token in AVCS_HUB_TOKEN is not sent, as it is for {other} and this is {}",
            hub.address().origin()
        )),
        // Not which server this is: whoever set that would send the token there the next time.
        Some(Withheld::WithoutOrigin) => output.note(
            "the token in AVCS_HUB_TOKEN is not sent — set AVCS_HUB_TOKEN_ORIGIN to the address of the server that issued it, such as https://host",
        ),
        None => {}
    }
    if let Some(id) = &id
        && keys.is_automatic(id)?
    {
        hub = hub.preferring_token();
    }
    Ok((hub, id))
}

/// Get what the store lacks, and what is damaged in it.
pub fn pull_from(store: &ObjectStore, hub: &Hub, output: &mut Output) -> Result<Pulled, CliError> {
    pull_with(store, hub, Vec::new(), output)
}

/// [`pull_from`], also asking for the objects `more`.
pub fn pull_with(
    store: &ObjectStore,
    hub: &Hub,
    more: Vec<String>,
    output: &mut Output,
) -> Result<Pulled, CliError> {
    let _ = store.remove_leftovers(LEFT_BEHIND)?;
    let comparison = store.compare_copies()?;
    let report = store.fsck(true)?;
    let mut again: Vec<String> = report.corrupt.into_iter().map(|c| c.oid).collect();
    again.extend(report.lost.first);
    again.extend(report.refused.first.into_iter().map(|c| c.oid));
    again.extend(comparison.lost.first);
    let was_damaged = !again.is_empty();
    again.extend(more);
    let options = PullOptions {
        again,
        ..PullOptions::default()
    };
    let done = hub.pull(store, &options)?;
    if was_damaged || done.pulled + done.replaced > 0 {
        settle_and_tell(store, "what the hub has was pulled nevertheless", output)?;
    }
    for (what, why) in [
        (
            &done.withheld,
            "blob(s) were evicted on the hub, so their content did not come",
        ),
        (
            &done.unusable,
            "object(s) from the hub are not what their name says, or cannot be read by this version, and were not stored",
        ),
        (
            &done.needs_newer,
            "record(s) from the hub were not stored: it takes a newer avcs to check them — update avcs, then pull again",
        ),
        (
            &done.unchecked,
            "record(s) from the hub were not stored: what it takes to check them is not here — they are asked for again the next time",
        ),
        (
            &done.missing,
            "object(s) that the hub names did not come — they are asked for again the next time",
        ),
        (
            &done.unreadable,
            "object(s) here cannot be read and were not replaced — run `avcs fsck`",
        ),
    ] {
        tell(what, why, output);
    }
    tell_applied(&done.redactions, output);
    tell_no_root(store, output)?;
    Ok(done)
}

fn tell<T>(what: &Listed<T>, why: &str, output: &mut Output) {
    if !what.is_empty() {
        output.note(format!("{} {why}", what.count));
    }
}

/// Tell about redactions that had no effect though they may be meant to have one.
fn tell_applied(done: &Redactions, output: &mut Output) {
    if !done.refused.is_empty() {
        output.note(format!(
            "{} redaction(s) are not signed by an admin that this device knows, so they were not applied",
            done.refused.len()
        ));
    }
    let bad = done.damaged.count + done.invalid.count;
    if bad > 0 {
        output.note(format!(
            "{bad} redaction(s) are damaged or do not say what to evict, so that content may still be here — run `avcs fsck`"
        ));
        output.failed = true;
    }
}

pub fn push_to(store: &ObjectStore, hub: &Hub, output: &mut Output) -> Result<Pushed, CliError> {
    let done = hub.push(store, &PushOptions::default())?;
    if let Some(first) = done.refused.first.first() {
        output.note(format!(
            "the hub refused {} object(s), the first of them {}: {}",
            done.refused.count, first.oid, first.reason
        ));
    }
    if done.unclear > 0 {
        output.note(format!(
            "{} blob(s) were not sent: an operation here cannot be read, and they may belong to a private one — run `avcs fsck`",
            done.unclear
        ));
        output.failed = true;
    }
    if !done.damaged.is_empty() {
        tell(
            &done.damaged,
            "object(s) here cannot be read and were not sent — run `avcs fsck`",
            output,
        );
        output.failed = true;
    }
    tell(
        &done.unapplied,
        "redaction(s) have no effect on the hub — an admin has to redact the same content again",
        output,
    );
    if let Some(why) = &done.landed {
        output.note(format!(
            "the hub did not take which workspaces have landed, so it does not show their files yet — push again: {why}"
        ));
        output.failed = true;
    }
    Ok(done)
}

fn refused(done: &Pushed) -> String {
    match done.refused.count {
        0 => String::new(),
        n => format!(", rejected {n} (gated)"),
    }
}

/// `avcs pull`
pub fn pull(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let store = open(&dir)?;
    let from = args.word(1).filter(|w| !w.is_empty());
    let from = from.ok_or_else(|| CliError::told("usage: avcs pull <hub-url | other-repo-dir>"))?;
    // One that is written in another way is no directory either, and is refused as an address.
    if from.contains("://") {
        let (hub, _) = connect(&store, from, args.value("--as"), output)?;
        let done = pull_from(&store, &hub, output)?;
        output.say(format!("pulled {} object(s) from hub {from}", done.pulled));
        return Ok(());
    }
    let store = open_to_write(&dir, "nothing was pulled", output)?;
    let done = avcs_hub::pull_from_store(&store, &ObjectStore::new(dir.join(from)))?;
    if done.unclear > 0 {
        output.note(format!(
            "{} blob(s) were not taken: an operation in {from} cannot be read, and they may belong to a private one",
            done.unclear
        ));
        output.failed = true;
    }
    if !done.damaged.is_empty() {
        output.note(format!(
            "{} object(s) in {from} cannot be read and were not taken",
            done.damaged.count
        ));
        output.failed = true;
    }
    if !done.needs_newer.is_empty() {
        output.note(format!(
            "{} record(s) in {from} were not taken: it takes a newer avcs to check them — update avcs, then pull again",
            done.needs_newer.count
        ));
        output.failed = true;
    }
    if !done.unchecked.is_empty() {
        output.note(format!(
            "{} record(s) in {from} were not taken: what it takes to check them is not here",
            done.unchecked.count
        ));
        output.failed = true;
    }
    if !done.unreadable.is_empty() {
        output.note(format!(
            "{} object(s) here cannot be read and were not replaced — run `avcs fsck`",
            done.unreadable.count
        ));
        output.failed = true;
    }
    tell_applied(&done.redactions, output);
    tell_no_root(&store, output)?;
    let replaced = match done.replaced {
        0 => String::new(),
        n => format!(", replaced {n} with a better copy"),
    };
    output.say(format!("pulled {} object(s){replaced}", done.copied));
    Ok(())
}

/// `avcs push`
pub fn push(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    open(&dir)?;
    let url = args.word(1).filter(|w| is_url(w));
    let url = url.ok_or_else(|| CliError::told("usage: avcs push <hub-url> [--as <actorId>]"))?;
    let store = open_to_write(&dir, NOT_PUSHED, output)?;
    let (hub, _) = connect(&store, url, args.value("--as"), output)?;
    let done = push_to(&store, &hub, output)?;
    output.say(format!(
        "pushed {} object(s) to {url}{}",
        done.pushed,
        refused(&done)
    ));
    Ok(())
}

/// Pull from the hub `remote`, then push to it. Returns how many objects came, and what was sent.
pub fn sync_with(
    store: &ObjectStore,
    remote: &str,
    hub: &Hub,
    output: &mut Output,
) -> Result<(usize, Pushed), CliError> {
    let pulled = pull_from(store, hub, output)?.pulled;
    let done = push_to(store, hub, output)?;
    let mut last = kept(store, LAST_SYNC)?;
    last.insert(remote.to_owned(), iso(SystemTime::now()).into());
    keep(store, LAST_SYNC, last)?;
    Ok((pulled, done))
}

/// `avcs sync`
pub fn sync(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let remote = args.name(1).unwrap_or("origin");
    if args.has("--watch") {
        return watch(&store, remote, args.value("--as"), output);
    }
    let url = url_of(&store, remote)?;
    let (hub, _) = connect(&store, &url, args.value("--as"), output)?;
    let (pulled, done) = sync_with(&store, remote, &hub, output)?;
    output.say(format!(
        "synced with {remote}: pulled {pulled}, pushed {}{}",
        done.pushed,
        refused(&done)
    ));
    Ok(())
}

/// `avcs clone`
pub fn clone(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let url = args.word(1).filter(|w| is_url(w)).ok_or_else(|| {
        CliError::Lines(vec![
            "usage: avcs clone <hub-url> [dir] [--at <checkpoint>] [--as <actor-id>] [--key <repo-dir|key-file>]".into(),
            "  (no --key needed when this machine holds a signing key — see `avcs key ls`)".into(),
        ])
    })?;
    let dir = args
        .name(2)
        .map_or_else(here, |dir| Ok(PathBuf::from(dir)))?;
    let store = match is_repo(&dir) {
        true => open(&dir)?,
        false => ObjectStore::new(&dir),
    };
    store.init()?;
    let mut to = Writer::new(&store);
    to.defaults()?;
    to.flush()?;

    let key = args.value("--key").map(str::to_owned);
    let key = key.or_else(|| std::env::var("AVCS_KEY").ok().filter(|k| !k.is_empty()));
    let named = args.value("--as");
    let mut signer = named.map(str::to_owned);
    if let Some(key) = &key {
        let (id, _) = Keys::of(&store)?.take(key, named, false, false, output)?;
        signer = Some(id);
    }
    let (hub, signs) = connect(&store, url, signer.as_deref(), output)?;
    let done = pull_from(&store, &hub, output)?;
    add_remote(&store, "origin", url, json!({}))?;
    let files = write_files(&store, &dir, args.value("--at"), output)?;
    let signing = match &signs {
        Some(id) if !hub.reads_with_token() => format!("  [signing as {id}]"),
        _ => String::new(),
    };
    output.say(format!(
        "cloned {} object(s) from {url} into {}, wrote {files} file(s)  [remote origin recorded]{signing}",
        done.pulled,
        dir.display()
    ));
    if let (Some(id), None) = (&signer, &signs) {
        output.note(format!(
            "no private key held for {id} — the clone was sent UNSIGNED (see `avcs key ls`)"
        ));
    }
    Ok(())
}

/// Write the files of a new clone, and return how many there are. Without a root key nobody can
/// tell what counts, so then there are none yet.
fn write_files(
    store: &ObjectStore,
    dir: &Path,
    at: Option<&str>,
    output: &mut Output,
) -> Result<usize, CliError> {
    if !store.has_roots() && !store.list_oids(Some("membership"))?.is_empty() {
        output.note("no files were written yet — add the root key, then run `avcs checkout` there");
        output.failed = true;
        return Ok(0);
    }
    let store = ready_in(dir, output)?;
    let (written, what) = write_view(&store, dir, None, at, false, output)?;
    tell_checkout(&written, &what, output);
    Ok(written.files.len())
}

/// `avcs remote`
pub fn remote(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    match args.word(1) {
        Some("add") => {
            let (Some(name), Some(url)) = (args.name(2), args.name(3)) else {
                return Err(CliError::told(
                    "usage: avcs remote add <name> <url> [--auto-sync] [--freshness-ms N]",
                ));
            };
            let mut more = Map::new();
            if args.has("--auto-sync") {
                more.insert("autoSync".into(), true.into());
            }
            if let Some(ms) = args.value("--freshness-ms") {
                more.insert("freshnessMs".into(), number(ms));
            }
            add_remote(&store, name, url, more.into())?;
            output.say(format!("remote {name} → {url}"));
        }
        Some("rm") => {
            let name = args.name(2);
            let name = name.ok_or_else(|| CliError::told("usage: avcs remote rm <name>"))?;
            let mut remotes = kept(&store, REMOTES)?;
            if remotes.remove(name).is_some() {
                keep(&store, REMOTES, remotes)?;
                output.say(format!("removed remote {name}"));
            } else {
                output.say(format!("no such remote: {name}"));
            }
        }
        Some("ls") | None => {
            let remotes = kept(&store, REMOTES)?;
            if remotes.is_empty() {
                output.say("(no remotes — add one with `avcs remote add origin <url>`)");
            }
            for (name, remote) in &remotes {
                let auto = match remote["autoSync"].as_bool() {
                    Some(true) => "  [auto-sync]",
                    _ => "",
                };
                let fresh = remote.get("freshnessMs");
                let fresh = fresh.map_or(String::new(), |ms| format!("  [freshness {ms}ms]"));
                let url = remote["url"].as_str().unwrap_or_default();
                output.row(&[name, &format!("{url}{auto}{fresh}")]);
            }
        }
        Some(_) => return Err(CliError::told("usage: avcs remote <add|rm|ls> ...")),
    }
    Ok(())
}

/// A number of the command line; `null` if it is none, as the reference writes it.
fn number(text: &str) -> Json {
    let whole = text.parse::<i64>().map(Json::from);
    whole.unwrap_or_else(|_| text.parse::<f64>().map_or(Json::Null, Json::from))
}
