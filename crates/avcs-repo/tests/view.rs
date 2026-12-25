//! Whose word counts when a view is reduced.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use avcs_core::identity::{self, Keypair, PublicKey};
use avcs_core::{Value, base64, compute_oid};
use avcs_objects::OperationStatus::{self, Accepted, Quarantined, Rejected};
use avcs_repo::{Fold, FoldOptions, Missing, RepoError, fold_view, get_view};
use avcs_store::redaction::redacted_stub;
use avcs_store::{ObjectStore, StoreError};
use serde_json::{Value as Json, json};

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-repo-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A repository with a root key.
struct Repo {
    store: ObjectStore,
    root: Keypair,
    dir: Dir,
}

fn keypair() -> Keypair {
    identity::generate_keypair().unwrap()
}

impl Repo {
    fn new() -> Self {
        let (dir, root) = (Dir::new(), keypair());
        let store = ObjectStore::new(&dir.0);
        store.init().unwrap();
        let store = store.with_roots([PublicKey::from_pem(&root.public_key).unwrap()]);
        Self { store, root, dir }
    }

    /// The same repository, opened without a root key.
    fn unrooted(&self) -> ObjectStore {
        ObjectStore::new(&self.dir.0)
    }

    fn put(&self, obj: Json, signer: Option<&Keypair>) -> String {
        let mut obj: Value = obj.into();
        if let (Some(key), Value::Obj(m)) = (signer, &mut obj) {
            let kind = m["type"].as_str().unwrap().to_owned();
            let oid = compute_oid(&kind, m).unwrap();
            let sig = identity::sign_message(&key.private_key, &oid).unwrap();
            let sig = json!({ "keyId": "k", "alg": "ed25519", "sig": sig });
            m.insert("sig".into(), sig.into());
        }
        self.store.put(&obj).unwrap()
    }

    fn membership(&self, actor: &str, role: &str, key: &Keypair) -> Json {
        json!({ "type": "membership", "actorId": actor, "publicKey": key.public_key,
            "role": role, "issuedBy": "root", "createdAt": "t" })
    }

    fn member(&self, actor: &str, role: &str) -> Keypair {
        let key = keypair();
        self.put(self.membership(actor, role, &key), Some(&self.root));
        key
    }

    fn revoke(&self, actor: &str, role: &str, key: &Keypair) {
        let mut m = self.membership(actor, role, key);
        m["revokedAt"] = json!("t");
        self.put(m, Some(&self.root));
    }

    fn blob(&self, content: &str) -> String {
        let data = base64::encode(content.as_bytes());
        self.put(
            json!({ "type": "blob", "data": data, "encoding": "base64" }),
            None,
        )
    }

    /// Write `path`, changing behavior, which takes a passing test.
    fn risky(&self, path: &str, actor: &str, signer: Option<&Keypair>) -> String {
        self.write(path, actor, signer, json!({ "changesBehavior": true }))
    }

    fn write(&self, path: &str, actor: &str, signer: Option<&Keypair>, effects: Json) -> String {
        let blob = self.blob(path);
        self.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": actor },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": effects }),
            signer,
        )
    }

    fn passes(&self, op: &str, by: &str, signer: Option<&Keypair>) -> String {
        self.put(
            json!({ "type": "evidence", "forOps": [op], "kind": "unit_test", "result": "pass",
                "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": by }),
            signer,
        )
    }

    /// Write `path` with the content `blob`, built on `deps`.
    fn write_blob(&self, path: &str, blob: &str, deps: &[&str], signer: &Keypair) -> String {
        self.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(signer),
        )
    }

    /// Make `ops` the protected head of `main`.
    fn protect(&self, ops: &[&str]) -> String {
        let head = self.put(
            json!({ "type": "checkpoint", "viewOid": "v", "headOps": ops, "treeHash": "h",
                "policyOid": "p", "materializerVersion": "m", "evidence": {}, "status": "verified",
                "summary": "", "createdAt": "t" }),
            None,
        );
        self.store.set_ref("head:main", &head).unwrap();
        head
    }

    fn promote(&self, op: &str, by: &str, signer: &Keypair) {
        self.put(
            json!({ "type": "promotion", "ops": [op], "by": by, "createdAt": "t" }),
            Some(signer),
        );
    }

    /// Set a field of the stored object `oid`, which keeps its oid.
    fn alter(&self, oid: &str, field: &str, value: Json) {
        let mut obj = self.store.get(oid).unwrap();
        if let Value::Obj(m) = &mut obj {
            m.insert(field.into(), value.into());
        }
        self.store.overwrite_at(oid, &obj).unwrap();
    }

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

