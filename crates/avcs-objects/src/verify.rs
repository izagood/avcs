//! Whether a record can be believed: its oid, who it says signed it, its signature, what it needs of
//! a newer version, and the rest of it, in this order.
//!
//! Whether the key that signed may do what the record says is not looked at.

use avcs_core::value::Map;
use avcs_core::{Value, compute_digest};

use crate::record::{RecordError, check_oid, check_record, check_signer, kind_of};
use crate::signature::{Approved, Inner, check_approval, check_inner, check_signature};

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// Gives the record with an oid, if it is here. It has to have been verified itself.
pub type Find<'f> = &'f dyn Fn(&str) -> Option<Value>;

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
pub(crate) fn look_up(map: &Map, oid: &str, kind: &str, find: Find) -> Result<Value, RecordError> {
    let refs = map.get("refs").and_then(Value::as_obj);
    let Some(digest) = refs.and_then(|refs| text(refs, oid)) else {
        return invalid(format!("refs does not have {oid}"));
    };
    let Some(found) = find(oid) else {
        return Err(RecordError::Missing(oid.to_owned()));
    };
    match compute_digest(kind, fields(&found)?)? == digest {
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
fn referred(map: &Map, name: &str, kind: &str, find: Find) -> Result<Value, RecordError> {
    let found = look_up(map, oid_in(map, name, kind)?, kind, find)?;
    // What it needs of a newer version is needed here, too.
    check_record(&found)?;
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
    check_record(&found)?;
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
pub fn verify_record(record: &Value, find: Find) -> Checked {
    let map = fields(record)?;
    let kind = text(map, "type").unwrap_or_default();
    check_signed(record, find)?;
    check_record(record)?;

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
    request: &Value,
    follow: impl Fn(&Map, &str, &str) -> Result<Value, RecordError>,
) -> Result<ApprovedBy, RecordError> {
    let request = fields(request)?;
    let digest = compute_digest("owner_request", request)?;
    if text(fields(approval)?, "requestDigest") != Some(&digest) {
        return invalid("requestDigest is not that of the request");
    }
    let kind = text(request, "kind").unwrap_or_default();
    let params = request.get("params").and_then(Value::as_obj);
    // For a register there is no list yet, and for a recover nobody has its keys any more.
    let mut keys = match kind {
        "register" | "recover" => Vec::new(),
        _ => {
            let list = follow(request, "listOid", "owner_list")?;
            items(fields(&list)?, "keys").to_vec()
        }
    };
    let of_list = keys.len();
    // Who moves to another server brings no key: those there are registered there.
    let brings_keys = match kind {
        "register" | "recover" => true,
        "owner_keys" => params.is_some_and(|params| is_null(params, "moveTo")),
        _ => false,
    };
    if let Some(params) = params.filter(|_| brings_keys) {
        for key in items(params, "keys") {
            let public = key.str_field("publicKey");
            if !keys.iter().any(|old| old.str_field("publicKey") == public) {
                keys.push(key.clone());
            }
        }
    }
    let approved = check_approval(approval, &keys)?;
    let public = Some(approved.public_key.as_str());
    let is_new = !keys[..of_list]
        .iter()
        .any(|key| key.str_field("publicKey") == public);
    Ok(ApprovedBy { approved, is_new })
}
