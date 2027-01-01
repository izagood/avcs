//! The tools that write to the store or to a directory, and those that run something.

use std::path::Path;
use std::time::Duration;

use avcs_objects::{
    Actor, ActorKind, Approval, Evidence, EvidenceKind, EvidenceResult, Intent, Lease, Operation,
    OperationKind, Session,
};
use avcs_repo::{
    Concern, FoldOptions, Instead, Linked, Released, SharedMode, Signer, Writer, contention,
    export, landed_workspaces, project, shared_paths,
};
use avcs_store::ObjectStore;
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};

use crate::answer::{Failure, json as to_json, string, strings, told};
use crate::query::Repo;
use crate::run;
use crate::trusted::{self, Author};
use crate::{Host, KeyError};

/// The tools that write. The store has to be [opened for it](Host::open_to_write).
pub const WRITING: [&str; 19] = [
    "avcs.sync.pull",
    "avcs.sync.push",
    "avcs.sync.land",
    "avcs.integration.submit",
    "avcs.integration.status",
    "avcs.release.cut",
    "avcs.approval.record",
    "avcs.key.provision",
    "avcs.intent.create",
    "avcs.session.start",
    "avcs.operation.propose",
    "avcs.workspace.land",
    "avcs.line.create",
    "avcs.operation.backport",
    "avcs.evidence.attach",
    "avcs.decision.record",
    "avcs.checkpoint.create",
    "avcs.lease.request",
    "avcs.validate.run",
];

