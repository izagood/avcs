//! Whether a record can be believed: its oid, who it says signed it, its signature, what it needs of
//! a newer version, and the rest of it, in this order.
//!
//! Whether the key that signed may do what the record says is not looked at.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;

use avcs_core::value::Map;
use avcs_core::{Value, compute_digest};

use crate::record::{RecordError, Rule, check_oid, check_record, check_signer, kind_of};
use crate::signature::{
    Approved, Inner, check_approval, check_inner, check_older_signature, check_signature,
};

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// A record that others are checked with.
///
/// It does not change, so what is found out about it is kept. Whoever gives the same one each time
/// it is asked for has that done once, however many others refer to it.
#[derive(Debug)]
pub struct Record {
    value: Value,
    /// Its hash as a record of the kind that it says it is.
    digest: OnceCell<Result<String, RecordError>>,
    /// What [`check_record`] says of it. Only records with keys, and what owners ask for, are looked
    /// at so, and no [`Rule`] is for those.
    checked: OnceCell<Checked>,
    /// The keys that it has as an `owner_list`.
    keys: OnceCell<OwnerKeys>,
    /// The keys that it brings as an `owner_request`.
    brought: OnceCell<OwnerKeys>,
    /// The key that made its signature over an oid, as an object of an older kind, and that oid.
    signer: OnceCell<(String, Result<String, RecordError>)>,
}

impl From<Value> for Record {
    fn from(value: Value) -> Self {
        Self {
            value,
            digest: OnceCell::new(),
            checked: OnceCell::new(),
            keys: OnceCell::new(),
            brought: OnceCell::new(),
            signer: OnceCell::new(),
        }
    }
}

impl Deref for Record {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.value
    }
}

impl Record {
    /// Its hash as a record of the kind `kind`.
    pub(crate) fn digest(&self, kind: &str) -> Result<String, RecordError> {
        let compute = || Ok(compute_digest(kind, fields(&self.value)?)?);
        match self.value.str_field("type") == Some(kind) {
            true => self.digest.get_or_init(compute).clone(),
            false => compute(),
        }
    }

    fn check(&self) -> Checked {
        self.checked
            .get_or_init(|| check_record(&self.value, &[]))
            .clone()
    }

    /// The key that made its signature over `oid`, as an object of an older kind.
    pub(crate) fn signer(&self, oid: &str) -> Result<String, RecordError> {
        let check = || check_older_signature(fields(&self.value)?, oid).map(str::to_owned);
        let (of, signer) = self.signer.get_or_init(|| (oid.to_owned(), check()));
        match of == oid {
            true => signer.clone(),
            false => check(),
        }
    }

    fn keys(&self) -> &OwnerKeys {
        self.keys
            .get_or_init(|| OwnerKeys::of(self.value.as_obj(), false))
    }

    fn brought(&self) -> &OwnerKeys {
        let params = || self.value.get("params").and_then(Value::as_obj);
        self.brought.get_or_init(|| OwnerKeys::of(params(), true))
    }
}

/// Keys of owners, to be found by what an approval says of them.
#[derive(Debug, Default)]
struct OwnerKeys {
    by_id: HashMap<String, Vec<Value>>,
    public: HashSet<Option<String>>,
}

/// The public key of the key `key` of an owner.
fn public_of(key: &Value) -> Option<String> {
    key.str_field("publicKey").map(str::to_owned)
}

impl OwnerKeys {
    /// The `keys` of `map`. If `once`, then of two with the same public key only the first counts.
    fn of(map: Option<&Map>, once: bool) -> Self {
        let mut found = Self::default();
        for key in map.map_or(&[][..], |map| items(map, "keys")) {
            if !found.public.insert(public_of(key)) && once {
                continue;
            }
            if let Some(id) = key.str_field("id") {
                let same = found.by_id.entry(id.to_owned()).or_default();
                same.push(key.clone());
            }
        }
        found
    }

    fn with_id(&self, id: &str) -> &[Value] {
        self.by_id.get(id).map_or(&[], Vec::as_slice)
    }
}

/// Gives the record with an oid, if it is here. It has to have been verified itself.
pub type Find<'f> = &'f dyn Fn(&str) -> Option<Rc<Record>>;

pub(crate) fn text<'m>(map: &'m Map, name: &str) -> Option<&'m str> {
    map.get(name).and_then(Value::as_str)
}

pub(crate) fn fields(value: &Value) -> Result<&Map, RecordError> {
    match value.as_obj() {
        Some(map) => Ok(map),
        None => invalid("not an object"),
    }
}

