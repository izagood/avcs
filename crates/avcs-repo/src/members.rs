//! What a root key signs: who is a member, with which key and role, and which keys count no more.

use avcs_core::identity::{PublicKey, public_key_from_private};
use avcs_objects::{AnyObject, Membership, RoleName};
use avcs_store::StoreError;
use avcs_store::membership::memberships;

use crate::write::{WriteError, Writer};

/// The longest name of a new member, in bytes.
const MAX_NAME: usize = 128;

impl Writer<'_> {
    /// Give `actor` the role `role` when they sign with `key`. The signer has to be a
    /// [root key of the store](avcs_store::ObjectStore::roots), or this is an error, as it would
    /// have no effect. So it is if the key was revoked: that is for good.
    ///
    /// Other keys of the actor go on counting, with the roles they have.
    pub fn appoint(
        &mut self,
        actor: &str,
        key: &PublicKey,
        role: RoleName,
    ) -> Result<String, WriteError> {
        let root = self.root()?;
        // The ref of the member is a file, whose name spells a `%` with three letters.
        let length = actor.len() + 2 * actor.matches('%').count();
        let fits = (1..=MAX_NAME).contains(&length)
            && !actor.contains(['/', '\\'])
            && !actor.chars().any(char::is_control);
        if !fits {
            return Err(invalid(format!("{actor:?} cannot be the name of a member")));
        }
        if !RoleName::KNOWN.contains(&role) {
            return Err(invalid(format!("unknown role: {role}")));
        }
        let all = memberships(self.store)?;
        if all
            .iter()
            .any(|m| m.revokes && m.root.is_some() && m.key == Some(*key))
        {
            return Err(invalid("this key was revoked, so it counts no more".into()));
        }
        let created_at = self.now();
        let oid = self.put_signed(Membership {
            created_at,
            ..membership(actor, key, role, root)
        })?;
        self.set_ref(format!("member:{actor}"), &oid);
        Ok(oid)
    }

    /// Turn `key` off for good, for everybody who has it. The signer has to be a root key of the
    /// store. Returns the oids of the revocations, one for each member with the key; none if nobody
    /// has it.
    pub fn revoke(&mut self, key: &PublicKey) -> Result<Vec<String>, WriteError> {
        let root = self.root()?;
        let all = memberships(self.store)?;
        let appointed = || all.iter().filter(|m| m.root.is_some() && !m.revokes);
        let revoked = |key: &Option<PublicKey>| {
            let mut gone = all.iter().filter(|m| m.root.is_some() && m.revokes);
            gone.any(|m| m.key == *key)
        };
        let mut holders: Vec<_> = appointed().filter(|m| m.key == Some(*key)).collect();
        holders.sort_by(|a, b| a.actor.cmp(&b.actor));
        holders.dedup_by(|a, b| a.actor == b.actor);
        let mut made = Vec::new();
        for m in holders {
            let now = self.now();
            let oid = self.put_signed(Membership {
                created_at: now.clone(),
                revoked_at: Some(now),
                ..membership(&m.actor, key, m.role.as_str().into(), root.clone())
            })?;
            // Somebody who has another key stays a member.
            let other =
                appointed().find(|o| o.actor == m.actor && o.key != Some(*key) && !revoked(&o.key));
            let current = other.map_or(&oid, |o| &o.oid).clone();
            self.set_ref(format!("member:{}", m.actor), &current);
            made.push(oid);
        }
        Ok(made)
    }

    /// Sign the membership `oid` again as it is, so that it counts for those who trust the signer,
    /// a root key of the store. Look at what it says before: nobody may have confirmed it so far.
    ///
    /// The store keeps one signature of it, that of the preferred root key. If the signer is not
    /// preferred to the one who signed it, nothing changes.
    pub fn endorse(&mut self, oid: &str) -> Result<(), WriteError> {
        self.root()?;
        let obj = AnyObject::from_value(&self.store.get(oid)?)?;
        if !matches!(obj, AnyObject::Membership(_)) {
            return Err(invalid(format!("{oid} is not a membership")));
        }
        if self.put_signed(obj)? != oid {
            return Err(invalid(format!("{oid} is stored as another object")));
        }
        Ok(())
    }

    /// The name of the signer, who must be a root key of the store.
    fn root(&self) -> Result<String, WriteError> {
        let signer = self
            .signer()
            .ok_or_else(|| invalid("a root key has to sign this".into()))?;
        let public = PublicKey::from_pem(&public_key_from_private(&signer.private_key)?)?;
        if !self.store.roots().contains(&public) {
            return Err(invalid(
                "the key that signs this is not a root key trusted here".into(),
            ));
        }
        Ok(signer.key_id.clone())
    }
}

fn invalid(why: String) -> WriteError {
    StoreError::Invalid(why).into()
}

fn membership(actor: &str, key: &PublicKey, role: RoleName, issued_by: String) -> Membership {
    Membership {
        actor_id: actor.to_owned(),
        public_key: key.to_pem(),
        role,
        issued_by,
        created_at: String::new(),
        scopes: None,
        revoked_at: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    }
}
