//! Choosing among all copies of an object that a store has. Reading takes a loose copy, or else the
//! one in the newest pack, without looking at the others.

use std::collections::BTreeSet;

use avcs_core::Value;

use crate::membership::endorsement;
use crate::store::{CHUNK, Judge, Prepared, decode_object};
use crate::{ObjectStore, StoreError};

/// What [`ObjectStore::compare_copies`] did, and what it had to leave.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[must_use = "it tells whether something is left to decide"]
pub struct Comparison {
    /// How many objects are read from a better copy now. Each is in the object log once more.
    pub replaced: usize,
    /// How many objects may have a better copy than the one that is read, which nobody can tell:
    /// this store was opened without root keys, or a copy cannot be read, and no signature confirms
    /// the one that is. In the first case call again with
    /// [`with_roots`](ObjectStore::with_roots), in the second get the objects from a peer again.
    pub undecided: usize,
}

/// What looking at all copies of one object came to.
struct Look {
    /// The best one, if that is not the one that is read.
    better: Option<Prepared>,
    /// See [`Comparison::undecided`].
    undecided: bool,
}

impl ObjectStore {
    /// Compare all copies that the packs and the loose files have of each object that needs a
    /// signature, and see to it that the best one is read: by the same rules as when a copy is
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
    /// Who is an admin does not depend on this: [`Admins::load`](crate::membership::Admins::load)
    /// looks at all copies itself. Whether it is needed, [`fsck`](Self::fsck) tells.
    pub fn compare_copies(&self) -> Result<Comparison, StoreError> {
        let mut done = Comparison::default();
        let oids: Vec<String> = self.with_several_copies()?.into_iter().collect();
        // Who is a member does not change by this, as all copies of a membership count.
        let judge = Judge::new(self);
        for chunk in oids.chunks(CHUNK) {
            let mut better = Vec::new();
            for oid in chunk {
                let look = self.look_at_copies(&judge, oid)?;
                better.extend(look.better);
                done.undecided += usize::from(look.undecided);
            }
            // Compares them once more, under the lock.
            let puts = self.put_prepared(&better, |_| ())?;
            done.replaced += puts.iter().filter(|put| put.replaced).count();
        }
        Ok(done)
    }

    /// The objects with a better copy than the one that is read. None can be told without root
    /// keys.
    pub(crate) fn outranked(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        if self.roots.is_empty() {
            return Ok(out);
        }
        let judge = Judge::new(self);
        for oid in self.with_several_copies()? {
            if self.look_at_copies(&judge, &oid)?.better.is_some() {
                out.push(oid);
            }
        }
        Ok(out)
    }

    /// A copy of the membership `oid` that a root signed, from any pack.
    pub(crate) fn endorsed_copy(&self, oid: &str) -> Result<Option<Value>, StoreError> {
        let (copies, _) = self.packed_copies(&Judge::new(self), oid)?;
        let mut values = copies.iter().filter_map(|raw| decode_object(raw, oid).ok());
        Ok(values.find(|m| endorsement(&self.roots, oid, m).is_some()))
    }

    /// The objects that need a signature and may be stored more than once.
    fn with_several_copies(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut oids = self.packed_repeatedly()?;
        oids.extend(self.covering()?);
        Ok(oids)
    }

    fn look_at_copies(&self, judge: &Judge, oid: &str) -> Result<Look, StoreError> {
        let mut look = Look {
            better: None,
            undecided: false,
        };
        let seen = match self.read_raw(oid) {
            Ok(raw) => Some(raw),
            Err(StoreError::Corrupt { .. }) => None,
            // Deleted meanwhile.
            Err(StoreError::NotFound(_)) => return Ok(look),
            Err(e) => return Err(e),
        };
        let (mut copies, lost) = self.packed_copies(judge, oid)?;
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
        look.undecided = lost && !confirmed(&best)?;
        Ok(look)
    }
}
