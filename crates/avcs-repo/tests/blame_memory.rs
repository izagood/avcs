//! How much memory telling the lines of a file apart takes. The only test in this file, as whatever
//! else runs in the same process would count too.

mod common;

use avcs_repo::{BlamedLine, CheckoutError, FoldOptions, blame_lines, fold_view};
use common::Repo;
use peak_alloc::PeakAlloc;
use serde_json::json;

#[global_allocator]
static MEMORY: PeakAlloc = PeakAlloc;

/// The lines of a file that held each of `contents` in turn, each written for `purpose` and
/// an intent called `title`, and the most bytes taken at one time to tell them, on top of those
/// taken before.
fn blamed(
    contents: &[String],
    purpose: &str,
    title: &str,
) -> (Result<Vec<BlamedLine>, CheckoutError>, Vec<String>, usize) {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let intent = r.intent_with(json!(title));
    let mut ops: Vec<String> = Vec::new();
    for (i, content) in contents.iter().enumerate() {
        let op = r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "put_file", "path": "f", "blobOid": r.blob(content) },
                "causalDeps": ops.last().map(|op| vec![op]).unwrap_or_default(),
                "declaredPurpose": purpose, "lamport": i + 1, "createdAt": "t" }),
            Some(&ai),
        );
        let entry = [("file:f".into(), op.clone())];
        r.store.append_entity_index_many(&entry).unwrap();
        ops.push(op);
    }
    let fold = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
    let before = MEMORY.current_usage();
    MEMORY.reset_peak_usage();
    let lines = blame_lines(&r.store, "main", &fold.reduction, "file:f", "f");
    (lines, ops, MEMORY.peak_usage() - before)
}

fn numbered(name: &str, count: usize) -> String {
    (0..count).map(|i| format!("{name}{i}\n")).collect()
}

#[test]
fn blaming_the_lines_of_a_file_takes_a_bounded_amount_of_memory() {
    const MB: usize = 1_000_000;
    // The most lines that a merge compares, and not one of them stayed.
    let (lines, ops, most) = blamed(&[numbered("a", 50_000), numbered("b", 50_000)], "p", "t");
    let lines = lines.unwrap();
    assert_eq!(lines.len(), 50_000);
    assert!(lines.iter().all(|l| l.by.operation == ops[1]));
    // The table of a bit for each pair of lines, and little else.
    assert!((312 * MB..350 * MB).contains(&most), "{most}");

    let (refused, ops, most) = blamed(&[numbered("a", 60_000), numbered("b", 60_001)], "p", "t");
    match refused {
        Err(CheckoutError::TooManyLines {
            path,
            operation,
            before: 60_000,
            after: 60_001,
        }) => assert_eq!((path.as_str(), &operation), ("f", &ops[1])),
        other => panic!("{:?}", other.map(|lines| lines.len())),
    }
    assert!(most < 40 * MB, "{most}");

    // What stays at the start is not compared, so a long file can still grow.
    let long = numbered("a", 60_000);
    let (lines, ops, _) = blamed(&[long.clone(), long + "end\n"], "p", "t");
    let lines = lines.unwrap();
    assert_eq!(lines.len(), 60_001);
    assert!(lines[..60_000].iter().all(|l| l.by.operation == ops[0]));
    assert_eq!(lines[60_000].by.operation, ops[1]);

    // The lines share what their operation says.
    let purpose = "p".repeat(100_000);
    let (lines, _, most) = blamed(&[numbered("a", 6_000)], &purpose, "t");
    assert!(lines.unwrap().iter().all(|l| l.by.purpose == purpose));
    assert!(most < 10 * MB, "{most}");

    // The operations share what their intent says.
    let title = "t".repeat(MB);
    let growing: Vec<String> = (1..=40).map(|count| numbered("a", count)).collect();
    let (lines, ops, most) = blamed(&growing, "p", &title);
    let lines = lines.unwrap();
    assert!(lines.iter().map(|l| &l.by.operation).eq(&ops));
    assert!(
        lines
            .iter()
            .all(|l| l.by.intent.as_deref() == Some(&*title))
    );
    assert!(most < 10 * MB, "{most}");
}
