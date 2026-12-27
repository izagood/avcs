//! Whose word counts.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use avcs_core::identity::PublicKey;
use avcs_core::{Outline, Value, Wanted, compute_oid};
use avcs_objects::{Oids, Operation, Promotion, RoleName};
use avcs_reducer::{Limit, ReduceError};
use avcs_store::membership::{Admins, Governance, Voucher, role_weight};
use avcs_store::{ObjectStore, StoreError};
use serde::de::DeserializeOwned;

use crate::memo;
use crate::read::{
    Meter, Source, active_policy, checkpoint, closure, deps, footprint, if_present, protected,
    read, size_of_names, typed,
};
use crate::{Absent, Listed, RepoError, Share};

/// Who may say what in a repository.
///
/// - With root keys, only members that a root vouches for count, and only for what they signed
///   themselves. That holds also while the store has no membership yet.
/// - With neither root keys nor memberships there is nobody to tell apart, as in a repository
///   that one person uses alone, and everything counts.
/// - With memberships but no root key nobody can be told apart although it matters, so there is
///   no answer: [`RepoError::NoRoot`].
#[derive(Debug, Clone, PartialEq)]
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

    /// The same without [`unverified`](Self::unverified): two that are equal give every signature
    /// the same effect.
    pub(crate) fn effective(mut self) -> Self {
        if let Some(members) = &mut self.members {
            members.unverified.clear();
        }
        self
    }

    /// Whether `obj`, stored as `oid`, counts as said by who it names: a member with the role
    /// `min` or a higher one.
    pub(crate) fn counts(&self, oid: &str, obj: &Value, min: &RoleName) -> bool {
        let members = self.members.as_ref();
        members.is_none_or(|m| m.vouched(oid, obj, min))
    }

    /// What the object `oid` of `store` says, which may be one that is not read, and the weight of
    /// the key that signed it, if it counts as said by a member with the role `min` or a higher
    /// one; see [`Admins::vouched_outline`]. `None` if everything counts, as nobody can be told apart
    /// then.
    pub(crate) fn vouched_outline(
        &self,
        store: &ObjectStore,
        oid: &str,
        min: &RoleName,
        wanted: &Wanted,
    ) -> Result<Option<(Outline, i64)>, RepoError> {
        let Some(members) = &self.members else {
            return Ok(None);
        };
        let found = members.vouched_outline(store, oid, min, wanted)?;
        Ok(found.map(|(outline, role)| (outline, role_weight(&role) as i64)))
    }

    /// Whether there are keys that were revoked.
    pub(crate) fn has_revoked(&self) -> bool {
        self.members.as_ref().is_some_and(Admins::has_revoked)
    }

    /// Whether `obj`, stored as `oid`, would [count](Self::counts) if no key had been revoked, but
    /// does not.
    pub(crate) fn counted(&self, oid: &str, obj: &Value, min: &RoleName) -> bool {
        let members = self.members.as_ref();
        members.is_some_and(|m| m.was_vouched(oid, obj, min) && !m.vouched(oid, obj, min))
    }

    /// Who vouches for `obj`, stored as `oid`, if only members count: whoever it names, with
    /// whatever role.
    pub(crate) fn voucher(&self, oid: &str, obj: &Value) -> Option<Voucher<'_>> {
        self.members.as_ref().and_then(|m| m.voucher(oid, obj))
    }

    /// Who would vouch for `obj`, stored as `oid`, if their key had not been revoked.
    pub(crate) fn revoked_voucher(&self, oid: &str, obj: &Value) -> Option<Voucher<'_>> {
        self.members
            .as_ref()
            .and_then(|m| m.revoked_voucher(oid, obj))
    }

    /// Whether what `voucher` signed counts, or what nobody did, if it takes the role `min` or a
    /// higher one.
    pub(crate) fn suffices(&self, voucher: Option<Voucher>, min: &RoleName) -> bool {
        !self.is_governed() || voucher.is_some_and(|v| role_weight(v.role) >= role_weight(min))
    }

    /// The weight of `obj`, stored as `oid`: that of the role which goes with the key that signed
    /// it. 0 if everything counts.
    pub(crate) fn weight(&self, oid: &str, obj: &Value) -> i64 {
        weight(self.voucher(oid, obj))
    }

    /// Whether `actor` made `signature`, of `message`, with a key that goes with the role `min` or
    /// a higher one. If everything counts nobody has a role, as nobody was given one.
    pub(crate) fn signed(
        &self,
        actor: &str,
        message: &str,
        signature: &str,
        min: &RoleName,
    ) -> bool {
        self.members
            .as_ref()
            .and_then(|m| m.role_of(actor, message, signature))
            .is_some_and(|role| role_weight(&role) >= role_weight(min))
    }

    /// Whether any admin signed `rules`, the protection of a view, or nobody has to.
    pub(crate) fn confirms(&self, rules: &Value) -> bool {
        let members = self.members.as_ref();
        members.is_none_or(|m| m.signed_by_any("protection", rules))
    }

    /// Whether two actors are the same person; see [`Admins::same_person`].
    pub(crate) fn same_person(&self, a: &str, b: &str) -> bool {
        a == b || self.members.as_ref().is_some_and(|m| m.same_person(a, b))
    }
}

