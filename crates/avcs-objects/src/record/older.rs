//! What the kinds of objects that were there before need so that a change may refer to them.
//!
//! None of it holds for an object that no change refers to: those stay as they are.

use super::*;

const TEXTS: Shape = List(&Text(LONG));
const ACTOR: Shape = Obj(&[
    Field("kind", One(&["human", "ai_agent", "ci_bot"]), REQUIRED),
    Field("id", Text(LONG), REQUIRED),
    Field("model", Text(LONG), OPTIONAL),
    Field("name", Text(LONG), OPTIONAL),
    Field("email", Text(LONG), OPTIONAL),
]);

/// What each of them has.
const EACH: &[Field] = &[
    Field("type", Text(LONG), REQUIRED),
    Field("oid", Text(LONG), OPTIONAL),
    Field(
        "sig",
        Obj(&[
            Field("keyId", Text(LONG), REQUIRED),
            Field("alg", Text(LONG), REQUIRED),
            Field("sig", Text(LONG), REQUIRED),
        ]),
        OPTIONAL,
    ),
    Field("must", TEXTS, OPTIONAL),
    // Without it a short secret in a text could be found from the oid.
    Field("salt", Hex32, REQUIRED),
];
/// `imported` is not here: this version does not know what to do with such an operation.
const OPERATION: &[Field] = &[
    Field("sessionOid", Oid(&["session"]), REQUIRED),
    Field("intentOid", Oid(&["intent"]), REQUIRED),
    Field("actor", ACTOR, REQUIRED),
    Field(
        "target",
        Obj(&[
            Field(
                "entityKind",
                One(&["file", "contract", "config", "test"]),
                REQUIRED,
            ),
            Field("entityId", Text(LONG), REQUIRED),
        ]),
        REQUIRED,
    ),
    Field(
        "body",
        Obj(&[
            Field(
                "kind",
                One(&[
                    "put_file",
                    "edit_file",
                    "delete_file",
                    "rename_file",
                    "note",
                ]),
                REQUIRED,
            ),
            Field("path", Path, OPTIONAL),
            Field("fromPath", Path, OPTIONAL),
            Field("blobOid", Oid(BLOB), OPTIONAL),
            Field("baseBlobOid", Oid(BLOB), OPTIONAL),
            Field("mode", One(&["normal", "exec"]), OPTIONAL),
            Field("entryKind", One(&["file", "link"]), OPTIONAL),
        ]),
        REQUIRED,
    ),
    Field("causalDeps", List(&Oid(&["operation"])), REQUIRED),
    Field("declaredPurpose", Text(LONG), REQUIRED),
    Field("lamport", Int(0), REQUIRED),
    Field("createdAt", Text(LONG), REQUIRED),
    Field("effects", Any, OPTIONAL),
    Field("confidence", Any, OPTIONAL),
    Field("line", Text(LONG), OPTIONAL),
    Field("workspace", Text(LONG), OPTIONAL),
    Field("derivedFrom", Text(LONG), OPTIONAL),
    Field("revertOf", Text(LONG), OPTIONAL),
    Field("coAuthors", List(&ACTOR), OPTIONAL),
    Field("private", Bool, OPTIONAL),
];
const INTENT: &[Field] = &[
    Field("title", Text(LONG), REQUIRED),
    Field("owner", Text(LONG), REQUIRED),
    Field(
        "kind",
        One(&["feature", "bugfix", "refactor", "formatting", "generated"]),
        REQUIRED,
    ),
    Field(
        "priority",
        One(&["low", "normal", "high", "critical"]),
        REQUIRED,
    ),
    Field("constraints", TEXTS, REQUIRED),
    Field(
        "constraintKinds",
        List(&One(&[
            "forbid_public_api_break",
            "forbid_behavior_change",
            "require_tests",
        ])),
        OPTIONAL,
    ),
    Field("successCriteria", TEXTS, REQUIRED),
    Field("allowedScopes", TEXTS, REQUIRED),
    Field("createdAt", Text(LONG), REQUIRED),
    Field("by", Key, REQUIRED),
    Field("wordsOid", Oid(BLOB), OPTIONAL),
    Field("maskedWordsOid", Oid(BLOB), OPTIONAL),
];
const SESSION: &[Field] = &[
    Field("intentOid", Oid(&["intent"]), REQUIRED),
    Field("actor", ACTOR, REQUIRED),
    Field("baseViewOid", OrNull(&Text(LONG)), REQUIRED),
    Field("summary", Text(LONG), REQUIRED),
    Field("openedEntities", TEXTS, REQUIRED),
    Field("toolCalls", TEXTS, REQUIRED),
    Field("startedAt", Text(LONG), REQUIRED),
    Field("conversation", CONVERSATION, REQUIRED),
];

