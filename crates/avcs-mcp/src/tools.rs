//! The tools.

use avcs_core::base64;
use avcs_objects::OperationStatus;
use avcs_reducer::cmp_utf16;
use avcs_repo::{Concern, FoldOptions, contention, landed_workspaces, text_lines, workspace_names};
use avcs_store::keystore::{Keystore, config_home};
use serde_json::{Map, Value as Json, json};

use crate::answer::{Failure, bounded, json as to_json, string, strings, told};
use crate::context::{self, Asked};
use crate::query::Repo;
use crate::trusted;
use crate::write::{self, WRITING};
use crate::{Host, surface};

/// The tools that this version has.
pub const TOOLS: [&str; 39] = {
    let mut all = [""; 39];
    let (mut at, mut from) = (0, 0);
    while from < READING.len() {
        all[at] = READING[from];
        (at, from) = (at + 1, from + 1);
    }
    from = 0;
    while from < WRITING.len() {
        all[at] = WRITING[from];
        (at, from) = (at + 1, from + 1);
    }
    all
};

/// The tools that do not write to the store.
const READING: [&str; 20] = [
    "avcs.guide",
    "avcs.governance.status",
    "avcs.context.build",
    "avcs.decision.recall",
    "avcs.workspace.project",
    "avcs.key.list",
    "avcs.intent.read",
    "avcs.intent.list",
    "avcs.contention.check",
    "avcs.workspace.list",
    "avcs.line.list",
    "avcs.view.materialize",
    "avcs.conflict.list",
    "avcs.repair.context",
    "avcs.metrics",
    "avcs.blame",
    "avcs.blame.lines",
    "avcs.history",
    "avcs.diff",
    "avcs.object.show",
];