/// Call the tool `name`, one of [`WRITING`].
pub fn call(host: &dyn Host, repo: &mut Repo, name: &str, i: &Json) -> Result<Json, Failure> {
    // Those that fold a view need the repository as a whole.
    match name {
        "avcs.workspace.land" => return land(repo, i),
        "avcs.sync.land" => return land_view(host, repo, i),
        "avcs.integration.submit" => return submit(host, repo, i),
        "avcs.release.cut" => return release(repo, i),
        "avcs.line.create" | "avcs.checkpoint.create" => return settle(repo, name, i),
        "avcs.validate.run" => return validate(host, repo, i),
        _ => (),
    }
    let mut to;
    let oid = match name {
        "avcs.sync.pull" | "avcs.sync.push" | "avcs.integration.status" => {
            return exchange(host, repo, name, i);
        }
        "avcs.approval.record" => return approve(host, repo, i),
        "avcs.key.provision" => {
            let actor = actor(i)?;
            let created = host.provision(&repo.store, &actor)?;
            return Ok(json!({ "keyId": actor.id, "created": created }));
        }
        "avcs.intent.create" => {
            to = Writer::new(&repo.store);
            to.intent(intent(i)?)
        }
        "avcs.session.start" => {
            // Operations are by the same one, so that it can be told whose they are.
            let by = author(host, repo, &i["actor"])?.unsigning(repo);
            let mut session = Session::new(string(&i["intentOid"]), by);
            session.summary = text(&i["summary"]).unwrap_or_default();
            let conversation = repo.conversation.to_value();
            session.extra.insert("conversation".into(), conversation);
            to = Writer::new(&repo.store);
            to.session(session)
        }
        "avcs.operation.propose" => {
            let by = author(host, repo, &i["actor"])?;
            let signer = by.signer(host, repo)?;
            let mut to = writer(&repo.store, signer);
            let oid = propose(&mut to, i, by.actor.clone())?;
            to.flush().map_err(told)?;
            if i["warnContention"] != true {
                return Ok(json!(oid));
            }
            let conversation = conversation_of(&repo.store, &string(&i["sessionOid"]));
            let concern = Concern {
                keys: vec![format!("file:{}", string(&i["path"]))],
                actor: Some(&by.actor.id),
                name: by.actor.name.as_deref(),
                conversation: conversation.as_deref(),
                line: i["line"].as_str(),
                ..Concern::default()
            };
            let warnings = contention(&repo.store, &concern).map_err(told)?;
            repo.note_namesakes(&warnings);
            return Ok(json!({ "oid": oid, "contentionWarnings": to_json(&warnings)? }));
        }
        "avcs.operation.backport" => {
            let source = string(&i["sourceOpOid"]);
            let is_named = !i["actor"].is_null();
            let by = if !is_named {
                let store = &repo.store;
                let object = store.get(&source).map_err(told)?;
                let op: Operation = object.to_typed().map_err(told)?;
                // Whoever has the key must not sign what somebody else wrote under their name.
                if !trusted::counts(store, &source)? {
                    return Err(format!(
                        "no member vouches for {source}, so who wrote it is not known, and nothing \
                         was written: name the actor who takes it over"
                    ));
                }
                // It stays by whoever wrote it: nobody else signs it unless they are named. If there
                // are members, it is an error below if there is no key for that name.
                let is_own = match trusted::is_governed(store)? {
                    true => Ok(false),
                    false => trusted::is_signed_here(host, store, &op),
                };
                match is_own {
                    Ok(true) => Author::of(host, repo, op.actor, true)?,
                    Ok(false) => {
                        let why = format!(
                            "{source} is not signed with a key of {} on this device: to sign the port, \
                             name in `actor` the agent who does it",
                            op.actor.id
                        );
                        Author::unsigned(op.actor, why)
                    }
                    Err(KeyError::Unread(why)) => Author::unsigned(op.actor, why),
                    Err(why) => return Err(why.into()),
                }
            } else {
                author(host, repo, &i["actor"])?
            };
            let signer = by.signer(host, repo).map_err(|why| match is_named {
                true => why,
                false => format!(
                    "{why}. {} wrote {source}: to port it, name in `actor` the agent who does so",
                    by.actor.id
                ),
            })?;
            to = writer(&repo.store, signer);
            to.port(&source, &string(&i["targetLine"]), by.actor)
        }
        "avcs.evidence.attach" => {
            let by = author(host, repo, &i["actor"])?;
            let signer = by.signer(host, repo)?;
            to = writer(&repo.store, signer);
            let mut evidence = Evidence::new(
                strings(&i["forOps"]),
                typed::<EvidenceKind>(&i["kind"])?,
                typed::<EvidenceResult>(&i["result"])?,
                by.actor,
            );
            evidence.command = text(&i["command"]);
            evidence.detail = text(&i["detail"]);
            evidence.tree_hash = text(&i["treeHash"]);
            to.evidence(evidence)
        }
        "avcs.decision.record" => return decide(host, repo, i),
        "avcs.lease.request" => return lease(host, repo, i),
        _ => return Err(format!("unknown tool: {name}")),
    }
    .map_err(told)?;
    to.flush().map_err(told)?;
    Ok(json!(oid))
}

/// The text that was given, if any.
fn text(raw: &Json) -> Option<String> {
    (!raw.is_null()).then(|| string(raw))
}

fn typed<T: DeserializeOwned>(raw: &Json) -> Result<T, Failure> {
    serde_json::from_value(raw.clone()).map_err(told)
}

/// A writer that signs with `signer`, if there has to be one.
fn writer(store: &ObjectStore, signer: Option<Signer>) -> Writer<'_> {
    let to = Writer::new(store);
    match signer {
        Some(signer) => to.signed_by(signer),
        None => to,
    }
}

/// Let the operations of a workspace join the base view.
fn land(repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    let name = string(&i["name"]);
    let held = held_unless_all(repo, &name)?;
    Writer::new(&repo.store).land(&name).map_err(told)?;
    repo.note_held(&held, &name);
    let landed = landed_workspaces(&repo.store).map_err(told)?;
    Ok(json!({ "landed": landed }))
}

/// The operations of the workspace `name` that do not count. It is an error if that is all of them
/// and it has not landed yet.
fn held_unless_all(repo: &mut Repo, name: &str) -> Result<Vec<String>, Failure> {
    let (held, all) = trusted::held_in_workspace(repo, name)?;
    let landed = landed_workspaces(&repo.store).map_err(told)?;
    if !held.is_empty() && held.len() == all && !landed.contains(name) {
        return Err(format!(
            "nothing was landed: no member vouches for any of the {all} operation(s) in {name}, so \
             none of its files would be in the view. {}",
            trusted::PROMOTE
        ));
    }
    Ok(held)
}

