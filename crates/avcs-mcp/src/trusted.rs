//! Whose word counts, in a repository with members.
//!
//! What no member vouches for is held back there: it is stored, but no file of a view shows it. So
//! what a tool writes is signed, or not written at all, and where something of others is held back
//! the answer says so. In a repository without members everything counts. What an agent writes is signed
//! there as well, so that it is known later whose it is, and what cannot be signed is written anyway.

use std::collections::{BTreeSet, HashSet};

use avcs_core::Value;
use avcs_core::identity::{PublicKey, public_key_from_private};
use avcs_objects::{Actor, ActorKind, Operation, OperationKind, OperationStatus};
use avcs_repo::{Fold, FoldOptions, Signer, Trust, Warning, Writer, missing_role};
use avcs_store::ObjectStore;
use avcs_store::membership::memberships;
use serde_json::Value as Json;

use crate::Host;
use crate::answer::{Failure, told};
use crate::query::Repo;

/// What to do about operations that are held back.
pub const PROMOTE: &str =
    "A reviewer can look at what does not count with `avcs promote`, and let it count.";

/// How many operations are named, where there can be many.
const NAMED: usize = 10;

/// Whether only what members sign counts.
pub fn is_governed(store: &ObjectStore) -> Result<bool, Failure> {
    Ok(Trust::load(store).map_err(told)?.is_governed())
}

/// Whether a member signed the operation `oid`.
pub fn counts(store: &ObjectStore, oid: &str) -> Result<bool, Failure> {
    let op = store.get(oid).map_err(told)?;
    Ok(missing_role(store, &op).map_err(told)?.is_none())
}

/// Who writes, and what they sign with.
pub struct Author {
    pub actor: Actor,
    signer: Option<Signer>,
    /// Why nobody signs, if whoever asked should know.
    unsigned: Option<String>,
}

impl Author {
    /// Who `said` is, as far as this device can sign for them. `is_named` tells whether the caller gave
    /// that name.
    ///
    /// An agent without a key here writes as the one whose key avcs made on this device, which is made
    /// now if there is none yet. The name that was given is only shown then. Whoever may be a person
    /// stays who they are, and nobody signs for them.
    pub fn of(
        host: &dyn Host,
        repo: &mut Repo,
        said: Actor,
        is_named: bool,
    ) -> Result<Self, Failure> {
        let store = &repo.store;
        let unsigned = |actor: Actor, why: Option<String>| Self {
            actor,
            signer: None,
            unsigned: why,
        };
        let id = said.id.clone();
        if is_named {
            let is_made = host.is_automatic(store, &id)?;
            if said.kind == ActorKind::Human || may_be_person(store, &id, is_made)? {
                let why = format!(
                    "{id} is a person or does not say otherwise, and tools do not sign for one"
                );
                return Ok(unsigned(said, Some(why)));
            }
            if !goes_with(&said) {
                let why = format!("{id} is not the name of a {}", said.kind.as_str());
                return Ok(unsigned(said, Some(why)));
            }
            if let Some(signer) = host.signer(store, &id)? {
                return Ok(Self {
                    actor: said,
                    signer: Some(signer),
                    unsigned: None,
                });
            }
            // What CI says counts for more, so it must not become the word of an agent or the other
            // way round.
            if is_ci(&id) {
                let why = format!("there is no local signing key for {id}");
                return Ok(unsigned(said, Some(why)));
            }
        }
        let agent = host.agent(store, true)?;
        repo.notes.extend(agent.notes);
        let Some(own) = agent.id else {
            return Ok(unsigned(said, agent.why_not));
        };
        let signer = host.signer(&repo.store, &own)?;
        let mut actor = Actor::new(ActorKind::AiAgent, own);
        actor.model = said.model;
        if is_named {
            repo.notes.push(format!(
                "there is no local signing key for {id}, so this is by {}, and {id} is only the name \
                 that is shown. Go on with either name",
                actor.id
            ));
            actor.name = Some(id);
        }
        Ok(Self {
            actor,
            signer,
            unsigned: None,
        })
    }

    /// Whoever wrote something before, who does not sign now.
    pub fn unsigned(actor: Actor, why: String) -> Self {
        Self {
            actor,
            signer: None,
            unsigned: Some(why),
        }
    }

