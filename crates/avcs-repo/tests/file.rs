//! Reading a file of a checkpoint.

mod common;

use std::cell::Cell;
use std::path::Path;

use avcs_core::identity::{Keypair, sign_message};
use avcs_reducer::Limit;
use avcs_repo::{
    FileLimits, Finalize, FoldOptions, Refusal, RepoError, Verdict, checkpoint_file,
    checkpoint_file_until, finalize, finalize_message, fold_view,
};
use avcs_store::ObjectStore;
use avcs_store::redaction::apply_redactions;
use common::{Dir, Repo};
use serde_json::{Value as Json, json};

const LINES: &str = "1\n2\n3\n4\n5\n";

type Answer = Result<Result<Option<Vec<u8>>, Refusal>, RepoError>;

fn team() -> (Repo, Keypair) {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    (r, ai)
}

fn read(r: &Repo, checkpoint: &str, path: &str) -> Answer {
    checkpoint_file(&r.store, "main", checkpoint, path, &FileLimits::default())
}

/// A copy of the repository without its members, and without the heads unless `heads`.
struct Copy {
    store: ObjectStore,
    _dir: Dir,
}

fn without_members(r: &Repo, heads: bool) -> Copy {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().map(Result::unwrap) {
            let to = to.join(entry.file_name());
            match entry.file_type().unwrap().is_dir() {
                true => copy(&entry.path(), &to),
                false => std::fs::copy(entry.path(), to).map(|_| ()).unwrap(),
            }
        }
    }
    let dir = Dir::new();
    copy(&r.dir.0, &dir.0);
    let store = ObjectStore::new(&dir.0);
    for oid in store.list_oids(Some("membership")).unwrap() {
        store.delete_object(&oid).unwrap();
    }
    for (name, _) in store.list_refs().unwrap() {
        if name.starts_with("member:") || !heads && name.starts_with("head:") {
            std::fs::remove_file(store.root().join("refs").join(&name)).unwrap();
        }
    }
    let fold = fold_view(&store, "main", &FoldOptions::default()).unwrap();
    assert!(!fold.governed);
    Copy { store, _dir: dir }
}

impl Copy {
    fn read(&self, checkpoint: &str, path: &str) -> Answer {
        let limits = FileLimits::default();
        checkpoint_file(&self.store, "main", checkpoint, path, &limits)
    }
}

/// What the file has, if there is one.
fn text(answer: Answer) -> Option<String> {
    let content = answer.unwrap().unwrap();
    content.map(|c| String::from_utf8(c).unwrap())
}

fn code(answer: Answer) -> &'static str {
    answer.unwrap().unwrap_err().code()
}

/// A checkpoint of `main` as it is.
fn now(r: &Repo) -> String {
    let fold = fold_view(&r.store, "main", &FoldOptions::default()).unwrap();
    let heads: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
    r.checkpoint(&heads, &fold.reduction.tree_hash)
}

/// Replace `LINES` in the file `f` by `to`.
fn edit(r: &Repo, to: &str, deps: &[&str], signer: &Keypair) -> String {
    r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
            "actor": { "kind": "ai_agent", "id": "ai:a" },
            "target": { "entityKind": "file", "entityId": "f" },
            "body": { "kind": "edit_file", "path": "f", "blobOid": r.blob(to),
                "baseBlobOid": r.blob(LINES) },
            "causalDeps": deps, "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
        Some(signer),
    )
}

/// A checkpoint whose file `f` is made of two edits.
fn merged(r: &Repo, ai: &Keypair) -> String {
    let first = r.write_blob("f", &r.blob(LINES), &[], ai);
    for to in [LINES.replace('1', "one"), LINES.replace('5', "five")] {
        edit(r, &to, &[&first], ai);
    }
    now(r)
}

fn reject(r: &Repo, op: &str, signer: &Keypair) {
    let decision = json!({ "type": "decision", "conflictId": "c", "chosenOps": [],
        "rejectedOps": [op], "reason": "r", "decidedBy": { "kind": "human", "id": "human:r" },
        "createdAt": "t" });
    r.put(decision, Some(signer));
}

