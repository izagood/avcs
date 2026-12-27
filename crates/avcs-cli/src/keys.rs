//! The private keys that this device can sign with, and the public ones that a store lists.
//!
//! What a store lists as trusted in `keys/` is for the reference to read. It gives nobody a role
//! here: that takes a membership which a root key signed.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use avcs_core::identity::{PublicKey, generate_keypair, public_key_from_private};
use avcs_objects::{Actor, ActorKind};
use avcs_repo::Signer;
use avcs_store::keystore::{KeyFile, Keystore, config_home};
use avcs_store::{ObjectStore, StoreError, resolve_store_dir};
use serde_json::{Value as Json, json};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::open::open;
use crate::setup::{config_of, configured_actor};

/// The keys that can be used in one store. Those of this device sign. One in the store itself may
/// have come with the store, so it does not.
pub struct Keys<'s> {
    store: &'s ObjectStore,
    own: Keystore,
    machine: Keystore,
}

/// Somebody of whom only the id is known. It says what kind of actor they are.
pub fn actor(id: &str) -> Actor {
    let kind = match id.split_once(':') {
        Some(("human", _)) => ActorKind::Human,
        Some(("ci", _)) => ActorKind::CiBot,
        _ => ActorKind::AiAgent,
    };
    Actor::new(kind, id)
}

fn kind_of(id: &str) -> String {
    actor(id).kind.as_str().to_owned()
}

/// The key that `keys` holds for `id`. An id that cannot name a file has none.
fn held(keys: &Keystore, id: &str) -> Result<Option<KeyFile>, CliError> {
    match keys.load(id) {
        Err(StoreError::Invalid(_)) => Ok(None),
        key => Ok(key?),
    }
}

impl<'s> Keys<'s> {
    /// Those for `store`.
    pub fn of(store: &'s ObjectStore) -> Result<Self, CliError> {
        Ok(Self {
            store,
            own: Keystore::of_store(store.root()),
            machine: Keystore::new(config_home()?),
        })
    }

    /// Every actor that there is a key for, and whether the store itself has one.
    fn all(&self) -> Result<BTreeMap<String, bool>, CliError> {
        let machine = self.machine.list()?.into_iter().map(|id| (id, false));
        let own = self.own.list()?.into_iter().map(|id| (id, true));
        Ok(machine.chain(own).collect())
    }

    /// Who works here: `named`, or `$AVCS_ACTOR`, or who the settings say, or whose the only key
    /// of this device is.
    pub fn who(&self, named: Option<&str>) -> Result<Option<String>, CliError> {
        let set = |id: &String| !id.is_empty();
        let known = named.map(str::to_owned);
        let known = known.or_else(|| std::env::var("AVCS_ACTOR").ok());
        if let Some(id) = known.filter(set) {
            return Ok(Some(id));
        }
        if let Some(id) = configured_actor(self.store)?.filter(set) {
            return Ok(Some(id));
        }
        let mut all = self.machine.list()?.into_iter();
        Ok(all.next().filter(|_| all.next().is_none()))
    }

    /// Who wrote what is committed: like [`who`](Self::who), with the name and the address that are
    /// set for them. If nobody is named and only the store has keys, it is an error: they do not
    /// sign, and what is written would silently be nobody's.
    pub fn author(&self, named: Option<&str>) -> Result<Actor, CliError> {
        let Some(id) = self.who(named)? else {
            if self.machine.list()?.is_empty() {
                for id in self.own.list()? {
                    if let Some(file) = self.in_store(&id)? {
                        return Err(self.whose(&id, &file, None));
                    }
                }
            }
            return Ok(actor("human:cli"));
        };
        let config = config_of(self.store)?;
        let set = |variable: &str, key: &str| {
            let known = std::env::var(variable).ok();
            let known = known.or_else(|| config.get(key)?.as_str().map(str::to_owned));
            known.filter(|value| !value.is_empty())
        };
        Ok(Actor {
            name: set("AVCS_AUTHOR_NAME", "authorName"),
            email: set("AVCS_AUTHOR_EMAIL", "authorEmail"),
            ..actor(&id)
        })
    }

