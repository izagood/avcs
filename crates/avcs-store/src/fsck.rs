use std::collections::{BTreeSet, HashSet};

use avcs_core::Value;
use serde::Serialize;

use crate::condition::{Condition, condition, is_evicted, object_in};
use crate::fsio::read_opt;
use crate::membership::{effect, is_revocation};
use crate::oid::{has_type, is_oid, oid_like};
use crate::orphan::Orphan;
use crate::redaction::CHANGED;
use crate::store::{Judge, decode_object};
use crate::unread::{Checked, Unread};
use crate::{Listed, ObjectStore, StoreError};

/// An object whose content does not match its address, or a file that does not belong here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Corrupt {
    /// Where it is stored: the oid. For a file among the objects that is not one, its place in the
    /// objects directory without the extension, and for a pack the file name of its index, or its
    /// own if it has none.
    pub oid: String,
    /// What is wrong.
    pub reason: String,
}

/// A membership without effect: no copy of it has a signature that a root key confirms, or it is
/// [`endorsed`](Self::endorsed) but does not say what it would have to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unverified {
    /// Its address.
    pub oid: String,
    /// Whether it says that a key is revoked, or may say so because it cannot be read. **If so,
    /// the key may still be in use.**
    pub revocation: bool,
    /// Whether a copy has a signature. Unless the membership is [`endorsed`](Self::endorsed), that is
    /// not of any of the root keys: another root made it, or it is not what it was. Without one, the
    /// membership may never have been signed.
    pub signed: bool,
    /// Whether a root key confirms it, but it names no actor or role, or a key that cannot be used.
    /// Getting it again does not help; a root has to make another one.
    pub endorsed: bool,
}

/// The result of an integrity check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FsckReport {
    /// How many objects were read.
    pub objects_checked: usize,
    /// Damage: objects that cannot be read or do not match their address, objects in the wrong
    /// place, whether or not there is another copy in the right one, pack indexes that do not
    /// fit their pack, and packs without an index that have something which is nowhere else.
    pub corrupt: Vec<Corrupt>,
    /// What is not an object to this implementation, but not damaged either: it was stored the way
    /// it is. That is records with a type that is not one or
    /// that nest too deeply, other files among the objects, and pack indexes that name such
    /// records. They hide no object, so they are for a person to know and no reason to stop.
    /// A redaction that an admin signed counts even so, once
    /// [`apply_redactions`](crate::redaction::apply_redactions) is called; if its content is not
    /// what was signed, it is in [`corrupt`](Self::corrupt).
    pub foreign: Listed<Corrupt>,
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
    /// Objects that may have lost their signature; see [`Comparison::lost`](crate::Comparison::lost).
    pub lost: Listed<String>,
    /// Memberships without effect, the same as in
    /// [`Admins::unverified`](crate::membership::Admins::unverified), the revocations with a signature first. This is no
    /// damage that can be told, and older stores have such memberships, so it is no reason to
    /// stop by itself. A person has to decide about each that is a [revocation](Unverified::revocation),
    /// or get it from a peer again: storing a copy that a root signed takes it off this list.
    ///
    /// Always empty without root keys, as nothing can be confirmed and nobody is an admin; see
    /// [`has_roots`](ObjectStore::has_roots).
    pub unverified: Listed<Unverified>,
    /// Records that others can make copies of, and of which no copy here is right, or none can be
    /// checked with what is here. Reading one is an error, so they are as good as not there. That is
    /// no damage: earlier versions stored such copies without a look, and so it is no reason to
    /// stop. Get them from a peer again; a right copy takes the place of the others.
    ///
    /// One of which the copy that is read is damaged is only in [`corrupt`](Self::corrupt).
    pub refused: Listed<Corrupt>,
    /// Entries added, when the op-log was repaired.
    pub rebuilt: Option<usize>,
    /// Entries added, when the object log was completed.
    pub completed: Option<usize>,
}

impl FsckReport {
    /// Whether something is damaged and may be gone. **If so, a server must not take requests.** Get the objects in [`corrupt`](Self::corrupt) and
    /// [`lost`](Self::lost) from a peer again.
    pub fn is_damaged(&self) -> bool {
        !self.corrupt.is_empty() || !self.lost.is_empty()
    }

    /// Nothing is [damaged](Self::is_damaged), no object has a better copy, and nothing is missing
    /// from the logs. What is [`foreign`](Self::foreign), [`unverified`](Self::unverified) or
    /// [`refused`](Self::refused) does not count.
    ///
    /// Without being damaged, a store that is not ok can be put right here: `rebuild` completes the
    /// logs, and [`compare_copies`](ObjectStore::compare_copies) chooses the better copies.
    pub fn ok(&self) -> bool {
        !self.is_damaged()
            && self.ops_missing_from_log.is_empty()
            && self.objects_missing_from_log.is_empty()
            && self.outranked.is_empty()
    }
}

