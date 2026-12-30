//! Who is a member, and who an admin: memberships signed by a root key this device was told to
//! trust.

use std::collections::{HashMap, HashSet};

use avcs_core::identity::PublicKey;
use avcs_core::signature::{RecordKey, SignatureBytes};
use avcs_core::{Value, compute_oid, sha256_hex};
use avcs_objects::RoleName;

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
#[derive(Debug, Clone, PartialEq)]
pub struct Admins {
    /// Tells "nobody is an admin" from "no root key is registered".
    pub governance: Governance,
    /// Memberships and revocations without effect: no root key signed them, they name no actor or
    /// role, or the key they name cannot be used. A revocation among them may still have to be signed by a root.
    pub unverified: Vec<String>,
    /// The keys of every member that a root vouches for, by actor, with the role of each.
    keys: HashMap<String, Vec<(PublicKey, RoleName)>>,
    /// The same for keys that were revoked.
    revoked: HashMap<String, Vec<(PublicKey, RoleName)>>,
    /// Everybody a root ever appointed, with a number that those who are the same person share.
    people: HashMap<String, usize>,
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
    /// If the store has several copies of a membership, any of them may have the signature. If none
    /// that can be read has it and one is damaged, that one may have been a signed revocation, so
    /// this is an error ([`StoreError::Corrupt`]): get the membership from a peer again. A record
    /// that was stored in a form this implementation does not read is no reason for one, unless a
    /// root signed it.
    ///
    /// A peer can withhold a revocation. Signatures cannot show that something is missing.
    pub fn load(store: &ObjectStore) -> Result<Self, StoreError> {
        Self::load_without(store, &HashSet::new())
    }

    /// [`load`](Self::load), with no error for those of the memberships `given_up`, which a person
    /// decided to do without.
    pub(crate) fn load_without(
        store: &ObjectStore,
        given_up: &HashSet<&str>,
    ) -> Result<Self, StoreError> {
        Ok(Self::read(store, given_up)?.0)
    }

    /// [`load_without`](Self::load_without), and by which memberships that is so.
    fn read(
        store: &ObjectStore,
        given_up: &HashSet<&str>,
    ) -> Result<(Self, Effective), StoreError> {
        let mut governance = Governance::Ungoverned;
        let mut unverified = Vec::new();
        let mut effective = Effective::default();
        let mut granted: Vec<(String, PublicKey, RoleName)> = Vec::new();
        let mut revoked: HashSet<PublicKey> = HashSet::new();
        for oid in store.list_oids(Some("membership"))? {
            governance = match store.roots[..] {
                [] => Governance::NoRoot,
                _ => Governance::Rooted,
            };
            let endorsed = match store.endorsed_copy(&oid) {
                Err(StoreError::Corrupt { .. }) if given_up.contains(oid.as_str()) => None,
                endorsed => endorsed?,
            };
            match endorsed.as_ref().and_then(effect) {
                Some(Effect::Revokes(key)) => {
                    revoked.insert(key);
                    effective.revocations.push(oid);
                }
                Some(Effect::Appoints(actor, key, role)) => {
                    granted.push((actor, key, role));
                    effective.appointments.insert(oid);
                }
                None => unverified.push(oid),
            }
        }
        effective.revocations.sort();

        let people = people(&granted);
        let (mut keys, mut gone) = (HashMap::new(), HashMap::new());
        for (actor, key, role) in granted {
            let of: &mut HashMap<String, Vec<_>> = match revoked.contains(&key) {
                true => &mut gone,
                false => &mut keys,
            };
            of.entry(actor).or_default().push((key, role));
        }
        let admins = Self {
            governance,
            unverified,
            keys,
            revoked: gone,
            people,
        };
        Ok((admins, effective))
    }

    /// Whether nobody is an admin.
    pub fn is_empty(&self) -> bool {
        !self
            .keys
            .values()
            .flatten()
            .any(|(_, r)| *r == RoleName::Admin)
    }

    /// Whether `obj`, an object of type `kind`, is signed with a key of the admin `actor_id`.
    pub fn signed(&self, actor_id: &str, kind: &str, obj: &Value) -> bool {
        signature(obj, kind)
            .is_some_and(|(oid, sig)| self.role_of(actor_id, &oid, sig) == Some(RoleName::Admin))
    }