/// The record of the kind `kind` with the oid `oid`, which `map` refers to. It is the one with the
/// hash that `refs` has. What it needs of a newer version is not looked at.
pub(crate) fn look_up(
    map: &Map,
    oid: &str,
    kind: &str,
    find: Find,
) -> Result<Rc<Record>, RecordError> {
    let refs = map.get("refs").and_then(Value::as_obj);
    let Some(digest) = refs.and_then(|refs| text(refs, oid)) else {
        return invalid(format!("refs does not have {oid}"));
    };
    let Some(found) = find(oid) else {
        return Err(RecordError::Missing(vec![oid.to_owned()]));
    };
    match found.digest(kind)? == digest {
        true => Ok(found),
        false => invalid(format!("refs has another hash of {oid}")),
    }
}

/// The oid of the kind `kind` in the field `name` of `map`.
pub(crate) fn oid_in<'m>(map: &'m Map, name: &str, kind: &str) -> Result<&'m str, RecordError> {
    match text(map, name).filter(|oid| kind_of(oid) == Some(kind)) {
        Some(oid) => Ok(oid),
        None => invalid(format!("{name} is not the oid of a {kind}")),
    }
}

/// The record of the kind `kind` that the field `name` of `map` has the oid of.
fn referred(map: &Map, name: &str, kind: &str, find: Find) -> Result<Rc<Record>, RecordError> {
    let found = look_up(map, oid_in(map, name, kind)?, kind, find)?;
    // What it needs of a newer version is needed here, too.
    found.check()?;
    Ok(found)
}

/// The key that has to have made the `sig` of a record, or none if it needs none.
fn signer(kind: &str, map: &Map, find: Find) -> Result<Option<String>, RecordError> {
    let key_in = |map: &Map| match text(map, "publicKey") {
        Some(key) => Ok(Some(key.to_owned())),
        None => invalid("the record that should have the key of who signed has none"),
    };
    match kind {
        "owner_list" | "owner_approval" => return Ok(None),
        "owner_recovery" => {
            let list = referred(map, "listOid", "owner_list", find)?;
            return match list.get("recovery").and_then(Value::as_obj) {
                Some(recovery) => key_in(recovery),
                None => invalid("the list cannot be recovered"),
            };
        }
        "server_key" if matches!(text(map, "step"), Some("first" | "cut")) => {
            // Whoever made it signed it, so it must not look as if a key known before did.
            return match ["serverKeyOid", "by"].iter().all(|name| is_null(map, name)) {
                true => key_in(map),
                false => invalid("a key that signs its own record names no other"),
            };
        }
        _ => {}
    }
    if let Some(by) = text(map, "by") {
        return Ok(Some(by.to_owned()));
    }
    if kind == "owner_request" {
        return Ok(None);
    }
    let oid = oid_in(map, "serverKeyOid", "server_key")?;
    let found = look_up(map, oid, "server_key", find)?;
    // The new key in an announce does not sign anything yet, and a withdraw has none.
    if matches!(
        found.str_field("step"),
        None | Some("announce" | "withdraw")
    ) {
        return invalid("serverKeyOid is not a step that gives a key to sign with");
    }
    found.check()?;
    key_in(fields(&found)?)
}

pub(crate) fn is_null(map: &Map, name: &str) -> bool {
    matches!(map.get(name), None | Some(Value::Null))
}

pub(crate) fn items<'m>(map: &'m Map, name: &str) -> &'m [Value] {
    match map.get(name) {
        Some(Value::Arr(items)) => items,
        _ => &[],
    }
}

/// Check the oid of a record, who it says signed it, and then its `sig`, and nothing else.
///
/// Gives whether there is such a signature to check. The kinds without one, and a request from the
/// window of an owner, have none. If the record with the key needs a newer version, so does this.
pub fn check_signed(record: &Value, find: Find) -> Result<bool, RecordError> {
    let map = fields(record)?;
    let kind = text(map, "type").unwrap_or_default();
    check_oid(kind, map)?;
    check_signer(kind, map)?;
    match signer(kind, map, find)? {
        Some(key) => check_signature(record, &key).map(|()| true),
        None => Ok(false),
    }
}

/// Check a record before it is stored, or when it is used for the first time.
///
/// `find` gives the records that have the keys: those of servers and of owners. If one is not
/// there, that is [`Missing`](RecordError::Missing), and nothing is known about this one yet.
///
/// The signature is looked at before what the record needs of a newer version. But
/// [`Newer`](RecordError::Newer) does not say that it is right. Nobody knows that if
///
/// - the record with the key needs a newer version,
/// - it is an `owner_approval` or an `owner_list`, which others vouch for or which has the
///   signature in it, or a request that has none.
///
/// [`check_signed`] tells. Without a right signature anybody can have made the record, so nothing
/// may be stopped because of it.
///
/// That an `owner_list` is right only means that it looks right by itself. Whether the owner
/// approved it, [`check_relations`](crate::relations::check_relations) tells.
///
/// `rules` are those that the caller follows. See [`Rule`].
pub fn verify_record(record: &Value, find: Find, rules: &[Rule]) -> Checked {
    let map = fields(record)?;
    let kind = text(map, "type").unwrap_or_default();
    check_signed(record, find)?;
    check_record(record, rules)?;

    match kind {
        "server_key" => {
            for (name, which) in [
                ("newKeySig", Inner::NewKey),
                ("legacyRootSig", Inner::LegacyRoot),
            ] {
                if map.contains_key(name) {
                    check_inner(record, which)?;
                }
            }
            Ok(())
        }
        // Whether it has to be there has been looked at.
        "commit" => match map.get("root").and_then(|root| root.get("founderSig")) {
            None | Some(Value::Null) => Ok(()),
            Some(_) => check_inner(record, Inner::Founder),
        },
        "test_run" => {
            for (at, job) in items(map, "jobs").iter().enumerate() {
                if job.str_field("runnerSig").is_some() {
                    check_inner(record, Inner::Runner(at))?;
                }
            }
            Ok(())
        }
        "owner_approval" => approved(record, find).map(drop),
        _ => Ok(()),
    }
}

