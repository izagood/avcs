//! What the tools ask a repository.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use avcs_core::{Value, base64};
use avcs_objects::{Operation, OperationStatus, RoleName};
use avcs_reducer::merge3::diff_hunks;
use avcs_reducer::{Reduction, cmp_utf16, conflict_id_for};
use avcs_repo::{Fold, FoldOptions, Trust, file_content, fold_at, fold_view, rules_of};
use avcs_store::ObjectStore;
use avcs_store::membership::{Admins, memberships, role_weight};
use serde_json::{Map, Value as Json, json};

use crate::answer::{Failure, json as to_json, told};

/// How often something was done and how long it took.
#[derive(Debug, Default)]
pub struct Metrics {
    calls: u64,
    total: f64,
    max: f64,
}

impl Metrics {
    pub fn snapshot(&self) -> Json {
        if self.calls == 0 {
            return json!({ "counters": {}, "timings": {} });
        }
        json!({
            "counters": { "materialize.calls": self.calls },
            "timings": { "reduce.ms": {
                "count": self.calls, "totalMs": self.total, "maxMs": self.max,
                "avgMs": self.total / self.calls as f64,
            } },
        })
    }
}

/// A repository that is being asked something.
pub struct Repo<'a> {
    pub store: ObjectStore,
    pub metrics: &'a mut Metrics,
}

