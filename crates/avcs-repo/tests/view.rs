//! Whose word counts when a view is reduced.

mod common;

use avcs_core::base64;
use avcs_core::identity::Keypair;
use avcs_objects::OperationStatus::{self, Accepted, Quarantined, Rejected};
use avcs_repo::{Fold, FoldOptions, RepoError, fold_view, get_view};
use avcs_store::redaction::redacted_stub;
use avcs_store::{ObjectStore, StoreError};
use common::{Repo, keypair};
use serde_json::{Value as Json, json};

impl Repo {
    fn try_fold(&self) -> Result<Fold, RepoError> {
        fold_view(&self.store, "main", &FoldOptions::default())
    }

    fn fold(&self) -> Fold {
        fold_view(&self.store, "main", &FoldOptions::default()).unwrap()
    }

    fn status(&self, op: &str) -> OperationStatus {
        self.fold().reduction.statuses[op].clone()
    }
}

#[test]
fn only_evidence_that_its_producer_signed_counts() {
    let r = Repo::new();
    let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
    let reader = r.member("ci:reader", "reader");
    let op = r.risky("a", "ai:a", Some(&ai));
    r.passes(&op, "ci:x", None);
    r.passes(&op, "ci:other", Some(&ci));
    r.passes(&op, "ci:reader", Some(&reader));
    let fold = r.fold();
    assert_eq!(fold.reduction.statuses[&op], Rejected);
    assert_eq!(fold.untrusted, 3);

    r.put(
        json!({ "type": "evidence", "forOps": [op], "kind": "unit_test", "result": "pass",
            "producedBy": { "kind": "ci_bot", "id": "ci:x" }, "createdAt": "later" }),
        Some(&ci),
    );
    assert_eq!(r.status(&op), Accepted);
    r.revoke("ci:x", "proposer", &ci);
    assert_eq!(r.status(&op), Rejected);
}

#[test]
fn passing_ones_own_change_earns_nothing() {
    let r = Repo::new();
    let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
    let op = r.risky("a", "ai:a", Some(&ai));
    r.passes(&op, "ai:a", Some(&ai));
    assert_eq!(r.status(&op), Rejected);

    // Nor does it raise one's standing: of two changes of one file, the policy prefers neither.
    let (b1, b2) = (
        r.write("b", "ai:a", Some(&ai), json!({})),
        r.write("b", "ci:x", Some(&ci), json!({ "reads": [] })),
    );
    r.passes(&b1, "ai:a", Some(&ai));
    let score = |r: &Repo, op: &str| {
        let conflicts = r.fold().reduction.conflicts;
        let options = conflicts.into_iter().flat_map(|c| c.options);
        options
            .into_iter()
            .find(|o| o.op_oid == op)
            .unwrap()
            .evidence
    };
    let earned = |notes: Vec<String>| notes.iter().any(|n| n.starts_with("reliability"));
    r.put(
        json!({ "type": "policy", "version": "1", "actorTrust": [], "createdAt": "t", "rules": [
            { "name": "ask", "when": {}, "effect": { "type": "require_human" } }] }),
        None,
    );
    let policy = r.store.list_oids(Some("policy")).unwrap();
    r.store.set_ref("policy", &policy[0]).unwrap();
    assert!(!earned(score(&r, &b1)));
    r.passes(&b2, "ci:other", Some(&r.member("ci:other", "proposer")));
    assert!(earned(score(&r, &b2)));
}

/// Make a policy with these rules the one in force.
fn rules(r: &Repo, rules: Json) {
    let policy = json!({ "type": "policy", "version": "1", "actorTrust": [], "createdAt": "t",
        "rules": rules });
    let policy = r.put(policy, None);
    r.store.set_ref("policy", &policy).unwrap();
}

