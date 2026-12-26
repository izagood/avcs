//! Commands for who is a member. A root key signs what they write, and it is read from a file each
//! time: it is not kept with the keys of this device.

use std::fs;
use std::io::Write;
use std::path::Path;

use avcs_core::identity::{PublicKey, generate_keypair, public_key_from_private};
use avcs_objects::RoleName;
use avcs_repo::{Signer, Writer};
use avcs_store::membership::{Membership, memberships};
use avcs_store::{ObjectStore, StoreError};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::keys::Keys;
use crate::open::{open, open_to_write, tell_no_root, tell_redactions};
use crate::plain::word;
use crate::roots::{Root, is_inside, read_key};

/// `avcs member`
pub fn member(args: &Args, output: &mut Output) -> Result<(), CliError> {
    match args.word(1) {
        Some("add") => add(args, output),
        Some("revoke") => revoke(args, output),
        Some("resign") => resign(args, output),
        Some("ls") | None => list(output),
        Some(other) => Err(CliError::told(format!(
            "unknown member subcommand: {other} — use `avcs member add`, `avcs member revoke`, `avcs member resign` or `avcs member ls`"
        ))),
    }
}

/// The root key in the file that `--root-key` names, which `store` has to trust.
fn root_key(store: &ObjectStore, args: &Args) -> Result<(Signer, Root), CliError> {
    let file = args.needed_value("--root-key")?.ok_or_else(|| {
        CliError::told("--root-key <file> is required: only a root key says who is a member")
    })?;
    let path = Path::new(file);
    let private_key = fs::read_to_string(path).map_err(CliError::at(path))?;
    let public = public_key_from_private(&private_key)
        .and_then(|pem| PublicKey::from_pem(&pem))
        .map_err(|e| CliError::told(format!("{file}: {e}")))?;
    let root = Root(public);
    if !store.roots().contains(&public) {
        return Err(CliError::told(format!(
            "this device does not trust the root key {} for this repo — if it is the right one, add \
             its public half with `avcs root add <key-file>`",
            root.fingerprint()
        )));
    }
    let signer = Signer {
        key_id: format!("root:{}", &root.fingerprint()[..16]),
        private_key,
    };
    Ok((signer, root))
}

fn add(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let usage =
        "usage: avcs member add <actor-id> --role <role> --root-key <file> [--public-key <file>]";
    let (Some(id), Some(role)) = (args.name(2), args.needed_value("--role")?) else {
        return Err(CliError::told(usage));
    };
    let role: RoleName = role.into();
    if !RoleName::KNOWN.contains(&role) {
        let known: Vec<_> = RoleName::KNOWN.iter().map(RoleName::as_str).collect();
        return Err(CliError::told(format!(
            "unknown role: {role} — use one of {}",
            known.join(", ")
        )));
    }
    let store = open_to_write(&here()?, "nobody was made a member", output)?;
    let (signer, _) = root_key(&store, args)?;
    let keys = Keys::of(&store)?;
    let key = match args.needed_value("--public-key")? {
        Some(file) => read_key(Path::new(file))?.0,
        // Not the one that the store lists: that may be from a peer.
        None => keys.public(id)?.ok_or_else(|| {
            CliError::told(format!(
                "this device has no key of {id} — have them send what `avcs key show {}` says, \
                 and give that file with --public-key",
                word(id)
            ))
        })?,
    };
    let mut to = Writer::new(&store).signed_by(signer);
    let oid = to.appoint(id, &key, role.clone())?;
    to.flush()?;
    keys.list_member(id, &key)?;
    let (this, others): (Vec<_>, Vec<_>) = held(&memberships(&store)?, |m| m.actor == id)
        .into_iter()
        .partition(|(k, _)| k.0 == key);
    let counts = this.first().map_or(role.as_str(), |(_, role)| role);
    output.say(format!("{oid} recorded — {id} is a {counts} here"));
    output.say(format!("  key {}", Root(key).fingerprint()));
    if counts != role.as_str() {
        output.note(format!(
            "{id} was a {counts} with this key before, and the highest role of a key counts, so they \
             did not become a {role} — for that, turn the key off with `avcs member revoke {}` and \
             appoint them with a new one",
            &Root(key).fingerprint()[..16]
        ));
    }
    for (key, role) in others {
        output.note(format!(
            "{id} also has the key {} with the role {role}, which goes on counting — turn it off with \
             `avcs member revoke {}` if it should not",
            key.fingerprint(),
            &key.fingerprint()[..16]
        ));
    }
    tell_redactions(&store, output)
}

