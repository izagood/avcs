//! Who is an admin: memberships signed by a root key this device was told to trust.

use std::collections::{HashMap, HashSet};

use avcs_core::identity::PublicKey;
use avcs_core::{Value, compute_oid};

use crate::{ObjectStore, StoreError};

/// What the store's memberships rest on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Governance {
    /// The store holds no membership.
    Ungoverned,
    /// The store holds memberships, but the caller passed no root key, so none of them can be
    /// checked and nobody is an admin. Ask the user to register the root key.
    NoRoot,
    /// Memberships were checked against the root keys. There may still be no admin.
    Rooted,
}

/// The admins of a store.
#[derive(Debug, Clone)]
pub struct Admins {
    /// Tells "nobody is an admin" from "no root key is registered".
    pub governance: Governance,
    /// Memberships and revocations without effect: no root key signed them, or the key they
    /// name cannot be read. A revocation among them may still have to be signed by a root.
    pub unverified: Vec<String>,
    keys: HashMap<String, Vec<PublicKey>>,
}

impl Admins {
    /// Read the memberships of `store` and keep the admins that one of `roots` vouches for.
    ///
    /// `roots` must come from this device's settings or from a person who checked the key,
    /// never from the store or a peer: whoever picks the roots picks the admins.
    ///
    /// - A signed revocation turns its *key* off for good, for every actor and whatever the
    ///   order or the `createdAt` of the records, so an admin who returns needs a new key.
    /// - Only a root revokes. An admin's own signature does not count here.
    /// - An actor may hold several keys, each with its own membership; all of them count.
    /// - A new membership with a lower role does not end an older one. Revoke that one.
    ///
    /// A peer can withhold a revocation. Signatures cannot show that something is missing.
    pub fn load(store: &ObjectStore, roots: &[PublicKey]) -> Result<Self, StoreError> {
        let mut governance = Governance::Ungoverned;
        let mut unverified = Vec::new();
        let mut granted: Vec<(String, PublicKey)> = Vec::new();
        let mut revoked: HashSet<PublicKey> = HashSet::new();
        for oid in store.list_oids(Some("membership"))? {
            governance = match roots {
                [] => Governance::NoRoot,
                _ => Governance::Rooted,
            };
            // An unreadable record is an error, not a skip: it could be a revocation.
            let m = store.get(&oid)?;
            if !roots.iter().any(|root| signed_by(root, "membership", &m)) {
                unverified.push(oid);
                continue;
            }
            let Some(key) = m.str_field("publicKey").and_then(PublicKey::from_peer_pem) else {
                unverified.push(oid);
                continue;
            };
            if m.get("revokedAt").is_some_and(|t| *t != Value::Null) {
                revoked.insert(key);
            } else if m.str_field("role") == Some("admin")
                && let Some(actor) = m.str_field("actorId")
            {
                granted.push((actor.to_owned(), key));
            }
        }

        let mut keys: HashMap<String, Vec<PublicKey>> = HashMap::new();
        for (actor, key) in granted {
            if !revoked.contains(&key) {
                keys.entry(actor).or_default().push(key);
            }
        }
        Ok(Self {
            governance,
            unverified,
            keys,
        })
    }

    /// Whether nobody is an admin.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Whether `obj`, an object of type `kind`, is signed with a key of the admin `actor_id`.
    pub fn signed(&self, actor_id: &str, kind: &str, obj: &Value) -> bool {
        self.keys
            .get(actor_id)
            .is_some_and(|keys| keys.iter().any(|k| signed_by(k, kind, obj)))
    }
}

/// Whether `obj` carries a signature by `key`. The oid is computed from the content, because
/// the one an object is stored under is only as good as whoever wrote the file.
fn signed_by(key: &PublicKey, kind: &str, obj: &Value) -> bool {
    let check = || {
        let sig = obj.get("sig")?.str_field("sig")?;
        let oid = compute_oid(kind, obj.as_obj()?).ok()?;
        Some(key.verify(&oid, sig))
    };
    check() == Some(true)
}