    /// What to sign as `id` with: the key that this device holds for them. It is an error if the store
    /// has a file for a key of `id` that is not the same one: a person has to say first which key is
    /// theirs. Only `key import` moves a key to this device.
    pub fn signer(&self, id: &str) -> Result<Option<Signer>, CliError> {
        let key = held(&self.machine, id)?;
        if let Some(file) = self.in_store(id)? {
            let own = held(&self.own, id).ok().flatten();
            let own = own.map(|own| own.private_key);
            if own.is_none() || own.as_ref() != key.as_ref().map(|key| &key.private_key) {
                return Err(self.whose(id, &file, key.as_ref()));
            }
        }
        Ok(key.map(|key| Signer {
            key_id: id.to_owned(),
            private_key: key.private_key,
        }))
    }

    /// The public half of the key that this device holds for `id`, to tell others whose it is. It is
    /// an error if the store has a file for a key of `id`, whatever is in it: a person has to say
    /// first which key is theirs.
    pub fn public(&self, id: &str) -> Result<Option<PublicKey>, CliError> {
        let key = held(&self.machine, id)?;
        if let Some(file) = self.in_store(id)? {
            return Err(self.whose(id, &file, key.as_ref()));
        }
        let public = key.map(|key| {
            public_key_from_private(&key.private_key).and_then(|pem| PublicKey::from_pem(&pem))
        });
        Ok(public.transpose().map_err(StoreError::from)?)
    }

    /// The file in the store for a key of `id`, if there is one. The keys of this device are not
    /// taken for some of the store, even if they are in the same directory.
    fn in_store(&self, id: &str) -> Result<Option<PathBuf>, CliError> {
        let Ok(file) = self.own.path(id) else {
            return Ok(None);
        };
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            found => found.map_err(CliError::at(&file))?,
        };
        let real = |keys: &Keystore| fs::canonicalize(keys.dir()).ok();
        let is_shared = real(&self.own).is_some_and(|dir| real(&self.machine) == Some(dir));
        Ok((!is_shared).then_some(file))
    }

    /// What to do about `file`, a key of `id` in the store, when this device holds `key` for them.
    fn whose(&self, id: &str, file: &Path, key: Option<&KeyFile>) -> CliError {
        let shown = file.display();
        let machine = self.machine.path(id).unwrap_or_else(|_| self.machine.dir());
        let machine = machine.display();
        let own = held(&self.own, id).ok().flatten();
        let next = match (key, own) {
            (_, None) => "it cannot be read as a key: delete it".to_owned(),
            (None, _) => format!(
                "if you made this key, move it to this device with `avcs key import '{shown}'` and \
                 delete the file; if not, only delete the file"
            ),
            (Some(key), Some(own)) if key.private_key == own.private_key => format!(
                "this device holds the same key, in {machine}: if you made it, delete the file in \
                 the repo; if not, delete both"
            ),
            _ => format!(
                "this device holds another one, in {machine}: if that is yours, delete the file in \
                 the repo; if the one in the repo is, `avcs key import '{shown}' --force` puts it in \
                 the place of the other, and then delete the file"
            ),
        };
        CliError::Lines(vec![
            format!(
                "this repo has a key of {id} in {shown}. A key can come with a repo, so it does not \
                 say whose it is, and nothing was done"
            ),
            format!("  {next}"),
        ])
    }

    /// List `key` in the store as that of `id`, whatever is listed so far.
    pub fn list_member(&self, id: &str, key: &PublicKey) -> Result<(), CliError> {
        self.write_public(id, &kind_of(id), &key.to_pem())
    }

    fn write_public(&self, id: &str, kind: &str, public: &str) -> Result<(), CliError> {
        let record = json!({ "keyId": id, "publicKey": public, "actorId": id, "actorKind": kind });
        let file = format!("keys/{id}.json");
        self.store.write_aux(&file, record.to_string().as_bytes())?;
        Ok(())
    }

    /// List the public half of `private_key` in the store as that of `id`. If the store has another
    /// one, that stays unless `replace`.
    fn list_public(
        &self,
        id: &str,
        kind: &str,
        private_key: &str,
        replace: bool,
        output: &mut Output,
    ) -> Result<(), CliError> {
        let public = public_key_from_private(private_key).map_err(StoreError::from)?;
        let file = format!("keys/{id}.json");
        let listed = self.store.read_aux(&file)?;
        let listed: Option<Json> = listed.and_then(|raw| serde_json::from_slice(&raw).ok());
        if let Some(listed) = listed.filter(|_| !replace) {
            if listed["publicKey"].as_str().map(str::trim) != Some(public.trim()) {
                output.note(format!(
                    "{id}: this repo already trusts a DIFFERENT public key for this actor — left as is; \
                     the local private key will not verify here"
                ));
            }
            return Ok(());
        }
        self.write_public(id, kind, &public)
    }
}

