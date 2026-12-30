//! The kinds that a change refers to, rule by rule, and `spec/record-vectors.json`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use avcs_core::value::Map;
use avcs_core::{Value, canonicalize, compute_digest, compute_oid};
use avcs_objects::AnyObject;
use avcs_objects::record::*;
use avcs_objects::verify::Record;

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
            "blob" => check_salt(&oid, &|_| Some(Rc::new(record.clone().into()))),
            "owner_list" => check_record(record, &[]),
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
    let texts = |blobs: &[&Value]| {
        let of = |blob: &&Value| {
            let kind = blob.str_field("type").unwrap();
            let oid = compute_oid(kind, blob.as_obj().unwrap()).unwrap();
            (oid, (*blob).clone())
        };
        let oids: Vec<String> = blobs.iter().map(|blob| of(blob).0).collect();
        (Texts(blobs.iter().map(of).collect()), oids)
    };
    let check_salt = |blob: &Value| {
        let (texts, oids) = texts(&[blob]);
        texts.check(&oids[0])
    };
    let check_masked = |a: &Value, b: &Value| {
        let (texts, oids) = texts(&[a, b]);
        texts.check_masked(&oids[0], &oids[1])
    };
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

/// Texts in parts, by oid.
#[derive(Default)]
struct Texts(BTreeMap<String, Value>);