    /// What to sign operations and evidence with. If the repository has members, it is an error if they
    /// would not count. If not, tell if nobody signs.
    pub fn signer(&self, host: &dyn Host, repo: &mut Repo) -> Result<Option<Signer>, Failure> {
        if is_governed(&repo.store)? {
            return signer(host, &repo.store, &self.actor).map(Some);
        }
        if let Some(why) = &self.unsigned {
            repo.notes.push(format!(
                "{why}, so what was written now is not signed, and will be left out when it is pushed \
                 later"
            ));
        }
        Ok(self.signer.clone())
    }
}

/// What the author of an operation is called here: `id`, unless that is an agent without a key on this
/// device. See [`Author::of`]. Nothing is made.
pub fn called(host: &dyn Host, store: &ObjectStore, id: &str) -> Result<String, Failure> {
    let is_made = host.is_automatic(store, id)?;
    let is_agent = !is_ci(id) && !may_be_person(store, id, is_made)?;
    // A key that cannot be used is not for this to tell.
    if is_agent && matches!(host.signer(store, id), Ok(None)) {
        let own = host.agent(store, false)?.id;
        return Ok(own.unwrap_or_else(|| id.to_owned()));
    }
    Ok(id.to_owned())
}

/// Whether the name of `actor` is one for its kind. What CI says counts for more than what an agent
/// does.
fn goes_with(actor: &Actor) -> bool {
    actor.kind == ActorKind::AiAgent || (is_ci(&actor.id) && actor.kind == ActorKind::CiBot)
}

/// What `actor` has to sign operations and evidence with in a repository with members. It is an error
/// if that would not make them count, or if `actor` may be a person: whoever calls a tool is an
/// agent, and must not speak for one although this device has the key.
fn signer(host: &dyn Host, store: &ObjectStore, actor: &Actor) -> Result<Signer, Failure> {
    let id = &actor.id;
    // A membership only has a name. What the caller says of its kind is not to be relied on.
    let is_made = host.is_automatic(store, id)?;
    let is_person = actor.kind == ActorKind::Human || may_be_person(store, id, is_made)?;
    if is_person {
        return Err(format!(
            "nothing was written: this repository has members, and {id} is a person or does not say \
             otherwise. Tools only sign for an agent (ai:… or ai_agent:…, or the agent:… of a key that \
             avcs made on this device) or for CI (ci:… or ci_bot:…); a person uses the avcs command line"
        ));
    }
    if !goes_with(actor) {
        return Err(format!(
            "nothing was written: {id} is not the name of a {}",
            actor.kind.as_str()
        ));
    }
    let signer = host.signer(store, id)?.ok_or_else(|| {
        format!(
            "nothing was written: this repository has members, so it would not count without a \
             signature, and there is no local signing key for {id}"
        )
    })?;
    let key = public_key_from_private(&signer.private_key).map_err(told)?;
    let key = PublicKey::from_pem(&key).map_err(told)?;
    let all = memberships(store).map_err(told)?;
    let same = all
        .iter()
        .filter(|m| m.root.is_some() && m.key == Some(key));
    for member in same {
        if may_be_person(store, &member.actor, is_made && member.actor == *id)? {
            return Err(format!(
                "nothing was written: the key of {id} is also that of {}, who may be a person",
                member.actor
            ));
        }
    }
    let probe = Operation::on_file("", "", actor.clone(), OperationKind::DeleteFile, "a");
    let to = Writer::new(store).signed_by(signer.clone());
    match to.missing_role(probe).map_err(told)? {
        None => Ok(signer),
        Some(needs) => Err(format!(
            "nothing was written: it would not count, as the key of {id} on this device does not go \
             with the role of a {} or a higher one here. Whoever runs the repository can make {id} a \
             member, with the public key that `avcs key show {id}` prints",
            needs.as_str()
        )),
    }
}

/// Whether `id` is a name that only agents and CI have.
fn is_automatic(id: &str) -> bool {
    id.starts_with("ai:") || id.starts_with("ai_agent:") || is_ci(id)
}