/// Store `obj` with more in it than is read; returns its oid.
fn put_heavy(r: &Repo, obj: Json) -> String {
    let Value::Obj(mut m) = Value::from(obj) else {
        panic!()
    };
    // Each of these maps weighs 752 bytes.
    let one = Value::from(json!({ "": 0 }));
    let heavy = vec![one; avcs_core::MAX_WEIGHT / 752];
    m.insert("more".into(), Value::Arr(heavy));
    let kind = m["type"].as_str().unwrap().to_owned();
    let oid = compute_oid(&kind, &m).unwrap();
    m.insert("oid".into(), oid.as_str().into());
    let hex = &oid[kind.len() + 1..][..2];
    let dir = r.store.root().join("objects").join(hex);
    std::fs::create_dir_all(&dir).unwrap();
    let raw = avcs_core::encode_cbor(&Value::Obj(m)).unwrap();
    std::fs::write(dir.join(format!("{oid}.json")), raw).unwrap();
    oid
}

#[test]
fn a_record_that_is_not_read_holds_back_only_what_needs_it() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let reviewer = r.member("human:r", "reviewer");
    let plain = r.write("a", "ai:a", Some(&ai), json!({}));
    let actor = json!({ "kind": "human", "id": "human:out" });
    let op = put_heavy(&r, json!({ "type": "operation", "actor": actor }));
    let evidence = put_heavy(&r, json!({ "type": "evidence", "producedBy": actor }));
    let blob = put_heavy(
        &r,
        json!({ "type": "blob", "data": "", "encoding": "base64" }),
    );
    let names_it = r.write_blob("b", &blob, &[], &ai);
    let part_of_it = r.in_parts(&[&r.blob("first"), &blob]);
    let names_part = r.write_blob("c", &part_of_it, &[], &ai);
    // It is there, so nothing waits for it as for one that has not arrived.
    let gone = r.blob("gone");
    let waits = r.write_blob("d", &gone, &[], &ai);
    r.take(&gone);
    let fold = r.fold();
    assert_eq!(fold.pending, [waits.as_str()]);
    let missing = Missing {
        operation: waits,
        blob: gone,
    };
    assert_eq!(fold.missing, [missing]);
    assert_eq!(fold.reduction.statuses[&plain], Accepted);
    assert_eq!(fold.reduction.statuses[&names_it], Quarantined);
    assert_eq!(fold.reduction.statuses[&names_part], Quarantined);
    let mut listed = fold.malformed.first;
    listed.sort();
    let mut expected = vec![op.clone(), evidence, names_it, names_part];
    expected.sort();
    assert_eq!(listed, expected);
    // Where it counts, there is no tree without it.
    r.promote(&op, "human:r", &reviewer);
    let e = r.try_fold().unwrap_err();
    assert!(
        matches!(&e, RepoError::Malformed { oid, .. } if *oid == op),
        "{e}"
    );

    let r = Repo::new();
    r.member("ai:a", "proposer");
    let op = put_heavy(&r, json!({ "type": "operation", "actor": actor }));
    r.protect(&[&op]);
    let e = r.try_fold().unwrap_err();
    assert!(
        matches!(&e, RepoError::Malformed { oid, .. } if *oid == op),
        "{e}"
    );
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

/// What a fold says, in a form that can be compared.
fn shown(fold: &Fold) -> String {
    format!("{fold:?}")
}

