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
    Field("sig", Signature, OPTIONAL),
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
            // Empty for an empty file.
            Field("baseBlobOid", Text(LONG), OPTIONAL),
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
    if let Some(oid) = object.str_field("oid")
        && oid != avcs_core::compute_oid(name, map)?
    {
        return invalid("it has another oid");
    }
    let known = || EACH.iter().chain(fields);
    check_must(map, known)?;
    let mut walk = Walk {
        is_closed: false,
        oids: BTreeSet::new(),
    };
    walk.fields(map, known(), "")?;
    rules(map)
}

fn operation_rules(map: &Map) -> Checked {
    if !is_null(map, "imported") {
        return invalid("imported is not named in must");
    }
    let Some(body) = map.get("body").and_then(Value::as_obj) else {
        return invalid("no body");
    };
    let needs: &[&str] = match text(body, "kind") {
        "put_file" | "edit_file" => &["path", "blobOid", "mode", "entryKind"],
        "delete_file" => &["path"],
        "rename_file" => &["path", "fromPath"],
        _ => &[],
    };
    match needs.iter().find(|name| is_null(body, name)) {
        Some(name) => invalid(format!("body.{name} is missing")),
        None => Ok(()),
    }
}

fn intent_rules(map: &Map) -> Checked {
    let words = text(map, "wordsOid");
    match !words.is_empty() && words == text(map, "maskedWordsOid") {
        true => invalid("the masked words are the words"),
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
pub fn check_masked(original: &Value, masked: &Value) -> Checked {
    check_salt(masked)?;
    match original.str_field("salt") == masked.str_field("salt") {
        true => invalid("the masked text has the salt of the original"),
        false => Ok(()),
    }
}