#[test]
fn a_file_is_what_the_checkpoint_has() {
    let (r, ai) = team();
    let cp = merged(&r, &ai);
    assert_eq!(text(read(&r, &cp, "f")).unwrap(), "one\n2\n3\n4\nfive\n");
    assert_eq!(text(read(&r, &cp, "g")), None);

    let parts = r.in_parts(&[&r.blob("a part, "), &r.blob("another")]);
    r.write_blob("g", &parts, &[], &ai);
    // Only one of the edits is left, so nothing is merged.
    let base = r.write_blob("h", &r.blob("base"), &[], &ai);
    r.write_blob("h", &r.blob(""), &[&base], &ai);
    let next = now(&r);
    assert_eq!(text(read(&r, &next, "g")).unwrap(), "a part, another");
    assert_eq!(text(read(&r, &next, "h")).unwrap(), "");
    // What came later is not in the one before.
    assert_eq!(text(read(&r, &cp, "g")), None);
}

#[test]
fn an_edit_that_there_is_nothing_to_merge_with_is_the_file() {
    let (r, ai) = team();
    let first = r.write_blob("f", &r.blob(LINES), &[], &ai);
    edit(&r, "new\n", &[&first], &ai);
    assert_eq!(text(read(&r, &now(&r), "f")).unwrap(), "new\n");
}

#[test]
fn nothing_is_written() {
    let (r, ai) = team();
    let cp = merged(&r, &ai);
    let stored = || {
        (
            r.store.list_refs().unwrap(),
            r.store.list_oids(None).unwrap(),
        )
    };
    let before = stored();
    read(&r, &cp, "f").unwrap().unwrap();
    assert_eq!(stored(), before);
}

#[test]
fn the_operations_have_to_give_the_tree() {
    let (r, ai) = team();
    let reviewer = r.member("human:r", "reviewer");
    let op = r.write("f", "ai:a", Some(&ai), json!({}));
    let good = now(&r);
    assert_eq!(text(read(&r, &good, "f")).unwrap(), "f");
    // Neither the content nor whether there is one is told.
    let bad = r.checkpoint(&[&op], &"0".repeat(64));
    for path in ["f", "g"] {
        assert_eq!(code(read(&r, &bad, path)), "tree");
    }
    reject(&r, &op, &reviewer);
    assert_eq!(code(read(&r, &good, "f")), "tree");
}

#[test]
fn the_view_has_to_show_what_is_accepted_and_nothing_else() {
    let (r, ai) = team();
    let reviewer = r.member("human:r", "reviewer");
    r.write("f", "ai:a", Some(&ai), json!({}));
    let rejected = r.write("g", "ai:a", Some(&ai), json!({}));
    reject(&r, &rejected, &reviewer);
    let shows = |statuses: Json| {
        let view = json!({ "type": "view", "name": "main", "baseViewOid": null, "createdAt": "t",
            "query": { "includeStatuses": statuses } });
        r.store.set_ref("view:main", &r.put(view, None)).unwrap();
    };
    for statuses in [
        json!(["accepted", "rejected"]),
        json!(["rejected"]),
        json!([]),
    ] {
        shows(statuses.clone());
        let hash = r.tree_hash();
        let ops = [r.write("f", "ai:a", Some(&ai), json!({})), rejected.clone()];
        let cp = r.checkpoint(&[&ops[0], &ops[1]], &hash);
        let copy = without_members(&r, false);
        for path in ["f", "g", "h"] {
            assert_eq!(code(read(&r, &cp, path)), "statuses", "{statuses} {path}");
            assert_eq!(code(copy.read(&cp, path)), "statuses", "{statuses} {path}");
        }
    }
    shows(json!(["accepted"]));
    let cp = now(&r);
    assert_eq!(text(read(&r, &cp, "f")).unwrap(), "f");
    assert_eq!(text(read(&r, &cp, "g")), None);
}

