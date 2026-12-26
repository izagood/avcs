//! How much memory folding a view takes. The only test in this file, as whatever else runs in the
//! same process would count too.

mod common;

use avcs_repo::{FoldOptions, fold_view};
use common::Repo;
use peak_alloc::PeakAlloc;
use serde_json::json;

#[global_allocator]
static MEMORY: PeakAlloc = PeakAlloc;

/// The most bytes taken at one time while folding `main`, on top of those taken before. `weakened`
/// operations of its head lost what spoke for them.
fn most(repo: &Repo, weakened: usize) -> usize {
    let before = MEMORY.current_usage();
    MEMORY.reset_peak_usage();
    let fold = fold_view(&repo.store, "main", &FoldOptions::default()).unwrap();
    let most = MEMORY.peak_usage() - before;
    assert_eq!(fold.file_conflicts.len(), 1);
    assert!(fold.unchecked.is_none());
    assert_eq!(fold.weakened.count, weakened);
    most
}

#[test]
fn looking_at_the_head_holds_the_files_of_one_reduction_only() {
    const SIZE: usize = 1 << 20;
    let repo = Repo::new();
    let author = repo.member("ai:a", "proposer");
    let gone = repo.member("ci:gone", "proposer");
    // Few lines, so that what is held is their text.
    let text = |c: &str| (c.repeat(SIZE / 16 - 1) + "\n").repeat(16);
    let base = repo.blob(&text("0"));
    let edits = ["1", "2"].map(|c| {
        repo.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": repo.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "edit_file", "path": "f", "blobOid": repo.blob(&text(c)),
                    "baseBlobOid": base },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(&author),
        )
    });
    let risky = repo.risky("g", "ai:a", Some(&author));
    repo.protect(&[&edits[0], &edits[1], &risky]);
    repo.passes(&risky, "ci:gone", Some(&gone));
    let once = most(&repo, 0);
    // The base, two edits, and what is made of them.
    assert!(once > 4 * SIZE, "{once}");
    // Now the head is looked at too.
    repo.revoke("ci:gone", "proposer", &gone);
    let again = most(&repo, 1);
    assert!(again < once + SIZE / 2, "{again} is more than {once}");
}
