//! Folders, against `spec/tree-vectors.json` and rule by rule.

use std::cell::RefCell;
use std::collections::BTreeMap;

use avcs_core::{Value, compute_oid, sha256_hex};
use avcs_objects::tree::*;

type Records = BTreeMap<String, Value>;

fn file(name: &str) -> TreeEntry {
    let blob = Value::Obj(
        [("type", "blob"), ("content", name)]
            .map(|(k, v)| (k.to_owned(), v.into()))
            .into(),
    );
    TreeEntry {
        name: name.to_owned(),
        kind: EntryKind::File,
        oid: compute_oid("blob", blob.as_obj().unwrap()).unwrap(),
        mode: EntryMode::Normal,
        digest: sha256_hex(name),
    }
}

fn dir(name: &str, tree: &TreeRef) -> TreeEntry {
    TreeEntry {
        kind: EntryKind::Dir,
        oid: tree.oid.clone(),
        digest: tree.digest.clone(),
        ..file(name)
    }
}

fn files(count: usize) -> Vec<TreeEntry> {
    (0..count).map(|n| file(&format!("f{n}"))).collect()
}

/// The same entries in another order.
fn shuffled(mut entries: Vec<TreeEntry>) -> Vec<TreeEntry> {
    entries.sort_by_key(|e| sha256_hex(format!("x{}", e.name)));
    entries
}

fn check(root: &TreeRef, records: &Records) -> Result<(), TreeError> {
    let mut checked = CheckedTrees::default();
    check_tree(root, &mut checked, |oid| Ok(records.get(oid).cloned()))
}

/// Store `tree` as it is, right or wrong.
fn add(records: &mut Records, tree: &Tree) -> TreeRef {
    let at = tree.reference().unwrap();
    records.insert(at.oid.clone(), tree.to_value());
    at
}

fn json(text: &str) -> Value {
    Value::from_json(text).unwrap()
}

fn vectors() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/tree-vectors.json");
    json(&std::fs::read_to_string(path).unwrap())
}

fn list<'v>(value: &'v Value, name: &str) -> &'v [Value] {
    match value.get(name) {
        Some(Value::Arr(items)) => items,
        _ => panic!("no {name}"),
    }
}

#[test]
fn the_fixed_examples_have_their_oids() {
    let vectors = vectors();
    for v in list(&vectors, "records") {
        let tree = Tree::from_value(v.get("record").unwrap()).unwrap();
        let at = tree.reference().unwrap();
        assert_eq!(Some(at.oid.as_str()), v.str_field("oid"));
        assert_eq!(Some(at.digest.as_str()), v.str_field("digest"));
        let canonical = avcs_core::canonicalize(&tree.to_value()).unwrap();
        assert_eq!(Some(canonical.as_str()), v.str_field("canonical"));
    }
    for v in list(&vectors, "many") {
        let count = v.get("count").and_then(Value::as_int).unwrap() as usize;
        for entries in [files(count), shuffled(files(count))] {
            let built = build_tree(entries).unwrap();
            assert_eq!(Some(built.root.oid.as_str()), v.str_field("oid"));
            assert_eq!(Some(built.root.digest.as_str()), v.str_field("digest"));
            let records = v.get("records").and_then(Value::as_int);
            assert_eq!(Some(built.records.len() as i64), records);
            check(&built.root, &built.records).unwrap();
        }
    }
}

#[test]
fn adding_and_removing_a_name_gives_the_same_folder() {
    for count in [999, 1000, 1001, 20_000] {
        let before = build_tree(files(count)).unwrap();
        let mut entries = files(count + 1);
        let more = build_tree(entries.clone()).unwrap();
        assert_ne!(more.root, before.root);
        entries.pop();
        assert_eq!(build_tree(shuffled(entries)).unwrap(), before);
        let read = |oid: &str| Ok(before.records.get(oid).cloned());
        let mut names = files(count);
        names.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(read_folder(&before.root, read).unwrap(), names);
    }
}

