use std::collections::{BTreeSet, HashSet};

use avcs_core::{Value, compute_oid};
use serde::Serialize;

use crate::oid::has_type;
use crate::store::decode_object;
use crate::{ObjectStore, StoreError};

/// An object whose content does not match its address, or a file that does not belong here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Corrupt {
    /// Where it is stored: the oid. For a file among the objects that is not one, its place in the
    /// objects directory without the extension, and for the index of a pack its file name.
    pub oid: String,
    /// What is wrong.
    pub reason: String,
}

/// The result of an integrity check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FsckReport {
    /// How many objects were read.
    pub objects_checked: usize,
    /// Objects that do not match their address, files among them that are not objects, and pack
    /// indexes that do not fit their pack. The latter two hide no other object.
    pub corrupt: Vec<Corrupt>,
    /// Operations absent from the op-log: real drift, a log reader would skip them.
    pub ops_missing_from_log: Vec<String>,
    /// Objects absent from the object log: drift too, a peer that follows the log would not get
    /// them. A blob evicted before it ever arrived is not one, as only its mark is stored.
    pub objects_missing_from_log: Vec<String>,
    /// Log entries without an object: garbage-collected or lost. Informational.
    pub log_entries_missing_object: Vec<String>,
    /// Objects of which a pack has a better copy than the one that is read: call
    /// [`compare_copies`](ObjectStore::compare_copies). Always empty without root keys, which this
    /// cannot be told without.
    pub outranked: Vec<String>,
    /// Entries added, when the op-log was repaired.
    pub rebuilt: Option<usize>,
    /// Entries added, when the object log was completed.
    pub completed: Option<usize>,
}

impl FsckReport {
    /// No corrupt object, none with a better copy, and nothing missing from the logs.
    pub fn ok(&self) -> bool {
        self.corrupt.is_empty()
            && self.ops_missing_from_log.is_empty()
            && self.objects_missing_from_log.is_empty()
            && self.outranked.is_empty()
    }
}

impl ObjectStore {
    /// Re-derive every object's address and reconcile the logs. Read-only unless `rebuild` is
    /// set, which adds what is missing to the end of each log. Positions in the object log stay
    /// valid; in an op-log that lacks something, damaged lines are repaired as well. Others may
    /// write to the store meanwhile. As in the reference, the returned report describes the state
    /// found, before any rebuild.
    ///
    /// Rebuild after a crash, before syncing: what was being stored then may be in no log yet.
    pub fn fsck(&self, rebuild: bool) -> Result<FsckReport, StoreError> {
        let oids = self.list_oids(None)?;
        let (mut corrupt, mut marks) = (Vec::new(), HashSet::new());
        for oid in &oids {
            // A bad object is a finding; a failing disk is an error.
            let reason = match self.read_raw(oid) {
                Ok(raw) => {
                    let obj = decode_object(&raw, oid);
                    if obj.as_ref().is_ok_and(is_evicted) {
                        marks.insert(oid.as_str());
                    }
                    check(oid, obj)
                }
                Err(StoreError::Corrupt { reason, .. }) => Some(reason),
                Err(e) => return Err(e),
            };
            corrupt.extend(reason.map(|reason| Corrupt {
                oid: oid.clone(),
                reason,
            }));
        }
        let strays = self.strays()?;
        let objects_checked = oids.len() + strays.len();
        corrupt.extend(strays.into_iter().map(|oid| Corrupt {
            oid,
            reason: "not named or placed like an object".into(),
        }));
        corrupt.extend(self.damaged_indexes()?.into_iter().map(|oid| Corrupt {
            oid,
            reason: "the index does not fit its pack".into(),
        }));
        let ops: BTreeSet<String> = oids
            .iter()
            .filter(|o| has_type(o, "operation"))
            .cloned()
            .collect();
        let logged: BTreeSet<String> = self.read_op_log()?.into_iter().map(|e| e.oid).collect();
        let ops_missing_from_log: Vec<_> = ops.difference(&logged).cloned().collect();
        let rebuilt = if rebuild && !ops_missing_from_log.is_empty() {
            Some(self.repair_op_log()?)
        } else {
            None
        };
        let logged_objects = self.logged_objects()?;
        let mut objects_missing_from_log: Vec<String> = match &logged_objects {
            // Written whole when it is first read.
            None => Vec::new(),
            Some(logged) => oids
                .iter()
                .filter(|o| !logged.contains(*o) && !marks.contains(o.as_str()))
                .cloned()
                .collect(),
        };
        objects_missing_from_log.sort();
        let completed = if rebuild && !objects_missing_from_log.is_empty() {
            self.complete_obj_log(&objects_missing_from_log)?;
            Some(objects_missing_from_log.len())
        } else {
            None
        };
        Ok(FsckReport {
            objects_checked,
            corrupt,
            log_entries_missing_object: logged.difference(&ops).cloned().collect(),
            ops_missing_from_log,
            objects_missing_from_log,
            outranked: self.outranked()?,
            rebuilt,
            completed,
        })
    }
}

/// Whether `obj` marks a blob whose content was evicted.
fn is_evicted(obj: &Value) -> bool {
    obj.str_field("type") == Some("blob")
        && obj.get("redacted").and_then(Value::as_bool) == Some(true)
}

/// Why what is stored at `oid` does not belong there, or `None` if it does.
fn check(oid: &str, obj: Result<Value, StoreError>) -> Option<String> {
    let obj = match obj {
        Ok(v) => v,
        Err(e) => return Some(e.to_string()),
    };
    let kind = obj.str_field("type").unwrap_or("undefined");
    if is_evicted(&obj) {
        return None; // the sanctioned overwrite
    }
    match obj.as_obj().map(|m| compute_oid(kind, m)) {
        Some(Ok(actual)) if actual == oid => None,
        Some(Ok(actual)) => Some(format!("content hashes to {actual}")),
        Some(Err(e)) => Some(format!("unhashable content: {e}")),
        None => Some("not an object".into()),
    }
}
