//! Taking operations out of a view again, as long as nobody else has them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::time::Duration;

use avcs_core::Value;
use avcs_objects::{AnyObject, Operation};
use avcs_store::lock::LockOptions;
use avcs_store::redaction::purged_stub;
use avcs_store::{ObjectStore, StoreError};
use serde_json::json;

use crate::RepoError;
use crate::gc::name_all;
use crate::read::{Contents, Source, get_view, read_typed};
use crate::view::{FoldOptions, fold_view};
use crate::write::{WriteError, Writer};

/// Which hubs accepted an operation. Whoever pushes writes it.
const PUSHED: &str = "pushed-ops.json";

/// What to undo.
#[derive(Debug, Clone, Copy)]
pub enum Undoing<'a> {
    /// These operations.
    Operations(&'a [String]),
    /// All of the last commit that was made in the view itself, or in this workspace over it. What
    /// a line or a workspace has from its base is not its own.
    Last {
        /// The workspace.
        workspace: Option<&'a str>,
    },
}

/// What an undo has done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undone {
    /// The record of it, unless there was nothing left to do.
    pub undo: Option<String>,
    /// The operations that the view does not have any more.
    pub excluded: Vec<String>,
    /// Those that it did not have before.
    pub already: Vec<String>,
    /// The blobs whose bytes are gone since.
    pub purged: Vec<String>,
    /// The blobs that these operations have and that stay, because something else has them, too.
    pub retained: Vec<String>,
}

/// Is told the oid of an operation and the content that it has, before that is evicted.
pub type Evicting<'a> = &'a mut dyn FnMut(&str, &[u8]);

/// How old a temporary file has to be for nobody to be writing it any more.
const LEFT_BEHIND: Duration = Duration::from_secs(60 * 60);

impl Writer<'_> {
    /// Leave operations out of `view` from now on, and record that `by` did so and why. They stay in
    /// the repository, as do their contents. What was put here before is [flushed](Self::flush)
    /// first, and so is this.
    ///
    /// Nothing is done if one of them was pushed to a hub, or if that cannot be told: others may
    /// have it, and build on it.
    pub fn undo(
        &mut self,
        view: &str,
        what: Undoing,
        by: &str,
        reason: Option<&str>,
    ) -> Result<Undone, WriteError> {
        self.leave_out(view, what, by, reason, None)
    }

    /// [`undo`](Self::undo), and evict the contents of these operations that nothing else has. That
    /// cannot be taken back. `leaving` gets each of them first.
    ///
    /// Operations that were undone before are fine, so this can be done after all to them, and again
    /// if it did not come to its end. Nothing is done if one of them is in another view, which could
    /// not be shown any more, or if an object cannot be read, as that may name any content.
    ///
    /// Whoever commits the same content at this very time may be left without it.
    pub fn purge(
        &mut self,
        view: &str,
        what: Undoing,
        by: &str,
        reason: Option<&str>,
        leaving: Evicting,
    ) -> Result<Undone, WriteError> {
        self.leave_out(view, what, by, reason, Some(leaving))
    }

    fn leave_out(
        &mut self,
        view: &str,
        what: Undoing,
        by: &str,
        reason: Option<&str>,
        purge: Option<Evicting>,
    ) -> Result<Undone, WriteError> {
        self.flush()?;
        // Two at once must not lose what the other has left out.
        let name = format!("undo:{view}");
        let _alone = self.store.lock(&name, &LockOptions::default())?;
        let mut targets = match what {
            Undoing::Operations(oids) => oids.to_vec(),
            Undoing::Last { workspace } => last_commit(self.store, view, workspace)?,
        };
        let mut seen = BTreeSet::new();
        targets.retain(|oid| seen.insert(oid.clone()));
        for oid in &targets {
            read_typed::<Operation>(Source::new(self.store), oid, "operation")?;
        }
        refuse_pushed(self.store, &targets)?;

        let old = get_view(self.store, view)?;
        let mut left_out = old.query.exclude_ops.clone().unwrap_or_default();
        let (already, excluded): (Vec<_>, Vec<_>) = targets
            .iter()
            .cloned()
            .partition(|oid| left_out.contains(oid));
        let is_purge = purge.is_some();
        let contents = match purge {
            Some(leaving) => {
                refuse_shown(self.store, view, &targets)?;
                let contents = Evictable::of(self.store, &targets)?;
                contents.tell(self.store, &targets, leaving)?;
                contents
            }
            None => Evictable::default(),
        };
        if excluded.is_empty() && contents.blobs.is_empty() {
            if is_purge {
                scrub(self.store)?;
            }
            return Ok(Undone {
                already,
                retained: contents.retained,
                ..Undone::default()
            });
        }
        let view_oid = match excluded.is_empty() {
            true => old.oid,
            false => {
                left_out.extend(excluded.iter().cloned());
                let mut query = old.query;
                query.exclude_ops = Some(left_out);
                Some(self.view(view, query, old.oid)?)
            }
        };
        let mut record = json!({
            "type": "undo", "view": view, "ops": excluded, "viewOid": view_oid, "by": by,
            "createdAt": self.now(),
        });
        if let Some(reason) = reason {
            record["reason"] = reason.into();
        }
        let mut purged = contents.blobs.clone();
        purged.sort();
        if !purged.is_empty() {
            record["purged"] = purged.clone().into();
        }
        let undo = self.put_value(&Value::from(record))?;
        // First the record: if this ends in between, doing it again evicts the rest. The other way
        // round, nothing would tell why the bytes are gone.
        self.flush()?;
        if is_purge {
            let stub = purged_stub(reason.unwrap_or("local undo --purge"), &undo);
            let stub = AnyObject::from(stub).to_value()?;
            for blob in &contents.blobs {
                self.store.overwrite_at(blob, &stub)?;
            }
            scrub(self.store)?;
        }
        Ok(Undone {
            undo: Some(undo),
            excluded,
            already,
            purged,
            retained: contents.retained,
        })
    }
}

