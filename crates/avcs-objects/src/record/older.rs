//! What the kinds of objects that were there before need so that a change may refer to them.
//!
//! None of it holds for an object that no change refers to: those stay as they are.

use std::rc::Rc;

use avcs_core::compute_oid;

use super::*;
use crate::verify::{Find, Record};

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
    // No rule is for these kinds.
    check_must(map, name, known, &[])?;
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

/// How many parts a content has at most: as many as the largest one has. A part that is there more
/// than once counts each time.
pub const MOST_PARTS: usize = 16_384;

const SAME_SALT: &str = "two parts of the text, or it and a part, have the same salt";
const SALT_OF_ORIGINAL: &str = "the masked text has a salt of the original";

/// Check that the blob at `oid`, a text that a record refers to by its oid only, has a `salt`. If it
/// is stored in parts, each of them has one of its own, which neither the text nor another part has.
///
/// `find` gives the text and its parts. All of those that are not here, or of which only something
/// else is here, such as the mark of an eviction, are [`Missing`](RecordError::Missing): that is no
/// text without a salt. If the text itself is, nothing is known of its parts.
pub fn check_salt(oid: &str, find: Find) -> Checked {
    is_all_here(Text::at(oid, find)?.salts(find)?.missing)
}

/// Check that the blob at `masked`, a copy of the text at `original` without its secrets, has salts
/// of its own: no salt of it or of its parts is one of the original or of its parts. The original
/// needs them, too. What is not here is told for both, as in [`check_salt`].
pub fn check_masked(original: &str, masked: &str, find: Find) -> Checked {
    let (original, masked) = (Text::at(original, find)?, Text::at(masked, find)?);
    // The same oid has the same salt, whether the blob is here or not.
    if !original.oids().is_disjoint(&masked.oids()) {
        return invalid(SALT_OF_ORIGINAL);
    }
    let (original, mut masked) = (original.salts(find)?, masked.salts(find)?);
    // That holds whatever else is not here.
    if !original.known.is_disjoint(&masked.known) {
        return invalid(SALT_OF_ORIGINAL);
    }
    let mut missing = original.missing;
    missing.append(&mut masked.missing);
    is_all_here(missing)
}

fn is_all_here(missing: Vec<String>) -> Checked {
    match missing.is_empty() {
        true => Ok(()),
        false => Err(RecordError::Missing(missing)),
    }
}

/// The blob at `oid`, if what is here is that.
fn find_blob(oid: &str, find: Find) -> Option<Rc<Record>> {
    find(oid).filter(|blob| is_of(blob, oid))
}

/// What a text says itself. None of its parts was looked for yet.
struct Text<'o> {
    oid: &'o str,
    /// None if the text is not here.
    salt: Option<String>,
    parts: Vec<String>,
}

/// The salts of a text and of its parts, and the oids of those that are not here.
struct Salts {
    known: BTreeSet<String>,
    missing: Vec<String>,
}

impl<'o> Text<'o> {
    fn at(oid: &'o str, find: Find) -> Result<Self, RecordError> {
        let mut text = Self {
            oid,
            salt: None,
            parts: Vec::new(),
        };
        if kind_of(oid) != Some("blob") {
            return invalid("not the oid of a blob");
        }
        if let Some(blob) = find_blob(oid, find) {
            text.salt = Some(salt_of(&blob)?.to_owned());
            text.parts = parts_of(&blob)?.into_iter().map(str::to_owned).collect();
            if text.oids().len() != 1 + text.parts.len() {
                return invalid(SAME_SALT);
            }
        }
        Ok(text)
    }

    /// The oids of the text and of its parts.
    fn oids(&self) -> BTreeSet<&str> {
        let parts = self.parts.iter().map(String::as_str);
        parts.chain([self.oid]).collect()
    }

    fn salts(self, find: Find) -> Result<Salts, RecordError> {
        let mut found = Salts {
            known: BTreeSet::new(),
            missing: Vec::new(),
        };
        match self.salt {
            Some(salt) => _ = found.known.insert(salt),
            None => found.missing.push(self.oid.to_owned()),
        }
        for oid in self.parts {
            let Some(part) = find_blob(&oid, find) else {
                found.missing.push(oid);
                continue;
            };
            if !parts_of(&part)?.is_empty() {
                return invalid("a part of the text has parts itself");
            }
            if !found.known.insert(salt_of(&part)?.to_owned()) {
                return invalid(SAME_SALT);
            }
        }
        Ok(found)
    }
}

fn salt_of(blob: &Value) -> Result<&str, RecordError> {
    let salt = blob.str_field("salt").unwrap_or_default();
    match blob.str_field("type") == Some("blob") && is_hex(salt, 32) {
        true => Ok(salt),
        false => invalid("not a blob with a salt"),
    }
}

/// The oids of the parts of `blob`, or none if it is in one piece.
fn parts_of(blob: &Value) -> Result<Vec<&str>, RecordError> {
    let is_in_parts = blob.get("chunked") == Some(&Value::Bool(true));
    match blob.get("chunks") {
        None if !is_in_parts => Ok(Vec::new()),
        Some(Value::Arr(parts)) if parts.len() > MOST_PARTS => {
            invalid(format!("a text has more than {MOST_PARTS} parts"))
        }
        Some(Value::Arr(parts)) if is_in_parts && !parts.is_empty() => {
            let oids = parts.iter().map(Value::as_str);
            let oids = oids.map(|oid| oid.filter(|oid| kind_of(oid) == Some("blob")));
            let oids: Option<Vec<_>> = oids.collect();
            oids.map_or_else(|| invalid("a part is not the oid of a blob"), Ok)
        }
        _ => invalid("chunked and chunks do not go together"),
    }
}

/// Whether `blob` is what `oid` stands for.
fn is_of(blob: &Value, oid: &str) -> bool {
    let of = blob.as_obj().map(|map| compute_oid("blob", map));
    matches!(of, Some(Ok(of)) if of == oid)
}