/// Make a checkpoint or a line of what a view is now.
fn settle(repo: &mut Repo, name: &str, i: &Json) -> Result<Json, Failure> {
    // Before anything is written.
    let is_governed = trusted::is_governed(&repo.store)?;
    let mut to = Writer::new(&repo.store);
    let (oid, view) = if name == "avcs.line.create" {
        let from = text(&i["fromLine"]).unwrap_or_else(|| "main".to_owned());
        let at = i["atCheckpointOid"].as_str();
        let oid = to.line(&string(&i["name"]), &from, at).map_err(told)?;
        (oid, at.is_none().then_some(from))
    } else {
        let (view, summary) = (text(&i["view"]), text(&i["summary"]));
        let view = view.unwrap_or_else(|| "main".to_owned());
        let summary = summary.as_deref().unwrap_or("checkpoint");
        let oid = to.checkpoint(&view, summary, None).map_err(told)?;
        (oid, Some(view))
    };
    to.flush().map_err(told)?;
    if let Some(view) = view.filter(|_| is_governed) {
        let fold = repo.fold(&view)?;
        repo.note_held(&trusted::held(&fold), &view);
    }
    Ok(json!(oid))
}

/// Who does it, as far as that is said.
fn actor(i: &Json) -> Result<Actor, Failure> {
    who(&i["actor"])
}

fn who(said: &Json) -> Result<Actor, Failure> {
    let kind = match &said["kind"] {
        Json::Null => ActorKind::AiAgent,
        kind => typed(kind)?,
    };
    let id = text(&said["id"]).unwrap_or_else(|| "ai:unknown".to_owned());
    let mut actor = Actor::new(kind, id);
    actor.model = text(&said["model"]).filter(|model| !model.is_empty());
    Ok(actor)
}

/// Who `said` is, as far as this device can sign for them.
fn author(host: &dyn Host, repo: &mut Repo, said: &Json) -> Result<Author, Failure> {
    let is_named = text(&said["id"]).is_some_and(|id| !id.is_empty());
    Author::of(host, repo, who(said)?, is_named)
}

/// The id of the conversation that `session` belongs to, if it is here and has one.
fn conversation_of(store: &ObjectStore, session: &str) -> Option<String> {
    let session = store.get(session).ok()?;
    let id = session.get("conversation")?.str_field("id")?;
    Some(id.to_owned())
}

fn intent(i: &Json) -> Result<Intent, Failure> {
    let mut intent = Intent::new(string(&i["title"]), string(&i["owner"]));
    if !i["kind"].is_null() {
        intent.kind = typed(&i["kind"])?;
    }
    if let Some(priority) = text(&i["priority"]) {
        intent.priority = priority;
    }
    intent.constraints = strings(&i["constraints"]);
    if !i["constraintKinds"].is_null() {
        intent.constraint_kinds = typed(&i["constraintKinds"])?;
    }
    intent.success_criteria = strings(&i["successCriteria"]);
    intent.allowed_scopes = strings(&i["allowedScopes"]);
    Ok(intent)
}

/// Whether `oid` can be that of a blob.
fn is_blob(oid: &str) -> bool {
    let is_hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let hex = oid.strip_prefix("blob_");
    hex.is_some_and(|hex| hex.len() == 32 && hex.bytes().all(is_hex))
}

