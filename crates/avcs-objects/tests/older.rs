//! The kinds that a change refers to, rule by rule, and `spec/record-vectors.json`.

use avcs_core::value::Map;
use avcs_core::{Value, canonicalize, compute_digest, compute_oid};
use avcs_objects::AnyObject;
use avcs_objects::record::*;

/// The records of the fixed examples, by name.
fn vectors() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/record-vectors.json"
    );
    let vectors = Value::from_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    match vectors.get("records") {
        Some(Value::Arr(records)) => records.clone(),
        _ => panic!("no records"),
    }
}

fn example(name: &str) -> Value {
    let vectors = vectors();
    let found = vectors.iter().find(|v| v.str_field("name") == Some(name));
    found.unwrap().get("record").unwrap().clone()
}

fn operation() -> Value {
    example("an operation that adds a program")
}

fn map(value: &mut Value) -> &mut Map {
    match value {
        Value::Obj(map) => map,
        _ => panic!("not an object"),
    }
}

/// `value` with the field at `path` as `to`, or without it.
fn with(value: &Value, path: &str, to: Option<&str>) -> Value {
    let mut value = value.clone();
    let mut at = map(&mut value);
    let (outside, name) = path.rsplit_once('.').unwrap_or(("", path));
    for name in outside.split('.').filter(|name| !name.is_empty()) {
        at = map(at.get_mut(name).unwrap());
    }
    match to {
        Some(json) => _ = at.insert(name.to_owned(), Value::from_json(json).unwrap()),
        None => assert!(at.remove(name).is_some(), "no {path}"),
    }
    value
}

#[track_caller]
fn wrong(value: &Value) {
    let found = check_for_change(value);
    assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
}

#[track_caller]
fn newer(value: &Value, name: &str) {
    let names = vec![name.to_owned()];
    assert_eq!(check_for_change(value), Err(RecordError::Newer(names)));
}

#[test]
fn the_fixed_examples_have_their_oids() {
    for v in vectors() {
        let record = v.get("record").unwrap();
        let (kind, map) = (record.str_field("type").unwrap(), record.as_obj().unwrap());
        let canonical = canonicalize(record).unwrap();
        assert_eq!(Some(canonical.as_str()), v.str_field("canonical"));
        let oid = compute_oid(kind, map).unwrap();
        assert_eq!(Some(oid.as_str()), v.str_field("oid"));
        let digest = compute_digest(kind, map).unwrap();
        assert_eq!(Some(digest.as_str()), v.str_field("digest"));
        let found = match kind {
            "blob" => check_salt(record),
            "owner_list" => check_record(record),
            _ => check_for_change(record),
        };
        assert_eq!(found, Ok(()), "{canonical}");
        // The fields that are new for a kind survive the typed objects of this version.
        if kind != "owner_list" {
            let typed = AnyObject::from_value(record).unwrap();
            assert_eq!(&typed.to_value().unwrap(), record);
        }
    }
}

