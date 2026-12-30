//! The private keys that this device can sign with, and the public ones that a store lists.
//!
//! What a store lists as trusted in `keys/` is for the reference to read. It gives nobody a role
//! here: that takes a membership which a root key signed.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use avcs_core::identity::{PublicKey, generate_keypair, public_key_from_private};
use avcs_core::sha256_hex;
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
use crate::plain::word;
use crate::roots::Roots;
use crate::setup::{config_of, configured_actor, makes_keys};

/// The author of what is committed while nobody is named.
pub const UNNAMED: &str = "human:cli";

/// The keys that can be used in one store. Those of this device sign. One in the store itself may
/// have come with the store, so it does not.
pub struct Keys<'s> {
    store: &'s ObjectStore,
    own: Keystore,
    machine: Keystore,
}

/// Who writes.
pub enum Worker {
    Known(String),
    /// Nobody has a key here, and none is to be made.
    Nobody,
    /// It cannot be told: why, and what to do.
    Unsure(Vec<String>),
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

/// The key that `keys` holds for `id`, if what is there is one. An id that cannot name a file has
/// none.
fn held(keys: &Keystore, id: &str) -> Result<Option<KeyFile>, CliError> {
    match keys.load(id) {
        Err(StoreError::Invalid(_)) => Ok(None),
        key => Ok(key
            .map_err(unread)?
            .filter(|key| public_key_from_private(&key.private_key).is_ok())),
    }
}

/// The actors that `keys` has a file for.
fn listed(keys: &Keystore) -> Result<Vec<String>, CliError> {
    keys.list().map_err(unread)
}

fn unread(e: StoreError) -> CliError {
    CliError::from(e).of_keys()
}

/// The words of a command that takes the key in `file` as that of `id`.
fn import_of(file: &Path, id: &str) -> String {
    let file = file.display().to_string();
    format!("avcs key import {} --as {}", word(&file), word(id))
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
        let machine = listed(&self.machine)?.into_iter().map(|id| (id, false));
        let own = listed(&self.own)?.into_iter().map(|id| (id, true));
        Ok(machine.chain(own).collect())
    }