impl Repo {
    fn in_parts(&self, parts: &[&str]) -> String {
        let blob = json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
            "chunks": parts });
        self.put(blob, None)
    }

    /// Two contents, and for each the blob of it to take away: a whole one, and a part.
    fn incomplete(&self) -> [[String; 2]; 2] {
        let (whole, part) = (self.blob("whole"), self.blob("part"));
        let parts = self.in_parts(&[&self.blob("first"), &part, &self.blob("last")]);
        [[whole.clone(), whole], [parts, part]]
    }

    /// The object `oid`, which is no longer stored after this.
    fn take(&self, oid: &str) -> Value {
        let obj = self.store.get(oid).unwrap();
        self.store.delete_object(oid).unwrap();
        obj
    }
}

#[test]
fn what_names_a_content_that_has_not_arrived_waits_with_all_that_was_built_on_it() {
    for case in 0..2 {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let reviewer = r.member("human:r", "reviewer");
        let [content, gone] = r.incomplete()[case].clone();
        let other = r.blob("other");
        let good = r.write_blob("good", &other, &[], &ai);
        let signed = r.write_blob("signed", &content, &[&good], &ai);
        let promoted = r.write_blob("promoted", &content, &[], &keypair());
        r.promote(&promoted, "human:r", &reviewer);
        let on_signed = r.write_blob("on signed", &other, &[&signed], &ai);
        // Also if what is in between does not count.
        let held = r.write_blob("held", &other, &[&promoted], &keypair());
        let on_held = r.write_blob("on held", &other, &[&held], &ai);
        // An operation that does not count needs no content.
        let outside = r.write_blob("outside", &content, &[], &keypair());
        let no_op = format!("operation_{}", "0".repeat(32));
        let no_dep = r.write_blob("no dep", &other, &[&no_op], &ai);
        let neither = r.write_blob("neither", &content, &[&no_op], &ai);

        let blob = r.take(&gone);
        let fold = r.fold();
        assert_eq!(fold.reduction.tree.keys().collect::<Vec<_>>(), ["good"]);
        let statuses: Vec<_> = fold.reduction.statuses.clone().into_iter().collect();
        let mut expected = [(good.clone(), Accepted), (outside.clone(), Quarantined)];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(statuses, expected);
        let sorted = |mut oids: Vec<String>| {
            oids.sort();
            oids
        };
        let waiting = [
            &signed, &promoted, &on_signed, &held, &on_held, &no_dep, &neither,
        ];
        assert_eq!(fold.pending, sorted(waiting.map(String::clone).to_vec()));
        let missing = sorted(vec![signed.clone(), promoted.clone()]);
        let missing = missing.into_iter().map(|operation| Missing {
            operation,
            blob: gone.clone(),
        });
        assert_eq!(fold.missing, missing.collect::<Vec<_>>());
        assert!(fold.malformed.is_empty());

        r.store.put(&blob).unwrap();
        let fold = r.fold();
        assert!(fold.missing.is_empty());
        assert_eq!(fold.pending, sorted(vec![no_dep, neither]));
        for op in [&good, &signed, &promoted, &on_signed, &on_held] {
            assert_eq!(fold.reduction.statuses[op], Accepted);
        }
        for op in [&held, &outside] {
            assert_eq!(fold.reduction.statuses[op], Quarantined);
        }
    }
}

#[test]
fn the_base_of_an_edit_is_waited_for_as_well() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let base = r.blob("base");
    let op = r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
            "actor": { "kind": "ai_agent", "id": "ai:a" },
            "target": { "entityKind": "file", "entityId": "a" },
            "body": { "kind": "edit_file", "path": "a", "blobOid": r.blob("a"),
                "baseBlobOid": base },
            "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
        Some(&ai),
    );
    r.take(&base);
    let fold = r.fold();
    assert_eq!(fold.pending, [op.as_str()]);
    let missing = Missing {
        operation: op,
        blob: base,
    };
    assert_eq!(fold.missing, [missing]);
}

