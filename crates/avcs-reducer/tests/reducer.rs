//! What the random comparison with the TypeScript implementation (`test/cross`) does not
//! reach: sizes, and input a peer could send to exhaust the process.

use std::collections::HashMap;

use avcs_core::Value;
use avcs_objects::{Operation, OperationStatus};
use avcs_reducer::merge3::{OnConflict, lcs_line_length, merge3};
use avcs_reducer::policy::default_policy;
use avcs_reducer::{ReduceInput, Reduction, materialize};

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
    let input = ReduceInput {
        ops,
        evidence: &[],
        decisions: &[],
        intents: &HashMap::new(),
        policy: &default_policy("t"),
        project: &[OperationStatus::Accepted],
        blobs,
        reliability: &HashMap::new(),
        authority: &HashMap::new(),
    };
    materialize(input).unwrap().0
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
    assert_eq!(r.synth_blobs[&r.tree["a"]], b"X\n2\nY");

    let r = run(&[edit("o1", "top"), edit("o2", "top2")], &blobs);
    assert_eq!(r.conflicts.len(), 1);
    assert_eq!(r.synth_blobs[&r.tree["a"]], b"X\n2\n3");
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