/// `avcs key`
pub fn key(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let keys = Keys::of(&store)?;
    match args.word(1).filter(|w| !w.is_empty()) {
        Some("provision") => provision(&keys, args, output),
        Some("import") => import(&keys, args, output),
        Some("show") => show(&keys, args, output),
        Some("ls") | None => list(&keys, output),
        Some(other) => Err(CliError::told(format!(
            "unknown key subcommand: {other} — use `avcs key provision <actor-id>`, `avcs key import <src>` or `avcs key ls`"
        ))),
    }
}

/// Print the public key alone, so that it can be sent to whoever makes members.
fn show(keys: &Keys, args: &Args, output: &mut Output) -> Result<(), CliError> {
    let id = args
        .name(2)
        .ok_or_else(|| CliError::told("usage: avcs key show <actor-id>"))?;
    let key = keys
        .public(id)?
        .ok_or_else(|| CliError::told(format!("no local signing key for {id}")))?;
    output.lines(key.to_pem().trim_end());
    Ok(())
}

fn provision(keys: &Keys, args: &Args, output: &mut Output) -> Result<(), CliError> {
    let id = args.name(2).ok_or_else(|| {
        CliError::told("usage: avcs key provision <actor-id> [--kind human|ai_agent|ci_bot]")
    })?;
    let kind = args
        .value("--kind")
        .map_or_else(|| kind_of(id), str::to_owned);
    if !ActorKind::KNOWN.iter().any(|k| k.as_str() == kind) {
        return Err(CliError::told(format!(
            "unknown kind of actor: {kind} — use human, ai_agent or ci_bot"
        )));
    }
    let path = keys.machine.path(id)?;
    if let Some(held) = keys.signer(id)? {
        keys.list_public(id, &kind, &held.private_key, false, output)?;
        output.say(format!(
            "{id} already has a local signing key (unchanged); this repo now trusts it"
        ));
        return Ok(());
    }
    let private_key = generate_keypair().map_err(StoreError::from)?.private_key;
    // The key first: without the public half in the store this can be run again.
    let made = keys.machine.save_new(&KeyFile {
        actor_id: id.to_owned(),
        private_key: private_key.clone(),
        actor_kind: Some(kind.clone()),
    })?;
    if made.is_none() {
        return Err(CliError::told(format!(
            "no key was made: {} is there, but holds no key that can be read — repair it, or move it away",
            path.display()
        )));
    }
    keys.list_public(id, &kind, &private_key, true, output)?;
    output.say(format!(
        "provisioned signing key for {id} in the machine keystore ({})",
        path.display()
    ));
    output.say(format!("  every repo on this machine can now sign as {id}"));
    Ok(())
}