#[test]
fn passing_what_one_promoted_earns_nothing() {
    let r = Repo::new();
    let ci = r.member("ci:x", "proposer");
    let (one, two) = (
        r.member("human:r", "reviewer"),
        r.member("human:s", "reviewer"),
    );
    r.put(r.membership("human:t", "reviewer", &one), Some(&r.root));
    let op = r.risky("a", "human:out", None);
    r.promote(&op, "human:r", &one);
    r.promote(&op, "human:s", &two);
    for (by, key) in [("human:r", &one), ("human:t", &one), ("human:s", &two)] {
        r.passes(&op, by, Some(key));
        assert_eq!(r.status(&op), Rejected, "{by}");
        assert!(r.fold().reduction.tree.is_empty());
    }
    r.passes(&op, "ci:x", Some(&ci));
    assert_eq!(r.status(&op), Accepted);
    // For an operation that a member signed it does not matter who promoted it.
    let signed = r.risky("b", "ci:x", Some(&ci));
    r.promote(&signed, "human:r", &one);
    r.passes(&signed, "human:r", Some(&one));
    assert_eq!(r.status(&signed), Accepted);
    // Once the member is gone, it does.
    r.revoke("ci:x", "proposer", &ci);
    assert_eq!(r.status(&signed), Rejected);
}

#[test]
fn passing_what_one_promoted_counts_in_the_head_of_the_view() {
    let r = Repo::new();
    let reviewer = r.member("human:r", "reviewer");
    // Another name for the reviewer.
    r.put(
        r.membership("human:t", "reviewer", &reviewer),
        Some(&r.root),
    );
    let op = r.risky("a", "human:t", None);
    let other = r.risky("b", "human:out", None);
    for op in [&op, &other] {
        r.promote(op, "human:r", &reviewer);
        r.passes(op, "human:r", Some(&reviewer));
    }
    let head = r.checkpoint(&[&op, &other], "h");
    // Not in the head of another view, nor in what a line was forked from.
    r.store.set_ref("head:other", &head).unwrap();
    assert_eq!(r.status(&other), Rejected);
    let line = json!({ "type": "line", "name": "side", "baseLine": "main", "forkCheckpointOid": head,
        "createdAt": "t" });
    let view = json!({ "type": "view", "name": "side", "baseViewOid": null, "createdAt": "t",
        "query": { "includeStatuses": ["accepted"], "line": "side" } });
    r.store.set_ref("line:side", &r.put(line, None)).unwrap();
    r.store.set_ref("view:side", &r.put(view, None)).unwrap();
    r.store.set_ref("head:main", &head).unwrap();
    let side = fold_view(&r.store, "side", &FoldOptions::default()).unwrap();
    assert_eq!(side.reduction.statuses[&other], Rejected);
    // In that of this view, except for the author.
    assert_eq!(r.status(&other), Accepted);
    assert_eq!(r.status(&op), Rejected);

    // Only a pass does.
    let partial = json!([{ "name": "partial", "when": {}, "effect":
        { "type": "require_evidence", "evidence": "unit_test", "result": "partial" } }]);
    rules(&r, partial);
    r.put(
        json!({ "type": "evidence", "forOps": [other], "kind": "unit_test", "result": "partial",
            "producedBy": { "kind": "human", "id": "human:r" }, "createdAt": "t" }),
        Some(&reviewer),
    );
    assert_eq!(r.status(&other), Rejected);
}

#[test]
fn passing_what_one_promoted_does_not_help_its_author() {
    let r = Repo::new();
    let reviewer = r.member("human:r", "reviewer");
    let ci = r.member("ci:x", "proposer");
    let write = |path: &str| {
        let op = r.write(path, "human:out", None, json!({}));
        r.promote(&op, "human:r", &reviewer);
        op
    };
    let old = write("a");
    r.protect(&[&old]);
    let new = [
        contend(&r, "human:out", None),
        contend(&r, "ci:x", Some(&ci)),
    ];
    r.promote(&new[0], "human:r", &reviewer);
    let scores = || -> Vec<f64> {
        let conflicts = r.fold().reduction.conflicts;
        conflicts[0].options.iter().map(|o| o.score).collect()
    };
    let before = scores();
    r.passes(&old, "human:r", Some(&reviewer));
    assert_eq!(scores(), before);
    // Somebody else's word does.
    r.passes(&old, "ci:x", Some(&ci));
    assert!(r.fold().reduction.conflicts.is_empty());
    assert_eq!(r.status(&new[0]), Accepted);
}

/// Write the file `f` with a content of one's own.
fn contend(r: &Repo, by: &str, key: Option<&Keypair>) -> String {
    let (blob, intent) = (r.blob(by), r.intent());
    r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
            "actor": { "kind": "ai_agent", "id": by },
            "target": { "entityKind": "file", "entityId": "f" },
            "body": { "kind": "put_file", "path": "f", "blobOid": blob },
            "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
        key,
    )
}