/// The least role whose key would have to sign `obj` for it to count in `store`, or `None` if it
/// counts as it is. It is about who may say something, not about whether that changes anything:
/// evidence of an agent counts, for example, but does not take the place of a check.
///
/// Only operations, evidence, decisions, approvals, promotions and redactions can be asked about.
/// Others count by other rules, or need no signature, so they are an error.
pub fn missing_role(store: &ObjectStore, obj: &Value) -> Result<Option<RoleName>, RepoError> {
    let invalid = |why: String| RepoError::from(StoreError::Invalid(why));
    let fields = obj.as_obj().filter(|_| obj.str_field("type").is_some());
    let fields = fields.ok_or_else(|| invalid("not an object with a type".into()))?;
    let kind = obj.str_field("type").unwrap_or_default();
    let policy = || active_policy(store);
    // Whether it counts for nobody where there are no members.
    let (needs, only_signed) = match kind {
        "operation" => (RoleName::Proposer, false),
        "evidence" => {
            let signed = policy()?.require_signed_evidence == Some(true);
            (RoleName::Proposer, signed)
        }
        "decision" => {
            let signed = policy()?.require_signed_decisions == Some(true);
            (RoleName::Reviewer, signed)
        }
        "approval" => (RoleName::Reviewer, true),
        "promotion" => (RoleName::Reviewer, false),
        "redaction" => (RoleName::Admin, true),
        _ => return Err(invalid(format!("whose {kind:?} counts is not told here"))),
    };
    // What it says of its oid is not to be relied on.
    let mut content = fields.clone();
    content.remove("oid");
    content.remove("sig");
    let oid = compute_oid(kind, &content).map_err(StoreError::from)?;
    let trust = Trust::load(store)?;
    let counts = match trust.is_governed() {
        true => trust.counts(&oid, obj, &needs),
        false => !only_signed,
    };
    Ok((!counts).then_some(needs))
}

fn weight(voucher: Option<Voucher>) -> i64 {
    voucher.map_or(0, |v| role_weight(v.role) as i64)
}

/// Something that counts.
pub(crate) struct Said<T> {
    pub oid: String,
    pub what: T,
    /// See [`Trust::weight`].
    pub weight: i64,
}

/// What somebody signed with one key.
#[derive(Default)]
struct Signed {
    bytes: u64,
    operations: u64,
    deps: u64,
    /// The lists of [`Records::lists`] that are in `bytes`.
    lists: HashSet<usize>,
    /// The contents that are in `bytes`, by their number in [`Records::contents`].
    contents: HashSet<usize>,
}

/// Reads what a store has to say about the operations of a view.
pub(crate) struct Records<'a> {
    pub store: Source<'a>,
    pub trust: &'a Trust,
    /// The name of the view.
    view: &'a str,
    /// What to take for the operations of its protected head, instead of what is stored.
    pub head: Option<&'a HashSet<String>>,
    /// The bytes of everything that is kept.
    pub held: Meter,
    /// What the operations that count were built on: each list once, with its number.
    lists: HashMap<Oids, usize>,
    /// The contents that they name, each with its number.
    contents: HashMap<String, usize>,
    /// How much of what is counted here each member signed with each key.
    signed: HashMap<(&'a str, &'a PublicKey), Signed>,
    /// The members who signed something with a key that was revoked, with that key.
    revoked: HashSet<(&'a str, &'a PublicKey)>,
    /// Who signed the first operation that names an intent, by the intent.
    intents: HashMap<String, Voucher<'a>>,
    /// The operations that count.
    pub operations: Meter,
    /// The names in what they were built on.
    pub deps: Meter,
    /// What would count if it had the form its type has.
    pub malformed: Listed<String>,
    /// Those of them that [`read`](Self::read) found to be in a form that is not read here.
    pub unread: Vec<String>,
    /// Go on if something below the protected head of another view cannot be read, and list it in
    /// `unusable`. Then nobody can tell what that was built on.
    pub lenient: bool,
    pub unusable: Vec<Absent>,
    /// Leave out the evidence and the decisions that say they are newer than this. Whoever wrote
    /// them can say what they like, so nothing may rest on it that is not checked otherwise.
    pub until: Option<&'a str>,
    /// See [`accepted_by_others`](Self::accepted_by_others).
    accepted: Option<Accepted>,
    /// The operations among those read so far that count although no member vouches for them.
    unsigned: HashSet<String>,
}