/// The keys that count among those that `which` picks, with the highest role of each.
fn held(all: &[Membership], which: impl Fn(&Membership) -> bool) -> Vec<(Root, String)> {
    let revoked = |key| {
        let mut gone = all.iter().filter(|m| m.revokes && m.root.is_some());
        gone.any(|m| m.key == Some(key))
    };
    let mut found: Vec<(Root, String)> = Vec::new();
    for m in all {
        let Some(key) = m.key.filter(|_| m.root.is_some() && !m.revokes && which(m)) else {
            continue;
        };
        if revoked(key) {
            continue;
        }
        let weight = |role: &str| avcs_store::membership::role_weight(&role.into());
        match found.iter_mut().find(|(k, _)| k.0 == key) {
            Some((_, role)) if weight(role) < weight(&m.role) => role.clone_from(&m.role),
            Some(_) => {}
            None => found.push((Root(key), m.role.clone())),
        }
    }
    found.sort_by_key(|(key, _)| key.fingerprint());
    found
}

fn revoke(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let who = args.name(2).ok_or_else(|| {
        CliError::told("usage: avcs member revoke <actor-id | key fingerprint> --root-key <file>")
    })?;
    let store = open_to_write(&here()?, "nothing was revoked", output)?;
    let (signer, _) = root_key(&store, args)?;
    let all = memberships(&store)?;
    let mut keys = held(&all, |m| m.actor == who);
    if keys.is_empty() && who.len() >= 8 {
        let start = who.to_ascii_lowercase();
        keys = held(&all, |_| true);
        keys.retain(|(key, _)| key.fingerprint().starts_with(&start));
        if keys.len() > 1 {
            return Err(CliError::told(format!(
                "{who} fits several keys — give more of the fingerprint"
            )));
        }
    }
    if keys.is_empty() {
        return Err(CliError::told(format!(
            "nothing was revoked: no key that counts here is {who}'s or has this fingerprint — see `avcs member ls`"
        )));
    }
    let mut to = Writer::new(&store).signed_by(signer);
    let mut made = Vec::new();
    for (key, _) in &keys {
        made.extend(to.revoke(&key.0)?);
    }
    to.flush()?;
    for oid in made {
        output.say(format!("{oid} recorded"));
    }
    for (key, role) in &keys {
        output.say(format!(
            "  the key {} ({role}) counts no more, whoever uses it",
            key.fingerprint()
        ));
    }
    output.say("  this is for good: to come back, they need a new key");
    output.say(
        "  it holds where it arrives: others go on taking the key until they have this record",
    );
    tell_redactions(&store, output)
}

fn resign(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let named = args.names(2);
    let store = open_to_write(&here()?, "nothing was signed", output)?;
    let (signer, root) = root_key(&store, args)?;
    let all = memberships(&store)?;
    if let Some(unknown) = named.iter().find(|n| !all.iter().any(|m| m.oid == **n)) {
        return Err(CliError::told(format!("no membership {unknown} here")));
    }
    let foreign = |m: &&Membership| m.root != Some(root.0);
    // A root key may be given up because somebody else has it, and then they can have appointed
    // whom they like. What it revoked only takes something away.
    let picked: Vec<&Membership> = match named.is_empty() {
        true => {
            let revoked = all.iter().filter(|m| m.revokes && m.root.is_some());
            revoked.filter(foreign).collect()
        }
        false => {
            let of_named = all.iter().filter(|m| named.contains(&m.oid.as_str()));
            of_named.filter(foreign).collect()
        }
    };
    let mut to = Writer::new(&store).signed_by(signer);
    for m in &picked {
        to.endorse(&m.oid)?;
    }
    to.flush()?;
    let after = memberships(&store)?;
    let mut left = 0;
    for m in &picked {
        let done = after.iter().any(|a| a.oid == m.oid && !foreign(&a));
        output.say(format!(
            "{} {}",
            if done { "signed" } else { "✗ kept  " },
            what(m)
        ));
        left += usize::from(!done);
    }
    if picked.is_empty() {
        output.say("nothing to sign again");
    }
    if left > 0 {
        return Err(CliError::told(format!(
            "{left} of them stay as they were: they are signed by a root key that was added later \
             than this one, and that one is preferred"
        )));
    }
    let waiting = |revokes: bool| -> Vec<&Membership> {
        let rest = after.iter().filter(foreign);
        rest.filter(|m| m.revokes == revokes && !named.contains(&m.oid.as_str()))
            .collect()
    };
    let mut tell = |found: Vec<&Membership>, about: &str| {
        if !found.is_empty() {
            output.part(about);
            found
                .iter()
                .for_each(|m| output.say(format!("  {}", what(m))));
        }
    };
    tell(
        waiting(true),
        "revocations that no trusted root key signed — if they are right, name them: `avcs member resign <oid> --root-key <file>`",
    );
    tell(
        waiting(false),
        "not signed by this root key — check each of them, and make those who should stay members again with `avcs member add`",
    );
    tell_redactions(&store, output)
}

