//! What changes in a repository while a client works with it.

use std::collections::{BTreeSet, HashSet};

use avcs_objects::Operation;
use avcs_reducer::keys_of;
use serde_json::{Value as Json, json};

use crate::answer::{Failure, told};
use crate::query::Repo;

/// What was there when it was last looked at.
#[derive(Debug, Default)]
pub struct Watcher {
    seen: Option<Seen>,
    /// What the client works on.
    keys: BTreeSet<String>,
}

#[derive(Debug)]
struct Seen {
    objects: usize,
    operations: HashSet<String>,
    head: Option<String>,
    conflicts: BTreeSet<String>,
}

impl Watcher {
    /// Tell from now on about operations on `key`.
    pub fn track(&mut self, key: String) {
        // The reference starts with this once it has looked for the first time.
        if self.seen.is_some() {
            self.keys.insert(key);
        }
    }

    /// What changed since the last time. Nothing the first time, and if it cannot be told.
    pub fn poll(&mut self, repo: &mut Repo) -> Vec<Json> {
        self.look(repo).unwrap_or_default()
    }

    fn look(&mut self, repo: &mut Repo) -> Result<Vec<Json>, Failure> {
        let objects = repo.store.read_obj_log().map_err(|e| e.to_string())?.len();
        let head = repo.head("main")?;
        // Without a new object or another head there is no other state.
        if let Some(seen) = &self.seen
            && seen.objects == objects
            && seen.head == head
        {
            return Ok(Vec::new());
        }
        let conflicts = repo.fold("main")?.reduction.conflicts;
        let operations = repo.store.list_oids(Some("operation"));
        let operations: HashSet<String> = operations.map_err(told)?.into_iter().collect();
        let mut events = Vec::new();
        if let Some(seen) = &self.seen {
            if objects > seen.objects {
                let count = objects - seen.objects;
                events.push(json!({ "type": "objects-arrived", "count": count }));
            }
            if head.is_some() && head != seen.head {
                events.push(json!({ "type": "head-advanced", "view": "main", "head": head }));
            }
            let is_new = |oid: &&String| !seen.operations.contains(*oid);
            for oid in operations.iter().filter(is_new) {
                events.extend(self.on_tracked(repo, oid)?);
            }
            for c in conflicts.iter().filter(|c| !seen.conflicts.contains(&c.id)) {
                events.push(json!({ "type": "conflict-opened", "key": c.key, "id": c.id }));
            }
        }
        self.seen = Some(Seen {
            objects,
            operations,
            head,
            conflicts: conflicts.into_iter().map(|c| c.id).collect(),
        });
        Ok(events)
    }

    /// That the operation `oid` is on something that the client works on. Private ones are nobody's
    /// business.
    fn on_tracked(&self, repo: &Repo, oid: &str) -> Result<Vec<Json>, Failure> {
        if self.keys.is_empty() {
            return Ok(Vec::new());
        }
        let op = repo.store.get(oid).map_err(told)?;
        let op: Operation = op.to_typed().map_err(told)?;
        if op.private == Some(true) {
            return Ok(Vec::new());
        }
        let keys = keys_of(&op).map_err(told)?;
        let tracked = keys.into_iter().filter(|key| self.keys.contains(key));
        let event = |key| json!({ "type": "foreign-op-hot-key", "key": key, "op": oid, "actor": op.actor.id });
        Ok(tracked.map(event).collect())
    }
}

/// The resource that an event is about.
pub fn resource(event: &Json) -> Option<&'static str> {
    match event["type"].as_str()? {
        "head-advanced" => Some("avcs://view/main/head"),
        "conflict-opened" => Some("avcs://view/main/conflicts"),
        _ => None,
    }
}
