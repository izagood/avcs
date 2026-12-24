//! Evicting a blob's bytes while keeping its oid valid.

use std::collections::HashMap;

use avcs_core::identity::verify_message;
use avcs_core::{Value, base64};
use avcs_objects::{AnyObject, Blob, RoleName};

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

/// Apply every redaction in the store to its blob; returns how many blobs changed.
///
/// Once memberships exist, only redactions signed by a current admin count — otherwise a
/// forged one could evict somebody else's content. Repeating the call changes nothing.
pub fn apply_redactions(store: &ObjectStore) -> Result<usize, StoreError> {
    let mut governed = false;
    let mut admins: HashMap<String, String> = HashMap::new();
    for m in store.list(Some("membership"))? {
        let m = m?;
        governed = true; // even a membership that cannot be read turns governance on
        if let Ok(AnyObject::Membership(m)) = AnyObject::from_value(&m)
            && m.revoked_at.is_none_or(|t| t.is_empty())
            && m.role == RoleName::Admin
        {
            admins.insert(m.actor_id, m.public_key);
        }
    }

    let mut applied = 0;
    for oid in store.list_oids(Some("redaction"))? {
        let red = store.get(&oid)?;
        let (Some(blob_oid), Some(reason)) = (red.str_field("blobOid"), red.str_field("reason"))
        else {
            continue;
        };
        let authorized = || {
            let key = admins.get(red.str_field("by")?)?;
            let sig = red.get("sig")?.str_field("sig")?;
            Some(verify_message(key, &oid, sig))
        };
        if governed && authorized() != Some(true) {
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
    Ok(applied)
}