#[test]
fn a_decision_of_a_reviewer_has_to_be_read() {
    for of_head in [true, false] {
        let (r, ai) = team();
        let reviewer = r.member("human:r", "reviewer");
        let other = r.write("g", "ai:a", Some(&ai), json!({}));
        let op = r.write("f", "ai:a", Some(&ai), json!({}));
        let about = if of_head {
            r.protect(&[&other]);
            &other
        } else {
            &op
        };
        let hash = {
            let view = json!({ "type": "view", "name": "one", "baseViewOid": null, "createdAt": "t",
                "query": { "includeStatuses": ["accepted"], "excludeOps": [other] } });
            r.store.set_ref("view:one", &r.put(view, None)).unwrap();
            let fold = fold_view(&r.store, "one", &FoldOptions::default()).unwrap();
            fold.reduction.tree_hash
        };
        let cp = r.checkpoint(&[&op], &hash);
        let unread = |by: &str, op: &str, signer: Option<&Keypair>| {
            let decision = json!({ "type": "decision", "conflictId": "c", "chosenOps": [],
                "rejectedOps": [op], "reason": "r", "decidedBy": { "kind": "human", "id": by },
                "createdAt": "t" });
            r.put_deep(decision, signer)
        };
        // Whoever is no reviewer decides nothing, and others are about something else.
        unread("human:r", about, None);
        unread("ai:a", about, Some(&ai));
        unread("human:r", "operation_0", Some(&reviewer));
        assert_eq!(text(read(&r, &cp, "f")).unwrap(), "f");

        let oid = unread("human:r", about, Some(&reviewer));
        for path in ["f", "h"] {
            let answer = read(&r, &cp, path);
            assert!(
                matches!(&answer, Err(RepoError::Malformed { oid: o, .. }) if *o == oid),
                "{of_head} {path}: {answer:?}"
            );
        }
        // Without members nobody can tell who made it, so it stops nobody.
        for heads in [true, false] {
            let copy = without_members(&r, heads);
            assert_eq!(text(copy.read(&cp, "f")).unwrap(), "f");
            assert_eq!(text(copy.read(&cp, "h")), None);
        }
    }
}

#[test]
fn nothing_of_the_history_may_be_left_out() {
    let (r, ai) = team();
    let long = |at: usize| -> String {
        let line = |n| format!("{} {n}\n", if n == at { "new" } else { "line" });
        (0..60).map(line).collect()
    };
    let first = r.write_blob("f", &r.blob(&long(60)), &[], &ai);
    let edits: Vec<String> = (0..9)
        .map(|n| {
            r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
                    "actor": { "kind": "ai_agent", "id": "ai:a" },
                    "target": { "entityKind": "file", "entityId": "f" },
                    "body": { "kind": "edit_file", "path": "f", "blobOid": r.blob(&long(n)),
                        "baseBlobOid": r.blob(&long(60)) },
                    "causalDeps": [first], "declaredPurpose": "p", "lamport": 10 + n,
                    "createdAt": "t" }),
                Some(&ai),
            )
        })
        .collect();
    let edits: Vec<&str> = edits.iter().map(String::as_str).collect();
    let cp = r.checkpoint(&edits, &r.tree_hash());
    let copy = without_members(&r, false);
    for path in ["f", "g"] {
        assert_eq!(code(read(&r, &cp, path)), "unmerged");
        assert_eq!(code(copy.read(&cp, path)), "unmerged");
    }
    // The history of this one does not name what is left out.
    let without = text(read(&r, &now(&r), "f")).unwrap();
    assert_eq!(without.matches("new").count(), 8);
    // What is part of the head counts for more, so the tree is another one.
    r.protect(&edits);
    assert_eq!(code(read(&r, &cp, "f")), "tree");
    let cp = r.checkpoint(&edits, &r.tree_hash());
    assert!(text(read(&r, &cp, "f")).is_some());
}

#[test]
fn the_whole_view_may_give_the_tree() {
    let r = Repo::new();
    let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
    let policy = r.put(
        json!({ "type": "policy", "version": "1", "actorTrust": [], "createdAt": "t", "rules": [
            { "name": "ask", "when": { "onConflict": true }, "effect": { "type": "require_human" } }] }),
        None,
    );
    r.store.set_ref("policy", &policy).unwrap();
    let one = r.write("f", "ai:a", Some(&ai), json!({}));
    r.write("f", "ci:x", Some(&ci), json!({ "reads": [] }));
    r.write_blob("g", &r.blob("g"), &[&one], &ai);
    // What is contended is not in the history, but holds `f` back.
    let cp = now(&r);
    assert_eq!(text(read(&r, &cp, "g")).unwrap(), "g");
    assert_eq!(text(read(&r, &cp, "f")), None);
}

