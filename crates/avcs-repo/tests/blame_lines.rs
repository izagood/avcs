//! Which operation each line of a file is from.

mod common;

use std::cell::Cell;

use avcs_reducer::Reduction;
use avcs_repo::{BlamedLine, FoldOptions, blame_lines, blame_lines_until, fold_view};
use common::Repo;
use serde_json::json;

const KEY: &str = "file:f";

/// A repository where `f` was written with each of `contents` in turn, what it holds, and the
/// operations.
fn written(contents: &[&str]) -> (Repo, Reduction, Vec<String>) {
    let r = Repo::new();
    let intents = vec![r.intent(); contents.len()];
    let (now, ops) = written_for(&r, contents, &intents);
    (r, now, ops)
}

/// The same in `r`, each content for the intent at its place in `intents`.
fn written_for(r: &Repo, contents: &[&str], intents: &[String]) -> (Reduction, Vec<String>) {
    let ai = r.member("ai:a", "proposer");
    let mut ops: Vec<String> = Vec::new();
    for (i, content) in contents.iter().enumerate() {
        let op = r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": intents[i],
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "put_file", "path": "f", "blobOid": r.blob(content) },
                "causalDeps": ops.last().map(|op| vec![op]).unwrap_or_default(),
                "declaredPurpose": "p", "lamport": i + 1, "createdAt": "t" }),
            Some(&ai),
        );
        let entry = [(KEY.into(), op.clone())];
        r.store.append_entity_index_many(&entry).unwrap();
        ops.push(op);
    }
    let fold = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
    (fold.reduction, ops)
}

fn owners(lines: &[BlamedLine]) -> Vec<(&str, &str)> {
    lines
        .iter()
        .map(|l| (l.text.as_str(), l.by.operation.as_str()))
        .collect()
}

#[test]
fn it_stops_wherever_it_is_told_to() {
    let (r, now, ops) = written(&["1\n2\n", "1\n2\n3\n", "0\n1\n2\n3\n"]);
    let whole = blame_lines(&r.store, "main", &now, KEY, "f").unwrap();
    let from = [("0", 2), ("1", 0), ("2", 0), ("3", 1)];
    assert_eq!(
        owners(&whole),
        from.map(|(text, i)| (text, ops[i].as_str()))
    );

    let mut times = 0;
    loop {
        let asked = Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) >= times;
        match blame_lines_until(&r.store, "main", &now, KEY, "f", &stop) {
            Ok(lines) => break assert_eq!(lines, whole),
            Err(e) => assert!(e.is_stopped(), "{times}: {e}"),
        }
        // Once told, it does not ask again.
        assert_eq!(asked.get(), times + 1);
        times += 1;
    }
    // Before and after each version at least, and before what is read for it.
    assert!(times > 3 * ops.len(), "{times}");
}

#[test]
fn each_line_has_the_title_of_its_own_intent() {
    let r = Repo::new();
    let [one, two, empty, number] =
        [json!("one"), json!("two"), json!(""), json!(1)].map(|title| r.intent_with(title));
    let missing = one.replace(|c: char| c.is_ascii_digit(), "0");
    let intents = [&one, &two, &empty, &number, &missing, &one].map(String::clone);
    let contents = ["1\n", "1\n2\n", "1\n2\n3\n", "1\n2\n3\n4\n"];
    let more = ["1\n2\n3\n4\n5\n", "1\n2\n3\n4\n5\n6\n"];
    let (now, ops) = written_for(&r, &[&contents[..], &more].concat(), &intents);

    let lines = blame_lines(&r.store, "main", &now, KEY, "f").unwrap();
    assert!(lines.iter().map(|l| &l.by.operation).eq(&ops));
    let titles: Vec<_> = lines.iter().map(|l| l.by.intent.as_deref()).collect();
    assert_eq!(
        titles,
        [Some("one"), Some("two"), None, None, None, Some("one")]
    );
}