impl Repo<'_> {
    pub fn fold(&mut self, view: &str) -> Result<Fold, Failure> {
        self.fold_with(view, None)
    }

    pub fn fold_with(
        &mut self,
        view: &str,
        include_statuses: Option<Vec<OperationStatus>>,
    ) -> Result<Fold, Failure> {
        let options = FoldOptions {
            include_statuses,
            ..FoldOptions::default()
        };
        let start = Instant::now();
        let fold = fold_view(&self.store, view, &options).map_err(told)?;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        self.metrics.calls += 1;
        self.metrics.total += ms;
        self.metrics.max = self.metrics.max.max(ms);
        Ok(fold)
    }

    /// Every object of type `kind`.
    pub fn all(&self, kind: &str) -> Result<Vec<Value>, Failure> {
        let all = self.store.list(Some(kind)).map_err(told)?;
        all.into_iter().map(|o| o.map_err(told)).collect()
    }

    pub fn head(&self, view: &str) -> Result<Option<String>, Failure> {
        self.store.get_ref(&format!("head:{view}")).map_err(told)
    }

    /// The operations on an entity, oldest first.
    pub fn history(&self, key: &str) -> Result<Vec<(String, Operation)>, Failure> {
        let mut ops: Vec<(String, Operation)> = Vec::new();
        for oid in self.store.read_entity_index(key).map_err(told)? {
            if self.store.has(&oid).map_err(told)? {
                let op = self.store.get(&oid).and_then(|op| Ok(op.to_typed()?));
                ops.push((oid, op.map_err(told)?));
            }
        }
        ops.sort_by(|(a, x), (b, y)| (x.lamport, a).cmp(&(y.lamport, b)));
        Ok(ops)
    }

    fn title(&self, intent: &str) -> Option<String> {
        let intent = self.store.get(intent).ok()?;
        intent.str_field("title").map(str::to_owned)
    }

    /// Who the entity `key` is from, and why.
    pub fn blame(&self, fold: &Fold, key: &str) -> Result<Option<Json>, Failure> {
        let accepted =
            |oid: &String| fold.reduction.statuses.get(oid) == Some(&OperationStatus::Accepted);
        let history = self.history(key)?;
        let Some((oid, op)) = history.iter().rev().find(|(oid, _)| accepted(oid)) else {
            return Ok(None);
        };
        let title = self.title(&op.intent_oid);
        origin(oid, op, title.as_deref()).map(|o| Some(Json::Object(o)))
    }

    /// Which operation each line of the file at `path` is from.
    pub fn blame_lines(&mut self, key: &str, path: &str, view: &str) -> Result<Json, Failure> {
        let fold = self.fold(view)?;
        let Some(content) = self.text_at(&fold.reduction, path)? else {
            return Ok(json!([]));
        };
        let mut history = self.history(key)?;
        // An operation that another one replaced has still written the lines that are left of it.
        history.retain(|(oid, _)| {
            let status = fold.reduction.statuses.get(oid);
            matches!(
                status,
                Some(OperationStatus::Accepted | OperationStatus::Superseded)
            )
        });
        let mut before = String::new();
        let mut owners: Vec<usize> = Vec::new();
        for (i, (oid, _)) in history.iter().enumerate() {
            let then = fold_at(&self.store, view, vec![oid.clone()]).map_err(told)?;
            let after = self.text_at(&then.reduction, path)?.unwrap_or_default();
            owners = {
                let (old, new) = (lines(&before), lines(&after));
                let mut next = Vec::with_capacity(new.len());
                let mut at = 0;
                for hunk in diff_hunks(&old, &new) {
                    next.extend_from_slice(&owners[at..hunk.start]);
                    next.extend(hunk.lines.iter().map(|_| i));
                    at = hunk.end;
                }
                next.extend_from_slice(&owners[at..]);
                next
            };
            before = after;
        }
        let mut titles: HashMap<&str, Option<String>> = HashMap::new();
        let mut found = Vec::new();
        for (i, line) in lines(&content).into_iter().enumerate() {
            let Some(owner) = owners.get(i).or(owners.last()) else {
                continue;
            };
            let (oid, op) = &history[*owner];
            let title = titles
                .entry(&op.intent_oid)
                .or_insert_with(|| self.title(&op.intent_oid).filter(|t| !t.is_empty()));
            let mut row = origin(oid, op, title.as_deref())?;
            row.insert("line".to_owned(), json!(i + 1));
            row.insert("text".to_owned(), json!(line));
            found.push(Json::Object(row));
        }
        Ok(Json::Array(found))
    }

    /// The file at `path` as text.
    fn text_at(&self, r: &Reduction, path: &str) -> Result<Option<String>, Failure> {
        let content = file_content(&self.store, r, path).map_err(told)?;
        Ok(content.map(|c| String::from_utf8_lossy(&c).into_owned()))
    }

    /// The paths that differ between two views, and how the files do if `patches` are asked for:
    /// all of them, or only the one of a path.
    pub fn diff(
        &mut self,
        a: &str,
        b: &str,
        patches: Option<Option<&str>>,
    ) -> Result<Json, Failure> {
        let (a, b) = (self.fold(a)?.reduction, self.fold(b)?.reduction);
        let mut added: Vec<&String> = Vec::new();
        let mut modified: Vec<&String> = Vec::new();
        for (path, oid) in &b.tree {
            match a.tree.get(path) {
                None => added.push(path),
                Some(was) if was != oid => modified.push(path),
                Some(_) => (),
            }
        }
        let gone = |p: &&String| !b.tree.contains_key(*p);
        let mut removed: Vec<&String> = a.tree.keys().filter(gone).collect();
        for paths in [&mut added, &mut removed, &mut modified] {
            paths.sort_by(|a, b| cmp_utf16(a, b));
        }
        let mut answer = json!({ "added": added, "removed": removed, "modified": modified });
        if let Some(only) = patches {
            let mut changed = [added, removed, modified].concat();
            changed.sort_by(|a, b| cmp_utf16(a, b));
            changed.retain(|p| only.is_none_or(|only| only == *p));
            let mut patches = Vec::new();
            for path in changed {
                let old = self.text_at(&a, path)?.unwrap_or_default();
                let new = self.text_at(&b, path)?.unwrap_or_default();
                patches.push(json!({ "path": path, "patch": patch(&old, &new) }));
            }
            answer["patches"] = Json::Array(patches);
        }
        Ok(answer)
    }

    /// What people decided about `key` before.
    pub fn decisions(&self, key: &str) -> Result<Vec<Json>, Failure> {
        let id = conflict_id_for(key);
        let mut found = Vec::new();
        for d in self.all("decision")? {
            let about = d.str_field("conflictId");
            if about != Some(&id) && about != Some(key) {
                continue;
            }
            let by = d.get("decidedBy").and_then(|by| by.str_field("id"));
            let mut row = picked(&d, &["reason", "futurePolicy"])?;
            row.insert("decidedBy".to_owned(), json!(by));
            found.push(Json::Object(row));
        }
        Ok(found)
    }

    /// What people said in decisions that is to be done from then on.
    pub fn policies(&self) -> Result<Vec<String>, Failure> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for d in self.all("decision")? {
            let policy = d.str_field("futurePolicy").filter(|p| !p.is_empty());
            if let Some(policy) = policy.filter(|p| seen.insert((*p).to_owned())) {
                found.push(policy.to_owned());
            }
        }
        Ok(found)
    }

    /// What is needed to repair `ops`, whose validation failed.
    pub fn repair(&self, ops: &[String]) -> Result<Json, Failure> {
        let is_about = |o: &Value, field: &str| match o.get(field) {
            Some(Value::Arr(of)) => {
                let mut of = of.iter().filter_map(Value::as_str);
                of.any(|o| ops.iter().any(|op| op == o))
            }
            _ => false,
        };
        let mut failed = Vec::new();
        for oid in ops {
            let op = self.store.get(oid).map_err(told)?;
            let inner = |of: &str, field: &str| {
                let of = op.get(of).and_then(|o| o.str_field(field));
                of.map(str::to_owned)
            };
            let target = |field: &str| inner("target", field).unwrap_or_default();
            let mut row = json!({
                "oid": oid,
                "purpose": op.str_field("declaredPurpose"),
                "target": format!("{}:{}", target("entityKind"), target("entityId")),
            });
            if let Some(path) = inner("body", "path") {
                row["path"] = json!(path);
            }
            failed.push(row);
        }
        let mut failures = Vec::new();
        let mut kinds: Vec<String> = Vec::new();
        for e in self.all("evidence")? {
            if e.str_field("result") != Some("fail") || !is_about(&e, "forOps") {
                continue;
            }
            let mut row = picked(&e, &["kind", "result", "command"])?;
            if let Some(detail) = e.str_field("detail") {
                row.insert("detail".to_owned(), json!(cut(detail, 1500)));
            }
            let kind = e.str_field("kind").unwrap_or_default().to_owned();
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
            failures.push(Json::Object(row));
        }
        let mut related = Vec::new();
        for d in self.all("decision")? {
            if is_about(&d, "chosenOps") || is_about(&d, "rejectedOps") {
                related.push(Json::Object(picked(
                    &d,
                    &["oid", "reason", "futurePolicy"],
                )?));
            }
        }
        let suggestion = if failures.is_empty() {
            "No failing evidence found for these ops.".to_owned()
        } else {
            let more = match related.is_empty() {
                true => "",
                false => " Respect the related prior decision(s).",
            };
            format!(
                "Fix the {} failure(s) by appending a new operation; do not hide or rewrite the \
                 failing op. Re-run the same checks.{more}",
                kinds.join(", ")
            )
        };
        Ok(json!({
            "failedOps": failed, "failures": failures, "relatedDecisions": related,
            "suggestion": suggestion,
        }))
    }

    /// The content of a blob as it is stored: that of an evicted one is what was put in its place.
    pub fn blob(&self, blob: &Value) -> Result<Vec<u8>, Failure> {
        let chunks = match blob.get("chunks") {
            Some(Value::Arr(chunks)) if blob.get("chunked") == Some(&Value::Bool(true)) => chunks,
            _ => {
                return Ok(base64::decode_lenient(
                    blob.str_field("data").unwrap_or_default(),
                ));
            }
        };
        let mut all = Vec::new();
        for chunk in chunks.iter().filter_map(Value::as_str) {
            all.extend(self.blob(&self.store.get(chunk).map_err(told)?)?);
        }
        Ok(all)
    }

    /// The rules of a view as they are stored.
    pub fn protection(&self, view: &str) -> Result<Json, Failure> {
        match rules_of(&self.store, view).map_err(told)? {
            Some(rules) => to_json(&rules.rules),
            None => Ok(Json::Null),
        }
    }

    /// The role that a root gave `actor` with a key that is still in use.
    pub fn role(&self, actor: &str) -> Result<RoleName, Failure> {
        let all = memberships(&self.store).map_err(told)?;
        let rooted = || all.iter().filter(|m| m.root.is_some());
        let is_revoked = |key| rooted().any(|m| m.revokes && m.key == key);
        let mut best = RoleName::Reader;
        for m in rooted().filter(|m| !m.revokes && m.actor == actor) {
            let role = RoleName::KNOWN.iter().find(|r| json!(r) == json!(m.role));
            let role = role.filter(|r| role_weight(r) > role_weight(&best));
            if let Some(role) = role.filter(|_| m.key.is_some() && !is_revoked(m.key)) {
                best = role.clone();
            }
        }
        Ok(best)
    }

    /// The last thing that each reviewer said about a checkpoint and signed.
    pub fn approvals(&self, checkpoint: &str) -> Result<Vec<Json>, Failure> {
        Trust::load(&self.store).map_err(told)?;
        let admins = Admins::load(&self.store).map_err(told)?;
        let mut said: Vec<(String, String, Value)> = Vec::new();
        for a in self.all("approval")? {
            let oid = a.str_field("oid").unwrap_or_default().to_owned();
            if a.str_field("checkpointOid") == Some(checkpoint)
                && admins.vouched(&oid, &a, &RoleName::Reviewer)
            {
                said.push((
                    a.str_field("createdAt").unwrap_or_default().to_owned(),
                    oid,
                    a,
                ));
            }
        }
        said.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        let mut last = Map::new();
        for (.., a) in &said {
            let by = a.str_field("by").unwrap_or_default().to_owned();
            last.insert(by, json!(a.str_field("verdict")));
        }
        let row = |(by, verdict): (String, Json)| json!({ "by": by, "verdict": verdict });
        Ok(last.into_iter().map(row).collect())
    }
}

