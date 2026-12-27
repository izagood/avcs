//! What changes in a repository while a client works with it.

use std::collections::BTreeSet;

use serde_json::{Value as Json, json};

use crate::answer::Failure;
use crate::query::Repo;

/// What was there when it was last looked at.
#[derive(Debug, Default)]
pub struct Watcher(Option<Seen>);

#[derive(Debug)]
struct Seen {
    objects: usize,
    head: Option<String>,
    conflicts: BTreeSet<String>,
}

impl Watcher {
    /// What changed since the last time. Nothing the first time, and if it cannot be told.
    pub fn poll(&mut self, repo: &mut Repo) -> Vec<Json> {
        self.look(repo).unwrap_or_default()
    }

    fn look(&mut self, repo: &mut Repo) -> Result<Vec<Json>, Failure> {
        let objects = repo.store.read_obj_log().map_err(|e| e.to_string())?.len();
        let head = repo.head("main")?;
        // Without a new object or another head there is no other state.
        if let Some(seen) = &self.0
            && seen.objects == objects
            && seen.head == head
        {
            return Ok(Vec::new());
        }
        let conflicts = repo.fold("main")?.reduction.conflicts;
        let mut events = Vec::new();
        if let Some(seen) = &self.0 {
            if objects > seen.objects {
                let count = objects - seen.objects;
                events.push(json!({ "type": "objects-arrived", "count": count }));
            }
            if head.is_some() && head != seen.head {
                events.push(json!({ "type": "head-advanced", "view": "main", "head": head }));
            }
            for c in conflicts.iter().filter(|c| !seen.conflicts.contains(&c.id)) {
                events.push(json!({ "type": "conflict-opened", "key": c.key, "id": c.id }));
            }
        }
        self.0 = Some(Seen {
            objects,
            head,
            conflicts: conflicts.into_iter().map(|c| c.id).collect(),
        });
        Ok(events)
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