/// What becomes of the blobs of some operations.
#[derive(Default)]
struct Evictable {
    /// Those to evict. What a content consists of comes before it, since it alone tells what that
    /// is.
    blobs: Vec<String>,
    /// Those that something else has as well.
    retained: Vec<String>,
}

impl Evictable {
    /// What `targets` have, unless any other object or a ref names it. Their base is not theirs. That
    /// it was evicted, or is to be, does not count as naming it.
    fn of(store: &ObjectStore, targets: &[String]) -> Result<Self, WriteError> {
        let mut own = BTreeSet::new();
        for oid in targets {
            let op: Operation = read_typed(Source::new(store), oid, "operation")?;
            own.extend(op.body.blob_oid.filter(|oid| !oid.is_empty()));
        }
        let mut parts = Vec::new();
        for oid in &own {
            parts.extend(parts_of(store, oid)?);
        }
        let mut named: HashSet<String> = store.list_refs()?.into_values().collect();
        for oid in store.list_oids(None)? {
            let kind = oid.split('_').next().unwrap_or_default();
            match kind {
                "undo" | "redaction" => {}
                "blob" if parts.is_empty() || own.contains(&oid) => {}
                "blob" => named.extend(parts_of(store, &oid)?),
                _ if targets.contains(&oid) => {}
                _ => name_all(&store.get(&oid)?, &mut named),
            }
        }
        // Those that stay need their parts.
        for oid in own
            .iter()
            .filter(|oid| named.contains(*oid))
            .cloned()
            .collect::<Vec<_>>()
        {
            named.extend(parts_of(store, &oid)?);
        }
        let mut found = Self::default();
        let mut seen = HashSet::new();
        for oid in parts.into_iter().chain(own) {
            if !seen.insert(oid.clone()) {
                continue;
            }
            if named.contains(&oid) {
                found.retained.push(oid);
            } else if store.has(&oid)? && !is_evicted(&store.get(&oid)?) {
                found.blobs.push(oid);
            }
        }
        found.retained.sort();
        Ok(found)
    }

