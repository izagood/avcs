//! Whether a record fits the ones that it refers to.
//!
//! [`verify_record`] looks at one record and its signatures. This
//! looks at what has to be the same, or to follow, in the others. It also looks at the parts of the
//! records of owners that this version does not use yet: that they fit does not mean that they can
//! be used, which `verify_record` tells.
//!
//! What only the chain of commits or the time can tell is not looked at: whether a list is the one
//! that a repository follows now, whether a request was used before, which computers there are, which
//! key the server had at a commit, and how long to wait. Where nothing can be said without that, the
//! record needs a newer version.

use std::collections::BTreeSet;
use std::rc::Rc;

use avcs_core::Value;
use avcs_core::value::Map;

use crate::record::{RecordError, check_salt, check_unused_parts};
use crate::signature::check_signature;
use crate::verify::{
    ApprovedBy, Find, Record, approved_with, fields, is_null, items, look_up, oid_in, text,
    verify_record,
};

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

fn newer<T>(name: &str) -> Result<T, RecordError> {
    Err(RecordError::Newer(vec![name.to_owned()]))
}

/// Check that `record` fits the records that it refers to.
///
/// `find` gives those. They, and `record` itself, have to have been verified. One that is not there
/// is [`Missing`](RecordError::Missing), and nothing is known yet.
///
/// The `prev` of an `owner_keys` has to have been checked with this, too: every list after the one
/// that it follows is looked at here, but not that one again.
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
) -> Result<(&'m str, Rc<Record>), RecordError> {
    let oid = oid_in(map, name, kind)?;
    Ok((oid, look_up(map, oid, kind, find)?))
}

fn is_there(map: &Map, name: &str) -> bool {
    !is_null(map, name)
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
    request: Rc<Record>,
    /// Those of the list that the request names. Only these count for what it needs.
    by: BTreeSet<String>,
    /// Those that only the request brings, which so say that they can be used.
    by_new: BTreeSet<String>,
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

    /// Whether each of `keys`, which the request brings, approved it.
    fn is_by_new(&self, keys: &BTreeSet<&str>) -> bool {
        keys.iter().all(|key| self.by_new.contains(*key))
    }

    /// Whether it is one of the two that give a repository to another owner.
    fn is_transfer(&self) -> bool {
        matches!(self.kind(), "transfer" | "receive")
    }
}

fn params(request: &Map) -> Result<&Map, RecordError> {
    match request.get("params").and_then(Value::as_obj) {
        Some(params) => Ok(params),
        None => invalid("a request without params"),
    }
}

const NOT_ONE: &str = "the approvals are not all for one request";

/// What the `approvals` of `map` approve. Those of the same request are together, and two by the
/// same public key are one.
fn asked(map: &Map, find: Find) -> Result<Vec<Asked>, RecordError> {
    let mut all: Vec<Asked> = Vec::new();
    for oid in items(map, "approvals").iter().filter_map(Value::as_str) {
        let approval = look_up(map, oid, "owner_approval", find)?;
        let (oid, request) = follow(fields(&approval)?, "requestOid", "owner_request", find)?;
        let ApprovedBy { approved, is_new } =
            approved_with(&approval, &request, |map, name, kind| {
                follow(map, name, kind, find).map(|(_, found)| found)
            })?;
        let at = match all.iter().position(|asked| asked.oid == oid) {
            Some(at) => at,
            // Nothing comes of three. Whoever made the record says how many there are.
            None if all.len() == 2 => return invalid(NOT_ONE),
            None => {
                all.push(Asked {
                    oid: oid.to_owned(),
                    request,
                    by: BTreeSet::new(),
                    by_new: BTreeSet::new(),
                });
                all.len() - 1
            }
        };
        let by = match is_new {
            true => &mut all[at].by_new,
            false => &mut all[at].by,
        };
        by.insert(approved.public_key);
    }
    Ok(all)
}

/// The one of `all` if there are no others, which fits what it refers to.
fn only_one(mut all: Vec<Asked>, find: Find) -> Result<Asked, RecordError> {
    match (all.pop(), all.is_empty()) {
        (Some(asked), true) => {
            request_fits(asked.map()?, find)?;
            Ok(asked)
        }
        _ => invalid(NOT_ONE),
    }
}

/// The one request that all the `approvals` of `map` are for.
fn asked_once(map: &Map, find: Find) -> Result<Asked, RecordError> {
    only_one(asked(map, find)?, find)
}

