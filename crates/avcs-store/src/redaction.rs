//! Evicting a blob's bytes while keeping its oid valid.

use avcs_core::{Value, base64};
use avcs_objects::{AnyObject, Blob};

use crate::membership::Admins;
use crate::{ObjectStore, StoreError};

fn stub(text: String) -> Blob {
    Blob {
        data: base64::encode(text.as_bytes()),
        encoding: "base64".into(),
        redacted: Some(true),
        oid: None,
        sig: None,
        chunked: None,
        chunks: None,
        redaction_oid: None,
        undo_oid: None,
        extra: Default::default(),
    }
}

/// What replaces a redacted blob. Derived from the redaction alone, so replicas converge.
pub fn redacted_stub(reason: &str, redaction_oid: &str) -> Blob {
    Blob {
        redaction_oid: Some(redaction_oid.to_owned()),
        ..stub(format!("[REDACTED: {reason}]"))
    }
}

/// What replaces a blob evicted by a local `undo --purge`. It never propagates.
pub fn purged_stub(reason: &str, undo_oid: &str) -> Blob {
    Blob {
        undo_oid: Some(undo_oid.to_owned()),
        ..stub(format!("[PURGED: {reason}]"))
    }
}

/// The undo that purged this blob. Such a stub must never be written out as file content;
/// `redacted` does not tell, because both kinds of stub set it.
pub fn purge_tombstone_of(blob: &Blob) -> Option<&str> {
    blob.undo_oid.as_deref()
}

/// Whether `oid` has the form every blob oid has: `blob_` and 32 lowercase hex digits.
fn is_blob_oid(oid: &str) -> bool {
    oid.strip_prefix("blob_")
        .is_some_and(|h| h.len() == 32 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// What [`apply_redactions`] did.
#[derive(Debug, Clone)]
pub struct Redactions {
    /// How many blobs changed.
    pub applied: usize,
    /// Redactions left out because the stored copy is not signed by the admin it names. Their
    /// blobs are as they were: with their content, evicted earlier, or missing.
    ///
    /// `admins` tells whether anybody is an admin. If a membership or a root key is added, or the
    /// key that signed the stored copy is revoked, get these redactions again from where they came from: another copy of the same redaction may
    /// have been signed by an admin, and it is stored in place of this one once that can be
    /// checked.
    pub refused: Vec<String>,
    /// The admins the redactions were checked against.
    pub admins: Admins,
}

/// Apply every redaction in the store to its blob. Repeating the call changes nothing.
///
/// Only redactions signed by an admin count, so in a store without memberships none does;
/// [`Admins::load`] says who is an admin.
///
/// A writer that was killed may have left the original in a temporary file. Call
/// [`ObjectStore::remove_leftovers`] afterwards, and again for as long as it says so.
pub fn apply_redactions(store: &ObjectStore) -> Result<Redactions, StoreError> {
    let admins = Admins::load(store)?;
    let mut applied = 0;
    let mut refused = Vec::new();
    for oid in store.list_oids(Some("redaction"))? {
        let red = store.get(&oid)?;
        let (Some(blob_oid), Some(reason)) = (red.str_field("blobOid"), red.str_field("reason"))
        else {
            continue;
        };
        let authorized = red
            .str_field("by")
            .is_some_and(|by| admins.signed(by, "redaction", &red));
        if !authorized {
            refused.push(oid);
            continue;
        }
        // The target is a peer's claim. One that is not a blob oid is skipped, so that it
        // cannot keep the other redactions from being applied.
        if !is_blob_oid(blob_oid) {
            continue;
        }
        if store.has(blob_oid)? {
            let current = match store.get(blob_oid) {
                Ok(v) => v,
                // Unreadable bytes still have to be evicted.
                Err(StoreError::Corrupt { .. }) => Value::Null,
                Err(e) => return Err(e),
            };
            if current.get("redacted").and_then(Value::as_bool) == Some(true)
                && current.str_field("redactionOid") == Some(&oid)
            {
                continue;
            }
        }
        let stub = AnyObject::from(redacted_stub(reason, &oid)).to_value()?;
        store.overwrite_at(blob_oid, &stub)?;
        applied += 1;
    }
    Ok(Redactions {
        applied,
        refused,
        admins,
    })
}
