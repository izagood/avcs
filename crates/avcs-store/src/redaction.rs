//! Evicting a blob's bytes while keeping its oid valid.

use std::collections::BTreeMap;

use avcs_core::{Value, base64};
use avcs_objects::{AnyObject, Blob};

use crate::condition::{Condition, condition};
use crate::membership::{Admins, Roster};
use crate::oid::{has_type, is_oid};
use crate::store::decode_object;
use crate::unread::{Checked, Unread};
use crate::{Corrupt, Listed, ObjectStore, StoreError};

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

/// What [`apply_redactions`] did.
///
/// Every redaction in the store is applied, or is in one of `refused`, `damaged`, `foreign` and
/// `invalid`. The blobs of those are as they were: with their content, evicted earlier, or missing.
#[derive(Debug, Clone)]
pub struct Redactions {
    /// How many blobs changed.
    pub applied: usize,
    /// How many of them still had their content.
    pub evicted: usize,
    /// Redactions left out because the stored copy is not signed by the admin it names.
    ///
    /// `admins` tells whether anybody is an admin. If a membership or a root key is added, or the
    /// key that signed the stored copy is revoked, get these redactions again from where they came from: another copy of the same redaction may
    /// have been signed by an admin, and it is stored in place of this one once that can be
    /// checked.
    pub refused: Vec<String>,
    /// Redactions left out because the stored copy is damaged. **Content that was to be evicted may
    /// still be there.** Get them from a peer again, then call [`apply_redactions`] again.
    ///
    /// Those that are not in their place are here only if an admin signed them, by where they are;
    /// [`fsck`](ObjectStore::fsck) tells about the others.
    pub damaged: Listed<Corrupt>,
    /// Redactions left out because what is stored is not an object to this implementation, though
    /// it is not damaged; the same as in [`FsckReport::foreign`](crate::FsckReport::foreign). No
    /// admin signed them, so they are not known to count. Getting them again does not help.
    pub foreign: Listed<Corrupt>,
    /// Redactions that an admin signed but that do not say what to evict and why: `blobOid` is not
    /// the oid of a blob, or there is no `reason`. An admin has to make another one.
    pub invalid: Listed<Corrupt>,
    /// The admins the redactions were checked against.
    pub admins: Admins,
}

/// Apply every redaction in the store to its blob. Repeating the call changes nothing.
///
/// Only redactions signed by an admin count, so in a store without memberships none does;
/// [`Admins::load`] says who is an admin. If several count for one blob, the one with the greatest
/// oid is applied, whatever order they came in.
///
/// Whether an admin signed a redaction and what it says can be told even if it is not an object
/// to this implementation or is not in its place, so such a one is applied like any other.
///
/// One that cannot be applied does not keep the others from it: [`Redactions`] tells which were
/// left out and why. A failing disk is an error, and so is a damaged membership.
///
/// A writer that was killed may have left the original in a temporary file. Call
/// [`ObjectStore::remove_leftovers`] afterwards, and again for as long as it says so.
///
/// The memberships are read again if one that has an effect comes meanwhile. To do more by the same
/// list, or to read it before taking a lock, use [`Roster::apply_redactions`].
pub fn apply_redactions(store: &ObjectStore) -> Result<Redactions, StoreError> {
    loop {
        if let Some(done) = apply(&Roster::load(store)?)? {
            return Ok(done);
        }
    }
}

impl Roster<'_> {
    /// [`apply_redactions`], going by this list. The memberships it goes by are not read again.
    ///
    /// `None` if the store has another membership with an effect by now, see
    /// [`is_current`](Self::is_current). Nothing was changed then: load the list again. That is
    /// looked at last thing before the first blob changes; one that comes while blobs are being
    /// changed only counts the next time. To rule that out, let nobody store memberships meanwhile.
    pub fn apply_redactions(&self) -> Result<Option<Redactions>, StoreError> {
        apply(self)
    }
}