/// Whether `id` is a name that only CI has.
fn is_ci(id: &str) -> bool {
    id.starts_with("ci:") || id.starts_with("ci_bot:")
}

/// Whether `id` is no name of an agent or CI, or the store lists its key as that of a person. Anybody
/// may have written that, so it is only a reason not to sign. `is_made` says that avcs made the key
/// of `id` by itself, so that it is the name of an agent.
fn may_be_person(store: &ObjectStore, id: &str, is_made: bool) -> Result<bool, Failure> {
    if !is_made && !is_automatic(id) {
        return Ok(true);
    }
    // A name that cannot be that of a file has no key either.
    let Ok(listed) = store.read_aux(&format!("keys/{id}.json")) else {
        return Ok(false);
    };
    let listed: Option<Json> = listed.and_then(|raw| serde_json::from_slice(&raw).ok());
    Ok(listed.is_some_and(|key| key["actorKind"] == "human"))
}

/// Whether `op` is signed with the key that this device has for whoever it says it is by.
pub fn is_signed_here(
    host: &dyn Host,
    store: &ObjectStore,
    op: &Operation,
) -> Result<bool, Failure> {
    let (Some(oid), Some(sig)) = (&op.oid, &op.sig) else {
        return Ok(false);
    };
    let Some(signer) = host.signer(store, &op.actor.id)? else {
        return Ok(false);
    };
    let key = public_key_from_private(&signer.private_key).map_err(told)?;
    let key = PublicKey::from_pem(&key).map_err(told)?;
    Ok(key.verify(oid, &sig.sig))
}

/// The operations of a view that do not count.
pub fn held(fold: &Fold) -> Vec<String> {
    let all = fold.reduction.statuses.iter();
    let held = all.filter(|(_, status)| **status == OperationStatus::Quarantined);
    let mut held: Vec<String> = held.map(|(oid, _)| oid.clone()).collect();
    held.sort_unstable();
    held
}

/// The operations of the workspace `name` that do not count, and how many it has in all. Nothing is
/// looked at if the repository has no members.
pub fn held_in_workspace(repo: &mut Repo, name: &str) -> Result<(Vec<String>, usize), Failure> {
    if !is_governed(&repo.store)? {
        return Ok((Vec::new(), 0));
    }
    let (mut own, mut lines) = (BTreeSet::new(), BTreeSet::new());
    for op in repo.store.list_oids(Some("operation")).map_err(told)? {
        let Ok(object) = repo.store.get(&op) else {
            continue;
        };
        if object.str_field("workspace") == Some(name) {
            let line = object.str_field("line").filter(|line| !line.is_empty());
            lines.insert(line.unwrap_or("main").to_owned());
            own.insert(op);
        }
    }
    let options = FoldOptions {
        workspace: Some(name.to_owned()),
        ..FoldOptions::default()
    };
    let mut found = Vec::new();
    for line in lines {
        let view = repo.store.get_ref(&format!("view:{line}")).map_err(told)?;
        // Anybody can name a line that is not there.
        if line == "main" || view.is_some() {
            found.extend(held(&repo.fold_with(&line, &options)?));
        }
    }
    found.retain(|op| own.contains(op));
    Ok((found, own.len()))
}

/// How many of the operations `held` are by `by`, or by nobody in particular.
pub fn own(store: &ObjectStore, held: &[String], by: &str) -> Result<usize, Failure> {
    /// Whom the command line names if nobody says who it is.
    const UNNAMED: &str = "human:cli";
    let trust = Trust::load(store).map_err(told)?;
    let mut own = 0;
    for oid in held {
        let op = store.get(oid).map_err(told)?;
        let author = op.get("actor").and_then(|a| a.str_field("id"));
        let author = author.filter(|id| !id.is_empty() && *id != UNNAMED);
        own += usize::from(author.is_none_or(|id| trust.same_person(id, by)));
    }
    Ok(own)
}

/// The operations that a checkpoint consists of.
pub struct Behind {
    pub ops: HashSet<String>,
    /// Whether these are all. If not, the checkpoint or some of the operations cannot be read here,
    /// so nothing is known of an operation that is not among `ops`.
    pub is_whole: bool,
}