    /// Whether `obj`, an object of type `kind`, is signed with a key of any admin.
    pub fn signed_by_any(&self, kind: &str, obj: &Value) -> bool {
        signature(obj, kind).is_some_and(|(oid, sig)| self.any_signed_oid(&oid, sig))
    }

    /// Whether `sig` is a signature of `oid` made with a key of the admin `actor_id`.
    pub(crate) fn signed_oid(&self, actor_id: &str, oid: &str, sig: &str) -> bool {
        self.role_of(actor_id, oid, sig) == Some(RoleName::Admin)
    }

    /// Whether `sig` is a signature of `oid` made with a key of any admin.
    pub(crate) fn any_signed_oid(&self, oid: &str, sig: &str) -> bool {
        let mut keys = self.keys.values().flatten();
        keys.any(|(key, role)| *role == RoleName::Admin && key.verify(oid, sig))
    }

    /// Whether `sig` is a signature of `oid` made with a key of anybody that goes with the role
    /// `min` or a higher one.
    pub(crate) fn anybody_signed(&self, oid: &str, sig: &str, min: &RoleName) -> bool {
        let mut keys = self.keys.values().flatten();
        keys.any(|(key, role)| role_weight(role) >= role_weight(min) && key.verify(oid, sig))
    }

    /// Whether somebody that `obj`, stored as `oid`, names as its author signed it, with a key
    /// that goes with the role `min` or a higher one. Who that is depends on the type, e.g.
    /// `producedBy` for evidence. The content has to be that of `oid`.
    ///
    /// Of several copies of an object only the one given counts. See
    /// [`ObjectStore::compare_copies`] for having the best one read.
    pub fn vouched(&self, oid: &str, obj: &Value, min: &RoleName) -> bool {
        self.voucher_role(oid, obj)
            .is_some_and(|role| role_weight(&role) >= role_weight(min))
    }

    /// The role that goes with the key which signed `obj`, stored as `oid`, if it is a key of
    /// somebody that `obj` names as its author; see [`vouched`](Self::vouched). Other keys of the
    /// same member may go with a higher role, which does not count here.
    pub fn voucher_role(&self, oid: &str, obj: &Value) -> Option<RoleName> {
        self.voucher(oid, obj).map(|v| v.role.clone())
    }

    /// The key that [`voucher_role`](Self::voucher_role) is about, and whose it is.
    pub fn voucher(&self, oid: &str, obj: &Value) -> Option<Voucher<'_>> {
        voucher_in(&self.keys, oid, obj)
    }

    /// The same among the keys that a root revoked. Nothing counts for that; it tells whose an
    /// object is.
    pub fn revoked_voucher(&self, oid: &str, obj: &Value) -> Option<Voucher<'_>> {
        voucher_in(&self.revoked, oid, obj)
    }

    /// Whether `obj`, stored as `oid`, has a signature that no other copy can improve on by who is
    /// a member: one of somebody that it names as its author, see [`voucher`](Self::voucher). For an
    /// intent or a session it is one of a member who may write, by the key that it says it is of.
    pub fn is_settled(&self, oid: &str, obj: &Value) -> bool {
        let kind = obj.str_field("type").unwrap_or_default();
        match counts_unsigned(kind) {
            true => matches!(backing(Some(self), kind, oid, obj), Backing::Member { .. }),
            false => self.voucher(oid, obj).is_some(),
        }
    }

    /// Whether there are keys that a root revoked.
    pub fn has_revoked(&self) -> bool {
        !self.revoked.is_empty()
    }

    /// Whether `obj`, stored as `oid`, was [vouched](Self::vouched) for with a key that was revoked
    /// since. When it was signed cannot be told: it may have been afterwards.
    pub fn was_vouched(&self, oid: &str, obj: &Value, min: &RoleName) -> bool {
        let kind = obj.str_field("type").unwrap_or_default();
        let signature = signature(obj, kind).filter(|(signed, _)| signed == oid);
        signature.is_some_and(|(_, sig)| {
            let keys = signers(kind, obj).into_iter();
            keys.filter_map(|actor| self.revoked.get(actor))
                .flatten()
                .any(|(key, role)| role_weight(role) >= role_weight(min) && key.verify(oid, sig))
        })
    }

    /// Whether two members are the same person as far as their keys tell: they have the same name,
    /// or have shared a key, directly or through others. Revoked keys tell, too.
    pub fn same_person(&self, a: &str, b: &str) -> bool {
        a == b || matches!((self.people.get(a), self.people.get(b)), (Some(a), Some(b)) if a == b)
    }

    /// The highest role of `actor_id` that goes with a key which made `sig`, a signature of
    /// `message`. What is signed of an object is its oid.
    pub fn role_of(&self, actor_id: &str, message: &str, sig: &str) -> Option<RoleName> {
        key_in(&self.keys, actor_id, message, sig).map(|v| v.role.clone())
    }
}