/// Check the fields of an `operation`, `intent` or `session` that a new change refers to. Its
/// signature, and what it refers to, are not looked at.
pub fn check_for_change(object: &Value) -> Checked {
    let Some(map) = object.as_obj() else {
        return invalid("not an object");
    };
    let name = object.str_field("type").unwrap_or_default();
    let (fields, rules): (_, fn(&Map) -> Checked) = match name {
        "operation" => (OPERATION, operation_rules),
        "intent" => (INTENT, intent_rules),
        "session" => (SESSION, |_| Ok(())),
        _ => return invalid(format!("a change does not refer to the kind {name:?} so")),
    };
    if !is_null(map, "oid") {
        check_oid(name, map)?;
    }
    let known = || EACH.iter().chain(fields);
    check_must(map, known)?;
    let mut walk = Walk {
        is_lenient: true,
        ..Walk::default()
    };
    walk.fields(map, known(), "")?;
    rules(map)
}

/// The fields of the body of an operation that not every kind of it has.
const BODY: &[&str] = &[
    "path",
    "fromPath",
    "blobOid",
    "baseBlobOid",
    "mode",
    "entryKind",
];

fn operation_rules(map: &Map) -> Checked {
    if map.contains_key("imported") {
        return invalid("imported is not named in must");
    }
    if map.get("private") == Some(&Value::Bool(true)) {
        return invalid("what is private does not go into a change");
    }
    let (Some(body), Some(target)) = (
        map.get("body").and_then(Value::as_obj),
        map.get("target").and_then(Value::as_obj),
    ) else {
        return invalid("no body or no target");
    };
    let kind = text(body, "kind");
    // What it has to have, and what it may have.
    let (needs, may): (&[&str], &[&str]) = match kind {
        "put_file" => (&["path", "blobOid", "mode", "entryKind"], &[]),
        // An edit of an empty file names the blob of that, too.
        "edit_file" => (
            &["path", "blobOid", "baseBlobOid", "mode", "entryKind"],
            &[],
        ),
        "delete_file" => (&["path"], &[]),
        "rename_file" => (&["path", "fromPath"], &[]),
        _ => (&[], &["path"]),
    };
    for name in BODY {
        match body.get(*name) {
            None if needs.contains(name) => return invalid(format!("body.{name} is missing")),
            None => {}
            Some(Value::Null) => return invalid(format!("body.{name} is null")),
            Some(_) if needs.contains(name) || may.contains(name) => {}
            Some(_) => return invalid(format!("body.{name} is not for {kind}")),
        }
    }
    let path = match kind {
        "note" => return Ok(()),
        "rename_file" => text(body, "fromPath"),
        _ => text(body, "path"),
    };
    match text(target, "entityId") == path {
        true => Ok(()),
        false => invalid("target.entityId is another path than that of the body"),
    }
}

fn intent_rules(map: &Map) -> Checked {
    let [words, masked] = ["wordsOid", "maskedWordsOid"].map(|name| map.get(name));
    if [words, masked].contains(&Some(&Value::Null)) {
        return invalid("wordsOid or maskedWordsOid is null, and is not left out");
    }
    match masked.is_some() && (words.is_none() || words == masked) {
        true => invalid("the masked words are the words, or there are no words"),
        false => Ok(()),
    }
}

/// Check that `blob`, a text that a record refers to by its oid only, has a `salt`.
pub fn check_salt(blob: &Value) -> Checked {
    let salt = blob.str_field("salt").unwrap_or_default();
    match blob.str_field("type") == Some("blob") && is_hex(salt, 32) {
        true => Ok(()),
        false => invalid("not a blob with a salt"),
    }
}

/// Check that `masked`, a copy of the text `original` without its secrets, has a salt of its own.
/// The original needs one, too.
pub fn check_masked(original: &Value, masked: &Value) -> Checked {
    check_salt(original)?;
    check_salt(masked)?;
    match original.str_field("salt") == masked.str_field("salt") {
        true => invalid("the masked text has the salt of the original"),
        false => Ok(()),
    }
}