/// The operations that others than their authors answer for.
struct Accepted {
    /// Those that are part of the protected head of the view.
    head: HashSet<String>,
    /// The others that are part of the protected head of another view.
    elsewhere: HashSet<String>,
    /// Those that were promoted, each with everybody who did.
    promoters: HashMap<String, Vec<Rc<str>>>,
}

impl<'a> Records<'a> {
    pub fn new(store: Source<'a>, trust: &'a Trust, view: &'a str) -> Self {
        Self {
            store,
            trust,
            view,
            head: None,
            held: store.held(),
            lists: HashMap::new(),
            contents: HashMap::new(),
            signed: HashMap::new(),
            revoked: HashSet::new(),
            intents: HashMap::new(),
            operations: Meter::new(Limit::Operations),
            deps: Meter::new(Limit::CausalDeps),
            malformed: Listed::default(),
            unread: Vec::new(),
            lenient: false,
            until: None,
            unusable: Vec::new(),
            accepted: None,
            unsigned: HashSet::new(),
        }
    }

    /// Count `bytes` that are kept of what `by` signed.
    pub fn hold(&mut self, bytes: u64, by: Option<Voucher<'a>>) -> Result<(), RepoError> {
        if let Some(signed) = self.signed_by(by) {
            signed.bytes += bytes;
        }
        let held = self.held.add(bytes);
        held.map_err(|e| self.too_much(e))
    }

    fn signed_by(&mut self, by: Option<Voucher<'a>>) -> Option<&mut Signed> {
        by.map(|by| self.signed.entry((by.actor, by.key)).or_default())
    }

    /// Count an operation of `by` that names `deps` others.
    fn count(&mut self, deps: u64, by: Option<Voucher<'a>>) -> Result<(), RepoError> {
        if let Some(signed) = self.signed_by(by) {
            signed.operations += 1;
            signed.deps += deps;
        }
        let counted = self.operations.add(1).and_then(|()| self.deps.add(deps));
        counted.map_err(|e| self.too_much(e))
    }

    /// The one copy there is of `list`, which an operation of `by` was built on. It counts once
    /// for everybody together, and once for each key.
    fn share(&mut self, list: Oids, by: Option<Voucher<'a>>) -> Result<Oids, RepoError> {
        let size = size_of_names(&list) + 128;
        let next = self.lists.len();
        let (list, number) = match self.lists.get_key_value(&list) {
            Some((known, number)) => (known.clone(), *number),
            None => {
                self.lists.insert(list.clone(), next);
                (list, next)
            }
        };
        if let Some(signed) = self.signed_by(by)
            && signed.lists.insert(number)
        {
            signed.bytes += size;
        }
        self.hold(if number == next { size } else { 0 }, None)?;
        Ok(list)
    }

    /// Count the content `oid` of `bytes`, which an operation of `by` names. It counts once for
    /// everybody together, when it is `new`, and once for each key.
    pub fn hold_content(
        &mut self,
        oid: &str,
        bytes: u64,
        new: bool,
        by: Option<Voucher<'a>>,
    ) -> Result<(), RepoError> {
        let next = self.contents.len();
        let number = match self.contents.get(oid) {
            Some(&number) => number,
            None => *self.contents.entry(oid.to_owned()).or_insert(next),
        };
        if let Some(signed) = self.signed_by(by)
            && signed.contents.insert(number)
        {
            signed.bytes += bytes;
        }
        self.hold(if new { bytes } else { 0 }, None)
    }

    /// `e`, with who signed most of what there is too much of.
    pub fn too_much(&self, e: RepoError) -> RepoError {
        match e {
            RepoError::Reduce(source @ ReduceError::LimitExceeded { limit, .. }) => {
                RepoError::TooMuch {
                    source,
                    shares: self.shares(limit),
                }
            }
            e => e,
        }
    }

    /// Count `bytes` that are kept of `obj`, stored as `oid`, which was signed with a key that was
    /// revoked.
    pub fn hold_revoked(&mut self, bytes: u64, oid: &str, obj: &Value) -> Result<(), RepoError> {
        let by = self.trust.revoked_voucher(oid, obj);
        self.revoked.extend(by.map(|by| (by.actor, by.key)));
        self.hold(bytes, by)
    }

