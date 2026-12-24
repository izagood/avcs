use std::collections::BTreeSet;

use avcs_core::compute_oid;
use serde::Serialize;

use crate::store::decode_object;
use crate::{ObjectStore, StoreError};

/// An object whose content does not match its address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Corrupt {
    /// Where it is stored.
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
    /// Objects that do not match their address.
    pub corrupt: Vec<Corrupt>,
    /// Operations absent from the op-log: real drift, a log reader would skip them.
    pub ops_missing_from_log: Vec<String>,
    /// Log entries without an object: garbage-collected or lost. Informational.
    pub log_entries_missing_object: Vec<String>,
    /// Entries written, when the op-log was rebuilt.
    pub rebuilt: Option<usize>,
}

impl FsckReport {
    /// No corrupt object, and no operation missing from the op-log.
    pub fn ok(&self) -> bool {
        self.corrupt.is_empty() && self.ops_missing_from_log.is_empty()
    }
}

impl ObjectStore {
    /// Re-derive every object's address and reconcile the op-log. Read-only unless `rebuild`
    /// is set, which rewrites a drifted op-log. As in the reference, the returned report
    /// describes the state found, before any rebuild.
    pub fn fsck(&self, rebuild: bool) -> Result<FsckReport, StoreError> {
        let oids = self.list_oids(None)?;
        let mut corrupt = Vec::new();
        for oid in &oids {
            // A bad object is a finding; a failing disk is an error.
            let reason = match self.read_raw(oid) {
                Ok(raw) => check(oid, &raw),
                Err(StoreError::Corrupt { reason, .. }) => Some(reason),
                Err(StoreError::InvalidOid(_)) => Some("file name is not an oid".into()),
                Err(e) => return Err(e),
            };
            corrupt.extend(reason.map(|reason| Corrupt {
                oid: oid.clone(),
                reason,
            }));
        }
        let ops: BTreeSet<String> = oids
            .iter()
            .filter(|o| o.starts_with("operation_"))
            .cloned()
            .collect();
        let logged: BTreeSet<String> = self.read_op_log()?.into_iter().map(|e| e.oid).collect();
        let ops_missing_from_log: Vec<_> = ops.difference(&logged).cloned().collect();
        let rebuilt = if rebuild && !ops_missing_from_log.is_empty() {
            Some(self.rebuild_op_log()?)
        } else {
            None
        };
        Ok(FsckReport {
            objects_checked: oids.len(),
            corrupt,
            log_entries_missing_object: logged.difference(&ops).cloned().collect(),
            ops_missing_from_log,
            rebuilt,
        })
    }
}

/// Why the bytes stored at `oid` do not belong there, or `None` if they do.
fn check(oid: &str, raw: &[u8]) -> Option<String> {
    let obj = match decode_object(raw, oid) {
        Ok(v) => v,
        Err(e) => return Some(e.to_string()),
    };
    let kind = obj.str_field("type").unwrap_or("undefined");
    if kind == "blob" && obj.get("redacted").and_then(|r| r.as_bool()) == Some(true) {
        return None; // the sanctioned overwrite
    }
    match obj.as_obj().map(|m| compute_oid(kind, m)) {
        Some(Ok(actual)) if actual == oid => None,
        Some(Ok(actual)) => Some(format!("content hashes to {actual}")),
        Some(Err(e)) => Some(format!("unhashable content: {e}")),
        None => Some("not an object".into()),
    }
}