/// The object that `raw`, which is stored as `stray`, is or was, and what is wrong with it. `None` if
/// it is not known to have been one.
///
/// Only something else than storing a record puts an object, or what is left of one, where it is
/// not found. It may be a better copy than the one that is.
pub(crate) fn misplaced(
    stray: &str,
    raw: &[u8],
    unread: Option<&Unread>,
) -> Option<(String, String)> {
    if let Some(oid) = object_in(raw) {
        let reason = format!("{oid} is here instead of in its place");
        return Some((oid, reason));
    }
    let name = stray.rsplit('/').next().unwrap_or(stray);
    let oid = oid_like(name);
    if is_oid(&oid)
        // The record may have been stored under either name.
        && let (Condition::Damaged(reason), Condition::Damaged(_)) =
            (condition(name, raw), condition(&oid, raw))
    {
        return Some((oid, reason));
    }
    let (oid, checked) = unread?.stray(stray, raw)?;
    (checked == Checked::Changed).then(|| (oid, CHANGED.into()))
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
        let (mut corrupt, mut foreign) = (Vec::new(), Listed::default());
        let mut marks = HashSet::new();
        let judge = Judge::new(self);
        // Without admins, no redaction is known to be one that counts. If a membership is damaged,
        // the report has that.
        let unread = judge.admins()?.map(|admins| Unread::new(self, admins));
        let is_changed = |oid: &str, raw: &[u8]| match &unread {
            Some(unread) if has_type(oid, "redaction") => {
                Ok::<_, StoreError>(unread.stored(oid, raw)? == Checked::Changed)
            }
            _ => Ok(false),
        };
        for oid in &oids {
            // A bad object is a finding; a failing disk is an error.
            let reason = match self.read_raw(oid) {
                Ok(raw) => {
                    if decode_object(&raw, oid).as_ref().is_ok_and(is_evicted) {
                        marks.insert(oid.as_str());
                    }
                    match condition(oid, &raw) {
                        Condition::Good => None,
                        Condition::Foreign(_) if is_changed(oid, &raw)? => Some(CHANGED.into()),
                        Condition::Foreign(reason) if !self.is_lost(oid, &raw) => {
                            foreign.push(Corrupt {
                                oid: oid.clone(),
                                reason: reason.into(),
                            });
                            None
                        }
                        Condition::Foreign(reason) => Some(reason.into()),
                        Condition::Damaged(reason) => Some(reason),
                    }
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
        for stray in strays {
            let raw = read_opt(&self.objects_dir().join(format!("{stray}.json")))?;
            let Some(raw) = raw else {
                continue; // deleted meanwhile
            };
            match misplaced(&stray, &raw, unread.as_ref()) {
                Some((_, reason)) => corrupt.push(Corrupt { oid: stray, reason }),
                None => foreign.push(Corrupt {
                    oid: stray,
                    reason: "not named or placed like an object".into(),
                }),
            }
        }
        corrupt.extend(self.damaged_indexes()?.into_iter().map(|oid| Corrupt {
            oid,
            reason: "the index does not fit its pack".into(),
        }));
        for oid in self.orphans()? {
            if self.look_at_orphan(&judge, &oid)? == Orphan::Unique {
                let reason = "the pack has no index, and something in it is nowhere else".into();
                corrupt.push(Corrupt { oid, reason });
            }
        }
        for oid in self.foreign_indexes()? {
            let reason = "the index names something that is not an object".into();
            foreign.push(Corrupt { oid, reason });
        }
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
        let (outranked, lost) = self.outranked_and_lost()?;
        let unverified = self.unverified_memberships(&judge, &oids)?;
        let is_corrupt: HashSet<&str> = corrupt.iter().map(|c| c.oid.as_str()).collect();
        let whole = oids.iter().filter(|oid| !is_corrupt.contains(oid.as_str()));
        let refused = self.not_right(whole)?.into_iter();
        let refused = refused.map(|(oid, why)| Corrupt {
            oid,
            reason: why.to_string(),
        });
        let refused = refused.collect();
        Ok(FsckReport {
            objects_checked,
            corrupt,
            foreign,
            log_entries_missing_object: logged.difference(&ops).cloned().collect(),
            ops_missing_from_log,
            objects_missing_from_log,
            outranked,
            lost,
            unverified,
            refused,
            rebuilt,
            completed,
        })
    }
    /// See [`FsckReport::unverified`].
    fn unverified_memberships(
        &self,
        judge: &Judge,
        oids: &[String],
    ) -> Result<Listed<Unverified>, StoreError> {
        let mut found = Vec::new();
        if !self.has_roots() {
            return Ok(Listed::default());
        }
        for oid in oids.iter().filter(|oid| has_type(oid, "membership")) {
            match self.endorsed_copy(oid) {
                Ok(None) => {}
                Ok(Some(m)) if effect(&m).is_none() => {
                    found.push(Unverified {
                        oid: oid.clone(),
                        revocation: is_revocation(&m),
                        signed: true,
                        endorsed: true,
                    });
                    continue;
                }
                // One that is damaged is told of as such.
                Ok(Some(_)) | Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
            let mut copies = self.packed_copies(judge, oid)?.0;
            copies.extend(read_opt(&self.path_for(oid)?)?);
            let copies: Vec<_> = copies.iter().map(|raw| decode_object(raw, oid)).collect();
            let any = |is: fn(&Value) -> bool| copies.iter().flatten().any(is);
            found.push(Unverified {
                oid: oid.clone(),
                revocation: any(is_revocation) || copies.iter().all(Result::is_err),
                signed: any(|m| m.get("sig").is_some_and(|v| *v != Value::Null)),
                endorsed: false,
            });
        }
        found.sort_by_key(|m| (!m.revocation, !m.signed));
        Ok(found.into_iter().collect())
    }
}