#[test]
fn how_a_folder_is_split_follows_from_the_number_of_names() {
    // What fits in one record, in parts.
    let mut records = Records::new();
    let by_slot = |entries: Vec<TreeEntry>, records: &mut Records| {
        let mut slots: BTreeMap<char, Vec<TreeEntry>> = BTreeMap::new();
        for e in entries {
            let slot = sha256_hex(&e.name).chars().next().unwrap();
            slots.entry(slot).or_default().push(e);
        }
        let parts = slots.into_iter().map(|(slot, mut entries)| {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            let count = entries.len() as u64;
            let TreeRef { oid, digest } = add(records, &Tree::Entries(entries));
            TreePart {
                slot,
                oid,
                digest,
                count,
            }
        });
        parts.collect::<Vec<_>>()
    };
    let parts = by_slot(files(1000), &mut records);
    let root = add(&mut records, &Tree::Parts(parts));
    assert!(matches!(check(&root, &records), Err(TreeError::Invalid(_))));

    let parts = by_slot(files(1001), &mut records);
    let root = add(&mut records, &Tree::Parts(parts.clone()));
    check(&root, &records).unwrap();
    assert_eq!(root, build_tree(files(1001)).unwrap().root);

    // What does not fit, in one record.
    let mut entries = files(1001);
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(Tree::from_value(&Tree::Entries(entries).to_value()).is_err());

    // A wrong count, a wrong slot, and the slots in another order or one of them twice.
    let mut wrong = vec![parts.clone(); 5];
    wrong[0][3].count += 1;
    let (a, b) = (wrong[1][0].slot, wrong[1][1].slot);
    (wrong[1][0].slot, wrong[1][1].slot) = (b, a);
    wrong[1].swap(0, 1);
    wrong[2].swap(0, 1);
    wrong[3][1].slot = wrong[3][0].slot;
    // Not all of the names, but as many as are said to be there.
    wrong[4].pop();
    wrong[4][0].count += parts.last().unwrap().count;
    for (at, parts) in wrong.into_iter().enumerate() {
        let root = add(&mut records, &Tree::Parts(parts));
        let found = check(&root, &records);
        assert!(matches!(found, Err(TreeError::Invalid(_))), "{at}");
    }
}

