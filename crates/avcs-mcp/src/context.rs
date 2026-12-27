//! What an agent has to know before it works on something, within a number of bytes.

use std::collections::{BTreeSet, HashSet};

use avcs_objects::{Operation, OperationStatus};
use avcs_reducer::{cmp_utf16, keys_of};
use avcs_repo::{active_leases, file_content};
use serde_json::{Map, Value as Json, json};

use crate::answer::{Failure, json as to_json, length, string, strings, told};
use crate::query::Repo;

/// What a pack is for.
#[derive(Debug, Default)]
pub struct Asked {
    pub intent: Option<String>,
    pub keys: Vec<String>,
    pub paths: Vec<String>,
    pub view: Option<String>,
    pub max_bytes: Option<f64>,
}

impl Asked {
    pub fn from(args: &Json) -> Self {
        let text = |field: &str| (!args[field].is_null()).then(|| string(&args[field]));
        Self {
            intent: text("intentOid").filter(|i| !i.is_empty()),
            keys: strings(&args["entityKeys"]),
            paths: strings(&args["paths"]),
            view: text("view"),
            max_bytes: args["maxBytes"].as_f64(),
        }
    }
}

/// The parts of a pack, the most important one first.
pub const SECTIONS: [&str; 7] = [
    "risks",
    "decisions",
    "policies",
    "symbols",
    "evidence",
    "history",
    "suggestedOps",
];

/// Put together what is known about what is `asked` for. A part that does not fit is left out and
/// named in `budget.truncated`.
pub fn build(repo: &mut Repo, asked: &Asked) -> Result<Json, Failure> {
    let view = asked.view.as_deref().unwrap_or("main");
    let max = asked.max_bytes.unwrap_or(8192.0).floor().max(1.0) as usize;
    let keys = scope(repo, asked)?;
    if keys.is_empty() {
        return Err(
            "context.build needs a scope: pass intentOid, entityKeys or paths. Refusing to pack \
             the whole repo — an unbounded context is the problem this tool exists to solve."
                .to_owned(),
        );
    }
    let fold = repo.fold(view)?;
    let r = &fold.reduction;
    let leases = active_leases(&repo.store).map_err(told)?;
    let policies = repo.policies()?;
    let (mut symbols, mut decisions, mut history) = (Vec::new(), Vec::new(), Vec::new());
    let mut risks: Vec<Json> = Vec::new();
    let mut seen = HashSet::new();
    let mut risk = |kind: &str, key: &str, detail: String| {
        if seen.insert((kind.to_owned(), key.to_owned(), detail.clone())) {
            risks.push(json!({ "kind": kind, "key": key, "detail": detail }));
        }
    };
    for key in &keys {
        if let Some(blame) = repo.blame(&fold, key)? {
            let path = key.strip_prefix("file:").unwrap_or(key);
            let content = file_content(&repo.store, r, path).ok().flatten();
            symbols.push(json!({
                "key": key,
                "blobOid": r.tree.get(path),
                "owner": blame["actor"]["id"],
                "intent": blame["intentTitle"],
                "purpose": blame["purpose"],
                "bytes": content.map(|c| c.len()),
            }));
        }
        for d in repo.decisions(key)? {
            decisions.push(json!({
                "key": key, "reason": d["reason"], "futurePolicy": d["futurePolicy"],
                "by": d["decidedBy"],
            }));
        }
        for (oid, op) in repo.history(key)?.iter().rev().take(3) {
            history.push(json!({
                "key": key, "op": oid, "actor": op.actor.id, "purpose": op.declared_purpose,
            }));
            if r.statuses.get(oid) == Some(&OperationStatus::Quarantined) {
                let start = oid.get(..16).unwrap_or(oid);
                risk(
                    "quarantine",
                    key,
                    format!("op {start} is quarantined pending review"),
                );
            }
        }
        for c in r.conflicts.iter().filter(|c| c.key == *key) {
            risk("conflict", key, c.reason.clone());
        }
        for (_, l) in &leases {
            if l.write_scopes.contains(key) {
                risk(
                    "lease",
                    key,
                    format!("held by {} until {}", l.actor.id, l.expires_at),
                );
            }
        }
    }
    let suggested: Vec<String> = policies
        .iter()
        .map(|p| format!("learned policy: {p}"))
        .collect();
    let built: [Json; 7] = [
        json!(risks),
        json!(decisions),
        json!(policies),
        json!(symbols),
        json!([]),
        json!(history),
        json!(suggested),
    ];
    let mut out = Map::from_iter([
        ("v".to_owned(), json!(1)),
        ("view".to_owned(), json!(view)),
        ("treeHash".to_owned(), json!(r.tree_hash)),
    ]);
    let mut envelope = out.clone();
    let budget = json!({ "maxBytes": max, "usedBytes": max, "truncated": SECTIONS });
    envelope.insert("budget".to_owned(), budget);
    let mut used = length(&Json::Object(envelope));
    let mut truncated = Vec::new();
    for (name, section) in SECTIONS.iter().zip(built) {
        let cost = length(&section) + name.len() + 4;
        let section = if used + cost <= max {
            used += cost;
            section
        } else {
            if section != json!([]) {
                truncated.push(*name);
            }
            json!([])
        };
        out.insert((*name).to_owned(), section);
    }
    let used = length(&Json::Object(out.clone()));
    let budget = json!({ "maxBytes": max, "usedBytes": used, "truncated": truncated });
    out.insert("budget".to_owned(), budget);
    to_json(&Json::Object(out))
}

/// The keys to look at: those that are asked for, and of an intent those it allows and those that
/// were worked on for it.
fn scope(repo: &Repo, asked: &Asked) -> Result<Vec<String>, Failure> {
    let mut keys: BTreeSet<String> = asked.keys.iter().cloned().collect();
    keys.extend(asked.paths.iter().map(|p| format!("file:{p}")));
    if let Some(intent) = &asked.intent {
        if let Ok(found) = repo.store.get(intent)
            && let Some(avcs_core::Value::Arr(scopes)) = found.get("allowedScopes")
        {
            keys.extend(scopes.iter().filter_map(|s| s.as_str().map(str::to_owned)));
        }
        let mut sessions = HashSet::new();
        for s in repo.all("session")? {
            if s.str_field("intentOid") == Some(intent) {
                sessions.extend(s.str_field("oid").map(str::to_owned));
            }
        }
        for op in repo.all("operation")? {
            if op
                .str_field("sessionOid")
                .is_some_and(|s| sessions.contains(s))
            {
                keys.extend(keys_in(&op));
            }
        }
    }
    let mut keys: Vec<String> = keys.into_iter().collect();
    keys.sort_by(|a, b| cmp_utf16(a, b));
    Ok(keys)
}

/// What an operation is about. Nothing if this version does not know its kind.
pub fn keys_in(op: &avcs_core::Value) -> Vec<String> {
    let op = op.to_typed::<Operation>().ok();
    op.and_then(|op| keys_of(&op).ok()).unwrap_or_default()
}