/// What a membership that a root signed does.
pub(crate) enum Effect {
    /// It turns this key off.
    Revokes(PublicKey),
    /// It gives the member this key, with this role.
    Appoints(String, PublicKey, RoleName),
}

/// What `m`, a membership that a root signed, does. `None` if that is nothing, as it names no actor
/// or role, or a key that cannot be used.
pub(crate) fn effect(m: &Value) -> Option<Effect> {
    let pem = m.str_field("publicKey").unwrap_or_default();
    if is_revocation(m) {
        return PublicKey::from_peer_pem(pem).map(Effect::Revokes);
    }
    let (role, actor) = (m.str_field("role")?, m.str_field("actorId")?);
    let key = PublicKey::from_pem(pem).ok()?;
    Some(Effect::Appoints(actor.to_owned(), key, role.into()))
}

/// Whether the membership `m` says that a key is revoked.
pub(crate) fn is_revocation(m: &Value) -> bool {
    m.get("revokedAt").is_some_and(|t| *t != Value::Null)
}

/// A membership of a store and what it does, for a person to look at.
#[derive(Debug, Clone, PartialEq)]
pub struct Membership {
    /// Its oid.
    pub oid: String,
    /// Who it says it is about. Empty if it does not say.
    pub actor: String,
    /// The key it names, unless that cannot be used.
    pub key: Option<PublicKey>,
    /// The role it says. Empty if it does not say.
    pub role: String,
    /// Whether it revokes the key.
    pub revokes: bool,
    /// The trusted root key that signed it, or `None`, and then it has no effect.
    pub root: Option<PublicKey>,
}

/// Every membership of `store`, by oid. Those that have no effect are among them, and what they say
/// may be made up. Errors are those of [`Admins::load`].
pub fn memberships(store: &ObjectStore) -> Result<Vec<Membership>, StoreError> {
    let mut all = Vec::new();
    for oid in store.list_oids(Some("membership"))? {
        let (m, root) = match store.endorsed_copy(&oid)? {
            Some(m) => {
                let root = endorsement(&store.roots, &oid, &m).map(|i| store.roots[i]);
                (m, root)
            }
            // What is no object to this implementation says nothing.
            None => match store.get(&oid) {
                Err(StoreError::Corrupt { .. }) => (Value::Null, None),
                m => (m?, None),
            },
        };
        let text = |field| m.str_field(field).unwrap_or_default().to_owned();
        let pem = text("publicKey");
        all.push(Membership {
            actor: text("actorId"),
            role: text("role"),
            revokes: is_revocation(&m),
            key: match is_revocation(&m) {
                true => PublicKey::from_peer_pem(&pem),
                false => PublicKey::from_pem(&pem).ok(),
            },
            root,
            oid,
        });
    }
    all.sort_by(|a, b| a.oid.cmp(&b.oid));
    Ok(all)
}

/// The memberships that have an effect.
#[derive(Debug, Clone, Default)]
struct Effective {
    /// In order.
    revocations: Vec<String>,
    appointments: HashSet<String>,
}

