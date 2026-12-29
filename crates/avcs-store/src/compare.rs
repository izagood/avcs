//! Choosing among all copies of an object that a store has. Reading takes a loose copy, or else the
//! one in the newest pack, without looking at the others.

use std::collections::BTreeSet;

use avcs_core::{MAX_WEIGHT, Value};
use serde::Serialize;

use crate::leftovers::needs_signature;
use crate::membership::endorsement;
use crate::store::{CHUNK, Judge, Prepared, decode_object};
use crate::{ObjectStore, StoreError};

/// Something found in a store, as a number and the first few. There can be any number of
/// them, so not all are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed<T> {
    /// How many there are.
    pub count: usize,
    /// The first of them, at most [`MAX`](Self::MAX).
    pub first: Vec<T>,
}

impl<T> Listed<T> {
    /// How many are kept.
    pub const MAX: usize = 1000;

    /// Whether there is none.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Count `item`, and keep it if there is room.
    pub fn push(&mut self, item: T) {
        self.count += 1;
        if self.first.len() < Self::MAX {
            self.first.push(item);
        }
    }
}

impl<T> Default for Listed<T> {
    fn default() -> Self {
        Self {
            count: 0,
            first: Vec::new(),
        }
    }
}

impl<T> FromIterator<T> for Listed<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let mut listed = Self::default();
        items.into_iter().for_each(|item| listed.push(item));
        listed
    }
}

/// What [`ObjectStore::compare_copies`] did, and what it had to leave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use = "it tells whether the store may be used"]
pub struct Comparison {
    /// How many objects are read from a better copy now. Each is in the object log once more.
    pub replaced: usize,
    /// Objects that may have lost their signature: a copy is damaged, and no signature confirms the
    /// one that is read. **If there are any, a server must not take requests.** Get them from a peer
    /// again, then call this again.
    ///
    /// Only damage to the files puts an object here. An object with
    /// a single copy, or one that needs no signature, is not looked at: [`fsck`](ObjectStore::fsck)
    /// tells about those.
    ///
    /// Always empty without root keys, which signatures mean nothing without.
    pub lost: Listed<String>,
    /// Objects that may have a better copy than the one that is read, which nobody can tell
    /// because this store was opened without root keys. No reason to stop, as nobody is an admin
    /// without them either: call again with [`with_roots`](ObjectStore::with_roots). Always empty
    /// with root keys.
    pub undecided: Listed<String>,
}

/// What looking at all copies of one object came to.
#[derive(Default)]
struct Look {
    /// The best one, if that is not the one that is read.
    better: Option<Prepared>,
    /// See [`Comparison::lost`].
    lost: bool,
    /// See [`Comparison::undecided`].
    undecided: bool,
}

impl ObjectStore {
    /// Compare all copies that the packs and the loose files have of each object that may have
    /// a signature, and see to it that the best one is read: by the same rules as when a copy is
    /// stored again, see [`put`](Self::put). The others stay in their packs.
    ///
    /// Give the store its root keys first, by [`with_roots`](Self::with_roots); without them this
    /// changes nothing. Call it
    ///
    /// - whenever a store is opened that another implementation writes to or wrote to, after
    ///   [`remove_leftovers`](Self::remove_leftovers) and before [`fsck`](Self::fsck). A server
    ///   must not take requests before;
    /// - after the root keys changed, or memberships came in that other signatures rest on.
    ///
    /// It can be repeated at any time, also after it failed or was killed on the way, and goes on
    /// with what is left. Others may write to the store meanwhile. When there is nothing to
    /// change it writes nothing and does not wait for the lock.
    ///
    /// This does not change who is an admin, as [`Admins::load`](crate::membership::Admins::load)
    /// looks at all copies itself. Rely on that only once [`fsck`](Self::fsck) has passed, all the
    /// same. It also tells whether this is needed.
    ///
    /// [`Comparison::lost`] tells whether the store may be used afterwards.
    pub fn compare_copies(&self) -> Result<Comparison, StoreError> {
        let mut done = Comparison::default();
        let oids: Vec<String> = self.with_several_copies()?.into_iter().collect();
        // Who is a member does not change by this, as all copies of a membership count.
        let judge = Judge::new(self);
        let mut oids = oids.iter().peekable();
        while oids.peek().is_some() {
            let (mut better, mut weight) = (Vec::new(), 0);
            for oid in oids.by_ref().take(CHUNK) {
                let look = self.look_at_copies(&judge, oid)?;
                weight += look.better.as_ref().map_or(0, |p| p.value.weight());
                better.extend(look.better);
                if look.lost {
                    done.lost.push(oid.clone());
                }
                if look.undecided {
                    done.undecided.push(oid.clone());
                }
                if weight > MAX_WEIGHT {
                    break;
                }
            }
            // Compares them once more, under the lock.
            let puts = self.put_prepared(&better, |_| ())?;
            done.replaced += puts.iter().filter(|put| put.replaced).count();
        }
        Ok(done)
    }

