//! Whether a record fits the ones that it refers to.
//!
//! [`verify_record`](crate::verify::verify_record) looks at one record and its signatures. This
//! looks at what has to be the same, or to follow, in the others. It also looks at the parts of the
//! records of owners that this version does not use yet: that they fit does not mean that they can
//! be used, which `verify_record` tells.
//!
//! What only the chain of commits or the time can tell is not looked at: whether a list is the one
//! that a repository follows now, whether a request was used before, and how long to wait.

use std::collections::BTreeSet;

use avcs_core::Value;
use avcs_core::value::Map;

use crate::record::{RecordError, check_salt};
use crate::signature::{check_approval, check_signature};
use crate::verify::{Find, fields, look_up, oid_in, text};

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// Check that `record` fits the records that it refers to.
///
/// `find` gives those. They, and `record` itself, have to have been verified. One that is not there
/// is [`Missing`](RecordError::Missing), and nothing is known yet.
pub fn check_relations(record: &Value, find: Find) -> Checked {
    let map = fields(record)?;
    match text(map, "type").unwrap_or_default() {
        "owner_list" => list_fits(map, find),
        "owner_keys" => keys_fit(map, find),
        "owner_recovery" => recovery_fits(map, find),
        "owner_request" => {
            said_fits(map, find)?;
            request_fits(map, find)
        }
        "test_run" => run_fits(map, find),
        "grant" => {
            grant_fits(map, find)?;
            approvals_fit(map, find)
        }
        "revoke" | "server_key" | "moved" | "hide" => approvals_fit(map, find),
        _ => Ok(()),
    }
}

/// The record in the field `name` of `map`, and its oid.
fn follow<'m>(
    map: &'m Map,
    name: &str,
    kind: &str,
    find: Find,
) -> Result<(&'m str, Value), RecordError> {
    let oid = oid_in(map, name, kind)?;
    Ok((oid, look_up(map, oid, kind, find)?))
}

fn is_there(map: &Map, name: &str) -> bool {
    !matches!(map.get(name), None | Some(Value::Null))
}

fn items<'m>(map: &'m Map, name: &str) -> &'m [Value] {
    match map.get(name) {
        Some(Value::Arr(items)) => items,
        _ => &[],
    }
}

fn same(a: &Map, b: &Map, names: &[&str], what: &str) -> Checked {
    match names.iter().find(|name| a.get(**name) != b.get(**name)) {
        Some(name) => invalid(format!("{name} is not that of {what}")),
        None => Ok(()),
    }
}

/// The public keys in `keys`. Whether two keys are the same is told by these, not by their ids.
fn public_keys(map: &Map) -> BTreeSet<&str> {
    let keys = items(map, "keys").iter();
    keys.filter_map(|key| key.str_field("publicKey")).collect()
}

/// `seq` is one more than in the record before.
fn check_next(map: &Map, prev: &Map) -> Checked {
    let seq = |map: &Map| map.get("seq").and_then(Value::as_int);
    match seq(prev).and_then(|seq| seq.checked_add(1)) == seq(map) {
        true => Ok(()),
        false => invalid("seq is not one more than that of prev"),
    }
}

/// A request, and the public keys that approved it.
struct Asked {
    oid: String,
    request: Value,
    by: BTreeSet<String>,
}

impl Asked {
    fn map(&self) -> Result<&Map, RecordError> {
        fields(&self.request)
    }

    fn kind(&self) -> &str {
        self.request.str_field("kind").unwrap_or_default()
    }

    fn params(&self) -> Result<&Map, RecordError> {
        params(self.map()?)
    }

    /// How many of `keys` approved it.
    fn count(&self, keys: &BTreeSet<&str>) -> usize {
        keys.iter().filter(|key| self.by.contains(**key)).count()
    }
}

fn params(request: &Map) -> Result<&Map, RecordError> {
    match request.get("params").and_then(Value::as_obj) {
        Some(params) => Ok(params),
        None => invalid("a request without params"),
    }
}