/// The members of a store as they were when this was read, for doing several things that have to go
/// by the same list, and for reading it, which takes long if there are many, before taking a lock
/// that others wait for:
///
/// ```no_run
/// # use avcs_store::{ObjectStore, membership::Roster, redaction::Redactions};
/// # fn redact<Guard>(
/// #     store: &ObjectStore,
/// #     lock: impl Fn() -> Guard,
/// #     is_complete: impl Fn(&[String]) -> bool,
/// # ) -> Result<Redactions, Box<dyn std::error::Error>> {
/// for attempt in 0..=5 {
///     // The last time, read it with the lock held, so that nothing can come in between.
///     let early = if attempt < 5 { Some(Roster::load(store)?) } else { None };
///     let _guard = lock(); // from here on, no membership is stored
///     let roster = match early {
///         Some(roster) => roster,
///         None => Roster::load(store)?,
///     };
///     if !roster.is_current()? {
///         continue; // another one came: read them again, without the lock
///     }
///     if !is_complete(roster.revocations()) {
///         return Err("a revocation that was known is gone".into());
///     }
///     if let Some(done) = roster.apply_redactions()? {
///         return Ok(done);
///     }
/// }
/// Err("memberships were stored in spite of the lock".into())
/// # }
/// ```
///
/// The lock has to keep out every way of storing a membership, until the redactions are applied.
/// Compare the revocations only with a list that [is current](Self::is_current): an older one lacks
/// those that came since, which are not lost.
#[derive(Debug, Clone)]
pub struct Roster<'s> {
    pub(crate) store: &'s ObjectStore,
    admins: Admins,
    effective: Effective,
}

impl<'s> Roster<'s> {
    /// Read the memberships of `store`, as [`Admins::load`] does.
    pub fn load(store: &'s ObjectStore) -> Result<Self, StoreError> {
        let (admins, effective) = Admins::read(store, &HashSet::new())?;
        Ok(Self {
            store,
            admins,
            effective,
        })
    }

    /// Who is an admin by this list.
    pub fn admins(&self) -> &Admins {
        &self.admins
    }

    /// The oids of the revocations that this list goes by, in order. Those without effect are in
    /// [`Admins::unverified`].
    ///
    /// If one that was known before is missing although the list [is current](Self::is_current), it
    /// was lost, and its key counts again. Do not go by the list then.
    pub fn revocations(&self) -> &[String] {
        &self.effective.revocations
    }

    /// The SHA-256 of the oids of all memberships with an effect. As long as it is the same, the same
    /// signatures count.
    pub fn digest(&self) -> String {
        let Effective {
            revocations,
            appointments,
        } = &self.effective;
        let mut oids: Vec<&str> = revocations.iter().map(String::as_str).collect();
        oids.extend(appointments.iter().map(String::as_str));
        oids.sort_unstable();
        sha256_hex(oids.join("\n"))
    }

    /// Whether the store has no membership with an effect that this list lacks. Only those that it
    /// does not go by are read. One that is damaged is an error, as for [`load`](Self::load).
    ///
    /// That a membership is gone does not count: the list still goes by it.
    pub fn is_current(&self) -> Result<bool, StoreError> {
        for oid in self.store.list_oids(Some("membership"))? {
            let Effective {
                revocations,
                appointments,
            } = &self.effective;
            if appointments.contains(&oid) || revocations.binary_search(&oid).is_ok() {
                continue;
            }
            if self.admins.governance == Governance::Ungoverned
                || self
                    .store
                    .endorsed_copy(&oid)?
                    .is_some_and(|m| effect(&m).is_some())
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The key among `keys` with the highest role that signed `obj`, stored as `oid`, for somebody that
/// it names as its author.
fn voucher_in<'a>(
    keys: &'a HashMap<String, Vec<(PublicKey, RoleName)>>,
    oid: &str,
    obj: &Value,
) -> Option<Voucher<'a>> {
    let kind = obj.str_field("type").unwrap_or_default();
    let (_, sig) = signature(obj, kind).filter(|(signed, _)| signed == oid)?;
    signers(kind, obj)
        .into_iter()
        .filter_map(|actor| key_in(keys, actor, oid, sig))
        .max_by_key(|v| (role_weight(v.role), v.actor))
}

/// The key of `actor_id` among `keys` which made `sig`, a signature of `message`, and goes with the
/// highest role.
fn key_in<'a>(
    keys: &'a HashMap<String, Vec<(PublicKey, RoleName)>>,
    actor_id: &str,
    message: &str,
    sig: &str,
) -> Option<Voucher<'a>> {
    let (actor, keys) = keys.get_key_value(actor_id)?;
    keys.iter()
        .filter(|(key, _)| key.verify(message, sig))
        .map(|(key, role)| Voucher { actor, key, role })
        .max_by_key(|v| role_weight(v.role))
}