#[test]
fn the_history_has_to_be_in_order() {
    let (r, ai) = team();
    let blob = r.blob("content");
    let first = r.write_blob("f", &blob, &[], &ai);
    let last = r.write_blob("g", &r.blob("g"), &[&first], &ai);
    let cp = now(&r);
    let put_back = |oid: &str, answer: fn(Answer)| {
        let was = r.store.get(oid).unwrap();
        r.store.delete_object(oid).unwrap();
        answer(read(&r, &cp, "g"));
        r.store.overwrite_at(oid, &was).unwrap();
    };
    put_back(&first, |a| {
        assert!(matches!(a, Ok(Err(Refusal::Missing(_)))))
    });
    put_back(&blob, |a| {
        assert!(matches!(a, Ok(Err(Refusal::MissingContents(_)))))
    });
    assert_eq!(text(read(&r, &cp, "g")).unwrap(), "g");

    let was = r.store.get(&blob).unwrap();
    r.alter(&blob, "data", json!("YWJj"));
    for path in ["f", "g"] {
        assert!(matches!(
            read(&r, &cp, path),
            Ok(Err(Refusal::DamagedContents(_)))
        ));
    }
    r.store.overwrite_at(&blob, &was).unwrap();

    // An operation that no member signed.
    let more = r.write("h", "ai:a", None, json!({}));
    let hash = r.tree_hash();
    let cp = r.checkpoint(&[&last, &more], &hash);
    assert!(matches!(
        read(&r, &cp, "g"),
        Ok(Err(Refusal::Quarantined(_)))
    ));
}

#[test]
fn a_redacted_file_is_told_from_others() {
    let (r, ai) = team();
    let admin = r.member("human:z", "admin");
    let (whole, part) = (r.blob("whole"), r.blob("part"));
    let parts = r.in_parts(&[&r.blob("other"), &part]);
    r.write_blob("f", &whole, &[], &ai);
    r.write_blob("g", &parts, &[], &ai);
    r.write_blob("h", &r.blob("h"), &[], &ai);
    let cp = now(&r);
    for (blob, path) in [(whole, "f"), (part, "g")] {
        assert!(read(&r, &cp, path).unwrap().unwrap().is_some());
        let redaction = json!({ "type": "redaction", "blobOid": blob, "reason": "r",
            "by": "human:z", "createdAt": "t" });
        r.put(redaction, Some(&admin));
        assert_eq!(apply_redactions(&r.store).unwrap().applied, 1);
        let answer = read(&r, &cp, path);
        assert!(matches!(answer, Err(RepoError::Redacted(oid)) if oid == blob));
    }
    assert_eq!(text(read(&r, &cp, "h")).unwrap(), "h");
}

#[test]
fn what_a_file_is_merged_from_may_not_be_redacted() {
    let (r, ai) = team();
    let admin = r.member("human:z", "admin");
    r.write_blob("g", &r.blob("g"), &[], &ai);
    let cp = merged(&r, &ai);
    assert_eq!(text(read(&r, &cp, "g")).unwrap(), "g");
    let redaction = json!({ "type": "redaction", "blobOid": r.blob(&LINES.replace('1', "one")),
        "reason": "r", "by": "human:z", "createdAt": "t" });
    r.put(redaction, Some(&admin));
    assert_eq!(apply_redactions(&r.store).unwrap().applied, 1);
    for path in ["f", "g", "h"] {
        assert_eq!(code(read(&r, &cp, path)), "tree");
    }
    assert_eq!(text(read(&r, &now(&r), "g")).unwrap(), "g");
}

#[test]
fn a_file_may_be_as_large_as_the_limit() {
    let (r, ai) = team();
    let part = "x".repeat(64 << 10);
    let parts: Vec<String> = (0..20)
        .map(|n| r.blob(&format!("{n:04}{}", &part[4..])))
        .collect();
    let mut parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let end = r.blob("the end");
    parts.push(&end);
    r.write_blob("parts", &r.in_parts(&parts), &[], &ai);
    r.write_blob("whole", &r.blob(&part), &[], &ai);
    r.write_blob("empty", &r.blob(""), &[], &ai);
    let cp = merged(&r, &ai);
    let sizes = [
        ("parts", 20 * (64 << 10) + 7),
        ("whole", 64 << 10),
        ("f", 15),
    ];
    for (path, size) in sizes {
        let within = |file| {
            let limits = FileLimits {
                file,
                ..FileLimits::default()
            };
            checkpoint_file(&r.store, "main", &cp, path, &limits)
        };
        assert_eq!(text(within(size)).unwrap().len() as u64, size);
        for less in [size - 1, size / 2, 0] {
            let err = within(less).unwrap_err();
            assert_eq!(err.limit(), Some(Limit::ReadBytes), "{path} {less}");
        }
    }
    let none = FileLimits {
        file: 0,
        ..FileLimits::default()
    };
    let empty = checkpoint_file(&r.store, "main", &cp, "empty", &none);
    assert_eq!(text(empty).unwrap(), "");
}