/// Call the tool `name`.
pub fn call(host: &dyn Host, repo: &mut Repo, name: &str, i: &Json) -> Result<Json, Failure> {
    let view = |field: &str| match &i[field] {
        Json::Null => "main".to_owned(),
        view => string(view),
    };
    match name {
        name if WRITING.contains(&name) => write::call(host, repo, name, i),
        "avcs.workspace.project" => write::write_out(host, repo, i),
        "avcs.guide" => Ok(surface::guide(i["topic"].as_str())),
        "avcs.governance.status" => governance(host, repo, i, &view("view")),
        "avcs.context.build" => context::build(repo, &Asked::from(i)),
        "avcs.decision.recall" => {
            let decisions = match i["conflictKey"].as_str() {
                Some(key) => repo.decisions(key)?,
                None => Vec::new(),
            };
            Ok(json!({ "decisions": decisions, "policies": repo.policies()? }))
        }
        "avcs.key.list" => keys(repo),
        "avcs.intent.read" => to_json(&repo.store.get(&string(&i["intentOid"])).map_err(told)?),
        "avcs.intent.list" => {
            let mut all = repo.all("intent")?;
            all.truncate(bounded(&i["limit"], 50));
            to_json(&all)
        }
        "avcs.contention.check" => {
            let actor = i["actor"].as_str().filter(|id| !id.is_empty());
            let given = actor;
            let actor = given.map(|id| trusted::called(host, &repo.store, id));
            let actor = actor.transpose()?;
            let session = i["sessionOid"].as_str();
            let concern = Concern {
                keys: strings(&i["keys"]),
                session,
                actor: actor.as_deref(),
                // An agent without a key here has written with that of the computer.
                name: given.filter(|id| actor.as_deref() != Some(*id)),
                // Without a session, the one that asks.
                conversation: match session {
                    None => Some(&repo.conversation.id),
                    Some(_) => None,
                },
                line: i["line"].as_str(),
                across_lines: i["acrossLines"] == true,
            };
            let warnings = contention(&repo.store, &concern).map_err(told)?;
            repo.note_namesakes(&warnings);
            to_json(&warnings)
        }
        "avcs.workspace.list" => {
            let sorted = |names: std::collections::BTreeSet<String>| {
                let mut names: Vec<String> = names.into_iter().collect();
                names.sort_by(|a, b| cmp_utf16(a, b));
                names
            };
            Ok(json!({
                "landed": sorted(landed_workspaces(&repo.store).map_err(told)?),
                "workspaces": sorted(workspace_names(&repo.store).map_err(told)?),
            }))
        }
        "avcs.line.list" => to_json(&repo.all("line")?),
        "avcs.view.materialize" => materialize(repo, i, &view("view")),
        "avcs.conflict.list" => to_json(&repo.fold(&view("view"))?.reduction.conflicts),
        "avcs.repair.context" => repo.repair(&strings(&i["ops"])),
        "avcs.metrics" => to_json(&repo.metrics.snapshot()),
        "avcs.blame" => {
            let fold = repo.fold(&view("line"))?;
            Ok(repo
                .blame(&fold, &string(&i["entityKey"]))?
                .unwrap_or(Json::Null))
        }
        "avcs.blame.lines" => {
            let (key, path) = (string(&i["entityKey"]), string(&i["path"]));
            repo.blame_lines(&key, &path, &view("line"))
        }
        "avcs.history" => {
            let all = repo.history(&string(&i["entityKey"]))?;
            let after = i["cursor"].as_str().filter(|c| !c.is_empty());
            let from = after.and_then(|c| all.iter().position(|(oid, _)| oid == c));
            let page = all.iter().skip(from.map_or(0, |at| at + 1));
            let row = |(oid, op): &(String, avcs_objects::Operation)| {
                json!({
                    "op": oid, "actor": op.actor.id, "purpose": op.declared_purpose,
                    "at": op.created_at, "line": op.line.as_deref().unwrap_or("main"),
                })
            };
            Ok(page.take(bounded(&i["limit"], 20)).map(row).collect())
        }
        "avcs.diff" => {
            let patches = (i["format"] == "patch").then(|| i["path"].as_str());
            repo.diff(&string(&i["viewA"]), &string(&i["viewB"]), patches)
        }
        "avcs.object.show" => show(repo, i),
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn governance(host: &dyn Host, repo: &Repo, i: &Json, view: &str) -> Result<Json, Failure> {
    let head = repo.head(view)?;
    let me = match i["as"].as_str() {
        Some(me) => Some(me.to_owned()),
        None => host.actor(&repo.store)?,
    };
    let role = match me.filter(|me| !me.is_empty()) {
        Some(me) => to_json(&repo.role(&me)?)?,
        None => Json::Null,
    };
    let target = i["checkpointOid"].as_str().or(head.as_deref());
    let approvals = match target.filter(|t| !t.is_empty()) {
        Some(target) => repo.approvals(target)?,
        None => Vec::new(),
    };
    Ok(json!({
        "view": view, "protection": repo.protection(view)?, "head": head, "myRole": role,
        "approvals": approvals,
    }))
}

fn materialize(repo: &mut Repo, i: &Json, view: &str) -> Result<Json, Failure> {
    let include: Option<Vec<OperationStatus>> = match &i["includeStatuses"] {
        Json::Null => None,
        given => Some(serde_json::from_value(given.clone()).map_err(told)?),
    };
    let options = FoldOptions {
        include_statuses: include.clone(),
        ..FoldOptions::default()
    };
    let r = repo.fold_with(view, &options)?.reduction;
    let shown = include.unwrap_or_else(|| vec![OperationStatus::Accepted]);
    let dropped: Vec<Json> = r
        .statuses
        .iter()
        .filter(|(_, status)| !shown.contains(status))
        .map(|(oid, status)| json!({ "oid": oid, "status": status }))
        .collect();
    let under = i["pathsOnlyUnder"].as_str().unwrap_or_default();
    let mut files: Vec<&String> = r.tree.keys().filter(|p| p.starts_with(under)).collect();
    files.sort_by(|a, b| cmp_utf16(a, b));
    let total = files.len();
    let limit = bounded(&i["filesLimit"], 500);
    files.truncate(limit);
    to_json(&json!({
        "treeHash": r.tree_hash, "files": files, "filesTotal": total,
        "filesTruncated": total > limit, "status": r.statuses, "conflicts": r.conflicts,
        "dropped": dropped,
    }))
}

/// Whose keys there are. Never a key.
fn keys(repo: &Repo) -> Result<Json, Failure> {
    let machine = Keystore::new(config_home().map_err(told)?);
    let on_machine = machine.list().map_err(told)?;
    let own = Keystore::of_store(repo.store.root()).list().map_err(told)?;
    let mut ids: Vec<&String> = on_machine.iter().chain(&own).collect();
    ids.sort_by(|a, b| cmp_utf16(a, b));
    ids.dedup();
    let source = |id: &&String| {
        let mut row = Map::from_iter([("actorId".to_owned(), json!(id))]);
        let is_own = own.contains(id);
        row.insert(
            "source".to_owned(),
            json!(if is_own { "repo" } else { "machine" }),
        );
        if is_own && on_machine.contains(id) {
            row.insert("shadowed".to_owned(), json!(true));
        }
        Json::Object(row)
    };
    let sources: Vec<Json> = ids.iter().map(source).collect();
    let mut trusted = Vec::new();
    // A repository that lists no key has no such directory.
    for entry in std::fs::read_dir(repo.store.root().join("keys"))
        .into_iter()
        .flatten()
    {
        let name = entry.map_err(told)?.file_name();
        trusted.extend(
            name.to_string_lossy()
                .strip_suffix(".json")
                .map(str::to_owned),
        );
    }
    trusted.sort_by(|a, b| cmp_utf16(a, b));
    Ok(json!({
        "local": ids, "trusted": trusted, "localSources": sources,
        "keystore": machine.dir().to_string_lossy(), "keystoreNotices": [],
    }))
}

fn show(repo: &Repo, i: &Json) -> Result<Json, Failure> {
    /// How far to look for a zero byte, which text does not have.
    const SNIFF: usize = 8000;
    let oid = string(&i["oid"]);
    let object = repo.store.get(&oid).map_err(told)?;
    let kind = object.str_field("type").unwrap_or("object");
    if kind != "blob" {
        return Ok(json!({ "oid": oid, "kind": kind, "object": to_json(&object)? }));
    }
    let content = repo.blob(&object)?;
    let bytes = content.len();
    let max = bounded(&i["maxBytes"], 65_536);
    if content.iter().take(SNIFF).any(|b| *b == 0) {
        return Ok(json!({
            "oid": oid, "kind": "blob", "encoding": "base64", "binary": true, "bytes": bytes,
            "truncated": bytes > max, "data": base64::encode(&content[..bytes.min(max)]),
        }));
    }
    let mut text = String::from_utf8_lossy(&content).into_owned();
    let mut truncated = false;
    let place = |field: &str| i["lines"][field].as_f64().map(f64::floor);
    let (start, end) = (place("start"), place("end"));
    if start.is_some() || end.is_some() {
        let all = text_lines(&text);
        let from = (start.unwrap_or(1.0).max(1.0) as usize - 1).min(all.len());
        // The reference counts a negative end from the back.
        let to = match end {
            Some(end) if end < 0.0 => all.len().saturating_sub(-end as usize),
            Some(end) => all.len().min(end as usize),
            None => all.len(),
        };
        let picked = &all[from..to.max(from)];
        truncated = picked.len() < all.len();
        text = picked.iter().map(|line| format!("{line}\n")).collect();
    }
    if text.len() > max {
        text = String::from_utf8_lossy(&text.as_bytes()[..max]).into_owned();
        truncated = true;
    }
    Ok(json!({
        "oid": oid, "kind": "blob", "encoding": "utf8", "binary": false, "bytes": bytes,
        "truncated": truncated, "text": text,
    }))
}