/// Write a file, or an edit of one if it is said what the content was made from.
fn propose(to: &mut Writer, i: &Json, by: Actor) -> Result<String, Failure> {
    let content = to.blob(string(&i["content"]).as_bytes()).map_err(told)?;
    let base = match (text(&i["baseBlobOid"]), text(&i["baseText"])) {
        // An empty file has a blob, too.
        (Some(base), _) if base.is_empty() => Some(to.blob(b"").map_err(told)?),
        (Some(base), _) if !is_blob(&base) => {
            return Err(format!("baseBlobOid is not the oid of a blob: {base:?}"));
        }
        (None, Some(base)) => Some(to.blob(base.as_bytes()).map_err(told)?),
        (base, _) => base,
    };
    let kind = match base {
        Some(_) => OperationKind::EditFile,
        None => OperationKind::PutFile,
    };
    let (session, intent) = (string(&i["sessionOid"]), string(&i["intentOid"]));
    let mut op = Operation::on_file(session, intent, by, kind, string(&i["path"]));
    op.body.blob_oid = Some(content);
    op.body.base_blob_oid = base;
    op.declared_purpose = string(&i["declaredPurpose"]);
    op.causal_deps = strings(&i["causalDeps"]).into();
    if !i["effects"].is_null() {
        op.effects = Some(typed(&i["effects"])?);
    }
    op.line = text(&i["line"]);
    op.workspace = text(&i["workspace"]);
    to.operation(op).map_err(told)
}

fn lease(host: &dyn Host, repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    let by = author(host, repo, &i["actor"])?.unsigning(repo);
    let (intent, session) = (string(&i["intentOid"]), string(&i["sessionOid"]));
    let mut lease = Lease::new(intent, session, by, strings(&i["writeScopes"]));
    if let Some(mode) = text(&i["mode"]) {
        lease.mode = mode;
    }
    let ttl = i["ttlMs"].as_f64();
    let ttl = ttl.map(|ms| Duration::from_millis(ms.max(0.0) as u64));
    let asked = Writer::new(&repo.store).lease(lease, ttl.unwrap_or(Writer::LEASE));
    Ok(match asked.map_err(told)? {
        Ok(oid) => json!({ "granted": true, "leaseOid": oid }),
        Err(conflicts) => {
            let namesakes = conflicts.iter().filter(|c| c.other_conversation);
            repo.note_other_conversation(namesakes.map(|c| &*c.held_by));
            repo.note_other_name(conflicts.iter().any(|c| c.other_name.is_some()));
            json!({ "granted": false, "conflicts": to_json(&conflicts)? })
        }
    })
}

fn approve(host: &dyn Host, repo: &Repo, i: &Json) -> Result<Json, Failure> {
    let by = string(&i["by"]);
    trusted::refuse_person(host, &repo.store, &by)?;
    let signer = host.signer(&repo.store, &by)?;
    let signer = signer.ok_or_else(|| format!("no local signing key for {by}"))?;
    let verdict = text(&i["verdict"]).unwrap_or_else(|| "approve".to_owned());
    let mut approval = Approval::new(string(&i["checkpointOid"]), by, verdict);
    approval.reason = i["reason"].as_str().map(str::to_owned);
    let mut to = Writer::new(&repo.store).signed_by(signer);
    let oid = to.approval(approval).map_err(told)?;
    to.flush().map_err(told)?;
    Ok(json!(oid))
}

/// A person has to confirm a decision, and there is no way to ask one here.
fn decide(host: &dyn Host, repo: &Repo, i: &Json) -> Result<Json, Failure> {
    let actor = actor(i)?;
    if actor.kind != ActorKind::Human {
        return Err(
            "avcs.decision.record requires a human actor; agents may not resolve their own \
             conflicts"
                .into(),
        );
    }
    if host.signer(&repo.store, &actor.id)?.is_none() {
        return Err(format!(
            "no local signing key for {}; provision one so decisions can be signed and trusted. \
             Without it the trust gate drops the decision.",
            actor.id
        ));
    }
    Err(
        "owner confirmation via MCP elicitation failed or is unsupported by this client; sign \
         decisions via the avcs CLI, or use an elicitation-capable client"
            .into(),
    )
}