/// What the `approvals` of `map` approve. Those of the same request are together, and two by the
/// same public key are one.
fn asked(map: &Map, find: Find) -> Result<Vec<Asked>, RecordError> {
    let mut all: Vec<Asked> = Vec::new();
    for oid in items(map, "approvals").iter().filter_map(Value::as_str) {
        let approval = look_up(map, oid, "owner_approval", find)?;
        let of = fields(&approval)?;
        let (oid, request) = follow(of, "requestOid", "owner_request", find)?;
        let digest = of.get("refs").and_then(|refs| refs.get(oid));
        if digest != of.get("requestDigest") {
            return invalid("requestDigest is not that of the request in refs");
        }
        let key = check_approval(&approval, &may_approve(fields(&request)?, find)?)?.public_key;
        match all.iter_mut().find(|asked| asked.oid == oid) {
            Some(asked) => {
                asked.by.insert(key);
            }
            None => all.push(Asked {
                oid: oid.to_owned(),
                by: BTreeSet::from([key]),
                request,
            }),
        }
    }
    Ok(all)
}

/// The keys that can approve `request`: those of the list that it names, and those that it brings
/// itself, as each new key of a list has to approve it, too.
fn may_approve(request: &Map, find: Find) -> Result<Vec<Value>, RecordError> {
    let kind = text(request, "kind").unwrap_or_default();
    let mut keys = Vec::new();
    if !matches!(kind, "register" | "recover") {
        let (_, list) = follow(request, "listOid", "owner_list", find)?;
        keys.extend_from_slice(items(fields(&list)?, "keys"));
    }
    if matches!(kind, "register" | "recover" | "owner_keys") {
        for key in items(params(request)?, "keys") {
            let public = key.str_field("publicKey");
            if !keys.iter().any(|old| old.str_field("publicKey") == public) {
                keys.push(key.clone());
            }
        }
    }
    Ok(keys)
}

/// The one request that all the `approvals` of `map` are for.
fn asked_once(map: &Map, find: Find) -> Result<Asked, RecordError> {
    let mut all = asked(map, find)?;
    match (all.pop(), all.is_empty()) {
        (Some(asked), true) => {
            request_fits(asked.map()?, find)?;
            Ok(asked)
        }
        _ => invalid("the approvals are not all for one request"),
    }
}

/// What the owner was told is here, and nobody can guess it from its hash. That is for whoever asks:
/// it does not go everywhere that the approvals go, and can be erased.
fn said_fits(map: &Map, find: Find) -> Checked {
    if let Some(oid) = text(map, "saidOid") {
        let Some(blob) = find(oid) else {
            return Err(RecordError::Missing(oid.to_owned()));
        };
        check_salt(&blob)?;
        if avcs_core::compute_oid("blob", fields(&blob)?)? != oid {
            return invalid("what was said is another blob");
        }
    }
    Ok(())
}

fn request_fits(map: &Map, find: Find) -> Checked {
    let kind = text(map, "kind").unwrap_or_default();
    if is_there(map, "listOid") {
        let (_, list) = follow(map, "listOid", "owner_list", find)?;
        let list = fields(&list)?;
        // One for a repository has another scope: which list that follows is not known here.
        let has_account = map.get("scope").and_then(|scope| scope.get("serverId"));
        if has_account.is_some() {
            same(map, list, &["scope"], "the list")?;
        }
        if kind == "recover" {
            let params = params(map)?;
            if !is_there(list, "recovery") {
                return invalid("the list cannot be recovered");
            }
            same(params, list, &["recovery"], "the list")?;
            if !public_keys(params).is_disjoint(&public_keys(list)) {
                return invalid("a key of the list is not a new one");
            }
        }
    }
    let (name, wanted) = match kind {
        "cancel" => ("target", None),
        "restore" => ("deleteRequest", Some("delete")),
        _ => return Ok(()),
    };
    let oid = oid_in(params(map)?, name, "owner_request")?;
    let target = look_up(map, oid, "owner_request", find)?;
    let target = fields(&target)?;
    same(map, target, &["scope"], "the request that it is about")?;
    match text(target, "kind") {
        // Only an owner_recovery cancels that.
        Some("recover") => invalid("a recover is not cancelled by a request"),
        other if wanted.is_some() && other != wanted => invalid("it was not deleted by that"),
        _ => Ok(()),
    }
}

/// The `owner_recovery` in the field `name`, which has the step `step` and is about the same
/// request and list.
fn recovery_in(
    map: &Map,
    name: &str,
    step: &str,
    [request, list]: [&str; 2],
    find: Find,
) -> Result<Value, RecordError> {
    let (_, found) = follow(map, name, "owner_recovery", find)?;
    let of = fields(&found)?;
    if text(of, "step") != Some(step) {
        return invalid(format!("{name} is not a {step}"));
    }
    if text(of, "requestOid") != Some(request) || text(of, "listOid") != Some(list) {
        return invalid(format!("{name} is about another request or list"));
    }
    recovery_fits(of, find)?;
    Ok(found)
}

