//! What the random comparison with the TypeScript implementation (`test/cross`) does not
//! reach: sizes, and input a peer could send to exhaust the process.

use std::collections::HashMap;

use avcs_core::{Value, compute_oid, sha256_hex};
use avcs_objects::{Operation, OperationStatus};
use avcs_reducer::merge3::{OnConflict, lcs_line_length, merge3};
use avcs_reducer::policy::default_policy;
use avcs_reducer::{FileConflict, ReduceInput, Reduction, materialize};

fn op(oid: &str, lamport: usize, deps: &[String], body: &str) -> Operation {
    let deps = deps.join("\",\"");
    let deps = if deps.is_empty() {
        String::new()
    } else {
        format!("\"{deps}\"")
    };
    let json = format!(
        r#"{{"oid":"{oid}","sessionOid":"s","intentOid":"i","actor":{{"kind":"ai_agent","id":"ai:a"}},
            "target":{{"entityKind":"file","entityId":"a"}},"body":{body},"causalDeps":[{deps}],
            "declaredPurpose":"p","lamport":{lamport},"createdAt":"t"}}"#
    );
    Value::from_json(&json).unwrap().to_typed().unwrap()
}

fn run(ops: &[Operation], blobs: &HashMap<String, Vec<u8>>) -> Reduction {
    materialize_all(ops, blobs).0
}

/// What the tree holds at `path`.
fn content<'a>(r: &'a Reduction, path: &str, blobs: &'a HashMap<String, Vec<u8>>) -> &'a [u8] {
    r.synth_blobs[&r.tree[path]].content(blobs)
}

fn materialize_all(
    ops: &[Operation],
    blobs: &HashMap<String, Vec<u8>>,
) -> (Reduction, Vec<FileConflict>) {
    let input = ReduceInput {
        ops,
        evidence: &[],
        decisions: &[],
        intents: &HashMap::new(),
        policy: &default_policy("t"),
        project: &[OperationStatus::Accepted],
        blobs,
        reliability: &HashMap::new(),
        authority: &[],
        lifting: &[],
    };
    materialize(input).unwrap()
}