/// Run checks on the files of a view and write what came of them.
fn validate(host: &dyn Host, repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    let is_governed = trusted::is_governed(&repo.store)?;
    // The reference leaves `ciActor` out of account. Where members count, somebody has to sign.
    let by = match is_governed && !i["ciActor"].is_null() {
        true => &i["ciActor"],
        false => &i["actor"],
    };
    let by = author(host, repo, by)?;
    let signer = by.signer(host, repo)?;
    let by = by.actor;
    let ops = strings(&i["ops"]);
    let view = text(&i["view"]).unwrap_or_else(|| "main".to_owned());
    let options = FoldOptions {
        workspace: text(&i["workspace"]).filter(|name| !name.is_empty()),
        ..FoldOptions::default()
    };
    let fold = repo.fold_with(&view, &options)?;
    if is_governed {
        let held = trusted::held(&fold);
        let is_absent = |op: &&String| held.contains(op) || fold.pending.contains(op);
        if let Some(op) = ops.iter().find(is_absent) {
            return Err(format!(
                "nothing was run: {op} is not in the files of {view}, as no member vouches for it or \
                 something it needs has not arrived, so this would not be about it. {}",
                trusted::PROMOTE
            ));
        }
        repo.note_held(&held, &view);
        repo.note_own(&ops, &by)?;
    }
    let reduction = fold.reduction;
    let given = i["dir"].as_str().filter(|dir| !dir.is_empty());
    let dir = match given {
        Some(dir) => dir.into(),
        None => run::fresh_dir()?,
    };
    if i["project"].as_bool().unwrap_or(given.is_none()) {
        export(&repo.store, &dir, &reduction).map_err(told)?;
    }
    let mut to = writer(&repo.store, signer);
    let mut found = Vec::new();
    for check in i["checks"].as_array().into_iter().flatten() {
        let command = string(&check["command"]);
        let (passed, detail) = run::check(&command, &dir);
        let result = match passed {
            true => EvidenceResult::Pass,
            false => EvidenceResult::Fail,
        };
        let kind = typed(&check["kind"])?;
        let mut evidence = Evidence::new(ops.clone(), kind, result, by.clone());
        evidence.command = Some(command);
        evidence.detail = Some(detail);
        evidence.tree_hash = Some(reduction.tree_hash.clone());
        found.push(to.evidence(evidence).map_err(told)?);
        to.flush().map_err(told)?;
    }
    Ok(json!(found))
}

