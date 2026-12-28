//! The records of the keys of owners. An owner approves with a key that no agent has.

use super::*;

const LIST: Shape = Oid(&["owner_list"]);
const RECOVERY: Shape = Oid(&["owner_recovery"]);
const ALGS: &[&str] = &["ES256", "Ed25519"];

pub(super) const KEYS: Shape = Set(
    &Obj(&[
        Field("id", Text(LONG), REQUIRED),
        Field("kind", One(&["passkey", "backup"]), REQUIRED),
        Field("alg", One(ALGS), REQUIRED),
        Field("publicKey", AnyKey, REQUIRED),
        Field("rpId", Host, OPTIONAL),
        Field("synced", Bool, OPTIONAL),
    ]),
    &["publicKey"],
);
pub(super) const PLACE: Shape = One(&["separate", "same_computer", "unknown"]);
const ACCOUNT: Shape = Obj(&[
    Field("serverId", Hex32, REQUIRED),
    // A server without accounts has none.
    Field("account", Hex32, OPTIONAL),
]);

/// The key of the service that recovers a list.
pub(super) const RECOVERY_KEY: Shape = Obj(&[
    Field("publicKey", AnyKey, REQUIRED),
    Field("alg", One(ALGS), REQUIRED),
    Field("enrollment", Digest, REQUIRED),
]);

pub(super) const KEYS_FIELDS: &[Field] = &[
    Field("seq", Int(0), REQUIRED),
    Field("prev", OrNull(&Oid(&["owner_keys"])), REQUIRED),
    Field("keys", KEYS, REQUIRED),
    Field("listOid", LIST, REQUIRED),
    Field("approvals", APPROVALS, REQUIRED),
    Field("releaseOid", Oid(&["moved"]), OPTIONAL),
    Field("confirmOid", RECOVERY, OPTIONAL),
    Field("place", PLACE, REQUIRED),
];
pub(super) const LIST_FIELDS: &[Field] = &[
    Field("scope", ACCOUNT, REQUIRED),
    Field("seq", Int(0), REQUIRED),
    Field("prev", OrNull(&LIST), REQUIRED),
    Field("keys", KEYS, REQUIRED),
    Field("place", PLACE, REQUIRED),
    Field("approvals", APPROVALS, REQUIRED),
    Field("replacesList", LIST, OPTIONAL),
    Field("recovery", RECOVERY_KEY, OPTIONAL),
    Field("recoveryOid", RECOVERY, OPTIONAL),
];
const REQUEST: Shape = Oid(&["owner_request"]);
pub(super) const APPROVAL_FIELDS: &[Field] = &[
    Field("requestOid", REQUEST, REQUIRED),
    Field("requestDigest", Digest, REQUIRED),
    Field("keyId", Text(LONG), REQUIRED),
    Field("alg", One(ALGS), REQUIRED),
    Field("signature", Sig64, REQUIRED),
    Field("authenticatorData", Base64, OPTIONAL),
    Field("clientDataJSON", Base64, OPTIONAL),
    Field("origin", Address, OPTIONAL),
];
pub(super) const RECOVERY_FIELDS: &[Field] = &[
    Field("scope", ACCOUNT, REQUIRED),
    Field(
        "step",
        One(&["start", "cancel", "finish", "confirm"]),
        REQUIRED,
    ),
    Field("requestOid", REQUEST, REQUIRED),
    Field("requestDigest", Digest, REQUIRED),
    Field("listOid", LIST, REQUIRED),
    Field("prev", OrNull(&RECOVERY), REQUIRED),
    Field("factors", Set(&Text(LONG), &[]), REQUIRED),
    Field("nonce", Hex32, REQUIRED),
];

/// Whether the kind is about an account of a server, or about what a request says.
pub(super) fn has_no_repo(kind: &str) -> bool {
    matches!(
        kind,
        "owner_list" | "owner_approval" | "owner_recovery" | "owner_request"
    )
}

/// Whether the kind has no `sig`: other records vouch for it, or it has the signature in it.
pub(super) fn is_unsigned(kind: &str) -> bool {
    matches!(kind, "owner_list" | "owner_approval")
}