fn recovery_fits(map: &Map, find: Find) -> Checked {
    let step = text(map, "step").unwrap_or_default();
    let (list_oid, list) = follow(map, "listOid", "owner_list", find)?;
    let list = fields(&list)?;
    let key = list
        .get("recovery")
        .and_then(|key| key.str_field("publicKey"));
    let Some(key) = key else {
        return invalid("the list cannot be recovered");
    };
    check_signature(&Value::Obj(map.clone()), key)?;
    same(map, list, &["scope"], "the list")?;

    let (request_oid, request) = follow(map, "requestOid", "owner_request", find)?;
    let request = fields(&request)?;
    same(map, request, &["scope", "listOid"], "the request")?;
    let wanted = match step {
        "confirm" => "owner_keys",
        _ => "recover",
    };
    if text(request, "kind") != Some(wanted) {
        return invalid(format!("a {step} is about a request for {wanted}"));
    }
    match step {
        "cancel" | "finish" => {
            recovery_in(map, "prev", "start", [request_oid, list_oid], find).map(drop)
        }
        _ if is_there(map, "prev") => invalid(format!("a {step} follows nothing")),
        _ => Ok(()),
    }
}

fn list_fits(map: &Map, find: Find) -> Checked {
    let asked = asked_once(map, find)?;
    let (request, params) = (asked.map()?, asked.params()?);
    same(map, request, &["scope"], "the request")?;
    same(map, params, &["keys", "recovery"], "the request")?;
    // To change the keys does not ask for a place.
    if asked.kind() != "owner_keys" {
        same(map, params, &["place"], "the request")?;
    }
    let keys = public_keys(map);
    let is_by_all = asked.count(&keys) == keys.len();
    if !is_there(map, "prev") {
        return match asked.kind() == "register" && is_by_all {
            true => Ok(()),
            false => invalid("not every key of the first list approved to register it"),
        };
    }

    let (prev_oid, prev) = follow(map, "prev", "owner_list", find)?;
    let prev = fields(&prev)?;
    check_next(map, prev)?;
    same(map, prev, &["scope"], "prev")?;
    if text(request, "listOid") != Some(prev_oid) {
        return invalid("the request is about another list than prev");
    }
    let about = [asked.oid.as_str(), prev_oid];
    let old = public_keys(prev);
    match asked.kind() {
        "owner_keys" => {
            let added: BTreeSet<&str> = keys.difference(&old).copied().collect();
            if asked.count(&added) != added.len() {
                return invalid("a new key did not approve");
            }
            let by_old = asked.count(&old);
            let is_changed = prev.get("recovery") != map.get("recovery");
            // To begin with a recovery needs two, as nobody can confirm it.
            let needed = match is_changed && !is_there(prev, "recovery") {
                true => 2,
                false => 1,
            };
            if by_old < needed {
                return invalid("too few keys of the list before approved");
            }
            match is_changed && is_there(prev, "recovery") {
                true => recovery_in(map, "recoveryOid", "confirm", about, find).map(drop),
                false if is_there(map, "recoveryOid") => {
                    invalid("there is nothing to confirm or to recover")
                }
                false => Ok(()),
            }
        }
        "recover" if is_by_all => recovery_in(map, "recoveryOid", "finish", about, find).map(drop),
        "recover" => invalid("a new key did not approve"),
        kind => invalid(format!("a request for {kind} makes no list")),
    }
}

