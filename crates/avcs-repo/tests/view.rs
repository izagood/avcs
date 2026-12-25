//! Whose word counts when a view is reduced.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use avcs_core::identity::{self, Keypair, PublicKey};
use avcs_core::{Value, base64, compute_oid};
use avcs_objects::OperationStatus::{self, Accepted, Quarantined, Rejected};
use avcs_repo::{Fold, FoldOptions, RepoError, fold_view, get_view};
use avcs_store::ObjectStore;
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
    let mut changed = r.store.get(&op).unwrap();
    if let Value::Obj(m) = &mut changed {
        m.insert("lamport".into(), json!(2).into());
    }
    r.store.overwrite_at(&op, &changed).unwrap();
    assert_eq!(r.status(&op), Quarantined);
}

#[test]
fn a_protected_head_outlives_the_keys_it_was_signed_with() {
    let r = Repo::new();
    let ai = r.member("ai:a", "proposer");
    let old = r.write("old", "ai:a", Some(&ai), json!({}));
    let new = r.write("new", "ai:a", Some(&ai), json!({}));
    let head = r.put(
        json!({ "type": "checkpoint", "viewOid": "v", "headOps": [old], "treeHash": "h",
            "policyOid": "p", "materializerVersion": "m", "evidence": {}, "status": "verified",
            "summary": "", "createdAt": "t" }),
        None,
    );
    r.store.set_ref("head:main", &head).unwrap();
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
    assert_eq!(r.status(&op), Quarantined);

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