#[test]
fn a_failure_counts_also_if_whoever_promoted_it_says_so() {
    let r = Repo::new();
    let reviewer = r.member("human:r", "reviewer");
    let known = |result: &str| {
        json!([{ "name": "known", "when": {}, "effect":
            { "type": "require_evidence", "evidence": "unit_test", "result": result } }])
    };
    let op = r.write("a", "human:out", None, json!({}));
    r.promote(&op, "human:r", &reviewer);
    for (result, status) in [("fail", Accepted), ("partial", Rejected)] {
        rules(&r, known(result));
        r.put(
            json!({ "type": "evidence", "forOps": [op], "kind": "unit_test", "result": result,
                "producedBy": { "kind": "human", "id": "human:r" }, "createdAt": "t" }),
            Some(&reviewer),
        );
        assert_eq!(r.status(&op), status, "{result}");
    }
}

#[test]
fn passing_what_one_promoted_decides_no_conflict() {
    let r = Repo::new();
    rules(&r, json!([]));
    let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
    let reviewer = r.member("human:r", "reviewer");
    let winner = |tree: Fold| tree.reduction.tree["f"].clone();
    let write = |blob: &str, by: &str, key: Option<&Keypair>| {
        let (blob, intent) = (r.blob(blob), r.intent());
        r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "put_file", "path": "f", "blobOid": blob },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            key,
        )
    };
    let outside = write("outside", "human:out", None);
    let member = write("member", "ai:a", Some(&ai));
    r.promote(&outside, "human:r", &reviewer);
    let before = r.fold();
    r.passes(&outside, "human:r", Some(&reviewer));
    let after = r.fold();
    assert_eq!(after.reduction.statuses, before.reduction.statuses);
    assert_eq!(after.reduction.tree, before.reduction.tree);
    // The word of somebody else does decide it, for either.
    r.passes(&outside, "ci:x", Some(&ci));
    assert_eq!(r.status(&outside), Accepted);
    let first = winner(r.fold());
    r.store
        .list_oids(Some("evidence"))
        .unwrap()
        .iter()
        .for_each(|e| r.store.delete_object(e).unwrap());
    r.passes(&member, "human:r", Some(&reviewer));
    assert_eq!(r.status(&member), Accepted);
    assert_ne!(winner(r.fold()), first);
}

#[test]
fn decisions_and_promotions_take_a_reviewer() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let reviewer = r.member("human:r", "reviewer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let outside = r.write("b", "human:out", Some(&keypair()), json!({}));
    let decide = |by: &str, key: &Keypair| {
        r.put(
            json!({ "type": "decision", "conflictId": "c", "chosenOps": [], "rejectedOps": [op],
                "reason": "r", "decidedBy": { "kind": "human", "id": by }, "createdAt": "t" }),
            Some(key),
        );
        r.put(
            json!({ "type": "promotion", "ops": [outside], "by": by, "createdAt": "t" }),
            Some(key),
        );
    };
    decide("ai:a", &ai);
    assert_eq!((r.status(&op), r.status(&outside)), (Accepted, Quarantined));
    decide("human:r", &reviewer);
    assert_eq!((r.status(&op), r.status(&outside)), (Rejected, Accepted));
}

#[test]
fn operations_that_no_member_signed_are_held_back() {
    let r = Repo::new();
    let (ai, reader) = (r.member("ai:a", "proposer"), r.member("ai:r", "reader"));
    let own = r.write("own", "ai:a", Some(&ai), json!({}));
    let held = [
        r.write("unsigned", "ai:a", None, json!({})),
        r.write("wrong key", "ai:a", Some(&keypair()), json!({})),
        r.write("no member", "ai:b", Some(&ai), json!({})),
        r.write("reader", "ai:r", Some(&reader), json!({})),
        // It does not have to be of the right form to be told apart.
        r.put(
            json!({ "type": "operation", "actor": { "id": "ai:a" } }),
            None,
        ),
    ];
    let fold = r.fold();
    assert_eq!(fold.reduction.tree.keys().collect::<Vec<_>>(), ["own"]);
    assert_eq!(fold.reduction.statuses[&own], Accepted);
    for op in &held {
        assert_eq!(fold.reduction.statuses[op], Quarantined);
    }
}

#[test]
fn a_signature_vouches_only_for_what_was_signed() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    assert_eq!(r.status(&op), Accepted);
    r.alter(&op, "lamport", json!(2));
    assert_eq!(r.status(&op), Quarantined);
}