#[test]
fn a_record_has_the_fields_of_a_tree_and_no_others() {
    let sound = |entries: &str| format!(r#"{{"type":"tree","entries":[{entries}]}}"#);
    let blob = format!("blob_{}", "a".repeat(32));
    let tree = format!("tree_{}", "a".repeat(32));
    let digest = "b".repeat(64);
    let entry = |name: &str, kind: &str, mode: &str, oid: &str| {
        format!(
            r#"{{"name":"{name}","kind":"{kind}","mode":"{mode}","oid":"{oid}","digest":"{digest}"}}"#
        )
    };
    let read = |text: &str| Tree::from_value(&json(text));
    let a = entry("a", "file", "normal", &blob);
    let b = entry("b", "dir", "normal", &tree);
    let c = entry("c", "link", "normal", &blob);
    let x = entry("x", "file", "exec", &blob);
    read(&sound(&[a.as_str(), &b, &c, &x].join(","))).unwrap();
    read(r#"{"type":"tree","entries":[]}"#).unwrap();
    let part = format!(r#"{{"slot":"0","oid":"{tree}","digest":"{digest}","count":1001}}"#);
    let parts = |part: &str| format!(r#"{{"type":"tree","parts":[{part}]}}"#);
    read(&parts(&part)).unwrap();
    let wrong = [
        r#"{"type":"tree"}"#.to_owned(),
        r#"{"type":"tree","parts":[]}"#.to_owned(),
        r#"{"type":"tree","entries":null}"#.to_owned(),
        r#"{"type":"tree","parts":null}"#.to_owned(),
        r#"{"type":"tree","entries":[],"parts":null}"#.to_owned(),
        r#"{"type":"tree","entries":[],"parts":[]}"#.to_owned(),
        r#"{"type":"tree","entries":[],"must":[]}"#.to_owned(),
        r#"{"type":"tree","entries":[],"repoId":"r"}"#.to_owned(),
        r#"{"type":"tree","entries":[],"sig":{}}"#.to_owned(),
        r#"{"type":"blob","entries":[]}"#.to_owned(),
        r#"{"entries":[]}"#.to_owned(),
        sound("null"),
        sound(&format!("{b},{a}")),
        sound(&format!("{a},{a}")),
        sound(&entry("b", "dir", "exec", &tree)),
        sound(&entry("c", "link", "exec", &blob)),
        sound(&entry("a", "file", "normal", &tree)),
        sound(&entry("b", "dir", "normal", &blob)),
        sound(&entry("a", "socket", "normal", &blob)),
        sound(&entry("a", "file", "setuid", &blob)),
        sound(&a.replace(r#""kind""#, r#""x":1,"kind""#)),
        sound(&a.replace(r#""mode":"normal","#, "")),
        sound(&a.replace(&digest, &"B".repeat(64))),
        sound(&a.replace(&digest, &"b".repeat(63))),
        parts(&part.replace("1001", "0")),
        parts(&part.replace("1001", "1000")),
        parts(&part.replace("1001", "-1001")),
        parts(&part.replace("1001", "1001.5")),
        parts(&part.replace(r#""slot":"0""#, r#""slot":"A""#)),
        parts(&part.replace(r#""slot":"0""#, r#""slot":"00""#)),
        parts(&part.replace(r#""slot":"0""#, r#""slot":"""#)),
        parts(&part.replace(r#""slot""#, r#""x":1,"slot""#)),
        parts(&format!("{part},{part}")),
    ];
    for text in wrong {
        assert!(matches!(read(&text), Err(TreeError::Invalid(_))), "{text}");
    }
}

#[test]
fn only_the_topmost_folder_may_be_empty() {
    let mut records = Records::new();
    let empty = add(&mut records, &Tree::Entries(Vec::new()));
    check(&empty, &records).unwrap();
    let root = add(&mut records, &Tree::Entries(vec![dir("sub", &empty)]));
    assert!(check(&root, &records).is_err());
    // Also if it was found to be in order where it is the topmost one.
    let mut checked = CheckedTrees::default();
    for (tree, is_right) in [(&empty, true), (&root, false)] {
        let read = |oid: &str| Ok(records.get(oid).cloned());
        assert_eq!(check_tree(tree, &mut checked, read).is_ok(), is_right);
    }
}

#[test]
fn a_part_and_a_folder_are_told_apart_by_where_they_are() {
    let built = build_tree(files(50_000)).unwrap();
    let mut records = built.records.clone();
    let mut checked = CheckedTrees::default();
    let reads = RefCell::new(0);
    let check = |records: &Records, root: &TreeRef, checked: &mut CheckedTrees| {
        check_tree(root, checked, |oid| {
            *reads.borrow_mut() += 1;
            Ok(records.get(oid).cloned())
        })
    };
    check(&records, &built.root, &mut checked).unwrap();
    assert_eq!(reads.take(), 273);
    check(&records, &built.root, &mut checked).unwrap();
    assert_eq!(reads.take(), 0);

    let Tree::Parts(parts) = Tree::from_value(&records[&built.root.oid]).unwrap() else {
        panic!("not split");
    };
    let split = TreeRef {
        oid: parts[0].oid.clone(),
        digest: parts[0].digest.clone(),
    };
    // Split by the second digit, which is wrong for a folder of its own.
    for root in [
        split.clone(),
        add(&mut records, &Tree::Entries(vec![dir("sub", &split)])),
    ] {
        assert!(check(&records, &root, &mut checked).is_err());
    }
    // A part with few names is a folder like any other.
    let Tree::Parts(inner) = Tree::from_value(&records[&split.oid]).unwrap() else {
        panic!("not split");
    };
    let small = TreeRef {
        oid: inner[0].oid.clone(),
        digest: inner[0].digest.clone(),
    };
    let root = add(&mut records, &Tree::Entries(vec![dir("sub", &small)]));
    check(&records, &root, &mut checked).unwrap();
}

#[test]
fn a_record_that_is_missing_or_another_one_is_found_out() {
    let mut records = Records::new();
    let sub = add(&mut records, &Tree::Entries(vec![file("a")]));
    let root = add(&mut records, &Tree::Entries(vec![dir("sub", &sub)]));
    check(&root, &records).unwrap();
    let wrong_digest = TreeRef {
        digest: sha256_hex("x"),
        ..sub.clone()
    };
    let other = add(
        &mut records,
        &Tree::Entries(vec![dir("sub", &wrong_digest)]),
    );
    assert!(matches!(
        check(&other, &records),
        Err(TreeError::Invalid(_))
    ));
    let mut swapped = records.clone();
    let mut value = Tree::Entries(vec![file("b")]).to_value();
    if let Value::Obj(map) = &mut value {
        map.insert("oid".into(), sub.oid.as_str().into());
    }
    swapped.insert(sub.oid.clone(), value);
    assert!(matches!(check(&root, &swapped), Err(TreeError::Invalid(_))));
    records.remove(&sub.oid);
    assert_eq!(check(&root, &records), Err(TreeError::Missing(sub.oid)));
    // Nothing of what was not all in order is taken for checked.
    let mut checked = CheckedTrees::default();
    for _ in 0..2 {
        assert!(check_tree(&root, &mut checked, |oid| Ok(records.get(oid).cloned())).is_err());
    }
}

#[test]
fn names_that_some_system_takes_for_others_are_refused() {
    let longest = "a".repeat(LONGEST_NAME);
    for name in [
        "a",
        ".gitignore",
        "git",
        ".github",
        "...a",
        "a b",
        "한글",
        "Makefile",
        "makefile",
        "git~2",
        // Next to those that are not shown.
        ".g\u{1bc9f}it",
        ".g\u{1d17b}it",
        &longest,
    ] {
        check_name(name).unwrap_or_else(|e| panic!("{e}"));
    }
    let too_long = format!("{longest}a");
    for name in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a\0b",
        ".git",
        ".Git",
        ".GIT.",
        ".git ",
        ".git. .",
        ".avcs",
        ".AVCS",
        "GIT~1",
        "avcs~1",
        ".g\u{200c}it",
        "\u{feff}.git",
        ".git\u{200d}.",
        ".g\u{1bca0}it",
        ".git\u{1bca3}",
        "\u{1d173}.git",
        ".av\u{1d17a}cs",
        ".gıt",
        ".avc\u{17f}",
        ".git::$INDEX_ALLOCATION",
        "a:b",
        &too_long,
    ] {
        assert!(check_name(name).is_err(), "{name:?}");
        assert!(build_tree(vec![file(name)]).is_err(), "{name:?}");
    }
    assert!(build_tree(vec![file("a"), file("a")]).is_err());
    assert!(build_tree(vec![file("Makefile"), file("makefile")]).is_ok());
}

#[test]
fn a_link_stays_in_the_repository() {
    let longest = "a".repeat(LONGEST_TARGET);
    for (folder, target) in [
        (&[][..], "a"),
        (&[], "./a/../b"),
        (&["x"], "../a"),
        (&["x", "y"], "../../a"),
        (&[], &longest),
    ] {
        check_link_target(folder, target).unwrap_or_else(|e| panic!("{e}"));
    }
    let too_long = format!("{longest}a");
    for (folder, target) in [
        (&[][..], ""),
        (&[], "/etc"),
        (&[], ".."),
        (&["x"], "../../a"),
        (&["x"], "../.git/config"),
        (&[], "a/../.GIT"),
        (&[], ".avcs"),
        (&["x"], "..\\..\\a"),
        (&[], &too_long),
    ] {
        assert!(check_link_target(folder, target).is_err(), "{target:.40}");
    }
}