/// Which operation something is from.
fn origin(oid: &str, op: &Operation, title: Option<&str>) -> Result<Map<String, Json>, Failure> {
    let mut row = Map::from_iter([
        ("op".to_owned(), json!(oid)),
        ("actor".to_owned(), to_json(&op.actor)?),
        ("purpose".to_owned(), json!(op.declared_purpose)),
        ("at".to_owned(), json!(op.created_at)),
    ]);
    if let Some(title) = title {
        row.insert("intentTitle".to_owned(), json!(title));
    }
    Ok(row)
}

/// The `fields` that `object` has.
fn picked(object: &Value, fields: &[&str]) -> Result<Map<String, Json>, Failure> {
    let mut row = Map::new();
    for field in fields {
        if let Some(value) = object.get(field) {
            row.insert((*field).to_owned(), to_json(value)?);
        }
    }
    Ok(row)
}

/// The first `max` units of `text` as the reference counts them, and how many more there are.
fn cut(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    match units.len().checked_sub(max) {
        None | Some(0) => text.to_owned(),
        Some(more) => format!(
            "{}… (+{more} chars)",
            String::from_utf16_lossy(&units[..max])
        ),
    }
}

/// The lines of `text`. A line break at its end does not start another one.
pub fn lines(text: &str) -> Vec<&str> {
    match text.strip_suffix('\n').unwrap_or(text) {
        "" if text.is_empty() => Vec::new(),
        body => body.split('\n').collect(),
    }
}