/// An approval that is signed right, and whether its key is one of those that are asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedBy {
    /// Which key it was, and where.
    pub approved: Approved,
    /// Whether only the request itself brings the key, and the list that it names does not have it.
    /// Such an approval says that the key can be used, and nothing else: it does not count among
    /// those that the request needs, for how long to wait, or to cancel anything.
    pub is_new: bool,
}

/// Check the signature in an `owner_approval` with the keys that may approve what it is for: those
/// of the list that the request names, and those that the request itself brings.
///
/// The signature is over `requestDigest`, so that has to be the hash of this very request.
pub fn approved(approval: &Value, find: Find) -> Result<ApprovedBy, RecordError> {
    let map = fields(approval)?;
    let request = referred(map, "requestOid", "owner_request", find)?;
    approved_with(approval, &request, |map, name, kind| {
        referred(map, name, kind, find)
    })
}

/// As [`approved`], for the `request` that the approval names. `follow` gives the record of a kind
/// that a field of another one has the oid of.
pub(crate) fn approved_with(
    approval: &Value,
    asked: &Record,
    follow: impl Fn(&Map, &str, &str) -> Result<Rc<Record>, RecordError>,
) -> Result<ApprovedBy, RecordError> {
    let request = fields(asked)?;
    let digest = asked.digest("owner_request")?;
    if text(fields(approval)?, "requestDigest") != Some(&digest) {
        return invalid("requestDigest is not that of the request");
    }
    let kind = text(request, "kind").unwrap_or_default();
    let params = request.get("params").and_then(Value::as_obj);
    // For a register there is no list yet, and for a recover nobody has its keys any more.
    let list = match kind {
        "register" | "recover" => None,
        _ => {
            let list = follow(request, "listOid", "owner_list")?;
            fields(&list)?;
            Some(list)
        }
    };
    // Who moves to another server brings no key: those there are registered there.
    let brings_keys = match kind {
        "register" | "recover" => true,
        "owner_keys" => params.is_some_and(|params| is_null(params, "moveTo")),
        _ => false,
    };
    // Only one that has the id that the approval names can be it, and none if there are two.
    let id = approval.str_field("keyId").unwrap_or_default();
    let of_list = list.as_ref().map(|list| list.keys());
    let is_in_list =
        |public: &Option<String>| of_list.is_some_and(|keys| keys.public.contains(public));
    let old = of_list.map_or(&[][..], |keys| keys.with_id(id));
    let new = match brings_keys {
        true => asked.brought().with_id(id),
        false => &[],
    };
    // A key that the list has, too, is as the list has it.
    let new = new.iter().filter(|key| !is_in_list(&public_of(key)));
    let keys: Vec<Value> = old.iter().chain(new).take(2).cloned().collect();
    let approved = check_approval(approval, &keys)?;
    let is_new = !is_in_list(&Some(approved.public_key.clone()));
    Ok(ApprovedBy { approved, is_new })
}

#[cfg(test)]
mod tests {
    use avcs_core::identity::{generate_keypair, sign_message};

    use super::*;

    #[test]
    fn a_signature_is_kept_only_for_the_oid_that_it_is_over() {
        let pair = generate_keypair().unwrap();
        let text = r#"{"type":"operation","sig":{"alg":"ed25519"}}"#;
        let mut value = Value::from_json(text).unwrap();
        if let Value::Obj(map) = &mut value
            && let Some(Value::Obj(sig)) = map.get_mut("sig")
        {
            let made = sign_message(&pair.private_key, "operation_a").unwrap();
            sig.insert("sig".to_owned(), made.into());
            sig.insert("keyId".to_owned(), pair.public_key.clone().into());
        }
        // Whichever is asked for first, and again.
        for first in ["operation_a", "operation_b"] {
            let record = Record::from(value.clone());
            for oid in [first, "operation_a", "operation_b", "operation_a"] {
                let found = record.signer(oid);
                match oid {
                    "operation_a" => assert_eq!(found, Ok(pair.public_key.clone())),
                    _ => assert!(found.is_err()),
                }
            }
        }
    }
}