    /// Who works here: `named`, or `$AVCS_ACTOR`, or who the settings say, or whose the only key
    /// of this device is. One that avcs made by itself says nothing about a person, so it is only
    /// taken if somebody named it.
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
        match &listed(&self.machine)?[..] {
            [id] if !self.is_automatic(id)? => Ok(Some(id.clone())),
            _ => Ok(None),
        }
    }

    /// Like [`who`](Self::who), but if that does not tell, the one key that avcs made by itself is taken.
    /// This is for what goes on under any name, and not for what a person has to stand for.
    pub fn worker(&self, named: Option<&str>) -> Result<Option<String>, CliError> {
        if let Some(id) = self.who(named)? {
            return Ok(Some(id));
        }
        self.made()
    }

    /// Whose the one key that avcs made by itself is.
    pub fn made(&self) -> Result<Option<String>, CliError> {
        let mut made = Vec::new();
        for id in listed(&self.machine)? {
            if self.is_automatic(&id)? {
                made.push(id);
            }
        }
        Ok(made.pop().filter(|_| made.is_empty()))
    }

    /// Whether avcs made the key of `id` on this device by itself.
    pub fn is_automatic(&self, id: &str) -> Result<bool, CliError> {
        match self.machine.is_automatic(id) {
            Err(StoreError::Invalid(_)) => Ok(false),
            is => is.map_err(unread),
        }
    }

    /// Like [`worker`](Self::worker). If this device has no key at all, one is made, unless that is
    /// turned off. Only for commands that write.
    pub fn who_or_create(
        &self,
        named: Option<&str>,
        output: &mut Output,
    ) -> Result<Worker, CliError> {
        let known = self.worker(named)?;
        if let Some(id) = known {
            return self.known(id, output);
        }
        if listed(&self.machine)?.is_empty() {
            if let Some(why_not) = self.make_first(output)? {
                return Ok(why_not);
            }
            if let Some(id) = self.worker(None)? {
                return self.known(id, output);
            }
        }
        let held = listed(&self.machine)?;
        Ok(Worker::Unsure(vec![
            format!(
                "this computer has {} signing keys, and which one to use here is not set",
                held.len()
            ),
            format!(
                "choose one with `avcs config actor <id>`, or once with AVCS_ACTOR=<id>: {}",
                held.join(", ")
            ),
        ]))
    }

    /// Who an agent that names nobody with a key here writes as: whose the one key that avcs made by
    /// itself is. If this device has no key at all, one is made, unless that is turned off. The key of
    /// a person is never taken, and none is made next to it: the person's own commands would sign with
    /// that one from then on.
    pub fn agent(&self, output: &mut Output) -> Result<Worker, CliError> {
        if let Some(id) = self.made()? {
            return self.known(id, output);
        }
        if listed(&self.machine)?.is_empty() {
            if let Some(why_not) = self.make_first(output)? {
                return Ok(why_not);
            }
            if let Some(id) = self.made()? {
                return self.known(id, output);
            }
        }
        Ok(Worker::Unsure(vec![
            "none of the signing keys on this computer is for whichever agent works here".into(),
            "make one for an agent with `avcs key provision ai:<name>`, and give that name in `actor`"
                .into(),
        ]))
    }

    /// `id` works here. If avcs made their key, this store may not list it yet.
    fn known(&self, id: String, output: &mut Output) -> Result<Worker, CliError> {
        if self.is_automatic(&id)?
            && let Some(key) = self.signer(&id)?
        {
            self.list_public(&id, "ai_agent", &key.private_key, false, output)?;
        }
        Ok(Worker::Known(id))
    }

    /// Make the first key of this device and tell so. Returns who works here if there is none after
    /// that.
    fn make_first(&self, output: &mut Output) -> Result<Option<Worker>, CliError> {
        for id in listed(&self.own)? {
            if let Some(file) = self.in_store(&id)? {
                return Err(self.whose(&id, &file, None));
            }
        }
        if !makes_keys(self.store, output)? {
            return Ok(Some(Worker::Nobody));
        }
        match self.create() {
            Ok(Some((id, path))) => {
                output.note(format!(
                    "this computer had no signing key, so one was made: {id} ({})",
                    path.display()
                ));
                output.note_more(
                    "this computer signs with it from now on. `avcs config actor <id>` sets \
                     another name for this repo, `avcs config auto-key off` stops making keys",
                );
            }
            // Another process was first.
            Ok(None) => (),
            Err(e) => {
                return Ok(Some(Worker::Unsure(vec![
                    format!("no signing key could be made on this computer: {e}"),
                    "make one with `avcs key provision <actor-id>`".into(),
                ])));
            }
        }
        Ok(None)
    }

    /// Make a key for this device, unless it has one by now.
    fn create(&self) -> Result<Option<(String, PathBuf)>, CliError> {
        let lock = self.machine.lock()?;
        if !listed(&self.machine)?.is_empty() {
            return Ok(None);
        }
        let key = KeyFile::automatic()?;
        if !lock.is_held() {
            return Err(CliError::told("another process took over"));
        }
        let path = self.machine.save_new(&key)?;
        Ok(path.map(|path| (key.actor_id, path)))
    }

    /// Who wrote what is committed, with the name and the address that are set for them. If nobody
    /// is named and only the store has keys, it is an error: they do not sign, and what is written
    /// would silently be nobody's. If it cannot be told who works here, also returns why, and what
    /// to do.
    pub fn author(
        &self,
        named: Option<&str>,
        output: &mut Output,
    ) -> Result<(Actor, Vec<String>), CliError> {
        let id = match self.who_or_create(named, output)? {
            Worker::Known(id) => id,
            Worker::Nobody => return Ok((actor(UNNAMED), Vec::new())),
            Worker::Unsure(why) => return Ok((actor(UNNAMED), why)),
        };
        let config = config_of(self.store)?;
        let set = |variable: &str, key: &str| {
            let known = std::env::var(variable).ok();
            let known = known.or_else(|| config.get(key)?.as_str().map(str::to_owned));
            known.filter(|value| !value.is_empty())
        };
        let author = Actor {
            name: set("AVCS_AUTHOR_NAME", "authorName"),
            email: set("AVCS_AUTHOR_EMAIL", "authorEmail"),
            ..actor(&id)
        };
        Ok((author, Vec::new()))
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
        if key.is_none() {
            self.is_readable(id)?;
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
        if key.is_none() {
            self.is_readable(id)?;
        }
        let public = key.map(|key| {
            public_key_from_private(&key.private_key).and_then(|pem| PublicKey::from_pem(&pem))
        });
        Ok(public.transpose().map_err(StoreError::from)?)
    }

    /// Fails if this device has a file for a key of `id`, but no key can be read from it.
    fn is_readable(&self, id: &str) -> Result<(), CliError> {
        let Ok(path) = self.machine.path(id) else {
            return Ok(());
        };
        if !self.machine.is_taken(id)? || held(&self.machine, id)?.is_some() {
            return Ok(());
        }
        Err(CliError::Signer(vec![
            format!(
                "{} is there for a key of {id}, but cannot be read as one, and nothing was done",
                path.display()
            ),
            format!(
                "  put a copy of the key in its place, or move the file away and make a new key with \
                 `avcs key provision {}`",
                word(id)
            ),
        ]))
    }

    /// The file in the store for a key of `id`, if there is one. The keys of this device are not
    /// taken for some of the store, even if they are in the same directory.
    fn in_store(&self, id: &str) -> Result<Option<PathBuf>, CliError> {
        let Ok(file) = self.own.path(id) else {
            return Ok(None);
        };
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            found => found.map_err(|e| CliError::at(&file)(e).of_keys())?,
        };
        let real = |keys: &Keystore| fs::canonicalize(keys.dir()).ok();
        let is_shared = real(&self.own).is_some_and(|dir| real(&self.machine) == Some(dir));
        Ok((!is_shared).then_some(file))
    }

    /// What to do about `file`, a key of `id` in the store, when this device holds `key` for them.
    fn whose(&self, id: &str, file: &Path, key: Option<&KeyFile>) -> CliError {
        let machine = self.machine.path(id).unwrap_or_else(|_| self.machine.dir());
        let machine = machine.display();
        let own = held(&self.own, id).ok().flatten();
        let mut lines = vec![format!(
            "this repo has a key of {id} in {}. A key can come with a repo, so it does not say whose \
             it is, and nothing was done",
            file.display()
        )];
        let import = import_of(file, id);
        match (key, own) {
            (_, None) => lines.push(
                "  it cannot be read as a key: delete it, or move it out of the repo if you may \
                 still need it"
                    .into(),
            ),
            (_, Some(own)) if !own.actor_id.is_empty() && own.actor_id != id => {
                lines.push(format!(
                    "  the file says that it is a key of {}: move it out of the repo, or delete it if \
                     you did not make it",
                    own.actor_id
                ));
            }
            (Some(key), Some(own)) if key.private_key == own.private_key => lines.push(format!(
                "  this device holds the same key, in {machine}: if you made it, delete the file in \
                 the repo; if not, delete both"
            )),
            (None, _) if !self.machine.is_taken(id).unwrap_or(false) => {
                lines.push(format!(
                    "  if you made this key, move it to this device with `{import}` and delete the \
                     file; if not, only delete the file"
                ));
                lines.push("  if you have another key for other repos, do this instead:".into());
                lines.extend(self.apart(id, file));
            }
            (key, _) => {
                let what = match key {
                    Some(_) => "another one",
                    None => "something that cannot be read as a key",
                };
                lines.push(format!("  this device holds {what}, in {machine}"));
                lines.push(
                    "  if you did not make the one in the repo, delete the file in the repo".into(),
                );
                lines.push("  if you made both, keep both:".into());
                lines.extend(self.apart(id, file));
                lines.push(format!(
                    "  if only the one in the repo is yours, first keep a copy of {machine} in case it \
                     is needed, then put the other in its place with `{import} --force` and delete \
                     the file in the repo"
                ));
            }
        }
        CliError::Signer(lines)
    }

    /// How to use the key in `file` for this store only, next to the one that this device holds for
    /// `id`: with a config home of its own. Root keys are trusted for each config home.
    fn apart(&self, id: &str, file: &Path) -> Vec<String> {
        let of = |store: &ObjectStore| {
            let path = fs::canonicalize(store.root()).ok()?;
            let name = sha256_hex(path.as_os_str().as_encoded_bytes());
            let home = std::path::absolute(config_home().ok()?).ok()?;
            Some(home.join("repos").join(&name[..16]))
        };
        let home = of(self.store).map_or_else(
            || "<a directory outside of the repo>".to_owned(),
            |home| word(&home.display().to_string()).into_owned(),
        );
        let set = format!("AVCS_CONFIG_HOME={home}");
        let mut lines = vec![format!("    {set} {}", import_of(file, id))];
        let roots = Roots::of(self.store).and_then(|roots| roots.files());
        for root in roots.unwrap_or_default() {
            let root = std::path::absolute(&root).unwrap_or(root);
            let root = root.display().to_string();
            lines.push(format!("    {set} avcs root add {}", word(&root)));
        }
        // One that is somewhere else may be the only copy that a person keeps.
        let delete = match file.starts_with(self.own.dir()) {
            true => format!("delete {} and ", file.display()),
            false => String::new(),
        };
        lines.push(format!(
            "    then {delete}run every avcs command in this repo with that AVCS_CONFIG_HOME. \
             It must be outside of the repo and of every directory that you commit from, since it \
             holds private keys. Each such directory has its own keys and root keys: what else this repo needs has to be \
             added there too, with `avcs key import` and `avcs root add`"
        ));
        lines
    }

    /// Make a key for `id` on this device, unless it has one, and list its public half in the store.
    /// Returns whether it was made.
    pub fn provision(&self, id: &str, kind: &str, output: &mut Output) -> Result<bool, CliError> {
        let path = self.machine.path(id)?;
        if let Some(held) = self.signer(id)? {
            self.list_public(id, kind, &held.private_key, false, output)?;
            return Ok(false);
        }
        let private_key = generate_keypair().map_err(StoreError::from)?.private_key;
        // The key first: without the public half in the store this can be run again.
        let made = self.machine.save_new(&KeyFile {
            actor_id: id.to_owned(),
            private_key: private_key.clone(),
            actor_kind: Some(kind.to_owned()),
            auto: false,
        })?;
        if made.is_none() {
            return Err(CliError::told(format!(
                "no key was made: {} is there, but holds no key that can be read — repair it, or move it away",
                path.display()
            )));
        }
        self.list_public(id, kind, &private_key, true, output)?;
        Ok(true)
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
    if !keys.provision(id, &kind, output)? {
        output.say(format!(
            "{id} already has a local signing key (unchanged); this repo now trusts it"
        ));
        return Ok(());
    }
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
    let is_own = args.has("--repo");
    let (id, path) = keys.take(
        source,
        args.value("--as"),
        is_own,
        args.has("--force"),
        output,
    )?;
    output.say(match is_own {
        true => format!("imported signing key for {id} into this repo only"),
        false => format!(
            "imported signing key for {id} into the machine keystore ({})",
            path.display()
        ),
    });
    Ok(())
}