/// How `b` differs from `a`, with three lines around each change.
fn patch(a: &str, b: &str) -> String {
    const AROUND: usize = 3;
    let (a, b) = (lines(a), lines(b));
    let hunks = diff_hunks(&a, &b);
    let near = |x: &avcs_reducer::merge3::Hunk, y: &avcs_reducer::merge3::Hunk| {
        y.start - x.end <= AROUND * 2
    };
    let mut out = String::new();
    for group in hunks.chunk_by(near) {
        let from = group[0].start.saturating_sub(AROUND);
        let to = a.len().min(group[group.len() - 1].end + AROUND);
        let mut body = String::new();
        let (mut at, mut new) = (from, 0);
        let mut write = |sign: char, lines: &[&str]| {
            for line in lines {
                body.push(sign);
                body.push_str(line);
                body.push('\n');
            }
            new += if sign == '-' { 0 } else { lines.len() };
        };
        for hunk in group {
            write(' ', &a[at..hunk.start]);
            write('-', &a[hunk.start..hunk.end]);
            write('+', &hunk.lines);
            at = hunk.end;
        }
        write(' ', &a[at..to]);
        let from = from + 1;
        out.push_str(&format!(
            "@@ -{from},{} +{from},{new} @@\n{body}",
            to + 1 - from
        ));
    }
    out
}