/// See [`Roster::apply_redactions`].
fn apply(roster: &Roster) -> Result<Option<Redactions>, StoreError> {
    let store = roster.store;
    let mut done = Redactions {
        applied: 0,
        evicted: 0,
        refused: Vec::new(),
        damaged: Listed::default(),
        foreign: Listed::default(),
        invalid: Listed::default(),
        admins: roster.admins().clone(),
    };
    // By blob, the oid of the redaction and its reason.
    let mut evictions: BTreeMap<String, (String, String)> = BTreeMap::new();
    let unread = Unread::new(store, roster.admins());
    let mut found = Vec::new();
    let mut oids = store.list_oids(Some("redaction"))?;
    oids.sort();
    for oid in oids {
        match read(store, &unread, &oid)? {
            Read::Redaction { red, authorized } => match authorized {
                true => found.push((oid, red)),
                false => done.refused.push(oid),
            },
            Read::Damaged(reason) => done.damaged.push(Corrupt { oid, reason }),
            Read::Foreign(reason) => done.foreign.push(Corrupt { oid, reason }),
        }
    }
    for (place, oid, checked) in unread.strays()? {
        match checked {
            Checked::Signed { texts, by_named } if by_named => found.push((oid, texts)),
            Checked::Changed => done.damaged.push(Corrupt {
                oid: place,
                reason: CHANGED.into(),
            }),
            _ => {}
        }
    }
    found.sort_by(|(a, _), (b, _)| a.cmp(b));
    found.dedup_by(|(a, _), (b, _)| a == b);
    for (oid, red) in found {
        match eviction(&red) {
            Ok((blob, reason)) => {
                // The last one is the greatest.
                evictions.insert(blob.to_owned(), (oid, reason.to_owned()));
            }
            Err(reason) => done.invalid.push(Corrupt {
                oid,
                reason: reason.into(),
            }),
        }
    }
    // What is evicted does not come back, so the list has to hold until right before.
    if !roster.is_current()? {
        return Ok(None);
    }
    for (blob, (oid, reason)) in evictions {
        let mut had_content = false;
        if store.has(&blob)? {
            let current = match store.get(&blob) {
                Ok(v) => v,
                // Unreadable bytes still have to be evicted.
                Err(StoreError::Corrupt { .. }) => Value::Null,
                Err(e) => return Err(e),
            };
            had_content = current.get("redacted").and_then(Value::as_bool) != Some(true);
            if !had_content && current.str_field("redactionOid") == Some(&oid) {
                continue;
            }
        }
        let stub = AnyObject::from(redacted_stub(&reason, &oid)).to_value()?;
        store.overwrite_at(&blob, &stub)?;
        done.applied += 1;
        done.evicted += usize::from(had_content);
    }
    Ok(Some(done))
}

/// The reason given for a redaction whose content does not go with the signature of an admin.
pub(crate) const CHANGED: &str = "its content is not what the admin signed";

/// What is stored as a redaction.
enum Read {
    /// The redaction, or at least its fields that are texts, and whether the admin it names signed
    /// it.
    Redaction {
        red: Value,
        authorized: bool,
    },
    Damaged(String),
    Foreign(String),
}

/// Read the redaction `oid`.
fn read(store: &ObjectStore, unread: &Unread, oid: &str) -> Result<Read, StoreError> {
    let raw = match store.read_raw(oid) {
        Ok(raw) => raw,
        Err(StoreError::Corrupt { reason, .. }) => return Ok(Read::Damaged(reason)),
        Err(e) => return Err(e),
    };
    Ok(match condition(oid, &raw) {
        Condition::Good => {
            let red = decode_object(&raw, oid)?;
            Read::Redaction {
                authorized: unread.is_authorized(&red),
                red,
            }
        }
        Condition::Foreign(reason) => match unread.stored(oid, &raw)? {
            Checked::Signed { texts, by_named } => Read::Redaction {
                red: texts,
                authorized: by_named,
            },
            Checked::Changed => Read::Damaged(CHANGED.into()),
            Checked::Unsigned => Read::Foreign(reason.into()),
        },
        Condition::Damaged(reason) => Read::Damaged(reason),
    })
}

/// The blob that `red` says to evict, and the reason it gives.
fn eviction(red: &Value) -> Result<(&str, &str), &'static str> {
    // The target becomes a file name, so it is checked whoever signed it.
    let blob = red
        .str_field("blobOid")
        .filter(|blob| is_oid(blob) && has_type(blob, "blob"))
        .ok_or("`blobOid` is not the oid of a blob")?;
    let reason = red.str_field("reason").ok_or("there is no `reason`")?;
    Ok((blob, reason))
}