    /// Give `leaving` what is evicted, by operation.
    fn tell(
        &self,
        store: &ObjectStore,
        targets: &[String],
        leaving: Evicting,
    ) -> Result<(), WriteError> {
        for oid in targets {
            let source = Source::new(store);
            let op: Operation = read_typed(source, oid, "operation")?;
            let Some(blob) = op.body.blob_oid.filter(|blob| self.blobs.contains(blob)) else {
                continue;
            };
            let parts = parts_of(store, &blob)?;
            let mut is_whole = true;
            for part in &parts {
                is_whole &= store.has(part)? && !is_evicted(&store.get(part)?);
            }
            if is_whole {
                leaving(oid, &Contents::default().content(source, &blob)?);
            }
        }
        Ok(())
    }
}

pub(crate) fn is_evicted(blob: &Value) -> bool {
    blob.get("redacted").and_then(Value::as_bool) == Some(true)
}

/// The blobs that the content `oid` consists of, if it is here and is not in one piece.
pub(crate) fn parts_of(store: &ObjectStore, oid: &str) -> Result<Vec<String>, WriteError> {
    let mut parts = HashSet::new();
    if store.has(oid)?
        && let Some(chunks) = store.get(oid)?.get("chunks")
    {
        name_all(chunks, &mut parts);
    }
    Ok(parts.into_iter().collect())
}

/// Remove what may have a copy of an evicted content: the cache of folded views, and the files of
/// writers that were killed.
pub(crate) fn scrub(store: &ObjectStore) -> Result<(), WriteError> {
    let kept = store.root().join("snapshot");
    match fs::remove_dir_all(&kept) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(StoreError::Io {
                path: kept,
                source: e,
            }
            .into());
        }
        _ => {}
    }
    _ = store.remove_leftovers(LEFT_BEHIND)?;
    Ok(())
}

/// Fails if any view but `view` has one of these operations.
fn refuse_shown(store: &ObjectStore, view: &str, oids: &[String]) -> Result<(), WriteError> {
    for name in store.list_refs()?.keys() {
        let Some(other) = name.strip_prefix("view:").filter(|other| *other != view) else {
            continue;
        };
        let fold = fold_view(store, other, &FoldOptions::default())?;
        if let Some(oid) = oids
            .iter()
            .find(|o| fold.reduction.statuses.contains_key(*o))
        {
            return Err(WriteError::InOtherView {
                operation: oid.clone(),
                view: other.to_owned(),
            });
        }
    }
    Ok(())
}

fn refuse_pushed(store: &ObjectStore, oids: &[String]) -> Result<(), WriteError> {
    let Some(raw) = store.read_aux(PUSHED)? else {
        return Ok(());
    };
    let pushed: BTreeMap<String, Vec<String>> =
        serde_json::from_slice(&raw).map_err(|e| RepoError::malformed(PUSHED, e))?;
    let gone: Vec<&String> = oids.iter().filter(|o| pushed.contains_key(*o)).collect();
    let Some(first) = gone.first() else {
        return Ok(());
    };
    let hubs: BTreeSet<&String> = gone.iter().flat_map(|o| &pushed[*o]).collect();
    Err(WriteError::Pushed {
        count: gone.len(),
        first: first.to_string(),
        hubs: hubs.into_iter().cloned().collect(),
    })
}

/// The operations of the session that has the last one. A commit has a session of its own.
fn last_commit(
    store: &ObjectStore,
    view: &str,
    workspace: Option<&str>,
) -> Result<Vec<String>, WriteError> {
    let options = FoldOptions {
        workspace: workspace.map(str::to_owned),
        include_statuses: None,
    };
    let fold = fold_view(store, view, &options)?;
    let mut own = Vec::new();
    for oid in fold.reduction.statuses.keys() {
        let op: Operation = read_typed(Source::new(store), oid, "operation")?;
        let is_own = match workspace {
            Some(workspace) => op.workspace.as_deref() == Some(workspace),
            None => view == "main" || op.line.as_deref() == Some(view),
        };
        if is_own {
            own.push((op.lamport, oid.clone(), op.session_oid));
        }
    }
    own.sort();
    let Some((_, _, session)) = own.last().cloned() else {
        return Err(WriteError::NothingToUndo(match (workspace, view) {
            (Some(workspace), _) => format!("workspace {workspace}"),
            (None, "main") => view.to_owned(),
            (None, line) => format!("line {line}"),
        }));
    };
    own.retain(|(_, _, of)| *of == session);
    Ok(own.into_iter().map(|(_, oid, _)| oid).collect())
}