/// Who vouches for an object.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Voucher<'a> {
    /// The member.
    pub actor: &'a str,
    /// Which of their keys signed it.
    pub key: &'a PublicKey,
    /// The role that goes with the key.
    pub role: &'a RoleName,
}

/// The types of object, besides `redaction`, that somebody they name has to sign.
const SIGNED: [&str; 7] = [
    "operation",
    "evidence",
    "decision",
    "approval",
    "release",
    "override",
    "promotion",
];

/// Whether an object of this type counts because a member it names signed it. A redaction does,
/// too, but `false` is returned for it, as it is stored under stricter rules.
pub(crate) fn is_signed(kind: &str) -> bool {
    SIGNED.contains(&kind)
}

/// The types of object that count without a signature, but may have one: older ones do not.
const MAY_BE_SIGNED: [&str; 2] = ["intent", "session"];

/// Whether an object of this type counts without a signature, and is better with the right one.
pub(crate) fn counts_unsigned(kind: &str) -> bool {
    MAY_BE_SIGNED.contains(&kind)
}

/// The field with the actor who signs an object of type `kind`, if it is not a text.
pub(crate) fn author_field(kind: &str) -> Option<&'static str> {
    match kind {
        "operation" => Some("actor"),
        "evidence" => Some("producedBy"),
        "decision" => Some("decidedBy"),
        _ => None,
    }
}

/// Who may sign `v`, an object of type `kind`.
fn signers<'v>(kind: &str, v: &'v Value) -> HashSet<&'v str> {
    if let Some(field) = author_field(kind) {
        let actor = v.get(field).and_then(|actor| actor.str_field("id"));
        return actor.into_iter().collect();
    }
    let one = match kind {
        "release" => {
            let Some(Value::Arr(ids)) = v.get("signedBy") else {
                return HashSet::new();
            };
            // A set: a name that is repeated is not checked again.
            return ids.iter().filter_map(Value::as_str).collect();
        }
        _ => v.str_field("by"),
    };
    one.into_iter().collect()
}

/// Number those who were appointed, so that whoever shares a key has the same number.
fn people(granted: &[(String, PublicKey, RoleName)]) -> HashMap<String, usize> {
    fn first(of: &[usize], mut i: usize) -> usize {
        while of[i] != i {
            i = of[i];
        }
        i
    }
    // Each appointment points at an earlier one of the same person, or at itself.
    let mut same: Vec<usize> = (0..granted.len()).collect();
    let (mut names, mut keys) = (HashMap::new(), HashMap::new());
    for (i, (actor, key, _)) in granted.iter().enumerate() {
        for j in [
            *names.entry(actor).or_insert(i),
            *keys.entry(key).or_insert(i),
        ] {
            let (a, b) = (first(&same, i), first(&same, j));
            same[a.max(b)] = a.min(b);
        }
    }
    let numbered = granted.iter().enumerate();
    numbered
        .map(|(i, (actor, ..))| (actor.clone(), first(&same, i)))
        .collect()
}

/// Roles by what they allow, 0 for a reader up to 4 for an admin. One that this version does not
/// know allows nothing.
pub fn role_weight(role: &RoleName) -> usize {
    RoleName::KNOWN.iter().position(|r| r == role).unwrap_or(0)
}

/// How well a copy of an object is vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Backing {
    /// It has no signature, or is not the object it is stored as.
    None,
    /// It has a signature, but is not known to be signed by who it names.
    Unknown,
    /// It is right if a certain key turns out to be that of a member: the one that is written in it
    /// signed it, or it gives the name of somebody who is not known. Or it was right: a key of the
    /// member it names signed it that was revoked since. Only for what
    /// [counts without a signature](counts_unsigned).
    Open,
    /// A member it names signed it.
    Member {
        /// The weight of the role that goes with the key.
        role: usize,
        /// Whether the signature gives the member as its key id. That is not signed itself, and
        /// the reference implementation looks the key up by it.
        named: bool,
    },
}