fn import(keys: &Keys, args: &Args, output: &mut Output) -> Result<(), CliError> {
    let source = args.name(2).ok_or_else(|| {
        CliError::told(
            "usage: avcs key import <repo-dir | key-file> [--as <actor-id>] [--repo] [--force]",
        )
    })?;
    let named = args.value("--as");
    let file = key_file(source, named)?;
    if !file.exists() {
        return Err(CliError::told(format!(
            "no such key file: {}",
            file.display()
        )));
    }
    let json: Option<Json> = fs::read(&file)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok());
    let json = json
        .ok_or_else(|| CliError::told(format!("key file is not valid JSON: {}", file.display())))?;
    let id = json["actorId"]
        .as_str()
        .or(named)
        .filter(|id| !id.is_empty());
    let (Some(id), Some(private_key)) = (id, json["privateKey"].as_str()) else {
        return Err(CliError::told(format!(
            "not an avcs key file (expected {{ actorId, privateKey }}): {}",
            file.display()
        )));
    };
    let public = public_key_from_private(private_key)
        .map_err(|e| CliError::told(format!("{}: {e}", file.display())))?;
    let kind = json["actorKind"]
        .as_str()
        .map_or_else(|| kind_of(id), str::to_owned);
    let to = if args.has("--repo") {
        &keys.own
    } else {
        &keys.machine
    };
    let key = KeyFile {
        actor_id: id.to_owned(),
        private_key: private_key.to_owned(),
        actor_kind: Some(kind.clone()),
    };
    let path = to.path(id)?;
    // One that cannot even be read is another one.
    let held = to.load(id).ok().flatten();
    let held = held.and_then(|key| public_key_from_private(&key.private_key).ok());
    if held.as_ref() != Some(&public) {
        if args.has("--force") {
            to.save(&key)?;
        } else if to.save_new(&key)?.is_none() {
            return Err(CliError::told(format!(
                "nothing was imported: {} already holds something else for {id} — keep a copy of it if it may \
                 still be needed, and replace it with --force",
                path.display()
            )));
        }
    }
    keys.list_public(id, &kind, private_key, false, output)?;
    output.say(match args.has("--repo") {
        true => format!("imported signing key for {id} into this repo only"),
        false => format!(
            "imported signing key for {id} into the machine keystore ({})",
            path.display()
        ),
    });
    Ok(())
}

/// The key file that `source` stands for, which may be a repository or a store that has keys.
fn key_file(source: &str, named: Option<&str>) -> Result<PathBuf, CliError> {
    let dir = Path::new(source);
    let store = resolve_store_dir(dir);
    let root = if store.join("private").exists() {
        store
    } else if dir.join("private").exists() && dir.join("objects").exists() {
        dir.to_path_buf()
    } else {
        return Ok(dir.to_path_buf());
    };
    let keys = Keystore::of_store(root);
    let held = keys.list()?;
    let id = match (named, held.as_slice()) {
        (_, []) => return Err(CliError::told(format!("no private key found in {source}"))),
        (Some(id), held) if !held.iter().any(|h| h == id) => {
            return Err(CliError::told(format!(
                "no private key for {id} in {source}"
            )));
        }
        (Some(id), _) => id,
        (None, [id]) => id,
        (None, held) => {
            return Err(CliError::told(format!(
                "{source} holds {} keys ({}) — say which one to import",
                held.len(),
                held.join(", ")
            )));
        }
    };
    Ok(keys.path(id)?)
}

fn list(keys: &Keys, output: &mut Output) -> Result<(), CliError> {
    let machine = keys.machine.list()?;
    let (mut signs, mut idle) = (Vec::new(), Vec::new());
    for (id, is_own) in keys.all()? {
        let can_sign = matches!(keys.signer(&id), Ok(Some(_)));
        let place = match (can_sign, is_own, machine.contains(&id)) {
            (true, false, _) => "machine keystore",
            (true, true, _) => "machine keystore — this repo has the same key",
            (false, true, true) => {
                "this repo has something else for this actor than the machine keystore"
            }
            (false, true, false) => "this repo only — not in the machine keystore",
            (false, false, _) => "machine keystore — holds no key that can be read",
        };
        let to = if can_sign { &mut signs } else { &mut idle };
        to.push(format!("  {id}  ({place})"));
    }
    output.say(format!("signable on this machine ({}):", signs.len()));
    signs.iter().for_each(|line| output.say(line));
    if !idle.is_empty() {
        output.say(format!("not used to sign ({}):", idle.len()));
        idle.iter().for_each(|line| output.say(line));
    }
    output.say(format!("  keystore: {}", keys.machine.dir().display()));
    let dir = keys.store.root().join("keys");
    let mut listed = Vec::new();
    match fs::read_dir(&dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        entries => {
            for entry in entries.map_err(CliError::at(&dir))? {
                let name = entry.map_err(CliError::at(&dir))?.file_name();
                listed.extend(
                    name.to_string_lossy()
                        .strip_suffix(".json")
                        .map(str::to_owned),
                );
            }
        }
    }
    listed.sort_unstable();
    output.say(format!("trusted by this repo ({}):", listed.len()));
    for id in listed {
        output.say(format!("  {id}"));
    }
    Ok(())
}
