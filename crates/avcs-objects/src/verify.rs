//! Whether a record can be believed: its oid, its signatures and its fields, in this order.
//!
//! Whether the key that signed may do what the record says is not looked at.

use avcs_core::value::Map;
use avcs_core::{Value, compute_digest};

use crate::record::{RecordError, check_oid, check_record, kind_of};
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
        "server_key" if matches!(text(map, "step"), Some("first" | "cut")) => return key_in(map),
        _ => {}
    }
    if let Some(by) = text(map, "by") {
        return Ok(Some(by.to_owned()));
    }
    if kind == "owner_request" {
        return Ok(None);
    }
    key_in(fields(&referred(map, "serverKeyOid", "server_key", find)?)?)
}

/// Check a record before it is stored, or when it is used for the first time.
///
/// `find` gives the records that have the keys: those of servers and of owners. If one is not
/// there, that is [`Missing`](RecordError::Missing), and nothing is known about this one yet.
///
/// The signature is looked at before what the record needs of a newer version. So
/// [`Newer`](RecordError::Newer) says that the signature is right, unless it is the record with
/// the key that needs a newer version.
pub fn verify_record(record: &Value, find: Find) -> Checked {
    let map = fields(record)?;
    let kind = text(map, "type").unwrap_or_default();
    check_oid(kind, map)?;
    if let Some(key) = signer(kind, map, find)? {
        check_signature(record, &key)?;
    }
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
            let jobs = match map.get("jobs") {
                Some(Value::Arr(jobs)) => jobs.as_slice(),
                _ => &[],
            };
            for (at, job) in jobs.iter().enumerate() {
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

/// Check the signature in an `owner_approval` with the keys that may approve what it is for: those
/// of the list that the request names, or those that the request itself brings.
pub fn approved(approval: &Value, find: Find) -> Result<Approved, RecordError> {
    let request = referred(fields(approval)?, "requestOid", "owner_request", find)?;
    let from = match request.str_field("kind") {
        // There is no list yet, or nobody has its keys any more.
        Some("register" | "recover") => request.get("params").cloned(),
        _ => Some(referred(fields(&request)?, "listOid", "owner_list", find)?),
    };
    match from.as_ref().and_then(|from| from.get("keys")) {
        Some(Value::Arr(keys)) => check_approval(approval, keys),
        _ => invalid("the request has no keys that could approve it"),
    }
}