#[test]
fn an_older_kind_says_what_it_needs_too() {
    for name in ["an intent", "a session", "an operation that adds a link"] {
        let value = example(name);
        assert_eq!(
            check_for_change(&with(&value, "must", Some(r#"["salt"]"#))),
            Ok(())
        );
        for name in ["x", "body.x", "kind=x", "rule:x/1"] {
            let must = with(&value, "must", Some(&format!(r#"["{name}"]"#)));
            // Whatever else is wrong with it.
            newer(&with(&must, "salt", None), name);
        }
        for must in ["[]", "null", r#""x""#, r#"["b","a"]"#, r#"["a","a"]"#] {
            wrong(&with(&value, "must", Some(must)));
        }
        // What is not known is kept.
        assert_eq!(check_for_change(&with(&value, "x", Some("1"))), Ok(()));
        for salt in [
            None,
            Some("null"),
            Some(r#""""#),
            Some(r#""0123456789ABCDEF0123456789ABCDEF""#),
        ] {
            wrong(&with(&value, "salt", salt));
        }
        wrong(&with(&value, "oid", Some(r#""x""#)));
        // The signature is that of the older kinds.
        let signature = r#"{"keyId":"k","alg":"ed25519","sig":"s"}"#;
        assert_eq!(
            check_for_change(&with(&value, "sig", Some(signature))),
            Ok(())
        );
        wrong(&with(&value, "sig", Some(r#""s""#)));
        // Before what it says that it needs.
        let must = with(&value, "must", Some(r#"["x"]"#));
        wrong(&with(&must, "oid", Some(r#""x""#)));
        wrong(&with(&value, "type", Some(r#""view""#)));
    }
}

#[test]
fn an_imported_operation_says_so_twice() {
    for from in [r#""git""#, r#""avcs""#] {
        let imported = with(&operation(), "imported", Some(from));
        wrong(&imported);
        wrong(&with(&imported, "must", Some(r#"["salt"]"#)));
        // This version cannot use it.
        newer(
            &with(&imported, "must", Some(r#"["imported"]"#)),
            "imported",
        );
    }
}

#[test]
fn a_value_that_is_not_known_is_refused() {
    let (intent, session) = (example("an intent"), example("a session"));
    for (value, path) in [
        (&operation(), "body.kind"),
        (&operation(), "body.mode"),
        (&operation(), "body.entryKind"),
        (&operation(), "actor.kind"),
        (&operation(), "target.entityKind"),
        (&intent, "kind"),
        (&intent, "priority"),
        (&session, "conversation.source"),
    ] {
        wrong(&with(value, path, Some(r#""x""#)));
    }
    wrong(&with(&intent, "constraintKinds", Some(r#"["x"]"#)));
    // It is newer, not wrong, if the operation says that it needs it.
    let link = with(&operation(), "body.entryKind", Some(r#""socket""#));
    let must = r#"["body.entryKind=socket"]"#;
    newer(&with(&link, "must", Some(must)), "body.entryKind=socket");
}

#[test]
fn an_operation_tells_what_becomes_of_the_file() {
    for path in ["body.path", "body.blobOid", "body.mode", "body.entryKind"] {
        wrong(&with(&operation(), path, None));
    }
    let moved = example("an operation that moves a file");
    wrong(&with(&moved, "body.fromPath", None));
    wrong(&with(&moved, "body.path", Some(r#""../a""#)));
    let note = with(&operation(), "body", Some(r#"{"kind":"note"}"#));
    assert_eq!(check_for_change(&note), Ok(()));
    let edit = with(&operation(), "body.kind", Some(r#""edit_file""#));
    wrong(&edit);
    let base = r#""blob_00000000000000000000000000000000""#;
    let edit = with(&edit, "body.baseBlobOid", Some(base));
    assert_eq!(check_for_change(&edit), Ok(()));
    let other = r#""tree_00000000000000000000000000000000""#;
    for base in ["null", r#""""#, r#""junk""#, r#""blob_0""#, other] {
        wrong(&with(&edit, "body.baseBlobOid", Some(base)));
    }

    // A field that is known, but not for such an operation, and one that is not known.
    let delete = with(
        &operation(),
        "body",
        Some(r#"{"kind":"delete_file","path":"a/run.sh"}"#),
    );
    assert_eq!(check_for_change(&delete), Ok(()));
    let blob = r#""blob_00000000000000000000000000000000""#;
    for (value, name, to) in [
        (&operation(), "fromPath", r#""a""#),
        (&operation(), "baseBlobOid", blob),
        (&moved, "blobOid", blob),
        (&moved, "mode", r#""exec""#),
        (&delete, "blobOid", blob),
        (&note, "fromPath", r#""a""#),
    ] {
        let path = format!("body.{name}");
        for to in [to, "null"] {
            let odd = with(value, &path, Some(to));
            wrong(&odd);
            wrong(&with(&odd, "must", Some(&format!(r#"["{path}"]"#))));
            newer(&with(&odd, "must", Some(r#"["rule:x/1"]"#)), "rule:x/1");
        }
    }
    for to in ["1", "null"] {
        let odd = with(&moved, "body.x", Some(to));
        assert_eq!(check_for_change(&odd), Ok(()));
        newer(&with(&odd, "must", Some(r#"["body.x"]"#)), "body.x");
    }
}

#[test]
fn an_operation_is_about_the_file_that_it_changes() {
    let entity = |value: &Value, to: &str| with(value, "target.entityId", Some(to));
    wrong(&entity(&operation(), r#""a/other""#));
    let moved = example("an operation that moves a file");
    assert_eq!(
        moved.get("target").unwrap().str_field("entityId"),
        Some("a/run.sh")
    );
    wrong(&entity(&moved, r#""b/run.sh""#));
    let note = with(&operation(), "body", Some(r#"{"kind":"note","path":"b"}"#));
    assert_eq!(check_for_change(&entity(&note, r#""c""#)), Ok(()));

    // Others cannot check what is private.
    wrong(&with(&operation(), "private", Some("true")));
    assert_eq!(
        check_for_change(&with(&operation(), "private", Some("false"))),
        Ok(())
    );
    wrong(&with(&operation(), "imported", Some("null")));
}

#[test]
fn an_intent_and_a_session_tell_where_they_are_from() {
    let intent = example("an intent");
    wrong(&with(&intent, "by", None));
    let words = format!("{:?}", intent.str_field("wordsOid").unwrap());
    wrong(&with(&intent, "maskedWordsOid", Some(&words)));
    // The masked words alone cannot be compared with anything.
    wrong(&with(&intent, "wordsOid", None));
    let bare = with(&intent, "maskedWordsOid", None);
    assert_eq!(check_for_change(&bare), Ok(()));
    assert_eq!(check_for_change(&with(&bare, "wordsOid", None)), Ok(()));
    for name in ["wordsOid", "maskedWordsOid"] {
        wrong(&with(&intent, name, Some("null")));
    }
    wrong(&with(&example("a session"), "conversation", None));
}

#[test]
fn a_text_has_a_salt_and_its_masked_copy_another() {
    let words = example("words with a salt");
    let masked = example("the same words with another salt");
    assert_eq!(check_masked(&words, &masked), Ok(()));
    assert!(check_masked(&words, &words).is_err());
    let bare = with(&words, "salt", None);
    assert!(check_salt(&bare).is_err());
    assert!(check_masked(&words, &bare).is_err());
    assert!(check_masked(&bare, &masked).is_err());
    assert!(check_salt(&with(&words, "salt", Some(r#""x""#))).is_err());
    assert!(check_salt(&operation()).is_err());
}