#[test]
fn a_protected_head_outlives_the_keys_it_was_signed_with() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let old = r.write("old", "ai:a", Some(&ai), json!({}));
    let new = r.write("new", "ai:a", Some(&ai), json!({}));
    r.protect(&[&old]);
    r.revoke("ai:a", "proposer", &ai);
    assert_eq!((r.status(&old), r.status(&new)), (Accepted, Quarantined));
}

#[test]
fn an_unsigned_revocation_is_reported() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let mut revocation = r.membership("ai:a", "proposer", &ai);
    revocation["revokedAt"] = json!("t");
    let revocation = r.put(revocation, None);
    let fold = r.fold();
    assert_eq!(fold.unverified_memberships, [revocation]);
    assert_eq!(fold.reduction.statuses[&op], Accepted);
}

#[test]
fn members_without_a_root_key_are_an_error_and_no_members_are_not() {
    let r = Repo::new();
    let op = r.write("a", "ai:a", None, json!({}));
    let fold = |store: &ObjectStore| fold_view(store, "main", &FoldOptions::default());
    // Nobody to tell apart, unless a root key says that there should be.
    let open = fold(&r.unrooted()).unwrap();
    assert_eq!(open.reduction.statuses[&op], Accepted);
    assert!(!open.governed);
    assert_eq!(r.status(&op), Quarantined);
    assert!(r.fold().governed);

    r.member("ai:a", "proposer");
    assert!(matches!(fold(&r.unrooted()), Err(RepoError::NoRoot)));
}

#[test]
fn a_policy_that_asks_for_signatures_is_kept_without_members() {
    let r = Repo::new();
    let op = r.risky("a", "ai:a", None);
    r.passes(&op, "ci:x", None);
    let fold = || fold_view(&r.unrooted(), "main", &FoldOptions::default()).unwrap();
    assert_eq!(fold().reduction.statuses[&op], Accepted);
    let mut policy: Json = serde_json::to_value(avcs_reducer::policy::default_policy("t")).unwrap();
    policy["type"] = json!("policy");
    policy["requireSignedEvidence"] = json!(true);
    r.store.set_ref("policy", &r.put(policy, None)).unwrap();
    assert_eq!(fold().reduction.statuses[&op], Rejected);
}

#[test]
fn main_is_a_view_before_it_is_stored_and_reading_writes_nothing() {
    let r = Repo::new();
    assert_eq!(get_view(&r.store, "main").unwrap().name, "main");
    assert!(matches!(
        get_view(&r.store, "other"),
        Err(RepoError::NoSuchView(_))
    ));
    r.fold();
    assert!(r.store.list_refs().unwrap().is_empty());
    assert!(r.store.list_oids(None).unwrap().is_empty());
}

#[test]
fn what_counts_by_its_oid_has_to_have_the_content_of_it() {
    let changed = |r: &Repo, oid: &str| match r.try_fold() {
        Err(RepoError::Mismatch(found)) => assert_eq!(found, oid),
        other => panic!("{other:?}"),
    };
    // Promoted.
    let r = Repo::new();
    let reviewer = r.member("human:r", "reviewer");
    let op = r.write("a", "human:out", None, json!({}));
    r.promote(&op, "human:r", &reviewer);
    assert_eq!(r.status(&op), Accepted);
    r.alter(&op, "lamport", json!(2));
    changed(&r, &op);

    // Part of a protected head, also if it is not in the view that is looked at.
    for line in ["main", "side"] {
        let r = Repo::new();
        let op = r.write("a", "human:out", None, json!({}));
        r.protect(&[&op]);
        assert_eq!(r.status(&op), Accepted);
        r.alter(&op, "line", json!(line));
        let other = r.write("b", "human:out", None, json!({}));
        r.alter(&op, "causalDeps", json!([other]));
        changed(&r, &op);
    }

    // The head itself.
    let r = Repo::new();
    let op = r.write("a", "human:out", None, json!({}));
    let head = r.protect(&[]);
    assert_eq!(r.status(&op), Quarantined);
    r.alter(&head, "headOps", json!([op]));
    changed(&r, &head);
}