/// How well `v`, a copy of the object `oid` of type `kind`, is vouched for. Only an admin can
/// vouch for a redaction.
pub(crate) fn backing(admins: Option<&Admins>, kind: &str, oid: &str, v: &Value) -> Backing {
    let Some((_, sig)) = signature(v, kind).filter(|(signed, _)| signed == oid) else {
        return Backing::None;
    };
    if counts_unsigned(kind) {
        return backing_of_unsigned(admins, kind, oid, v, sig);
    }
    let Some(admins) = admins else {
        return Backing::Unknown;
    };
    let key_id = v.get("sig").and_then(|s| s.str_field("keyId"));
    signers(kind, v)
        .into_iter()
        .filter_map(|actor| Some((actor, admins.role_of(actor, oid, sig)?)))
        .filter(|(_, role)| kind != "redaction" || *role == RoleName::Admin)
        .map(|(actor, role)| Backing::Member {
            role: role_weight(&role),
            named: key_id == Some(actor),
        })
        .max()
        .unwrap_or(Backing::Unknown)
}

/// [`backing`] for an object that [counts without a signature](counts_unsigned) and has `sig`.
///
/// The key is the one in `by` of an intent that has that, else the one in `keyId`, which may also be
/// the name of a member. The actor and the owner are labels and tell nothing. All who may write are
/// as good as each other, so the first right copy stays.
fn backing_of_unsigned(
    admins: Option<&Admins>,
    kind: &str,
    oid: &str,
    v: &Value,
    sig: &str,
) -> Backing {
    let text = |field| v.get("sig").and_then(|s| s.str_field(field));
    let bytes = SignatureBytes::from_text(sig).filter(|_| text("alg") == Some("ed25519"));
    // The strict check, for no copy to stay that another reader may refuse.
    let made = |key: &PublicKey| {
        let key = RecordKey::Ed25519(*key);
        bytes
            .as_ref()
            .is_some_and(|b| key.verify(oid.as_bytes(), b))
    };
    let may_write = |role: &RoleName| role_weight(role) >= role_weight(&RoleName::Proposer);
    let member = Backing::Member {
        role: 0,
        named: false,
    };
    let key_id = text("keyId").unwrap_or_default();
    let (pem, name) = match v.get("by").filter(|_| kind == "intent") {
        Some(by) => (by.as_str().unwrap_or_default(), None),
        None => (key_id, Some(key_id)),
    };
    if let Some(key) = RecordKey::from_pem(pem) {
        return match key {
            RecordKey::Ed25519(key) if made(&key) => {
                let mut keys = admins.iter().flat_map(|a| a.keys.values().flatten());
                match keys.any(|(k, role)| *k == key && may_write(role)) {
                    true => member,
                    false => Backing::Open,
                }
            }
            _ => Backing::Unknown,
        };
    }
    let Some(name) = name.filter(|_| bytes.is_some()) else {
        return Backing::Unknown;
    };
    let Some((admins, keys)) = admins.and_then(|a| Some((a, a.keys.get(name)?))) else {
        return Backing::Open;
    };
    let is_by = |keys: &[(PublicKey, RoleName)]| {
        let mut keys = keys.iter();
        keys.any(|(key, role)| may_write(role) && made(key))
    };
    match admins.revoked.get(name) {
        _ if is_by(keys) => member,
        // As if the signature gave the key itself instead of the name.
        Some(revoked) if is_by(revoked) => Backing::Open,
        _ => Backing::Unknown,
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

/// The oid that the signature of `obj` must cover, and the signature. The oid is computed from
/// the content, because the one an object is stored under is only as good as whoever wrote the
/// file.
fn signature<'a>(obj: &'a Value, kind: &str) -> Option<(String, &'a str)> {
    let sig = obj.get("sig")?.str_field("sig")?;
    Some((compute_oid(kind, obj.as_obj()?).ok()?, sig))
}
