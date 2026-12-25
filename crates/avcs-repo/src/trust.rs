//! Whose word counts.

use std::collections::HashMap;

use avcs_core::Value;
use avcs_objects::RoleName;
use avcs_store::membership::{Admins, Governance};
use avcs_store::{ObjectStore, StoreError};

use crate::RepoError;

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

    /// Read the objects of type `kind` that count, and how many do not. If `signed`, nothing
    /// counts without a member's signature, whether or not there are members.
    pub(crate) fn read<T: serde::de::DeserializeOwned>(
        &self,
        store: &ObjectStore,
        kind: &str,
        min: &RoleName,
        signed: bool,
    ) -> Result<(Vec<T>, usize), RepoError> {
        let (mut kept, mut dropped) = (Vec::new(), 0);
        for oid in store.list_oids(Some(kind))? {
            let obj = match store.get(&oid) {
                Err(StoreError::NotFound(_)) => continue,
                obj => obj?,
            };
            if (signed && !self.is_governed()) || !self.counts(&oid, &obj, min) {
                dropped += 1;
                continue;
            }
            // Only now: what does not count need not even be well-formed.
            kept.push(crate::read::typed(&oid, &obj)?);
        }
        Ok((kept, dropped))
    }
}