/// What the checkpoint `head` consists of, as far as that is here.
pub fn behind(store: &ObjectStore, head: &str) -> Behind {
    let names = |oid: &str, field: &str| -> Option<Vec<String>> {
        match store.get(oid).ok()?.get(field) {
            Some(Value::Arr(names)) => {
                let names = names.iter().map(|name| name.as_str().map(str::to_owned));
                names.collect()
            }
            _ => None,
        }
    };
    let mut found = Behind {
        ops: HashSet::new(),
        is_whole: true,
    };
    let mut next = vec![names(head, "headOps")];
    while let Some(ops) = next.pop() {
        let Some(ops) = ops else {
            found.is_whole = false;
            continue;
        };
        for op in ops {
            if !found.ops.contains(&op) {
                next.push(names(&op, "causalDeps"));
                found.ops.insert(op);
            }
        }
    }
    found
}

/// The names of the first of `ops`, and how many more there are.
fn some(ops: &[String]) -> String {
    let named = ops[..ops.len().min(NAMED)].join(", ");
    match ops.len().saturating_sub(NAMED) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

impl Repo<'_> {
    /// Tell which of `warnings` are about another conversation of whoever asked, or about another agent
    /// that writes with the same key.
    pub fn note_namesakes(&mut self, warnings: &[Warning]) {
        let ops = warnings.iter().flat_map(|w| &w.theirs);
        let ops = ops.filter(|op| op.other_conversation).map(|op| &*op.actor);
        let leases = warnings.iter().flat_map(|w| &w.lease_holders);
        let leases = leases.filter(|l| l.other_conversation).map(|l| &*l.actor);
        self.note_other_conversation(ops.chain(leases));
        let ops = warnings.iter().flat_map(|w| &w.theirs);
        let leases = warnings.iter().flat_map(|w| &w.lease_holders);
        let mut names = (ops.map(|op| &op.other_name)).chain(leases.map(|l| &l.other_name));
        self.note_other_name(names.any(Option::is_some));
    }

    /// Tell what an `otherName` stands for, if the answer `has_one`. The name itself is only in the
    /// answer: somebody else wrote it.
    pub fn note_other_name(&mut self, has_one: bool) {
        if has_one {
            self.notes.push(
                "what has an otherName is of another agent on the same key, and not of this one"
                    .into(),
            );
        }
    }

    /// Tell that `names`, all the same one, stand for another conversation than this one.
    pub fn note_other_conversation<'n>(&mut self, mut names: impl Iterator<Item = &'n str>) {
        if let Some(name) = names.next() {
            self.notes.push(format!(
                "what says otherConversation is of another conversation with the same name ({name}), and \
                 not of this one"
            ));
        }
    }

    /// Tell that the operations `held` of `place` are not among what was asked for.
    pub fn note_held(&mut self, held: &[String], place: &str) {
        if held.is_empty() {
            return;
        }
        self.notes.push(format!(
            "{} operation(s) of {place} do not count, as no member vouches for them, and are left out: \
             {}. {PROMOTE}",
            held.len(),
            some(held)
        ));
    }

    /// Tell that it is not known whether the operations `held` of `view` are in its new head.
    pub fn note_unclear(&mut self, held: &[String], view: &str) {
        self.notes.push(format!(
            "{} operation(s) of {view} do not count here, as no member vouches for them. Whether they \
             are in the new head is not known, as not all of it could be had from the hub: {}",
            held.len(),
            some(held)
        ));
    }

    /// Tell it if `by` vouches for operations of their own among `ops`.
    pub fn note_own(&mut self, ops: &[String], by: &Actor) -> Result<(), Failure> {
        let trust = Trust::load(&self.store).map_err(told)?;
        let is_own = |op: &&String| {
            let op = self.store.get(op).ok();
            let author = op.as_ref().and_then(|op| op.get("actor")?.str_field("id"));
            author.is_some_and(|author| trust.same_person(author, &by.id))
        };
        let own = ops.iter().filter(is_own).count();
        if own > 0 {
            self.notes.push(format!(
                "{own} of these operation(s) are by {} as well. Nobody vouches for their own work, so \
                 where a rule demands a check, another member has to run it",
                by.id
            ));
        }
        Ok(())
    }
}