/// As [`asked_once`], for what can also come of a transfer. This version has no transfers.
fn asked_once_or_transfer(map: &Map, find: Find) -> Result<Asked, RecordError> {
    let all = asked(map, find)?;
    match !all.is_empty() && all.iter().all(Asked::is_transfer) {
        true => newer("kind=transfer"),
        false => only_one(all, find),
    }
}

/// What the owner was told is here, and nobody can guess it from its hash. That is for whoever asks:
/// it does not go everywhere that the approvals go, and can be erased.
fn said_fits(map: &Map, find: Find) -> Checked {
    if let Some(oid) = text(map, "saidOid") {
        check_salt(oid, find)?;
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
        if matches!(kind, "owner_keys" | "recover") {
            // An approval names its key by the id, so that does not come to mean another key.
            let mut keys = items(params(map)?, "keys").iter();
            let is_other = |key: &Value| {
                items(list, "keys").iter().any(|old| {
                    old.get("id") == key.get("id") && old.get("publicKey") != key.get("publicKey")
                })
            };
            if keys.any(is_other) {
                return invalid("a new key has the id of another one in the list");
            }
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
        let to = params(map)?.get("moveTo").and_then(Value::as_obj);
        if let Some(to) = to.filter(|_| kind == "owner_keys") {
            // Those at the other server are registered there.
            same(params(map)?, list, &["keys"], "the list that is left")?;
            let oid = oid_in(to, "listOid", "owner_list")?;
            let there = look_up(map, oid, "owner_list", find)?;
            if there.get("scope").and_then(|scope| scope.get("serverId")) != to.get("serverId") {
                return invalid("the list to move to is of another server");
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
    if kind == "cancel" {
        // Otherwise the keys of a list that nobody follows yet could cancel it.
        same(map, target, &["listOid"], "the request that it is about")?;
    }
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
) -> Result<Rc<Record>, RecordError> {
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
    if is_there(params, "moveTo") {
        return invalid("a request to move makes no list");
    }
    same(map, params, &["keys", "recovery"], "the request")?;
    // To change the keys does not ask for a place.
    if asked.kind() != "owner_keys" {
        same(map, params, &["place"], "the request")?;
    }
    let keys = public_keys(map);
    let is_by_all = asked.is_by_new(&keys);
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
            // The request does not say another place.
            same(map, prev, &["place"], "prev")?;
            let of = |list, key: &Value| {
                let is_it = |other: &&Value| other.get("publicKey") == key.get("publicKey");
                items(list, "keys").iter().find(is_it).cloned()
            };
            for key in items(map, "keys") {
                if of(prev, key).is_some_and(|old| old != *key) {
                    return invalid("a key that stays is not as it was");
                }
            }
            let added: BTreeSet<&str> = keys.difference(&old).copied().collect();
            if !asked.is_by_new(&added) {
                return invalid("a new key did not approve");
            }
            let is_changed = prev.get("recovery") != map.get("recovery");
            // To begin with a recovery needs two, as nobody can confirm it.
            let needed = match is_changed && !is_there(prev, "recovery") {
                true => 2,
                false => 1,
            };
            if asked.by.len() < needed {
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

/// Check `list`, and each one before it down to the first, or to the one with the oid `until`, which
/// was checked. That one of them is stored does not say that it was, so all of it is looked at.
fn lists_fit(list: &Map, until: Option<&str>, find: Find) -> Checked {
    let mut at = list.clone();
    loop {
        check_unused_parts(&Value::Obj(at.clone()))?;
        list_fits(&at, find)?;
        let before = match text(&at, "prev") {
            Some(oid) if Some(oid) == until => return Ok(()),
            Some(oid) => look_up(&at, oid, "owner_list", find)?,
            None if until.is_none() => return Ok(()),
            None => return invalid("the list does not follow the one before"),
        };
        at = fields(&before)?.clone();
    }
}

fn keys_fit(map: &Map, find: Find) -> Checked {
    let (list_oid, list) = follow(map, "listOid", "owner_list", find)?;
    let list = fields(&list)?;
    same(map, list, &["keys", "place"], "the list")?;
    if !is_there(map, "prev") {
        let asked = asked_once(map, find)?;
        let request = asked.map()?;
        if asked.kind() != "accept" || text(request, "listOid") != Some(list_oid) {
            return invalid("the first keys are not those that accepted the repository");
        }
        check_repo(map, request)?;
        // Which key the server had at the commit in the request, only the chain tells.
        return lists_fit(list, None, find);
    }

    let (_, prev) = follow(map, "prev", "owner_keys", find)?;
    let prev = fields(&prev)?;
    check_next(map, prev)?;
    same(map, prev, &["repoId"], "prev")?;
    if is_there(map, "releaseOid") {
        // Whether it may go back, and to which list, only the chain tells.
        return match is_there(map, "confirmOid") {
            true => invalid("a release has nothing to confirm"),
            false => newer("releaseOid"),
        };
    }
    let asked = asked_once_or_transfer(map, find)?;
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
        check_moved(map, to)?;
        match is_there(left, "recovery") {
            true => {
                let about = [asked.oid.as_str(), left_oid];
                recovery_in(map, "confirmOid", "confirm", about, find)?;
            }
            false => no_confirm(map)?,
        }
        return lists_fit(list, None, find);
    }
    no_confirm(map)?;
    // The approvals are those of the list, so they are looked at with it.
    if map.get("approvals") != list.get("approvals") {
        return invalid("the approvals are not those of the list");
    }
    lists_fit(list, Some(left_oid), find)
}

/// What the first keys of an owner accepted the repository with.
pub(crate) struct Accepted {
    pub(crate) request: Rc<Record>,
    /// The commit in it.
    pub(crate) commit: String,
    /// The record with the key of the server in it, which is the one at that commit.
    pub(crate) server_key: String,
    /// The public keys of the computers in it, which are those that were in at that commit.
    pub(crate) computers: BTreeSet<String>,
}

/// What the first keys of an owner, in `map`, accepted the repository with.
pub(crate) fn accepted_commit(map: &Map, find: Find) -> Result<Accepted, RecordError> {
    let request = asked_once(map, find)?.request;
    let params = params(fields(&request)?)?;
    let commit = params
        .get("commit")
        .and_then(|commit| commit.str_field("oid"));
    let Some(commit) = commit.map(str::to_owned) else {
        return invalid("the request has no commit");
    };
    let server_key = oid_in(params, "serverKeyOid", "server_key")?.to_owned();
    let computers = items(params, "computers").iter().filter_map(Value::as_str);
    let computers = computers.map(str::to_owned).collect();
    Ok(Accepted {
        request,
        commit,
        server_key,
        computers,
    })
}

/// The keys in `map` go back to the list that was left with the ones before them. That nothing came
/// after those is for the chain to tell. Gives the release.
pub(crate) fn release_fits(map: &Map, find: Find) -> Result<Rc<Record>, RecordError> {
    let (list_oid, list) = follow(map, "listOid", "owner_list", find)?;
    let (_, prev) = follow(map, "prev", "owner_keys", find)?;
    let (_, found) = follow(map, "releaseOid", "moved", find)?;
    verify_record(&found, find, &[])?;
    let release = fields(&found)?;
    if text(release, "step") != Some("release") {
        return invalid("releaseOid is not a release");
    }
    let (_, moved) = follow(release, "releases", "moved", find)?;
    verify_record(&moved, find, &[])?;
    check_relations(&moved, find)?;
    let moved = fields(&moved)?;
    for (of, what) in [(release, "the release"), (moved, "the move")] {
        same(map, of, &["repoId"], what)?;
    }
    if is_there(map, "approvals") && !items(map, "approvals").is_empty() {
        return invalid("a release has no approvals");
    }
    same(
        fields(&prev)?,
        moved,
        &["approvals"],
        "the move that is released",
    )?;
    let asked = asked_once(moved, find)?;
    let left = text(asked.map()?, "listOid").unwrap_or_default();
    if left != list_oid {
        lists_fit(fields(&list)?, Some(left), find)?;
    }
    Ok(found)
}

/// Whether the keys in `map`, which are right and not the first ones, move to a list elsewhere.
pub(crate) fn moves(map: &Map, find: Find) -> Result<bool, RecordError> {
    Ok(is_there(
        asked_once_or_transfer(map, find)?.params()?,
        "moveTo",
    ))
}

/// The lists after `list` up to the one of the keys in `map`, which are right. The last one is first.
pub(crate) fn lists_since(map: &Map, list: &str, find: Find) -> Result<Vec<String>, RecordError> {
    let mut since = Vec::new();
    let (oid, mut found) = follow(map, "listOid", "owner_list", find)?;
    let mut oid = oid.to_owned();
    while oid != list {
        let (before, next) = follow(fields(&found)?, "prev", "owner_list", find)?;
        since.push(std::mem::replace(&mut oid, before.to_owned()));
        found = next;
    }
    Ok(since)
}

/// The repository of `map` is one of those that go to `to`.
fn check_moved(map: &Map, to: &Map) -> Checked {
    let repo = text(map, "repoId");
    match items(to, "repos").iter().any(|to| to.as_str() == repo) {
        true => Ok(()),
        false => invalid("the request does not move this repository"),
    }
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

/// The approvals are for one request, and `map` is what that asks for.
fn approvals_fit(map: &Map, find: Find) -> Checked {
    if !is_there(map, "approvals") {
        return Ok(());
    }
    let record = text(map, "type").unwrap_or_default();
    let asked = match record {
        "grant" | "revoke" => asked_once_or_transfer(map, find)?,
        _ => asked_once(map, find)?,
    };
    check_repo(map, asked.map()?)?;
    let params = asked.params()?;
    // The field `name` is what the request has as `wanted`. None is the same as null.
    let has = |name: &str, wanted: &str| {
        let of = |map: &Map, name| map.get(name).cloned().unwrap_or(Value::Null);
        match of(map, name) == of(params, wanted) {
            true => Ok(()),
            false => invalid(format!("{name} is not what was approved")),
        }
    };
    match (record, asked.kind()) {
        ("grant", kind @ ("add_computer" | "limit")) => {
            has("key", "publicKey")?;
            if !is_there(map, "replaces") && is_there(map, "parent") {
                return invalid("who comes in by the owner is under nobody");
            }
            if kind == "limit" {
                has("limit", "limit")?;
                // What the key could do before, only the chain tells.
                return newer("kind=limit");
            }
            has("can", "can")?;
            match is_there(map, "limit") {
                // It is the one that the key had last.
                true => newer("limit"),
                false => Ok(()),
            }
        }
        ("revoke", "add_computer") => match params.get("endOthers") {
            Some(Value::Bool(true)) => Ok(()),
            _ => invalid("to end the others was not approved"),
        },
        ("server_key", "server_key") if text(map, "step") == Some("cut") => {
            for name in ["prev", "publicKey", "throughCommit", "moveOid"] {
                has(name, name)?;
            }
            Ok(())
        }
        ("hide", "unhide") if text(map, "step") == Some("unhide") => unhide_fits(map, params, find),
        ("moved", "owner_keys") if text(map, "step") == Some("move") => {
            let Some(to) = params.get("moveTo").and_then(Value::as_obj) else {
                return invalid("the request does not move anything");
            };
            check_moved(map, to)?;
            let there = map.get("toServer").and_then(Value::as_obj);
            match there {
                Some(there) => same(there, to, &["serverId", "address"], "the request")?,
                None => return invalid("it does not say where to"),
            }
            let (_, switch) = follow(map, "switchOid", "server_key", find)?;
            let switch = fields(&switch)?;
            if text(switch, "step") != Some("switch") {
                return invalid("switchOid is not a switch");
            }
            same(switch, to, &["publicKey"], "the request")?;
            match switch.get("throughCommit") == map.get("lastCommit") {
                true => Ok(()),
                false => invalid("lastCommit is not the last one before the switch"),
            }
        }
        (_, kind) => invalid(format!("a request for {kind} makes no such {record}")),
    }
}

/// What is shown again was hidden by the record that the owner approved to undo, and that is one of
/// those before this one.
fn unhide_fits(map: &Map, params: &Map, find: Find) -> Checked {
    let wanted = oid_in(params, "hideOid", "hide")?;
    let mut at = map.clone();
    loop {
        if !is_there(&at, "prev") {
            return invalid("prev does not lead to the hide that was approved");
        }
        let (oid, before) = follow(&at, "prev", "hide", find)?;
        let is_it = oid == wanted;
        at = fields(&before)?.clone();
        if is_it {
            let hidden = items(&at, "targets");
            return match items(map, "targets").iter().all(|oid| hidden.contains(oid)) {
                true => Ok(()),
                false => invalid("more is shown again than was approved"),
            };
        }
    }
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
        same(map, fields(&run)?, &["repoId"], "the run")?;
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