    /// Count what `other` holds, too: all of it is kept at the same time.
    pub fn hold_with(&mut self, other: Records<'a>) -> Result<(), RepoError> {
        for (by, more) in other.signed {
            let signed = self.signed.entry(by).or_default();
            signed.bytes += more.bytes;
            signed.operations += more.operations;
            signed.deps += more.deps;
        }
        self.revoked.extend(other.revoked);
        let counted = self.operations.add(other.operations.sum());
        let counted = counted.and_then(|()| self.deps.add(other.deps.sum()));
        counted.map_err(|e| self.too_much(e))?;
        self.hold(other.held.sum(), None)
    }

    /// Who signed most of what `limit` is about.
    fn shares(&self, limit: Limit) -> Vec<Share> {
        let shares = self.signed.iter().map(|((actor, key), signed)| Share {
            actor: (*actor).to_owned(),
            public_key: key.to_pem(),
            revoked: self.revoked.contains(&(*actor, *key)),
            bytes: signed.bytes,
            operations: signed.operations,
            deps: signed.deps,
        });
        let mut shares: Vec<Share> = shares.collect();
        shares.sort_by(|a, b| {
            let names = |s: &Share| (s.actor.clone(), s.public_key.clone());
            let most = b.of(limit).cmp(&a.of(limit));
            most.then_with(|| names(a).cmp(&names(b)))
        });
        shares.truncate(RepoError::MAX_SHARES);
        shares
    }

    /// `obj`, stored as `oid`, to be kept. If it does not have the form its type has, it is listed
    /// instead: whoever may store something must not be able to stop everybody else with it.
    pub fn keep<T: DeserializeOwned>(
        &mut self,
        oid: &str,
        obj: &Value,
        by: Option<Voucher<'a>>,
    ) -> Result<Option<T>, RepoError> {
        self.keep_as(footprint(obj), oid, obj, by)
    }

    /// [`keep`](Self::keep), where `obj` takes up `bytes`.
    fn keep_as<T: DeserializeOwned>(
        &mut self,
        bytes: u64,
        oid: &str,
        obj: &Value,
        by: Option<Voucher<'a>>,
    ) -> Result<Option<T>, RepoError> {
        self.hold(bytes, by)?;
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
    ) -> Result<(Vec<Said<T>>, usize), RepoError> {
        self.read_parts(kind, min, signed, |obj, _| Some(footprint(obj)))
    }

    /// [`read`](Self::read), where `cut` takes out of each what is not needed. It says how many
    /// bytes the rest takes up, or `None` if nothing is needed.
    pub fn read_parts<T: DeserializeOwned>(
        &mut self,
        kind: &str,
        min: &RoleName,
        signed: bool,
        cut: impl Fn(&Value, &mut T) -> Option<u64>,
    ) -> Result<(Vec<Said<T>>, usize), RepoError> {
        let (mut kept, mut dropped) = (Vec::new(), 0);
        for oid in self.store.oids(kind)? {
            let obj = match if_present(read(self.store, &oid)) {
                // Nobody can tell whose it is.
                Err(RepoError::Malformed { .. }) => {
                    self.malformed.push(oid.clone());
                    self.unread.push(oid);
                    continue;
                }
                obj => obj?,
            };
            let Some(obj) = obj else {
                continue;
            };
            let by = self.trust.voucher(&oid, &obj);
            if (signed && !self.trust.is_governed()) || !self.trust.suffices(by, min) {
                dropped += 1;
                continue;
            }
            let Ok(mut what) = typed(&oid, &obj) else {
                self.malformed.push(oid);
                continue;
            };
            if let Some(bytes) = cut(&obj, &mut what) {
                self.hold(bytes, by)?;
                let weight = weight(by);
                kept.push(Said { oid, what, weight });
            }
        }
        Ok((kept, dropped))
    }

    /// `obj`, the operation stored as `oid`, unless it is to be held back: somebody has to vouch
    /// for it, and it has to have the form of one.
    pub fn operation(
        &mut self,
        oid: &str,
        obj: &memo::Operation,
    ) -> Result<Option<Operation>, RepoError> {
        Ok(self.operation_by(oid, obj)?.0)
    }