/// What `m` says, in one line. Nobody may have confirmed it, so what is free text is in quotes.
fn what(m: &Membership) -> String {
    let key = m
        .key
        .map_or("no usable key".into(), |k| Root(k).fingerprint());
    let verb = if m.revokes { "revokes" } else { "appoints" };
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    let role = match RoleName::KNOWN.iter().any(|r| r.as_str() == m.role) {
        true => m.role.clone(),
        false => quoted(&m.role),
    };
    format!("{}  {verb} {} ({role})  key {key}", m.oid, quoted(&m.actor))
}

fn list(output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let all = memberships(&store)?;
    let mut actors: Vec<&str> = all
        .iter()
        .filter(|m| m.root.is_some())
        .map(|m| m.actor.as_str())
        .collect();
    actors.sort_unstable();
    actors.dedup();
    let members: Vec<_> = actors
        .into_iter()
        .map(|id| (id, held(&all, |m| m.actor == id)))
        .filter(|(_, keys)| !keys.is_empty())
        .collect();
    output.say(format!("members ({}):", members.len()));
    for (id, keys) in members {
        for (key, role) in keys {
            output.say(format!("  {id}  {role}  key {}", key.fingerprint()));
        }
    }
    let mut revoked: Vec<_> = all
        .iter()
        .filter(|m| m.revokes && m.root.is_some())
        .filter_map(|m| Some((m.actor.as_str(), Root(m.key?).fingerprint())))
        .collect();
    revoked.sort();
    revoked.dedup();
    if !revoked.is_empty() {
        output.say(format!("revoked keys ({}):", revoked.len()));
        for (id, key) in revoked {
            output.say(format!("  {id}  key {key}"));
        }
    }
    let without = all.iter().filter(|m| m.root.is_none()).count();
    if store.has_roots() && without > 0 {
        output.note(format!(
            "{without} membership(s) without effect, as no trusted root key signed them — see `avcs fsck`"
        ));
        output.failed |= all.iter().any(|m| m.root.is_none() && m.revokes);
    }
    tell_no_root(&store, output)
}

/// `avcs root new`: make a root key, in a file outside of the repo.
pub fn new_root(store: &ObjectStore, file: &Path, output: &mut Output) -> Result<(), CliError> {
    let dir = match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    // Next to the files of the repo it would be recorded with them sooner or later.
    let repo = store.root().parent().unwrap_or(store.root());
    if is_inside(dir, store.root())? || is_inside(dir, repo)? {
        return Err(CliError::told(
            "keep the root key out of the repo: whoever has it decides who is a member",
        ));
    }
    let mut public_file = file.as_os_str().to_owned();
    public_file.push(".pub");
    let public_file = Path::new(&public_file);
    let pair = generate_keypair().map_err(StoreError::from)?;
    let root = PublicKey::from_pem(&pair.public_key).map_err(StoreError::from)?;
    create(public_file, &pair.public_key, 0o644)?;
    if let Err(e) = create(file, &pair.private_key, 0o600) {
        let _ = fs::remove_file(public_file);
        return Err(e);
    }
    output.say(format!("made the root key {}", Root(root).fingerprint()));
    output.say(format!("  private  {}", file.display()));
    output.say(format!("  public   {}", public_file.display()));
    output.say("  keep the private one safe and have a copy: without it nobody can be appointed or revoked");
    output.say(format!(
        "  next: avcs root add {}",
        word(&public_file.display().to_string())
    ));
    Ok(())
}

/// Write `text` to a file that is not there yet.
fn create(path: &Path, text: &str, mode: u32) -> Result<(), CliError> {
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = open.open(path).map_err(CliError::at(path))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(CliError::at(path))
}
