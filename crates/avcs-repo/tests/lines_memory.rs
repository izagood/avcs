//! How much memory telling whether the head loses lines takes. The only test in this file, as whatever
//! else runs in the same process would count too.

mod common;

use avcs_repo::{FoldOptions, fold_view, leaving};
use common::Repo;
use peak_alloc::PeakAlloc;
use serde_json::json;

#[global_allocator]
static MEMORY: PeakAlloc = PeakAlloc;

/// The head has an edit of the first line of a file with `count` lines, and another edit of that line
/// takes its place. Whether the first one is said to leave the head, and the most bytes taken at one
/// time to tell, on top of those taken before.
fn lost(count: usize) -> (bool, usize) {
    let r = Repo::new();
    r.protection(json!({ "requiredApprovals": 1 }));
    let ai = r.member("ai:a", "proposer");
    let ci = r.member("ci:x", "proposer");
    let rest: String = (1..count).map(|i| format!("{i:x}\n")).collect();
    let text = |first: &str| r.blob(&format!("{first}\n{rest}"));
    let base = text("base");
    let first = r.write_blob("a", &base, &[], &ai);
    let edit = |to: &str| {
        r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "a" },
                "body": { "kind": "edit_file", "path": "a", "blobOid": text(to),
                    "baseBlobOid": base },
                "causalDeps": [first], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            Some(&ai),
        )
    };
    let now = || {
        let fold = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
        let heads: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
        r.checkpoint(&heads, &fold.reduction.tree_hash)
    };
    let old = edit("ours");
    r.store.set_ref("head:main", &now()).unwrap();
    let new = edit("new");
    r.passes(&new, "ci:x", Some(&ci));
    let next = now();
    let before = MEMORY.current_usage();
    MEMORY.reset_peak_usage();
    let leaving = leaving(&r.store, "main", &next).unwrap().unwrap();
    let most = MEMORY.peak_usage() - before;
    (leaving.operations.first.contains(&old), most)
}

#[test]
fn long_files_are_not_compared_to_tell_whether_lines_are_lost() {
    const MB: usize = 1_000_000;
    let (is_lost, most) = lost(50_000);
    assert!(is_lost);
    // The table of a bit for each pair of lines, and little else.
    assert!((312 * MB..370 * MB).contains(&most), "{most}");
    let (is_lost, most) = lost(60_000);
    assert!(is_lost);
    // The files and their lines.
    assert!(most < 60 * MB, "{most}");
}