#[test]
fn only_operations_are_followed_from_a_protected_head() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let outside = r.write("outside", "human:out", None, json!({}));
    let blob = r.blob("a");
    let base = r.write("base", "ai:a", Some(&ai), json!({}));
    let op = r.write_blob("a", &blob, &[&blob, &base], &ai);
    r.protect(&[&op, &blob]);
    let stub = redacted_stub("r", &format!("redaction_{}", "0".repeat(32)));
    let mut stub: Json = serde_json::to_value(stub).unwrap();
    stub["type"] = json!("blob");
    // What is not an operation vouches for nothing.
    stub["causalDeps"] = json!([outside]);
    r.store.overwrite_at(&blob, &stub.into()).unwrap();
    for revoked in [false, true] {
        if revoked {
            r.revoke("ai:a", "proposer", &ai);
        }
        let fold = r.fold();
        assert_eq!(fold.reduction.statuses[&op], Accepted);
        assert_eq!(fold.reduction.statuses[&base], Accepted);
        assert_eq!(fold.reduction.statuses[&outside], Quarantined);
    }
    r.alter(&base, "lamport", json!(2));
    assert!(matches!(r.try_fold(), Err(RepoError::Mismatch(oid)) if oid == base));
}

#[test]
fn a_malformed_content_holds_back_only_what_names_it() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let in_parts = |parts: Json| {
        json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
            "chunks": parts })
    };
    let good = r.put(in_parts(json!([r.blob("x"), r.blob("y")])), None);
    let good = r.write_blob("good", &good, &[], &ai);
    let nested = r.put(in_parts(json!([r.blob("x")])), None);
    let untyped = r.put(json!({ "type": "blob", "data": 1 }), None);
    let mut held = Vec::new();
    for (i, blob) in [
        r.put(in_parts(json!([nested])), None),
        r.put(in_parts(json!([untyped])), None),
        r.put(in_parts(json!(["x"])), None),
        r.put(in_parts(json!("x")), None),
        untyped.clone(),
        // Of another type, or of none.
        good.clone(),
        format!("operation_{}", "0".repeat(32)),
        "x".to_owned(),
    ]
    .iter()
    .enumerate()
    {
        // More than one operation may name it.
        held.push(r.write_blob(&format!("{i}"), blob, &[], &ai));
        held.push(r.write_blob(&format!("{i} again"), blob, &[], &ai));
    }
    let fold = r.fold();
    assert_eq!(fold.reduction.tree.keys().collect::<Vec<_>>(), ["good"]);
    assert_eq!(fold.reduction.statuses[&good], Accepted);
    for op in &held {
        assert_eq!(fold.reduction.statuses[op], Quarantined);
    }
    let mut listed = fold.malformed.first;
    listed.sort();
    held.sort();
    assert_eq!(listed, held);
}

#[test]
fn a_content_is_malformed_only_if_it_was_stored_like_that() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let blob = r.blob("a");
    r.write_blob("a", &blob, &[], &ai);
    r.fold();
    r.alter(&blob, "data", json!(1));
    let Err(RepoError::Content { source, .. }) = r.try_fold() else {
        panic!("not an error of the content")
    };
    assert!(matches!(*source, RepoError::Mismatch(oid) if oid == blob));
}

/// Values that are not a signature.
fn no_signatures() -> [Json; 4] {
    [
        json!(1),
        json!(null),
        json!({}),
        json!({ "keyId": 1, "alg": "ed25519", "sig": "AAAA" }),
    ]
}

#[test]
fn the_form_of_a_content_does_not_depend_on_its_signature() {
    for sig in no_signatures() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let reviewer = r.member("human:r", "reviewer");
        let twice = |mut blob: Json| {
            let plain = blob.clone();
            blob["sig"] = sig.clone();
            let oid = r.put(blob, None);
            assert_eq!(r.put(plain, None), oid);
            assert_eq!(
                r.store.get(&oid).unwrap().get("sig"),
                Some(&sig.clone().into())
            );
            oid
        };
        let data = |text: &str| {
            let data = base64::encode(text.as_bytes());
            json!({ "type": "blob", "data": data, "encoding": "base64" })
        };
        let in_parts = |parts: [&str; 2]| {
            json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
                "chunks": parts })
        };
        let part = twice(data("part"));
        let blobs = [
            twice(data("whole")),
            r.put(in_parts([&r.blob("x"), &part]), None),
            twice(in_parts([&r.blob("y"), &r.blob("z")])),
        ];
        let mut paths = Vec::new();
        let (stranger, gone) = (keypair(), r.member("ai:gone", "proposer"));
        let mut head = Vec::new();
        for (i, blob) in blobs.iter().enumerate() {
            r.write_blob(&format!("{i} signed"), blob, &[], &ai);
            let op = r.write_blob(&format!("{i} promoted"), blob, &[], &stranger);
            r.promote(&op, "human:r", &reviewer);
            head.push(r.write_blob(&format!("{i} head"), blob, &[], &gone));
            paths.extend(["head", "promoted", "signed"].map(|how| format!("{i} {how}")));
        }
        r.protect(&head.iter().map(String::as_str).collect::<Vec<_>>());
        let fold = r.fold();
        assert!(fold.malformed.is_empty(), "{sig}");
        assert_eq!(fold.reduction.tree.into_keys().collect::<Vec<_>>(), paths);
    }
}