fn keys_fit(map: &Map, find: Find) -> Checked {
    let (list_oid, list) = follow(map, "listOid", "owner_list", find)?;
    let list = fields(&list)?;
    same(map, list, &["keys"], "the list")?;
    if !is_there(map, "prev") {
        let asked = asked_once(map, find)?;
        let request = asked.map()?;
        if asked.kind() != "accept" || text(request, "listOid") != Some(list_oid) {
            return invalid("the first keys are not those that accepted the repository");
        }
        return check_repo(map, request);
    }

    let (_, prev) = follow(map, "prev", "owner_keys", find)?;
    let prev = fields(&prev)?;
    check_next(map, prev)?;
    same(map, prev, &["repoId"], "prev")?;
    if is_there(map, "releaseOid") {
        // Which list it goes back to, the chain tells.
        return match is_there(map, "confirmOid") {
            true => invalid("a release has nothing to confirm"),
            false => Ok(()),
        };
    }
    let kinds = asked(map, find)?;
    if kinds.iter().any(|asked| asked.kind() == "transfer") {
        // This version has no transfers.
        return Err(RecordError::Newer(vec!["kind=transfer".to_owned()]));
    }
    let asked = asked_once(map, find)?;
    let (request, params) = (asked.map()?, asked.params()?);
    let (left_oid, left) = follow(prev, "listOid", "owner_list", find)?;
    let left = fields(&left)?;
    if let Some(to) = params.get("moveTo").and_then(Value::as_obj) {
        if asked.kind() != "owner_keys" || text(request, "listOid") != Some(left_oid) {
            return invalid("the request is about another list than the one that is left");
        }
        if text(to, "listOid") != Some(list_oid) {
            return invalid("listOid is not the list that it moves to");
        }
        let repo = text(map, "repoId");
        if !items(to, "repos").iter().any(|to| to.as_str() == repo) {
            return invalid("the request does not move this repository");
        }
        if asked.count(&public_keys(left)) == 0 {
            return invalid("no key of the list that is left approved");
        }
        return match is_there(left, "recovery") {
            true => {
                let about = [asked.oid.as_str(), left_oid];
                recovery_in(map, "confirmOid", "confirm", about, find).map(drop)
            }
            false => no_confirm(map),
        };
    }
    no_confirm(map)?;
    // The approvals are those of the list, so they are looked at with it.
    if map.get("approvals") != list.get("approvals") {
        return invalid("the approvals are not those of the list");
    }
    list_fits(list, find)?;
    let mut at = list.clone();
    while let Some(oid) = text(&at, "prev").map(str::to_owned) {
        if oid == left_oid {
            return Ok(());
        }
        let before = look_up(&at, &oid, "owner_list", find)?;
        check_next(&at, fields(&before)?)?;
        at = fields(&before)?.clone();
    }
    invalid("the list does not follow the one before")
}

fn no_confirm(map: &Map) -> Checked {
    match is_there(map, "confirmOid") {
        true => invalid("there is nothing to confirm"),
        false => Ok(()),
    }
}

/// A request for a repository is for that of `map`.
fn check_repo(map: &Map, request: &Map) -> Checked {
    let repo = request.get("scope").and_then(|scope| scope.get("repoId"));
    match repo.is_none() || repo == map.get("repoId") {
        true => Ok(()),
        false => invalid("the approved request is for another repository"),
    }
}

fn approvals_fit(map: &Map, find: Find) -> Checked {
    for asked in asked(map, find)? {
        request_fits(asked.map()?, find)?;
        check_repo(map, asked.map()?)?;
    }
    Ok(())
}

fn grant_fits(map: &Map, find: Find) -> Checked {
    if !is_there(map, "replaces") {
        return Ok(());
    }
    let (_, before) = follow(map, "replaces", "grant", find)?;
    let names = ["key", "parent", "repoId"];
    same(map, fields(&before)?, &names, "the grant that it replaces")
}

fn run_fits(map: &Map, find: Find) -> Checked {
    for job in items(map, "jobs").iter().filter_map(Value::as_obj) {
        let Some(from) = job.get("reusedFrom").and_then(Value::as_obj) else {
            continue;
        };
        let oid = oid_in(from, "oid", "test_run")?;
        let run = look_up(map, oid, "test_run", find)?;
        let mut jobs = items(fields(&run)?, "jobs")
            .iter()
            .filter_map(Value::as_obj);
        let is_it = |old: &&Map| {
            old.get("name") == job.get("name") && old.get("configOid") == from.get("configOid")
        };
        let Some(old) = jobs.find(is_it) else {
            return invalid(format!("{oid} does not have the job that is used again"));
        };
        if is_there(old, "reusedFrom") {
            return invalid("the job that is used again was not run there");
        }
        let names = [
            "runner",
            "runnerOwner",
            "place",
            "isolation",
            "image",
            "inputsDigest",
            "result",
        ];
        same(job, old, &names, "the job that is used again")?;
    }
    Ok(())
}