    /// The objects with a better copy than the one that is read, which cannot be told without root
    /// keys, and those that may have [lost](Comparison::lost) their signature.
    pub(crate) fn outranked_and_lost(&self) -> Result<(Vec<String>, Listed<String>), StoreError> {
        let (mut outranked, mut lost) = (Vec::new(), Listed::default());
        let judge = Judge::new(self);
        for oid in self.with_several_copies()? {
            let look = self.look_at_copies(&judge, &oid)?;
            if look.lost {
                lost.push(oid.clone());
            }
            if look.better.is_some() {
                outranked.push(oid);
            }
        }
        Ok((outranked, lost))
    }

    /// A copy of the membership `oid` that a root signed, from wherever there is one. If there is
    /// none but one may have been [lost](Self::is_lost), this is an error: it could be a
    /// revocation. Without root keys there is none to miss, and only a copy that is read and
    /// cannot be decoded is an error.
    pub(crate) fn endorsed_copy(&self, oid: &str) -> Result<Option<Value>, StoreError> {
        let endorsed = |raw: &Vec<u8>| {
            let value = decode_object(raw, oid).ok()?;
            endorsement(&self.roots, oid, &value).map(|_| value)
        };
        let seen = self.read_raw(oid);
        if let Some(m) = seen.as_ref().ok().and_then(endorsed) {
            return Ok(Some(m));
        }
        let (copies, lost) = self.packed_copies(&Judge::new(self), oid)?;
        if let Some(m) = copies.iter().find_map(endorsed) {
            return Ok(Some(m));
        }
        let seen = seen?;
        let seen_is_lost = self.is_lost(oid, &seen);
        let lost = match self.roots[..] {
            [] => seen_is_lost && decode_object(&seen, oid).is_err(),
            _ => seen_is_lost || lost,
        };
        match lost {
            true => Err(Self::lost(oid)),
            false => Ok(None),
        }
    }

    /// The objects that may have a signature and may be stored more than once.
    pub(crate) fn with_several_copies(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut oids = self.packed_repeatedly()?;
        oids.extend(self.covering()?);
        Ok(oids)
    }

    fn look_at_copies(&self, judge: &Judge, oid: &str) -> Result<Look, StoreError> {
        let mut look = Look::default();
        let seen = match self.read_raw(oid) {
            Ok(raw) => Some(raw),
            Err(StoreError::Corrupt { .. }) => None,
            // Deleted meanwhile.
            Err(StoreError::NotFound(_)) => return Ok(look),
            Err(e) => return Err(e),
        };
        let (mut copies, mut lost) = self.packed_copies(judge, oid)?;
        let seen_is_lost = seen.as_ref().is_none_or(|raw| self.is_lost(oid, raw));
        lost |= seen_is_lost;
        copies.retain(|copy| Some(copy) != seen.as_ref());
        if self.roots.is_empty() {
            look.undecided = lost || !copies.is_empty();
            return Ok(look);
        }
        // Nothing can be decoded from no bytes.
        let mut best = seen.unwrap_or_default();
        for copy in copies {
            if judge.prefers(oid, &copy, &best)? {
                look.better = Some(Prepared {
                    oid: oid.to_owned(),
                    value: decode_object(&copy, oid)?,
                });
                best = copy;
            }
        }
        let confirmed = |raw| match decode_object(raw, oid) {
            Ok(value) => judge.confirms(oid, &value),
            Err(_) => Ok(false),
        };
        look.lost = needs_signature(oid) && lost && !confirmed(&best)?;
        if look.lost && seen_is_lost {
            // In its place, one without a confirmed signature would hide that there was damage.
            look.better = None;
        }
        Ok(look)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_counts_all_and_keeps_the_first() {
        let mut list = Listed::default();
        assert!(list.is_empty());
        (0..Listed::<usize>::MAX + 5).for_each(|n| list.push(n));
        assert_eq!(list.count, Listed::<usize>::MAX + 5);
        assert_eq!(list.first, (0..Listed::<usize>::MAX).collect::<Vec<_>>());
    }
}
