//! Who is an admin: memberships signed by a root key this device was told to trust.

use std::collections::{HashMap, HashSet};

use avcs_core::identity::PublicKey;
use avcs_core::{Value, compute_oid};

use crate::{ObjectStore, StoreError};

/// What the store's memberships rest on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Governance {
    /// The store holds no membership, so nobody is an admin.
    Ungoverned,
    /// The store holds memberships, but was given no root key, so none of them can be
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
    /// name cannot be used. A revocation among them may still have to be signed by a root.
    pub unverified: Vec<String>,
    keys: HashMap<String, Vec<PublicKey>>,
}

impl Admins {
    /// Read the memberships of `store` and keep the admins that one of its root keys vouches
    /// for; see [`ObjectStore::with_roots`].
    ///
    /// - A signed revocation turns its *key* off for good, for every actor and whatever the
    ///   order or the `createdAt` of the records, so an admin who returns needs a new key.
    /// - Only a root revokes. An admin's own signature does not count here.
    /// - An appointed key must be a usable public key. A revocation may name any key.
    /// - An actor may hold several keys, each with its own membership; all of them count.
    /// - A new membership with a lower role does not end an older one. Revoke that one.
    ///
    /// A peer can withhold a revocation. Signatures cannot show that something is missing.
    pub fn load(store: &ObjectStore) -> Result<Self, StoreError> {
        let mut governance = Governance::Ungoverned;
        let mut unverified = Vec::new();
        let mut granted: Vec<(String, PublicKey)> = Vec::new();
        let mut revoked: HashSet<PublicKey> = HashSet::new();
        for oid in store.list_oids(Some("membership"))? {
            governance = match store.roots[..] {
                [] => Governance::NoRoot,
                _ => Governance::Rooted,
            };
            // An unreadable record is an error, not a skip: it could be a revocation.
            let m = store.get(&oid)?;
            if endorsement(&store.roots, &oid, &m).is_none() {
                unverified.push(oid);
                continue;
            }
            let pem = m.str_field("publicKey").unwrap_or_default();
            if m.get("revokedAt").is_some_and(|t| *t != Value::Null) {
                match PublicKey::from_peer_pem(pem) {
                    Some(key) => _ = revoked.insert(key),
                    None => unverified.push(oid),
                }
            } else if m.str_field("role") == Some("admin")
                && let Some(actor) = m.str_field("actorId")
            {
                match PublicKey::from_pem(pem) {
                    Ok(key) => granted.push((actor.to_owned(), key)),
                    Err(_) => unverified.push(oid),
                }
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

/// How well a copy of an object is vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Backing {
    /// It has no signature, or is not the object it is stored as.
    None,
    /// It has a signature that no admin is known to have made.
    Unknown,
    /// The admin it names in `by` signed it.
    Admin,
}

/// How well `v`, a copy of the object `oid` of type `kind`, is vouched for.
pub(crate) fn backing(admins: Option<&Admins>, kind: &str, oid: &str, v: &Value) -> Backing {
    match signature(v, kind) {
        Some((signed, _)) if signed == oid => {
            let by = v.str_field("by");
            match admins.zip(by).is_some_and(|(a, by)| a.signed(by, kind, v)) {
                true => Backing::Admin,
                false => Backing::Unknown,
            }
        }
        _ => Backing::None,
    }
}

/// Which of `roots` signed `m`, the membership stored as `oid`: the position of the first.
pub(crate) fn endorsement(roots: &[PublicKey], oid: &str, m: &Value) -> Option<usize> {
    let (signed, sig) = signature(m, "membership")?;
    if signed != oid {
        return None;
    }
    roots.iter().position(|root| root.verify(&signed, sig))
}

/// Whether `obj` carries a signature by `key`.
fn signed_by(key: &PublicKey, kind: &str, obj: &Value) -> bool {
    signature(obj, kind).is_some_and(|(oid, sig)| key.verify(&oid, sig))
}

/// The oid that the signature of `obj` must cover, and the signature. The oid is computed from
/// the content, because the one an object is stored under is only as good as whoever wrote the
/// file.
fn signature<'a>(obj: &'a Value, kind: &str) -> Option<(String, &'a str)> {
    let sig = obj.get("sig")?.str_field("sig")?;
    Some((compute_oid(kind, obj.as_obj()?).ok()?, sig))
}