/// Write the files of a view to a directory. As in the reference, what is there is overwritten.
pub fn write_out(host: &dyn Host, repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    let out = string(&i["out"]);
    let view = text(&i["view"]).unwrap_or_else(|| "main".to_owned());
    let options = FoldOptions {
        workspace: i["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_owned),
        ..FoldOptions::default()
    };
    let fold = repo.fold_with(&view, &options)?;
    if fold.governed {
        repo.note_held(&trusted::held(&fold), &view);
    }
    let reduction = fold.reduction;
    host.ignore_caches(&repo.store)?;
    let written = project(&repo.store, Path::new(&out), &reduction, true).map_err(told)?;
    let mut answer = json!({
        "dir": out, "fileCount": written.files.len(), "treeHash": reduction.tree_hash,
    });
    if !written.shared.is_empty() {
        let modes = shared_paths(&repo.store).map_err(told)?;
        let is_copy = |path: &str| {
            let mut all = modes.iter();
            all.any(|one| one.path == path && one.mode == SharedMode::Copy)
        };
        let row = |one: &Linked| linked(one, is_copy(&one.path));
        answer["shared"] = written.shared.iter().map(row).collect();
    }
    if !written.in_shared.is_empty() {
        answer["skippedInSharedPaths"] = json!(written.in_shared.len());
    }
    Ok(answer)
}

fn linked(one: &Linked, is_copy: bool) -> Json {
    let mut why = Vec::new();
    if one.unkeyed {
        why.push("no keyFrom, so every workspace shares this one cache".to_owned());
    }
    if !one.missing.is_empty() {
        why.push(format!(
            "keyFrom absent from the view, hashed as empty: {}",
            one.missing.join(", ")
        ));
    }
    let path = &one.path;
    match &one.instead {
        Some(Instead::Link(to)) => why.push(format!(
            "{path} is a symlink to {}, outside this store's cache — left alone",
            to.display()
        )),
        Some(Instead::Other) => why.push(format!(
            "{path} exists and is not a link to the cache — left alone (your data)"
        )),
        None => (),
    }
    let key = one.cache.parent().and_then(Path::file_name);
    let mut row = json!({
        "path": path,
        "key": key.unwrap_or_default().to_string_lossy(),
        "cache": one.cache.to_string_lossy(),
        "mode": if is_copy { "copy" } else { "symlink" },
        "linked": one.instead.is_none(),
        "populated": one.populated,
    });
    if !why.is_empty() {
        row["warning"] = json!(why.join("; "));
    }
    row
}

/// Call a tool that needs a hub, and pass on what there is to know besides its answer.
fn exchange(host: &dyn Host, repo: &mut Repo, name: &str, i: &Json) -> Result<Json, Failure> {
    host.exchange(&repo.store, name, i, &mut repo.notes)
}

/// Make what a view is now its head. What is needed to decide a conflict that was found here is
/// added to the answer.
fn land_view(host: &dyn Host, repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    if let Some(by) = i["by"].as_str() {
        trusted::refuse_person(host, &repo.store, by)?;
    }
    if let Some(workspace) = i["workspace"].as_str() {
        held_unless_all(repo, workspace)?;
    }
    let mut answer = exchange(host, repo, "avcs.sync.land", i)?;
    if answer["reason"] == "conflict" && answer.get("packet").is_none() {
        let open = answer["conflicts"].as_array().into_iter().flatten();
        let options = open.flat_map(|c| c["options"].as_array().into_iter().flatten());
        let ops: Vec<String> = options.map(|o| string(&o["opOid"])).collect();
        if let Ok(packet) = repo.repair(&ops) {
            answer["packet"] = packet;
        }
    }
    if answer["landed"] == true {
        let left = tell_left_out(host, repo, i, "hub", &string(&i["by"]), &mut answer)?;
        // Whoever looks only at whether it landed must not take it that their work is in.
        if left.own > 0 && left.is_known {
            answer["landed"] = json!(false);
            answer["reason"] = json!("left_out");
            answer["detail"] = json!(format!(
                "the head moved, but {} operation(s) of yours do not count and are not in it",
                left.own
            ));
            answer["nextActions"] = json!([
                "have a reviewer look at them with `avcs promote`",
                "avcs.sync.land (again, once they are promoted)",
            ]);
        } else if left.own > 0 {
            answer["landed"] = json!(false);
            answer["reason"] = json!("unknown");
            answer["detail"] = json!(format!(
                "the head moved, but not all of it could be had from the hub, so it is not known \
                 whether {} operation(s) of yours are in it",
                left.own
            ));
            answer["nextActions"] = json!(["avcs.sync.pull", "avcs.sync.land (again)"]);
        }
    }
    Ok(answer)
}

/// Have the hub make a checkpoint the head of a view.
fn submit(host: &dyn Host, repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    if let Some(by) = i["actor"]["id"].as_str() {
        trusted::refuse_person(host, &repo.store, by)?;
    }
    let mut answer = exchange(host, repo, "avcs.integration.submit", i)?;
    if answer["verdict"] == "advanced" {
        let by = string(&i["actor"]["id"]);
        tell_left_out(host, repo, i, "remote", &by, &mut answer)?;
    }
    Ok(answer)
}

/// What does not count and is not in the new head of a view.
struct LeftOut {
    /// How many operations of it are by whoever asked, or by nobody in particular.
    own: usize,
    /// If not, they may be in the head after all: not all of it is here.
    is_known: bool,
}

/// Add to `answer`, which has the new head of a view, how many operations are not in it because they
/// do not count. `by` is who asked, and `remote` the argument that names the hub.
fn tell_left_out(
    host: &dyn Host,
    repo: &mut Repo,
    i: &Json,
    remote: &str,
    by: &str,
    answer: &mut Json,
) -> Result<LeftOut, Failure> {
    let mut left = LeftOut {
        own: 0,
        is_known: true,
    };
    if !trusted::is_governed(&repo.store)? {
        return Ok(left);
    }
    let view = text(&i["view"]).unwrap_or_else(|| "main".to_owned());
    let mut held = trusted::held(&repo.fold(&view)?);
    // A hub may count what does not count here.
    if answer["via"] != "local" && !held.is_empty() {
        let head = string(&answer["head"]);
        let mut within = trusted::behind(&repo.store, &head);
        held.retain(|op| !within.ops.contains(op));
        // The hub makes a new checkpoint if its head has moved, and that is not here yet.
        if !within.is_whole && !held.is_empty() {
            let remote = i[remote].as_str().unwrap_or("origin");
            let mut told = Vec::new();
            let pulled = host.pull(&repo.store, remote, by, &mut told);
            // What is so for the hub was told when it was asked first.
            told.retain(|note| !repo.notes.contains(note));
            repo.notes.extend(told);
            if let Err(why) = pulled {
                repo.notes.push(format!("the new head did not come: {why}"));
            }
            within = trusted::behind(&repo.store, &head);
            held.retain(|op| !within.ops.contains(op));
        }
        left.is_known = within.is_whole;
    }
    if held.is_empty() {
        return Ok(left);
    }
    left.own = trusted::own(&repo.store, &held, by)?;
    if left.is_known {
        answer["leftOut"] = json!({ "own": left.own, "others": held.len() - left.own });
        repo.note_held(&held, &view);
    } else {
        answer["leftOut"] = json!({ "unknown": held.len() });
        repo.note_unclear(&held, &view);
    }
    Ok(left)
}

fn release(repo: &mut Repo, i: &Json) -> Result<Json, Failure> {
    let view = text(&i["view"]).unwrap_or_else(|| "main".to_owned());
    let summary = text(&i["summary"]).unwrap_or_else(|| format!("release of {view}"));
    let artifacts = match &i["artifacts"] {
        Json::Null => Vec::new(),
        some => serde_json::from_value(some.clone()).map_err(told)?,
    };
    let signed_by = strings(&i["signedBy"]);
    let done = Writer::new(&repo.store).release(&view, &summary, artifacts, signed_by);
    let oid = match done.map_err(told)? {
        Released::Done(oid, _) => oid,
        Released::Refused(why) => return Ok(json!({ "released": false, "reason": why })),
    };
    if trusted::is_governed(&repo.store)? {
        let fold = repo.fold(&view)?;
        repo.note_held(&trusted::held(&fold), &view);
    }
    Ok(json!({ "released": true, "releaseOid": oid }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_names_the_blob_that_it_was_made_from() {
        let dir = std::env::temp_dir().join(format!("avcs-propose-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let mut to = Writer::new(&store);
        let empty = to.blob(b"").unwrap();
        let one = to.blob(b"1").unwrap();
        for (base, meant) in [
            (json!({}), None),
            (json!({ "baseBlobOid": one }), Some(&one)),
            (json!({ "baseBlobOid": "" }), Some(&empty)),
            (json!({ "baseText": "" }), Some(&empty)),
            (json!({ "baseText": "1" }), Some(&one)),
        ] {
            let mut said = json!({ "sessionOid": "s", "intentOid": "i", "path": "a",
                "content": "2", "declaredPurpose": "p", "actor": { "id": "ai:a" } });
            let more = base.as_object().unwrap().clone();
            said.as_object_mut().unwrap().extend(more);
            let oid = propose(&mut to, &said, Actor::new(ActorKind::AiAgent, "ai:a")).unwrap();
            to.flush().unwrap();
            let op = store.get(&oid).unwrap();
            let body = op.get("body").unwrap();
            let kind = if meant.is_some() {
                "edit_file"
            } else {
                "put_file"
            };
            assert_eq!(body.str_field("kind"), Some(kind), "{base}");
            assert_eq!(body.str_field("baseBlobOid"), meant.map(|m| &**m), "{base}");
        }
        for base in ["junk", "blob_1", "tree_00000000000000000000000000000000"] {
            let said = json!({ "content": "2", "path": "a", "baseBlobOid": base });
            let by = Actor::new(ActorKind::AiAgent, "ai:a");
            assert!(propose(&mut to, &said, by).is_err(), "{base}");
        }
        drop(to);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