#[test]
fn a_long_chain_numbered_backwards_does_not_exhaust_the_stack() {
    let n = 20_000;
    let ops: Vec<Operation> = (0..n)
        .map(|i| {
            let deps: Vec<String> = (i > 0).then(|| format!("o{}", i - 1)).into_iter().collect();
            let body = format!(r#"{{"kind":"put_file","path":"a","blobOid":"b{i}"}}"#);
            op(&format!("o{i}"), n - i, &deps, &body)
        })
        .collect();
    let r = run(&ops, &HashMap::new());
    let last = n - 1;
    assert_eq!(r.head_ops, [format!("o{last}")]);
    assert_eq!(r.tree["a"], format!("b{last}"));
}

/// A chain of operations, each built on the one before.
fn chain(n: usize, body: impl Fn(usize) -> String) -> Vec<Operation> {
    let deps =
        |i: usize| -> Vec<String> { (i > 0).then(|| format!("o{}", i - 1)).into_iter().collect() };
    let one = |i| op(&format!("o{i}"), i + 1, &deps(i), &body(i));
    (0..n).map(one).collect()
}

#[test]
fn a_long_history_of_moving_a_file_away_and_writing_it_again() {
    let put = |i| format!(r#"{{"kind":"put_file","path":"a","blobOid":"b{i}"}}"#);
    let mv = |i| format!(r#"{{"kind":"rename_file","fromPath":"a","path":"to{i}"}}"#);
    let ops = chain(3_000, |i| if i % 3 == 2 { mv(i) } else { put(i) });
    let r = run(&ops, &HashMap::new());
    // Of two writes in a row the second covers the first; one that was moved away stays.
    assert_eq!(r.statuses["o0"], OperationStatus::Superseded);
    assert_eq!(r.statuses["o1"], OperationStatus::Accepted);
    assert_eq!(r.statuses["o3"], OperationStatus::Superseded);
    assert_eq!(r.head_ops, ["o2999"]);
}

#[test]
fn a_file_is_followed_through_a_long_line_of_names() {
    let n = 5_000;
    let mut ops = chain(n, |i| {
        let to = i + 1;
        format!(r#"{{"kind":"rename_file","fromPath":"p{i}","path":"p{to}"}}"#)
    });
    // Whoever edits it under an early name, not knowing of the moves, edits it at the end.
    ops.push(edit_of("w", 1, "p7", "b", "none"));
    // Names that lead back to themselves have no end, and neither has what leads there.
    for (i, (from, to)) in [("x", "y"), ("y", "z"), ("z", "y")].into_iter().enumerate() {
        let body = format!(r#"{{"kind":"rename_file","fromPath":"{from}","path":"{to}"}}"#);
        ops.push(op(&format!("c{i}"), 2, &[], &body));
    }
    let r = run(&ops, &HashMap::new());
    assert_eq!(r.tree.keys().collect::<Vec<_>>(), [&format!("p{n}")]);
}

#[test]
fn names_that_lead_back_to_themselves_are_followed_one_move_at_a_time() {
    let mut ops = chain(3, |i| {
        let (from, to) = [("c", "a"), ("a", "b"), ("b", "c")][i];
        format!(r#"{{"kind":"rename_file","fromPath":"{from}","path":"{to}"}}"#)
    });
    ops.push(edit_of("w", 1, "a", "b", "none"));
    // More than once, as nothing may depend on where the search starts.
    for _ in 0..20 {
        let r = run(&ops, &HashMap::new());
        assert_eq!(r.tree.keys().collect::<Vec<_>>(), ["c"]);
    }
}

#[test]
fn files_with_the_same_content_share_it() {
    let blobs = HashMap::from([("x".to_owned(), vec![b'a'; 1 << 20])]);
    let edits: Vec<_> = (0..300)
        .map(|i| edit_of(&format!("o{i}"), 1, &format!("p{i}"), "x", "none"))
        .collect();
    let r = run(&edits, &blobs);
    assert_eq!((r.tree.len(), r.synth_blobs.len()), (300, 1));
}

#[test]
fn a_cycle_ends_and_keeps_every_operation() {
    let body = r#"{"kind":"note"}"#;
    let ops = [
        op("x", 1, &["y".into()], body),
        op("y", 2, &["x".into()], body),
    ];
    assert_eq!(run(&ops, &HashMap::new()).statuses.len(), 2);
}

#[test]
fn concurrent_edits_of_different_lines_merge_and_of_the_same_line_conflict() {
    let edit = |oid: &str, blob: &str| {
        let body =
            format!(r#"{{"kind":"edit_file","path":"a","blobOid":"{blob}","baseBlobOid":"base"}}"#);
        op(oid, 1, &[], &body)
    };
    let text = [
        ("base", "1\n2\n3"),
        ("top", "X\n2\n3"),
        ("end", "1\n2\nY"),
        ("top2", "Z\n2\n3"),
    ];
    let blobs = text
        .map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec()))
        .into();

    let r = run(&[edit("o1", "top"), edit("o2", "end")], &blobs);
    assert!(r.conflicts.is_empty());
    assert_eq!(content(&r, "a", &blobs), b"X\n2\nY");

    let r = run(&[edit("o1", "top"), edit("o2", "top2")], &blobs);
    assert_eq!(r.conflicts.len(), 1);
    assert_eq!(content(&r, "a", &blobs), b"X\n2\n3");
}

fn edit_of(oid: &str, lamport: usize, path: &str, blob: &str, base: &str) -> Operation {
    let body = format!(
        r#"{{"kind":"edit_file","path":"{path}","blobOid":"{blob}","baseBlobOid":"{base}"}}"#
    );
    op(oid, lamport, &[], &body)
}

fn three_lines() -> HashMap<String, Vec<u8>> {
    let text = [
        ("base", "1\n2\n3"),
        ("top", "X\n2\n3"),
        ("end", "1\n2\nY"),
        ("mid", "1\nM\n3"),
    ];
    text.map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec()))
        .into()
}

#[test]
fn a_conflict_lists_every_edit_also_when_contents_are_shared() {
    let mut blobs = three_lines();
    blobs.insert("raw".into(), b"\xff\n2\n3".to_vec());
    // Not the same bytes, but the same text.
    blobs.insert("raw2".into(), b"\xfe\n2\n3".to_vec());
    let named = ["top", "raw", "base", "top", "raw2", "end", "raw"];
    let ops: Vec<_> = (named.iter().enumerate())
        .map(|(i, blob)| edit_of(&format!("o{i}"), 1, "a", blob, "base"))
        .collect();
    let (_, files) = materialize_all(&ops, &blobs);
    let [file] = &files[..] else {
        panic!("{files:?}")
    };
    assert_eq!(file.ops.len(), named.len());
    let [region] = &file.regions[..] else {
        panic!("{file:?}")
    };
    let options: Vec<_> = (region.options.iter())
        .map(|o| (o.text.as_str(), o.sides.as_slice()))
        .collect();
    assert_eq!(options, [("X", &[0, 3][..]), ("\u{fffd}", &[1, 4, 6])]);
}

#[test]
fn a_write_counts_unless_all_that_follow_come_after_a_move() {
    // Both moves know of the early writes, but not of each other.
    let n = 1_000;
    let put = |i: usize| format!(r#"{{"kind":"put_file","path":"a","blobOid":"b{i}"}}"#);
    let mv = r#"{"kind":"rename_file","fromPath":"a","path":"x"}"#;
    let early: Vec<String> = (0..n).map(|i| format!("o{i}")).collect();
    let mut ops: Vec<_> = (0..n).map(|i| op(&early[i], i, &[], &put(i))).collect();
    ops.push(op("m0", n, &early, mv));
    ops.push(op("m1", n + 1, &early, mv));
    for i in 0..n {
        let before = if i == 0 {
            "m1".into()
        } else {
            format!("w{}", i - 1)
        };
        ops.push(op(&format!("w{i}"), n + 2 + i, &[before], &put(n + i)));
    }
    // This one knows of a single early write, and of no move.
    ops.push(op("late", 3 * n, &["o7".into()], &put(0)));
    let r = run(&ops, &HashMap::new());
    for (i, oid) in early.iter().enumerate() {
        let expected = match i {
            7 => OperationStatus::Superseded,
            _ => OperationStatus::Accepted,
        };
        assert_eq!(r.statuses[oid], expected, "{oid}");
    }
    assert_eq!(r.statuses["w0"], OperationStatus::Superseded);
}

#[test]
fn a_merge_result_that_a_later_edit_names_is_still_there() {
    // "X\n2\nY" exists only as the result of the first two edits, and the third replaces it.
    // The fourth is based on it.
    let merged = format!("blob_{}", &sha256_hex(b"X\n2\nY")[..32]);
    let mut blobs = three_lines();
    blobs.insert("last".into(), b"X\n2\nY\nend".to_vec());
    let ops = [
        edit_of("o1", 1, "a", "top", "base"),
        edit_of("o2", 2, "a", "end", "base"),
        edit_of("o3", 3, "a", "mid", "base"),
        edit_of("o4", 4, "a", "last", &merged),
    ];
    let r = run(&ops, &blobs);
    assert_eq!(content(&r, "a", &blobs), b"X\nM\nY\nend");
    assert_eq!(r.synth_blobs.len(), 1);
}

#[test]
fn a_merge_result_that_two_files_share_outlives_one_of_them() {
    let ops = [
        edit_of("o1", 1, "a", "top", "base"),
        edit_of("o2", 2, "a", "end", "base"),
        edit_of("o3", 3, "b", "top", "base"),
        edit_of("o4", 4, "b", "end", "base"),
        edit_of("o5", 5, "a", "mid", "base"),
    ];
    let blobs = three_lines();
    let r = run(&ops, &blobs);
    assert_eq!(content(&r, "a", &blobs), b"X\nM\nY");
    assert_eq!(content(&r, "b", &blobs), b"X\n2\nY");
}

/// "X\n2\n3" and "1\n2\nY" as they are stored: the oid, and the text it is the hash of.
fn stored_lines() -> [(String, String); 2] {
    ["WAoyCjM=", "MQoyClk="].map(|data| {
        let object = format!(r#"{{"data":"{data}","encoding":"base64","type":"blob"}}"#);
        let value = Value::from_json(&object).unwrap();
        let oid = compute_oid("blob", value.as_obj().unwrap()).unwrap();
        (oid, format!("blob {object}"))
    })
}

#[test]
fn merged_content_is_kept_apart_from_stored_blobs() {
    let [(top, top_text), (end, end_text)] = stored_lines();
    let mut blobs = three_lines();
    for (oid, content) in [
        (&top[..], "X\n2\n3"),
        (&end, "1\n2\nY"),
        ("t", &top_text),
        ("e", &end_text),
        ("later", "X\n2\n3\nend"),
    ] {
        blobs.insert(oid.to_owned(), content.into());
    }
    let two = [
        edit_of("o1", 10, "a", &top, "base"),
        edit_of("o2", 20, "a", &end, "base"),
    ];
    let put = format!(r#"{{"kind":"put_file","path":"p","blobOid":"{top}"}}"#);
    let put = op("p1", 11, &[], &put);
    let later = op(
        "p2",
        21,
        &["p1".into()],
        &format!(r#"{{"kind":"edit_file","path":"p","blobOid":"later","baseBlobOid":"{top}"}}"#),
    );
    let alone = run(&two, &blobs);
    for at in [0, 15, 30] {
        let others = [
            edit_of("z1", at, "z1", "t", ""),
            edit_of("z2", at + 1, "z2", "e", ""),
        ];
        let mut ops = [&two[..], &others, std::slice::from_ref(&put)].concat();
        for _ in 0..ops.len() {
            ops.rotate_left(1);
            let r = run(&ops, &blobs);
            assert_eq!(content(&r, "a", &blobs), b"X\n2\nY");
            assert_eq!(r.tree["a"], alone.tree["a"]);
            assert_eq!(content(&r, "z1", &blobs), top_text.as_bytes());
            assert_eq!(content(&r, "z2", &blobs), end_text.as_bytes());
            assert_eq!(r.tree["p"], top);
            assert!(!r.synth_blobs.contains_key(&top));
        }
        ops.push(later.clone());
        let r = run(&ops, &blobs);
        assert_eq!(content(&r, "p", &blobs), b"X\n2\n3\nend");
    }
}

#[test]
fn an_edit_based_on_a_stored_blob_does_not_take_a_merged_file_for_it() {
    let [(top, top_text), _] = stored_lines();
    let blobs: HashMap<String, Vec<u8>> = [
        ("base", "q\nr".to_owned()),
        ("first", format!("{top_text}\nr")),
        ("second", "q".into()),
        (&top, "X\n2\n3".into()),
        ("third", "X\n2\n3\nn".into()),
    ]
    .map(|(oid, content)| (oid.to_owned(), content.into_bytes()))
    .into();
    // Together the first two leave `top_text`, which is not what the third is based on: they
    // overlap.
    let ops = [
        edit_of("o1", 1, "a", "first", "base"),
        edit_of("o2", 2, "a", "second", "base"),
        edit_of("o3", 3, "a", "third", &top),
    ];
    for n in [2, 3] {
        let r = run(&ops[..n], &blobs);
        assert_eq!(content(&r, "a", &blobs), top_text.as_bytes());
    }
}

#[test]
fn large_files_merge_within_bounded_memory() {
    // A table of lengths for these would take 400 MB; one bit per cell takes 12.5 MB.
    let lines: Vec<String> = (0..10_000).map(|i| i.to_string()).collect();
    let base = lines.join("\n");
    let edited = |at: usize| {
        let mut l = lines.clone();
        l[at] = "changed".into();
        l.join("\n")
    };
    let (a, b) = (edited(0), edited(9_999));
    let m = merge3(&base, &[&a, &b], OnConflict::Base, |_| None);
    assert!(m.conflicts.is_empty() && !m.atomic);
    assert!(m.merged.starts_with("changed\n1\n") && m.merged.ends_with("\n9998\nchanged"));
    let split = |s: &'static str| s.split(' ').collect::<Vec<_>>();
    assert_eq!(lcs_line_length(&split("a b c d"), &split("b x d")), 2);
}

#[test]
fn content_is_told_apart_from_its_own_kind_too() {
    // Each is the text that an oid of the one before could be made from.
    let [(_, first), _] = stored_lines();
    let second = format!("blob {{{}", sha256_hex(&first));
    let third = format!("blob {{{}", sha256_hex(&second));
    let texts = [first, second, third];
    let named = |i: usize| format!("t{i}");
    let blobs = texts.iter().enumerate();
    let blobs: HashMap<String, Vec<u8>> = blobs
        .map(|(i, text)| (named(i), text.clone().into_bytes()))
        .collect();
    let ops: Vec<Operation> = (0..texts.len())
        .map(|i| edit_of(&format!("o{i}"), i, &format!("f{i}"), &named(i), ""))
        .collect();
    let r = run(&ops, &blobs);
    assert_eq!(r.synth_blobs.len(), texts.len());
    for (i, text) in texts.iter().enumerate() {
        assert_eq!(content(&r, &format!("f{i}"), &blobs), text.as_bytes());
    }
}

#[test]
fn an_edit_based_on_what_a_merge_left_still_merges_next_to_other_files() {
    let [(top, top_text), (end, end_text)] = stored_lines();
    // The merge leaves a text that has an oid of its own.
    let base = "q\nr";
    let blobs: HashMap<String, Vec<u8>> = [
        ("base", base.to_owned()),
        ("first", format!("{top_text}\nr")),
        ("second", "q".into()),
        ("third", format!("{top_text}\nend")),
        ("other", end_text),
        (&top, "X\n2\n3".into()),
        (&end, "1\n2\nY".into()),
    ]
    .map(|(oid, content)| (oid.to_owned(), content.into_bytes()))
    .into();
    let two = [
        edit_of("o1", 1, "a", "first", "base"),
        edit_of("o2", 2, "a", "second", "base"),
    ];
    let merged = run(&two, &blobs).tree["a"].clone();
    assert_ne!(merged, top);
    let mut ops = two.to_vec();
    ops.push(edit_of("o3", 3, "a", "third", &merged));
    ops.push(edit_of("o4", 4, "z", "other", ""));
    for _ in 0..ops.len() {
        ops.rotate_left(1);
        let r = run(&ops, &blobs);
        let expected = format!("{top_text}\nend");
        assert_eq!(content(&r, "a", &blobs), expected.as_bytes());
    }
}