#[test]
fn a_file_that_is_too_large_is_not_read_to_its_end() {
    let (r, ai) = team();
    let first = r.blob(&"x".repeat(64 << 10));
    let last = r.blob("last");
    let mut parts = vec![first.as_str(); 10];
    parts.push(&last);
    r.write_blob("f", &r.in_parts(&parts), &[], &ai);
    let cp = now(&r);
    // How often it is asked tells how much was read.
    let asked = |file| {
        let n = Cell::new(0);
        let stop = || {
            n.set(n.get() + 1);
            false
        };
        let limits = FileLimits {
            file,
            ..FileLimits::default()
        };
        let _ = checkpoint_file_until(&r.store, "main", &cp, "f", &limits, &stop).map_err(|e| {
            assert_eq!(e.limit(), Some(Limit::ReadBytes));
        });
        n.get()
    };
    assert!(asked(64 << 10) + 8 <= asked(1 << 20));
}

#[test]
fn what_is_held_has_a_limit() {
    let (r, ai) = team();
    let cp = merged(&r, &ai);
    let within = |memory| {
        let limits = FileLimits {
            memory,
            ..FileLimits::default()
        };
        checkpoint_file(&r.store, "main", &cp, "f", &limits)
    };
    assert_eq!(
        within(1 << 10).unwrap_err().limit(),
        Some(Limit::ObjectBytes)
    );
    assert!(within(1 << 20).unwrap().unwrap().is_some());
}

#[test]
fn it_stops_wherever_it_is_told_to() {
    let (r, ai) = team();
    let cp = merged(&r, &ai);
    let mut times = 0;
    loop {
        let asked = Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) >= times;
        let limits = FileLimits::default();
        match checkpoint_file_until(&r.store, "main", &cp, "f", &limits, &stop) {
            Ok(answer) => break assert!(answer.unwrap().is_some()),
            Err(e) => assert!(e.is_stopped(), "{times}: {e}"),
        }
        assert_eq!(asked.get(), times + 1);
        times += 1;
    }
    assert!(times > 20, "{times}");
}

#[test]
fn members_need_a_root_key() {
    let (r, ai) = team();
    let cp = merged(&r, &ai);
    let limits = FileLimits::default();
    let answer = checkpoint_file(&r.unrooted(), "main", &cp, "f", &limits);
    assert!(matches!(answer, Err(RepoError::NoRoot)));
}

#[test]
fn without_members_the_tree_is_looked_at_too() {
    let r = Repo::new();
    let store = r.unrooted();
    let op = r.write("f", "ai:a", None, json!({}));
    let fold = fold_view(&store, "main", &FoldOptions::default()).unwrap();
    let read = |tree: &str| {
        let cp = r.checkpoint(&[&op], tree);
        checkpoint_file(&store, "main", &cp, "f", &FileLimits::default())
    };
    assert_eq!(text(read(&fold.reduction.tree_hash)).unwrap(), "f");
    assert_eq!(code(read("h")), "tree");
}

/// Everything that is said of `f` and the other files: merged, decided, tested, promoted, deleted
/// and contended. `say` is called after each step.
fn history_of_all_kinds(r: &Repo, keys: [&Keypair; 3], mut say: impl FnMut()) {
    let [ai, ci, reviewer] = keys;
    let first = r.write_blob("f", &r.blob(LINES), &[], ai);
    say();
    let one = edit(r, &LINES.replace('1', "one"), &[&first], ai);
    let five = edit(r, &LINES.replace('5', "five"), &[&first], ai);
    say();
    let g = r.write("g", "ai:a", Some(ai), json!({}));
    let rejected = r.write("rejected", "ai:a", Some(ai), json!({}));
    reject(r, &rejected, reviewer);
    say();
    let risky = r.risky("risky", "ai:a", Some(ai));
    say();
    r.passes(&risky, "ci:x", Some(ci));
    let promoted = r.write("promoted", "human:x", None, json!({}));
    r.promote(&promoted, "human:r", reviewer);
    say();
    // More edits than count at once, but built on each other.
    let mut last = vec![one, five];
    for n in 0..12 {
        let deps: Vec<&str> = last.iter().map(String::as_str).collect();
        last = vec![r.write_blob("f", &r.blob(&format!("{n}\n")), &deps, ai)];
    }
    say();
    let delete = json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
        "actor": { "kind": "ai_agent", "id": "ai:a" },
        "target": { "entityKind": "file", "entityId": "g" },
        "body": { "kind": "delete_file", "path": "g" }, "causalDeps": [g],
        "declaredPurpose": "p", "lamport": 3, "createdAt": "t" });
    r.put(delete, Some(ai));
    say();
    // Two at once, of different people.
    r.write_blob("x", &r.blob("1"), &[], ai);
    r.write("x", "ci:x", Some(ci), json!({}));
    say();
}

