//! Whose word counts.

use std::collections::HashMap;

use avcs_core::Value;
use avcs_objects::RoleName;
use avcs_reducer::Limit;
use avcs_store::ObjectStore;
use avcs_store::membership::{Admins, Governance};
use serde::de::DeserializeOwned;

use crate::read::{Meter, footprint, if_present, read, typed};
use crate::{Listed, RepoError};

/// Who may say what in a repository.
///
/// - With root keys, only members that a root vouches for count, and only for what they signed
///   themselves. That holds also while the store has no membership yet.
/// - With neither root keys nor memberships there is nobody to tell apart, as in a repository
///   that one person uses alone, and everything counts.
/// - With memberships but no root key nobody can be told apart although it matters, so there is
///   no answer: [`RepoError::NoRoot`].
#[derive(Debug, Clone)]
pub struct Trust {
    /// `None` if everything counts.
    members: Option<Admins>,
}

impl Trust {
    /// Read the members of `store`, checked against the root keys it was given.
    pub fn load(store: &ObjectStore) -> Result<Self, RepoError> {
        let admins = Admins::load(store)?;
        let members = match admins.governance {
            Governance::NoRoot => return Err(RepoError::NoRoot),
            Governance::Ungoverned if !store.has_roots() => None,
            Governance::Ungoverned | Governance::Rooted => Some(admins),
        };
        Ok(Self { members })
    }

    /// Whether only members count.
    pub fn is_governed(&self) -> bool {
        self.members.is_some()
    }

    /// Memberships and revocations without effect; see [`Admins::unverified`].
    pub fn unverified(&self) -> &[String] {
        self.members.as_ref().map_or(&[], |m| &m.unverified)
    }

    /// Whether `obj`, stored as `oid`, counts as said by who it names: a member with the role
    /// `min` or a higher one.
    pub(crate) fn counts(&self, oid: &str, obj: &Value, min: &RoleName) -> bool {
        let members = self.members.as_ref();
        members.is_none_or(|m| m.vouched(oid, obj, min))
    }

    /// The weight of each member's decisions.
    pub(crate) fn weights(&self) -> HashMap<String, i64> {
        self.members
            .as_ref()
            .map_or_else(HashMap::new, Admins::weights)
    }
}

/// Reads what a store has to say about the operations of a view.
pub(crate) struct Records<'a> {
    pub store: &'a ObjectStore,
    pub trust: &'a Trust,
    /// The bytes of everything that is kept.
    pub held: Meter,
    /// The operations that count.
    pub operations: Meter,
    /// What would count if it had the form its type has.
    pub malformed: Listed<String>,
}

impl<'a> Records<'a> {
    pub fn new(store: &'a ObjectStore, trust: &'a Trust) -> Self {
        Self {
            store,
            trust,
            held: Meter::new(Limit::ObjectBytes),
            operations: Meter::new(Limit::Operations),
            malformed: Listed::default(),
        }
    }

    /// `obj`, stored as `oid`, to be kept. If it does not have the form its type has, it is listed
    /// instead: whoever may store something must not be able to stop everybody else with it.
    pub fn keep<T: DeserializeOwned>(
        &mut self,
        oid: &str,
        obj: &Value,
    ) -> Result<Option<T>, RepoError> {
        self.held.add(footprint(obj))?;
        let kept = typed(oid, obj).ok();
        if kept.is_none() {
            self.malformed.push(oid.to_owned());
        }
        Ok(kept)
    }

    /// Read the objects of type `kind` that count, and how many do not for lack of a signature. If
    /// `signed`, nothing counts without a member's signature, whether or not there are members.
    pub fn read<T: DeserializeOwned>(
        &mut self,
        kind: &str,
        min: &RoleName,
        signed: bool,
    ) -> Result<(Vec<T>, usize), RepoError> {
        let (mut kept, mut dropped) = (Vec::new(), 0);
        for oid in self.store.list_oids(Some(kind))? {
            let obj = match if_present(read(self.store, &oid)) {
                // Nobody can tell whose it is.
                Err(RepoError::Malformed { .. }) => {
                    self.malformed.push(oid);
                    continue;
                }
                obj => obj?,
            };
            let Some(obj) = obj else {
                continue;
            };
            if (signed && !self.trust.is_governed()) || !self.trust.counts(&oid, &obj, min) {
                dropped += 1;
                continue;
            }
            kept.extend(self.keep(&oid, &obj)?);
        }
        Ok((kept, dropped))
    }
}