impl Texts {
    /// A blob with these fields and, unless it is 0, the salt `salt`. Returns its oid.
    fn add(&mut self, salt: u32, more: &str) -> String {
        let salt = match salt {
            0 => String::new(),
            _ => format!(r#","salt":"{salt:032x}""#),
        };
        let text = format!(r#"{{"type":"blob","encoding":"base64"{salt}{more}}}"#);
        let blob = Value::from_json(&text).unwrap();
        let oid = compute_oid("blob", blob.as_obj().unwrap()).unwrap();
        self.0.insert(oid.clone(), blob);
        oid
    }

    fn part(&mut self, salt: u32, data: &str) -> String {
        self.add(salt, &format!(r#","data":"{data}""#))
    }

    fn of_parts(&mut self, salt: u32, parts: &[&str]) -> String {
        let parts = parts.join(r#"",""#);
        let more = format!(r#","data":"","chunked":true,"chunks":["{parts}"]"#);
        self.add(salt, &more)
    }

    /// A text with this salt, in parts that have these.
    fn text(&mut self, salt: u32, of_parts: &[u32]) -> String {
        // The same content each time, so that only the salts tell the parts apart.
        let parts = of_parts.iter().map(|salt| self.part(*salt, "YQ=="));
        let parts: Vec<String> = parts.collect();
        self.of_parts(salt, &parts.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn find(&self, oid: &str) -> Option<Rc<Record>> {
        self.0.get(oid).cloned().map(|v| Rc::new(v.into()))
    }

    fn check(&self, oid: &str) -> Result<(), RecordError> {
        check_salt(oid, &|oid| self.find(oid))
    }

    fn check_masked(&self, original: &str, masked: &str) -> Result<(), RecordError> {
        check_masked(original, masked, &|oid| self.find(oid))
    }

    /// As `check` if `masked` is none, and which blobs were looked for.
    fn looks_for(
        &self,
        text: &str,
        masked: Option<&str>,
    ) -> (Result<(), RecordError>, Vec<String>) {
        let asked = RefCell::new(Vec::new());
        let find = |oid: &str| {
            asked.borrow_mut().push(oid.to_owned());
            self.find(oid)
        };
        let found = match masked {
            Some(masked) => check_masked(text, masked, &find),
            None => check_salt(text, &find),
        };
        (found, asked.into_inner())
    }
}

#[track_caller]
fn is_invalid(found: Result<(), RecordError>, why: &str) {
    match found {
        Err(RecordError::Invalid(reason)) => assert!(reason.contains(why), "{reason}"),
        found => panic!("{found:?}"),
    }
}

#[test]
fn each_part_of_a_text_has_a_salt_of_its_own() {
    let mut texts = Texts::default();
    let good = texts.text(1, &[2, 3, 4]);
    assert_eq!(texts.check(&good), Ok(()));
    for (salt, parts, why) in [
        (0, [2, 3, 4], "not a blob with a salt"),
        (1, [2, 0, 4], "not a blob with a salt"),
        (1, [2, 3, 2], "the same salt"),
        (1, [2, 1, 4], "the same salt"),
    ] {
        let text = texts.text(salt, &parts);
        is_invalid(texts.check(&text), why);
    }
    // With the same salt a part is no other one because it has another content.
    let (one, other) = (texts.part(2, "YQ=="), texts.part(2, "Yg=="));
    let text = texts.of_parts(1, &[&one, &other]);
    is_invalid(texts.check(&text), "the same salt");

    let nested = texts.of_parts(9, &[&good]);
    is_invalid(texts.check(&nested), "parts itself");
    let operation = format!("operation_{}", "0".repeat(32));
    let text = texts.of_parts(1, &[&operation]);
    is_invalid(texts.check(&text), "not the oid of a blob");
    for more in [
        r#","data":"","chunked":true"#.to_owned(),
        r#","data":"","chunked":true,"chunks":[]"#.to_owned(),
        r#","data":"","chunked":true,"chunks":[1]"#.to_owned(),
        r#","data":"","chunked":true,"chunks":null"#.to_owned(),
        format!(r#","data":"","chunks":["{one}"]"#),
        format!(r#","data":"","chunked":false,"chunks":["{one}"]"#),
    ] {
        let text = texts.add(1, &more);
        is_invalid(texts.check(&text), "");
    }
    // In one piece.
    let text = texts.add(1, r#","data":"YQ==","chunked":false"#);
    assert_eq!(texts.check(&text), Ok(()));
}

#[test]
fn a_part_that_is_not_here_is_not_one_without_a_salt() {
    let mut texts = Texts::default();
    let text = texts.text(1, &[2, 3, 4]);
    let masked = texts.text(5, &[6, 7]);
    let part = texts.part(3, "YQ==");
    let missing = Err(RecordError::Missing(vec![part.clone()]));
    let whole = texts.0.remove(&part).unwrap();
    assert_eq!(texts.check(&text), missing);
    assert_eq!(texts.check_masked(&text, &masked), missing);
    assert_eq!(texts.check_masked(&masked, &text), missing);
    // What stands in for it, or is damaged, is not it either.
    let mark = r#"{"type":"blob","data":"","encoding":"base64","redacted":true}"#;
    for other in [
        Value::from_json(mark).unwrap(),
        with(&whole, "data", Some(r#""Yg==""#)),
        Value::Null,
    ] {
        texts.0.insert(part.clone(), other);
        assert_eq!(texts.check(&text), missing);
    }
    // What is wrong with the others is told all the same.
    texts.0.remove(&part);
    let bare = texts.part(0, "YQ==");
    let worse = texts.of_parts(1, &[&part, &bare]);
    is_invalid(texts.check(&worse), "not a blob with a salt");
    let copy = texts.text(5, &[2]);
    is_invalid(texts.check_masked(&text, &copy), "a salt of the original");
}

#[test]
fn all_that_is_not_here_is_told() {
    let mut texts = Texts::default();
    let text = texts.text(1, &[2, 3, 4]);
    let masked = texts.text(5, &[6, 7]);
    let [two, four, six] = [2, 4, 6].map(|salt| texts.part(salt, "YQ=="));
    let missing = |oids: &[&String]| {
        let oids = oids.iter().map(|oid| (*oid).clone()).collect();
        Err(RecordError::Missing(oids))
    };
    for oid in [&two, &four, &six] {
        texts.0.remove(oid);
    }
    assert_eq!(texts.check(&text), missing(&[&two, &four]));
    let both = missing(&[&two, &four, &six]);
    assert_eq!(texts.check_masked(&text, &masked), both);
    let told = both.unwrap_err().to_string();
    assert_eq!(told, format!("{two} and 2 more are not here"));
    let one = texts.check(&masked).unwrap_err().to_string();
    assert_eq!(one, format!("{six} is not here"));

    // So is the text itself, whatever is here in its place.
    let whole = texts.0.remove(&text).unwrap();
    let mark = r#"{"type":"blob","data":"","encoding":"base64","redacted":true}"#;
    for other in [
        None,
        Some(Value::from_json(mark).unwrap()),
        Some(with(&whole, "salt", None)),
        Some(operation()),
        Some(Value::Null),
    ] {
        match other {
            Some(other) => _ = texts.0.insert(text.clone(), other),
            None => assert!(!texts.0.contains_key(&text)),
        }
        assert_eq!(texts.check(&text), missing(&[&text]));
        let both = missing(&[&text, &six]);
        assert_eq!(texts.check_masked(&text, &masked), both);
        let both = missing(&[&six, &text]);
        assert_eq!(texts.check_masked(&masked, &text), both);
    }
    // What is wrong with the other one is told all the same.
    let bare = texts.text(8, &[0]);
    is_invalid(texts.check_masked(&text, &bare), "not a blob with a salt");
    is_invalid(texts.check_masked(&bare, &text), "not a blob with a salt");
    // What is no oid of a blob does not come later.
    let operation = format!("operation_{}", "0".repeat(32));
    is_invalid(texts.check(&operation), "not the oid of a blob");
}

#[test]
fn the_same_oid_is_the_same_salt_before_anything_is_looked_for() {
    let mut texts = Texts::default();
    let [gone, other, third] = [2, 3, 4].map(|salt| texts.part(salt, "YQ=="));
    let twice = texts.of_parts(1, &[&gone, &other, &gone]);
    let text = texts.of_parts(1, &[&gone, &other]);
    let masked = texts.of_parts(5, &[&third, &gone]);
    for is_here in [true, false] {
        if !is_here {
            for oid in [&gone, &other, &third] {
                texts.0.remove(oid);
            }
        }
        let (found, asked) = texts.looks_for(&twice, None);
        is_invalid(found, "the same salt");
        assert_eq!(asked, [twice.as_str()]);
        for (a, b) in [(&text, &masked), (&masked, &text)] {
            let (found, asked) = texts.looks_for(a, Some(b));
            is_invalid(found, "a salt of the original");
            assert_eq!(asked, [a.as_str(), b]);
        }
    }
    // It is its own copy, or has the original as a part.
    let whole = texts.of_parts(6, &[&text]);
    texts.0.remove(&text);
    for (a, b) in [(&text, &text), (&text, &whole), (&whole, &text)] {
        is_invalid(texts.check_masked(a, b), "a salt of the original");
    }
}

#[test]
fn a_text_has_so_many_parts_and_no_more() {
    let mut texts = Texts::default();
    let oids: Vec<String> = (0..=MOST_PARTS).map(|n| format!("blob_{n:032x}")).collect();
    let oids: Vec<&str> = oids.iter().map(String::as_str).collect();
    let within = texts.of_parts(1, &oids[..MOST_PARTS]);
    let beyond = texts.of_parts(1, &oids);
    let same = texts.of_parts(1, &vec![oids[0]; MOST_PARTS + 1]);
    let masked = texts.part(2, "YQ==");
    match texts.check(&within) {
        Err(RecordError::Missing(missing)) => assert_eq!(missing, oids[..MOST_PARTS]),
        found => panic!("{found:?}"),
    }
    for text in [&beyond, &same] {
        let (found, asked) = texts.looks_for(text, None);
        is_invalid(found, "more than 16384 parts");
        assert_eq!(asked, [text.as_str()]);
        is_invalid(texts.check_masked(text, &masked), "more than 16384 parts");
        is_invalid(texts.check_masked(&masked, text), "more than 16384 parts");
    }
    // With all of them here.
    let salts: Vec<u32> = (2..).take(MOST_PARTS).collect();
    let text = texts.text(1, &salts);
    assert_eq!(texts.check(&text), Ok(()));
}

#[test]
fn a_masked_text_shares_no_salt_with_any_part_of_the_original() {
    let mut texts = Texts::default();
    let original = texts.text(1, &[2, 3]);
    let short = texts.part(1, "YQ==");
    for (salt, parts, is_right) in [
        (4, vec![5, 6], true),
        (4, vec![5, 3], false),
        (4, vec![1, 5], false),
        (2, vec![5, 6], false),
        (1, vec![5, 6], false),
    ] {
        let masked = texts.text(salt, &parts);
        for (a, b) in [(&original, &masked), (&masked, &original)] {
            match is_right {
                true => assert_eq!(texts.check_masked(a, b), Ok(())),
                false => is_invalid(texts.check_masked(a, b), "a salt of the original"),
            }
        }
    }
    // One of the two can be in one piece.
    let masked = texts.text(4, &[5, 6]);
    assert_eq!(texts.check_masked(&short, &masked), Ok(()));
    let masked = texts.text(4, &[1, 5]);
    is_invalid(
        texts.check_masked(&short, &masked),
        "a salt of the original",
    );
    // Neither goes without.
    let bare = texts.text(4, &[5, 0]);
    is_invalid(
        texts.check_masked(&original, &bare),
        "not a blob with a salt",
    );
    is_invalid(
        texts.check_masked(&bare, &original),
        "not a blob with a salt",
    );
}