const PATHS: [&str; 7] = ["f", "g", "rejected", "risky", "promoted", "x", "none"];

#[test]
fn a_finalized_checkpoint_is_read_without_the_members_too() {
    let (r, ai) = team();
    let ci = r.member("ci:x", "proposer");
    let reviewer = r.member("human:r", "reviewer");
    let maintainer = r.member("human:m", "maintainer");
    r.protection(json!({}));
    let mut found = 0;
    history_of_all_kinds(&r, [&ai, &ci, &reviewer], || {
        let cp = now(&r);
        let parent = r.store.get_ref("head:main").unwrap();
        let message = finalize_message("main", &cp, parent.as_deref());
        let signature = sign_message(&maintainer.private_key, &message).unwrap();
        let request = Finalize {
            view: "main",
            checkpoint: &cp,
            parent: parent.as_deref(),
            by: "human:m",
            signature: Some(&signature),
        };
        let is_head = parent.as_ref() == Some(&cp);
        assert!(is_head || finalize(&r.store, &request).unwrap() == Verdict::Finalized);
        for heads in [true, false] {
            let copy = without_members(&r, heads);
            for path in PATHS {
                let content = text(read(&r, &cp, path));
                found += usize::from(content.is_some());
                assert_eq!(text(copy.read(&cp, path)), content, "{path} {heads}");
            }
        }
    });
    assert_eq!(found, 40);
}

#[test]
fn a_repository_that_never_had_members_is_read_too() {
    let r = Repo::new();
    let store = r.unrooted();
    let key = common::keypair();
    let mut all = Vec::new();
    let mut found = 0;
    history_of_all_kinds(&r, [&key; 3], || {
        let fold = fold_view(&store, "main", &FoldOptions::default()).unwrap();
        let heads: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
        let cp = r.checkpoint(&heads, &fold.reduction.tree_hash);
        let before = store.get_ref("head:main").unwrap();
        for finalized in [false, true] {
            if finalized && before.as_ref() != Some(&cp) {
                let request = Finalize {
                    view: "main",
                    checkpoint: &cp,
                    parent: before.as_deref(),
                    by: "human:m",
                    signature: None,
                };
                assert_eq!(finalize(&store, &request).unwrap(), Verdict::Finalized);
            }
            for path in PATHS {
                let limits = FileLimits::default();
                let answer = text(checkpoint_file(&store, "main", &cp, path, &limits));
                let has = fold.reduction.tree.contains_key(path);
                assert_eq!(answer.is_some(), has, "{path} {finalized}");
                found += usize::from(has);
            }
        }
        all.push(cp);
    });
    assert_eq!((all.len(), found), (8, 40));
}

#[test]
fn it_has_to_be_a_checkpoint_of_the_view() {
    let (r, ai) = team();
    let op = r.write("f", "ai:a", Some(&ai), json!({}));
    let cp = now(&r);
    assert!(matches!(
        read(&r, &op, "f"),
        Err(RepoError::Malformed { .. })
    ));
    let none = format!("checkpoint_{}", "0".repeat(32));
    assert!(matches!(read(&r, &none, "f"), Err(RepoError::Store(_))));

    let of = |view: &str| checkpoint_file(&r.store, view, &cp, "f", &FileLimits::default());
    assert!(matches!(of("other"), Err(RepoError::NoSuchView(_))));
    // A view that leaves the operation out.
    let view: Json = json!({ "type": "view", "name": "other", "baseViewOid": null,
        "createdAt": "t", "query": { "includeStatuses": ["accepted"], "excludeOps": [op] } });
    r.store.set_ref("view:other", &r.put(view, None)).unwrap();
    assert_eq!(code(of("other")), "tree");

    let obj = json!({ "type": "checkpoint", "viewOid": "v", "headOps": [op], "treeHash": r.tree_hash(),
        "policyOid": "p", "materializerVersion": "m", "evidence": {}, "status": "draft",
        "summary": "s", "createdAt": "t", "workspace": "w" });
    let of_workspace = r.put(obj, None);
    assert!(matches!(read(&r, &of_workspace, "f"), Ok(Err(Refusal::Workspace(w))) if w == "w"));
}