    /// [`operation`](Self::operation), and who signed it, be it with a key that was revoked.
    pub fn operation_by(
        &mut self,
        oid: &str,
        obj: &memo::Operation,
    ) -> Result<(Option<Operation>, Option<Voucher<'a>>), RepoError> {
        let by = self.trust.voucher(oid, obj);
        if !self.trust.suffices(by, &RoleName::Proposer) {
            if !self.is_accepted(oid)? {
                let by = by.or_else(|| {
                    let by = self.trust.revoked_voucher(oid, obj)?;
                    self.revoked.insert((by.actor, by.key));
                    Some(by)
                });
                return Ok((None, by));
            }
            obj.check(oid)?;
            self.unsigned.insert(oid.to_owned());
        }
        self.count(deps(obj).count() as u64, by)?;
        // What it was built on is shared, so it counts by itself.
        let list = obj.get("causalDeps").map_or(0, footprint);
        let mut op: Option<Operation> = self.keep_as(footprint(obj) - list, oid, obj, by)?;
        if let Some(op) = &mut op {
            op.causal_deps = self.share(std::mem::take(&mut op.causal_deps), by)?;
        }
        if let (Some(op), Some(by)) = (&op, by)
            && !self.intents.contains_key(&op.intent_oid)
        {
            self.intents.insert(op.intent_oid.clone(), by);
        }
        let op = op.map(|op| Operation {
            oid: Some(oid.to_owned()),
            ..op
        });
        Ok((op, by))
    }

    /// Who to count the intent `oid` for.
    pub fn user_of(&self, oid: &str) -> Option<Voucher<'a>> {
        self.intents.get(oid).copied()
    }

    /// The operations that count although no member vouches for them: a reviewer promoted them, or
    /// they are part of a protected head.
    fn accepted_by_others(&mut self) -> Result<&Accepted, RepoError> {
        let accepted = match self.accepted.take() {
            Some(accepted) => accepted,
            None => {
                let (promotions, _) =
                    self.read::<Promotion>("promotion", &RoleName::Reviewer, false)?;
                let mut promoters: HashMap<String, Vec<Rc<str>>> = HashMap::new();
                for promotion in promotions {
                    let by: Rc<str> = promotion.what.by.into();
                    for op in promotion.what.ops {
                        let all = promoters.entry(op).or_default();
                        if !all.contains(&by) {
                            all.push(by.clone());
                        }
                    }
                }
                let unusable = self.lenient.then_some(&mut self.unusable);
                let [head, elsewhere] = protected(self.store, self.view, self.head, unusable)?;
                Accepted {
                    head,
                    elsewhere,
                    promoters,
                }
            }
        };
        Ok(self.accepted.insert(accepted))
    }

    /// Whether the operation `oid` counts although no member vouches for it: a reviewer promoted
    /// it, or it is part of a protected head.
    pub fn is_accepted(&mut self, oid: &str) -> Result<bool, RepoError> {
        Ok(self.is_settled(oid)? || self.accepted_by_others()?.promoters.contains_key(oid))
    }

    /// Whether the operation `oid` is part of a protected head, of whatever view.
    pub fn is_settled(&mut self, oid: &str) -> Result<bool, RepoError> {
        let accepted = self.accepted_by_others()?;
        Ok(accepted.head.contains(oid) || accepted.elsewhere.contains(oid))
    }

    /// Who promoted the operation `oid`, which was read before, or `None` if a member vouches for
    /// it. The name in an operation that nobody signed proves nothing, so whoever promoted it
    /// answers for it like an author. There may be nobody: it can be part of a protected head.
    pub fn promoters(&self, oid: &str) -> Option<&[Rc<str>]> {
        if !self.unsigned.contains(oid) {
            return None;
        }
        let accepted = self.accepted.as_ref();
        let promoters = accepted.and_then(|a| a.promoters.get(oid));
        Some(promoters.map_or(&[], Vec::as_slice))
    }

    /// The operations that are part of the protected head of the view. Does not look at those of
    /// other views.
    pub fn own_head(&self) -> Result<Cow<'_, HashSet<String>>, RepoError> {
        if let Some(head) = self.accepted.as_ref().map(|a| &a.head).or(self.head) {
            return Ok(Cow::Borrowed(head));
        }
        let head = self.store.get_ref(&format!("head:{}", self.view))?;
        let ops = match head {
            Some(oid) => checkpoint(self.store, &oid)?.head_ops,
            None => Vec::new(),
        };
        closure(self.store, ops, true, &HashSet::new()).map(Cow::Owned)
    }

    /// Whether the operation `oid`, for which no member vouches, is part of the protected head of
    /// the view.
    pub fn in_head(&self, oid: &str) -> bool {
        let accepted = self.accepted.as_ref();
        accepted.is_some_and(|a| a.head.contains(oid))
    }
}