/// Refuse to go on with what this version does not use yet, before anything is said about it.
pub(super) fn check_used(kind: &str, map: &Map) -> Checked {
    let names: &[&str] = match kind {
        "owner_keys" => &["confirmOid"],
        "owner_list" => &["recovery", "recoveryOid"],
        "owner_recovery" => return Err(RecordError::Newer(vec![kind.to_owned()])),
        "owner_request" if text(map, "kind") == "recover" => {
            return Err(RecordError::Newer(vec!["kind=recover".to_owned()]));
        }
        _ => &[],
    };
    let there = names.iter().filter(|name| !is_null(map, name));
    let there: Vec<String> = there.map(|name| (*name).to_owned()).collect();
    match there.is_empty() {
        true => Ok(()),
        false => Err(RecordError::Newer(there)),
    }
}

/// `publicKey` is a key for `alg`.
pub(super) fn check_alg(key: &Map) -> Checked {
    match RecordKey::from_pem(text(key, "publicKey")) {
        Some(public) if public.alg() == text(key, "alg") => Ok(()),
        _ => invalid("a publicKey is not one for its alg"),
    }
}

pub(super) fn check_keys(map: &Map) -> Checked {
    let keys = list(map, "keys");
    if keys.len() < 2 {
        return invalid("fewer than two keys");
    }
    let mut ids = BTreeSet::new();
    for key in keys.iter().filter_map(Value::as_obj) {
        check_alg(key)?;
        let is_passkey = text(key, "kind") == "passkey";
        if ["rpId", "synced"]
            .iter()
            .any(|name| key.contains_key(*name) != is_passkey)
        {
            return invalid("rpId and synced are for a passkey and only then");
        }
        let id = text(key, "id");
        let is_right = match is_passkey {
            true => is_base64(id),
            false => id == sha256_hex(text(key, "publicKey")),
        };
        if !is_right {
            return invalid("the id of a key is not that of its credential, or not its hash");
        }
        if !ids.insert(id) {
            return invalid("two keys have the same id");
        }
    }
    Ok(())
}

/// The first list, and no other, has the number 0 and follows none.
fn check_first(map: &Map) -> Checked {
    let is_first = map.get("seq").and_then(Value::as_int) == Some(0);
    match is_null(map, "prev") == is_first {
        true => Ok(()),
        false => invalid("prev is null if seq is 0 and only then"),
    }
}

pub(super) fn keys_rules(map: &Map) -> Checked {
    check_first(map)?;
    check_keys(map)?;
    let approvals = list(map, "approvals").len();
    if is_null(map, "releaseOid") == (approvals == 0) {
        return invalid("there are approvals, or a releaseOid, and not both");
    }
    if is_null(map, "prev") && (approvals != 1 || !is_null(map, "confirmOid")) {
        return invalid("the first keys have one approval and nothing else");
    }
    Ok(())
}

pub(super) fn list_rules(map: &Map) -> Checked {
    check_absent(map, &["sig", "repoId"])?;
    check_first(map)?;
    check_keys(map)?;
    let approvals = list(map, "approvals").len();
    if approvals == 0 {
        return invalid("no approvals");
    }
    if is_null(map, "prev") {
        if approvals < list(map, "keys").len() {
            return invalid("not every key of the first list approved it");
        }
        if !is_null(map, "recoveryOid") {
            return invalid("the first list has nothing to recover");
        }
    }
    match map.get("recovery").and_then(Value::as_obj) {
        Some(recovery) => check_alg(recovery),
        None => Ok(()),
    }
}

/// `requestDigest` is what `refs` has for the request.
fn check_request(map: &Map) -> Checked {
    let refs = map.get("refs").and_then(Value::as_obj);
    let named = refs.and_then(|refs| refs.get(text(map, "requestOid")));
    match named == map.get("requestDigest") {
        true => Ok(()),
        false => invalid("requestDigest is not that of the request in refs"),
    }
}

pub(super) fn approval_rules(map: &Map) -> Checked {
    check_absent(map, &["sig", "repoId"])?;
    check_request(map)?;
    let is_passkey = !is_null(map, "authenticatorData");
    if is_null(map, "clientDataJSON") == is_passkey || is_null(map, "origin") != is_passkey {
        return invalid(
            "authenticatorData and clientDataJSON are for a passkey, origin for another key",
        );
    }
    Ok(())
}

pub(super) fn recovery_rules(map: &Map) -> Checked {
    check_absent(map, &["repoId"])?;
    check_request(map)?;
    let follows_a_start = matches!(text(map, "step"), "cancel" | "finish");
    match is_null(map, "prev") != follows_a_start {
        true => Ok(()),
        false => invalid("prev is there for a cancel and a finish and only then"),
    }
}