#[test]
fn the_form_of_a_record_does_not_depend_on_its_signature() {
    for sig in no_signatures() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let reviewer = r.member("human:r", "reviewer");
        // One without rules, as the default asks for evidence before the public API breaks.
        let policy = r.put(
            json!({ "type": "policy", "version": "1", "actorTrust": [], "rules": [],
                "createdAt": "t" }),
            None,
        );
        r.store.set_ref("policy", &policy).unwrap();
        let intent = r.put(
            json!({ "type": "intent", "title": "t", "owner": "h", "kind": "feature",
                "priority": "p", "constraints": [], "successCriteria": [], "allowedScopes": [],
                "createdAt": "t", "sig": sig }),
            None,
        );
        let write = |path: &str, sig: Option<&Json>, signer| {
            let mut op = json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": r.blob(path) },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": { "breaksPublicApi": true } });
            if let Some(sig) = sig {
                op["sig"] = sig.clone();
            }
            r.put(op, signer)
        };
        write("signed", None, Some(&ai));
        let promoted = write("promoted", Some(&sig), None);
        let head = write("head", Some(&sig), None);
        // Without anybody else to vouch for it, that is no signature.
        let held = write("held", Some(&sig), None);
        r.promote(&promoted, "human:r", &reviewer);
        r.protect(&[&head]);
        let fold = r.fold();
        assert!(fold.malformed.is_empty(), "{sig}");
        let tree: Vec<_> = fold.reduction.tree.keys().collect();
        assert_eq!(tree, ["head", "promoted", "signed"]);
        assert_eq!(fold.reduction.statuses[&held], Quarantined);
    }
}

#[test]
fn what_a_member_signed_counts_whatever_else_the_signature_says() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let sig = r.store.get(&op).unwrap().get("sig").cloned().unwrap();
    let sig = sig.str_field("sig").unwrap();
    r.alter(&op, "sig", json!({ "keyId": 1, "sig": sig }));
    let fold = r.fold();
    assert!(fold.malformed.is_empty());
    assert_eq!(fold.reduction.statuses[&op], Accepted);
}

#[test]
fn a_rule_is_read_whatever_its_signature_is() {
    let r = Repo::new();
    let op = r.write("a", "human:out", None, json!({}));
    let head = r.protect(&[&op]);
    r.alter(&head, "sig", json!(1));
    r.alter(&head, "oid", json!(1));
    assert_eq!(r.status(&op), Accepted);
}

#[test]
fn a_malformed_record_is_reported_and_leaves_the_rest_as_it_is() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let reviewer = r.member("human:r", "reviewer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let outside = r.write("b", "human:out", None, json!({}));
    r.promote(&outside, "human:r", &reviewer);
    let tree = r.fold().reduction.tree;
    assert_eq!(tree.len(), 2);

    let actor = |id: &str| json!({ "kind": "human", "id": id });
    let mut bad = vec![
        r.put(
            json!({ "type": "operation", "actor": actor("ai:a") }),
            Some(&ai),
        ),
        r.put(
            json!({ "type": "evidence", "producedBy": actor("ai:a"), "forOps": op }),
            Some(&ai),
        ),
        r.put(
            json!({ "type": "decision", "decidedBy": actor("human:r"), "rejectedOps": [op] }),
            Some(&reviewer),
        ),
        r.put(
            json!({ "type": "promotion", "by": "human:r", "ops": op }),
            Some(&reviewer),
        ),
    ];
    // Of somebody whose word does not count anyway, it does not matter.
    r.put(
        json!({ "type": "evidence", "producedBy": actor("ai:a") }),
        None,
    );
    let fold = r.fold();
    assert_eq!(fold.reduction.tree, tree);
    assert_eq!(fold.reduction.statuses[&bad[0]], Quarantined);
    assert_eq!((fold.malformed.count, fold.untrusted), (4, 1));
    let mut listed = fold.malformed.first;
    listed.sort();
    bad.sort();
    assert_eq!(listed, bad);
}