impl Keys<'_> {
    /// Take the key that `source` stands for as one of this device, or of the store only if `is_own`.
    /// Returns whose it is, and the file that it is in now.
    pub fn take(
        &self,
        source: &str,
        named: Option<&str>,
        is_own: bool,
        force: bool,
        output: &mut Output,
    ) -> Result<(String, PathBuf), CliError> {
        let keys = self;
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
        let json = json.ok_or_else(|| {
            CliError::told(format!("key file is not valid JSON: {}", file.display()))
        })?;
        let says = json["actorId"].as_str().filter(|id| !id.is_empty());
        let id = says.or(named);
        let (Some(id), Some(private_key)) = (id, json["privateKey"].as_str()) else {
            return Err(CliError::told(format!(
                "not an avcs key file (expected {{ actorId, privateKey }}): {}",
                file.display()
            )));
        };
        // Whose key is replaced must be what the person sees, not only what is in the file.
        let stem = file.file_name().and_then(|name| name.to_str());
        let stem = stem.and_then(|name| name.strip_suffix(".json"));
        for (called, what) in [
            (named, "--as"),
            (stem.filter(|_| says.is_some()), "its name"),
        ] {
            if let Some(called) = called.filter(|called| *called != id) {
                return Err(CliError::Lines(vec![
                    format!(
                        "nothing was imported: {} says that it is a key of {id}, but {what} says {called}",
                        file.display()
                    ),
                    format!(
                        "  if it is your key of {id}, import a copy that is called {}, with --as {} or \
                     without --as",
                        word(&format!("{id}.json")),
                        word(id)
                    ),
                ]));
            }
        }
        let public = public_key_from_private(private_key)
            .map_err(|e| CliError::told(format!("{}: {e}", file.display())))?;
        let kind = json["actorKind"]
            .as_str()
            .map_or_else(|| kind_of(id), str::to_owned);
        let to = if is_own { &keys.own } else { &keys.machine };
        let key = KeyFile {
            actor_id: id.to_owned(),
            private_key: private_key.to_owned(),
            actor_kind: Some(kind.clone()),
            // What a file from elsewhere says of that does not count here.
            auto: false,
        };
        let path = to.path(id)?;
        // One that cannot even be read is another one.
        let held = to.load(id).ok().flatten();
        let held = held.and_then(|key| public_key_from_private(&key.private_key).ok());
        if held.as_ref() != Some(&public) {
            if force {
                to.save(&key)?;
            } else if to.save_new(&key)?.is_none() {
                let mut lines = vec![format!(
                    "nothing was imported: {} already holds something else for {id} — keep a copy of it if it may \
                 still be needed, and replace it with --force",
                    path.display()
                )];
                if !is_own {
                    lines.push("  or keep both, and use this one in this repo only:".into());
                    lines.extend(keys.apart(id, &std::path::absolute(&file).unwrap_or(file)));
                }
                return Err(CliError::Lines(lines));
            }
        }
        keys.list_public(id, &kind, private_key, false, output)?;
        Ok((id.to_owned(), path))
    }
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
