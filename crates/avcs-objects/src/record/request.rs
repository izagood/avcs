//! What an owner is asked to approve.

use super::owner::{KEYS, PLACE, RECOVERY_KEY, check_alg, check_keys};
use super::server::COMMIT;
use super::*;

const LIST: Shape = Oid(&["owner_list"]);
const REQUEST: Shape = Oid(&["owner_request"]);
const REPOS: Shape = Set(&Hex32, &[]);

pub(super) const FIELDS: &[Field] = &[
    // Every other kind has one: what is asked for in the owner's window has none.
    Field("sig", Sig64, OPTIONAL),
    Field(
        "scope",
        Obj(&[
            Field("repoId", Hex32, OPTIONAL),
            Field("serverId", Hex32, OPTIONAL),
            Field("account", Hex32, OPTIONAL),
        ]),
        REQUIRED,
    ),
    Field("kind", One(KINDS), REQUIRED),
    Field("listOid", OrNull(&LIST), REQUIRED),
    Field("saidOid", Oid(BLOB), OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
const KINDS: &[&str] = &[
    "register",
    "accept",
    "owner_keys",
    "recover",
    "delete",
    "restore",
    "transfer",
    "receive",
    "alerts",
    "publish",
    "cancel",
    "server_key",
    "add_computer",
    "unhide",
    "limit",
];

const PLACED_KEYS: &[Field] = &[Field("params", Closed(PLACED_KEYS_PARAMS), REQUIRED)];
const PLACED_KEYS_PARAMS: &[Field] = &[
    Field("keys", KEYS, REQUIRED),
    Field("place", PLACE, REQUIRED),
    Field("recovery", RECOVERY_KEY, OPTIONAL),
];
const ACCEPT: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("commit", COMMIT, REQUIRED),
        Field("serverKeyOid", Oid(&["server_key"]), REQUIRED),
        Field("computers", COMPUTERS, REQUIRED),
        Field("replacesRepo", Hex32, OPTIONAL),
    ]),
    REQUIRED,
)];
const OWNER_KEYS: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("keys", KEYS, REQUIRED),
        Field("recovery", RECOVERY_KEY, OPTIONAL),
        Field(
            "moveTo",
            Closed(&[
                Field("serverId", Hex32, REQUIRED),
                Field("address", Address, REQUIRED),
                Field("publicKey", Key, REQUIRED),
                Field("listOid", LIST, REQUIRED),
                Field("repos", REPOS, REQUIRED),
            ]),
            OPTIONAL,
        ),
    ]),
    REQUIRED,
)];
const DELETE: &[Field] = &[Field(
    "params",
    Closed(&[Field("commit", COMMIT, REQUIRED)]),
    REQUIRED,
)];
const RESTORE: &[Field] = &[Field(
    "params",
    Closed(&[Field("deleteRequest", REQUEST, REQUIRED)]),
    REQUIRED,
)];
const TRANSFER: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("repos", REPOS, REQUIRED),
        Field("receiveOid", REQUEST, REQUIRED),
        Field("receiveApprovals", APPROVALS, REQUIRED),
    ]),
    REQUIRED,
)];
const RECEIVE: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("repos", REPOS, REQUIRED),
        Field("computers", COMPUTERS, REQUIRED),
    ]),
    REQUIRED,
)];
const ALERTS: &[Field] = &[Field(
    "params",
    Closed(&[Field("destinations", Set(&Digest, &[]), REQUIRED)]),
    REQUIRED,
)];
const PUBLISH: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("commit", COMMIT, REQUIRED),
        Field("target", Text(LONG), REQUIRED),
    ]),
    REQUIRED,
)];
const CANCEL: &[Field] = &[Field(
    "params",
    Closed(&[Field("target", REQUEST, REQUIRED)]),
    REQUIRED,
)];
const SERVER_KEY: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("prev", Oid(&["server_key"]), REQUIRED),
        Field("publicKey", Key, REQUIRED),
        Field("throughCommit", COMMIT, REQUIRED),
        Field("moveOid", Oid(&["moved"]), OPTIONAL),
    ]),
    REQUIRED,
)];
const ADD_COMPUTER: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("publicKey", Key, REQUIRED),
        Field("can", CAN_SET, REQUIRED),
        Field("endOthers", Bool, OPTIONAL),
    ]),
    REQUIRED,
)];
const UNHIDE: &[Field] = &[Field(
    "params",
    Closed(&[Field("hideOid", Oid(&["hide"]), REQUIRED)]),
    REQUIRED,
)];
const LIMIT: &[Field] = &[Field(
    "params",
    Closed(&[
        Field("publicKey", Key, REQUIRED),
        Field("limit", OrNull(&CAN_SET), REQUIRED),
    ]),
    REQUIRED,
)];