#[test]
fn a_malformed_intent_holds_back_only_what_it_could_forbid() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let intent = r.put(json!({ "type": "intent", "title": 1 }), None);
    let write = |path: &str, effects: Json| {
        let blob = r.blob(path);
        r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": effects }),
            Some(&ai),
        )
    };
    let plain = write("a", json!({}));
    let breaking = write("b", json!({ "breaksPublicApi": true }));
    let fold = r.fold();
    assert_eq!(fold.reduction.statuses[&plain], Accepted);
    assert_eq!(fold.reduction.statuses[&breaking], Quarantined);
    assert_eq!(fold.malformed.first, [intent]);
}

#[test]
fn a_malformed_rule_is_an_error() {
    for (name, kind) in [
        ("policy", "policy"),
        ("view:main", "view"),
        ("line:main", "line"),
        ("head:main", "checkpoint"),
    ] {
        let r = Repo::new();
        r.write("a", "ai:a", None, json!({}));
        r.try_fold().unwrap();
        let bad = r.put(json!({ "type": kind, "broken": true }), None);
        r.store.set_ref(name, &bad).unwrap();
        let err = r.try_fold().unwrap_err();
        assert!(
            matches!(err, RepoError::Malformed { oid, .. } if oid == bad),
            "{name}"
        );
    }
}

#[test]
fn a_membership_that_says_too_little_is_reported() {
    let r = Repo::new();
    let mut m = r.membership("ai:a", "proposer", &keypair());
    m.as_object_mut().unwrap().remove("role");
    let m = r.put(m, Some(&r.root));
    assert_eq!(r.fold().unverified_memberships, [m]);
}

#[test]
fn a_missing_content_is_an_error_that_names_the_operation() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let blob = r.blob("a");
    r.store.delete_object(&blob).unwrap();
    let err = r.try_fold().unwrap_err();
    assert!(err.to_string().contains(&blob));
    let RepoError::Content { operation, source } = err else {
        panic!("{err:?}")
    };
    assert_eq!(operation, op);
    let missing = matches!(*source, RepoError::Store(StoreError::NotFound(oid)) if oid == blob);
    assert!(missing);
}

#[test]
fn members_who_share_a_key_are_one_person() {
    let r = Repo::new();
    let (ai, extra) = (r.member("ai:a", "proposer"), keypair());
    // `ci:x` has the key of `ai:a`, and `ci:y` shares another one with `ci:x`.
    for (actor, key) in [("ci:x", &ai), ("ci:x", &extra), ("ci:y", &extra)] {
        r.put(r.membership(actor, "proposer", key), Some(&r.root));
    }
    let op = r.risky("a", "ai:a", Some(&ai));
    r.passes(&op, "ci:x", Some(&extra));
    r.passes(&op, "ci:y", Some(&extra));
    assert_eq!(r.status(&op), Rejected);
    r.passes(&op, "ci:z", Some(&r.member("ci:z", "proposer")));
    assert_eq!(r.status(&op), Accepted);
}

#[test]
fn a_decision_weighs_as_much_as_the_key_that_signed_it() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let op = r.write("a", "ai:a", Some(&ai), json!({}));
    let maintainer = r.member("human:m", "maintainer");
    // The key of a reviewer, who is an admin with another one.
    let (low, high) = (
        r.member("human:r", "reviewer"),
        r.member("human:r", "admin"),
    );
    let decide = |by: &str, key, verdict: &str, at: &str| {
        let mut d = json!({ "type": "decision", "conflictId": "c", "chosenOps": [],
            "rejectedOps": [], "reason": "r", "decidedBy": { "kind": "human", "id": by },
            "createdAt": at });
        d[verdict] = json!([op]);
        r.put(d, Some(key));
    };
    decide("human:m", &maintainer, "chosenOps", "1");
    decide("human:r", &low, "rejectedOps", "2");
    assert_eq!(r.status(&op), Accepted);
    decide("human:r", &high, "rejectedOps", "3");
    assert_eq!(r.status(&op), Rejected);
}