#[test]
fn a_protected_head_does_not_go_without_its_contents() {
    for case in 0..2 {
        for signer_is_member in [true, false] {
            let r = Repo::new();
            let ai = r.member("ai:a", "proposer");
            let [content, gone] = r.incomplete()[case].clone();
            let other = r.blob("other");
            let before = r.write_blob("before", &content, &[], &ai);
            let between = r.write_blob("between", &other, &[&before], &ai);
            let head = r.write_blob("head", &other, &[&between], &ai);
            r.protect(&[&head]);
            let later = r.write_blob("later", &content, &[&head], &ai);
            if !signer_is_member {
                r.revoke("ai:a", "proposer", &ai);
            }
            let blob = r.take(&gone);
            let err = r.try_fold().unwrap_err();
            assert!(err.to_string().contains(&gone));
            let RepoError::Content { operation, source } = err else {
                panic!("{err:?}")
            };
            // Of the operations that name it, the one that is part of the head.
            assert_eq!(operation, before);
            let missing =
                matches!(*source, RepoError::Store(StoreError::NotFound(oid)) if oid == gone);
            assert!(missing);
            r.store.put(&blob).unwrap();
            let status = if signer_is_member {
                Accepted
            } else {
                Quarantined
            };
            assert_eq!(r.status(&later), status);
        }
    }

    // The head itself, and one that everybody's word counts in.
    let r = Repo::new();
    let op = r.write("a", "ai:a", None, json!({}));
    r.take(&r.blob("a"));
    let open = |r: &Repo| fold_view(&r.unrooted(), "main", &FoldOptions::default());
    assert_eq!(open(&r).unwrap().pending, [op.as_str()]);
    r.protect(&[&op]);
    assert!(matches!(open(&r), Err(RepoError::Content { operation, .. }) if operation == op));
}

#[test]
fn the_order_in_which_things_arrive_makes_no_difference() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let reviewer = r.member("human:r", "reviewer");
    let [[whole, _], [parts, part]] = r.incomplete();
    let a = r.write_blob("a", &whole, &[], &ai);
    let b = r.write_blob("b", &parts, &[&a], &ai);
    r.write_blob("a", &r.blob("later"), &[&b], &ai);
    let c = r.write_blob("c", &parts, &[], &keypair());
    r.promote(&c, "human:r", &reviewer);
    r.write_blob("c", &whole, &[], &ai);
    let complete = shown(&r.fold());

    let late = [whole, part];
    let all = r.store.list_oids(None).unwrap();
    let (last, first): (Vec<_>, Vec<_>) = all.into_iter().partition(|oid| late.contains(oid));
    let objects = |oids: &[String]| -> Vec<Value> {
        oids.iter().map(|oid| r.store.get(oid).unwrap()).collect()
    };
    let (first, last) = (objects(&first), objects(&last));
    let mut without = Vec::new();
    for turn in (0..first.len()).step_by(5) {
        for backwards in [false, true] {
            let dir = Dir::new();
            let store = ObjectStore::new(&dir.0);
            store.init().unwrap();
            let store = store.with_roots([PublicKey::from_pem(&r.root.public_key).unwrap()]);
            let mut order: Vec<&Value> = first.iter().collect();
            order.rotate_left(turn);
            if backwards {
                order.reverse();
            }
            let half = order.len() / 2;
            for (i, obj) in order.into_iter().enumerate() {
                store.put(obj).unwrap();
                // Packed ones are found in another order.
                if backwards && i == half {
                    store.pack().unwrap();
                }
            }
            let fold = || fold_view(&store, "main", &FoldOptions::default()).unwrap();
            assert_eq!(fold().missing.len(), 4);
            without.push(shown(&fold()));
            for obj in &last {
                store.put(obj).unwrap();
            }
            assert_eq!(shown(&fold()), complete);
        }
    }
    without.dedup();
    assert_eq!(without.len(), 1);
}