/// `params`, as the `kind` of the request has it. None if the kind is not known.
pub(super) fn params(request: &Map) -> &'static [Field] {
    match text(request, "kind") {
        "register" | "recover" => PLACED_KEYS,
        "accept" => ACCEPT,
        "owner_keys" => OWNER_KEYS,
        "delete" => DELETE,
        "restore" => RESTORE,
        "transfer" => TRANSFER,
        "receive" => RECEIVE,
        "alerts" => ALERTS,
        "publish" => PUBLISH,
        "cancel" => CANCEL,
        "server_key" => SERVER_KEY,
        "add_computer" => ADD_COMPUTER,
        "unhide" => UNHIDE,
        "limit" => LIMIT,
        _ => &[],
    }
}

/// `repo`, or a repository of GitHub.
fn is_publish_target(target: &str) -> bool {
    let is_name = |name: &str, more: &[u8]| {
        let fits = |b: u8| b.is_ascii_alphanumeric() || more.contains(&b);
        !name.is_empty() && name.bytes().all(fits)
    };
    let at_github = || {
        let (owner, name) = target
            .strip_prefix("https://github.com/")?
            .split_once('/')?;
        let is_right = is_name(owner, b"-") && is_name(name, b"-_.") && name != "." && name != "..";
        is_right.then_some(())
    };
    target == "repo" || at_github().is_some()
}

pub(super) fn rules(map: &Map) -> Checked {
    check_absent(map, &["repoId"])?;
    if map.contains_key("sig") == is_null(map, "by") {
        return invalid("there is a signature if there is a key in by, and only then");
    }
    let kind = text(map, "kind");
    let (Some(scope), Some(params)) = (
        map.get("scope").and_then(Value::as_obj),
        map.get("params").and_then(Value::as_obj),
    ) else {
        return invalid("no scope or no params");
    };
    let has = |name: &str| scope.contains_key(name);
    let is_repo = has("repoId");
    if is_repo == has("serverId") || (is_repo && has("account")) {
        return invalid("scope is not one repository, or one account of a server");
    }
    let wants_repo = match kind {
        // Who gives repositories away does it once for all of them.
        "register" | "owner_keys" | "recover" | "transfer" | "receive" | "alerts" => Some(false),
        // As what it cancels.
        "cancel" => None,
        _ => Some(true),
    };
    if wants_repo.is_some_and(|wants| wants != is_repo) {
        return invalid(format!("a request for {kind} has the other scope"));
    }
    if is_null(map, "listOid") != (kind == "register") {
        return invalid("listOid is null for a register and only then");
    }
    match kind {
        "recover" if !is_null(map, "by") => {
            return invalid("a recover is asked for in the window of the owner");
        }
        "recover" if !params.contains_key("recovery") => {
            return invalid("a recover has the recovery of the list");
        }
        "register" | "recover" | "owner_keys" => {
            check_keys(params)?;
            if let Some(recovery) = params.get("recovery").and_then(Value::as_obj) {
                check_alg(recovery)?;
            }
        }
        "transfer" | "receive" if list(params, "repos").is_empty() => {
            return invalid("no repository is named");
        }
        "alerts" if list(params, "destinations").is_empty() => {
            return invalid("alerts would go nowhere");
        }
        "receive" if list(params, "computers").is_empty() => {
            return invalid("nobody could use what is received");
        }
        "transfer" if list(params, "receiveApprovals").len() < 2 => {
            return invalid("fewer than two approvals of who receives it");
        }
        "publish" if !is_publish_target(text(params, "target")) => {
            return invalid("target is not repo and not a repository of GitHub");
        }
        "add_computer" if params.get("endOthers") == Some(&Value::Bool(false)) => {
            return invalid("endOthers is true or left out");
        }
        // Nothing would be left of a limit, and it would not say so.
        "limit" if !is_null(params, "limit") && list(params, "limit").is_empty() => {
            return invalid("limit is empty");
        }
        _ => {}
    }
    Ok(())
}
