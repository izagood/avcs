//! Which checkpoints become the protected head of a view.

mod common;

use std::process::{Command, Stdio};
use std::time::Duration;

use avcs_core::identity::{Keypair, sign_message};
use avcs_objects::OperationStatus::{Accepted, NeedsDecision, Quarantined, Rejected, Superseded};
use avcs_reducer::{ReduceError, SynthBlob};
use avcs_repo::{
    Finalize, FoldOptions, Leaving, Listed, Named, Refusal, RepoError, Verdict, finalize,
    finalize_message, finalize_until, fold_view, leaving,
};
use avcs_store::ObjectStore;
use avcs_store::lock::LockOptions;
use avcs_store::redaction::{apply_redactions, purged_stub, redacted_stub};
use common::{Repo, keypair};
use serde_json::{Value as Json, json};

/// A repository with a protected `main` and one member of each kind.
struct Team {
    r: Repo,
    ai: Keypair,
    ci: Keypair,
    reviewer: Keypair,
    maintainer: Keypair,
}

impl Team {
    fn new(protection: Json) -> Self {
        let r = Repo::new();
        r.protection(protection);
        Self {
            ai: r.member("ai:a", "proposer"),
            ci: r.member("ci:x", "proposer"),
            reviewer: r.member("human:r", "reviewer"),
            maintainer: r.member("human:m", "maintainer"),
            r,
        }
    }

    fn write(&self, path: &str) -> String {
        self.r.write(path, "ai:a", Some(&self.ai), json!({}))
    }

    /// An operation built on `deps`.
    fn after(&self, path: &str, deps: &[&str], signer: Option<&Keypair>) -> String {
        let blob = self.r.blob(path);
        self.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": self.r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            signer,
        )
    }

    /// Another view of the same operations, without a protection.
    fn view(&self, name: &str) {
        let view = json!({ "type": "view", "name": name, "baseViewOid": null, "createdAt": "t",
            "query": { "includeStatuses": ["accepted"] } });
        let oid = self.r.put(view, None);
        self.r.store.set_ref(&format!("view:{name}"), &oid).unwrap();
    }

    /// Finalize the first head of `view`.
    fn start(&self, view: &str, by: &str, key: &Keypair, checkpoint: &str) -> Verdict {
        ask_for(&self.r.store, view, by, key, checkpoint, None).unwrap()
    }

    fn unprotect(&self) {
        for file in std::fs::read_dir(self.r.store.root().join("refs")).unwrap() {
            let path = file.unwrap().path();
            if path.to_string_lossy().contains("protection") {
                std::fs::remove_file(path).unwrap();
            }
        }
        assert_eq!(self.r.store.get_ref("protection:main").unwrap(), None);
    }

    /// A checkpoint of `main` as it is.
    fn now(&self) -> String {
        let fold = fold_view(&self.r.store, "main", &FoldOptions::default()).unwrap();
        let heads: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
        self.r.checkpoint(&heads, &fold.reduction.tree_hash)
    }

    fn head(&self) -> Option<String> {
        self.r.store.get_ref("head:main").unwrap()
    }

    fn try_as(&self, by: &str, key: &Keypair, checkpoint: &str) -> Result<Verdict, RepoError> {
        let parent = self.head();
        ask(&self.r.store, by, key, checkpoint, parent.as_deref())
    }

    /// Finalize as the maintainer; `None` if that worked.
    fn refusal(&self, checkpoint: &str) -> Option<Refusal> {
        let before = self.head();
        match self
            .try_as("human:m", &self.maintainer, checkpoint)
            .unwrap()
        {
            Verdict::Finalized => {
                assert_eq!(self.head().as_deref(), Some(checkpoint));
                None
            }
            Verdict::Refused(why) => {
                assert_eq!(self.head(), before);
                Some(why)
            }
        }
    }

    fn code(&self, checkpoint: &str) -> &'static str {
        self.refusal(checkpoint).map_or("finalized", |r| r.code())
    }

    /// Approve `cp` in place of the head there is now.
    fn approve(
        &self,
        cp: &str,
        by: &str,
        key: Option<&Keypair>,
        verdict: &str,
        at: &str,
    ) -> String {
        let mut approval = approval(cp, by, verdict, at);
        if let Some(head) = self.head() {
            approval["replaces"] = json!(head);
        }
        self.r.put(approval, key)
    }

    /// Evidence for `op`, besides what `fields` say.
    fn result(&self, op: &str, by: &str, key: Option<&Keypair>, fields: Json) -> String {
        let mut e = json!({ "type": "evidence", "forOps": [op], "kind": "unit_test",
            "result": "pass", "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": "1" });
        let set = e.as_object_mut().unwrap();
        set.extend(fields.as_object().unwrap().clone());
        self.r.put(e, key)
    }
}

/// An approval that names no head.
fn approval(cp: &str, by: &str, verdict: &str, at: &str) -> Json {
    json!({ "type": "approval", "checkpointOid": cp, "by": by, "verdict": verdict,
        "createdAt": at })
}

fn ask(
    store: &ObjectStore,
    by: &str,
    key: &Keypair,
    checkpoint: &str,
    parent: Option<&str>,
) -> Result<Verdict, RepoError> {
    ask_for(store, "main", by, key, checkpoint, parent)
}

fn ask_for(
    store: &ObjectStore,
    view: &str,
    by: &str,
    key: &Keypair,
    checkpoint: &str,
    parent: Option<&str>,
) -> Result<Verdict, RepoError> {
    let message = finalize_message(view, checkpoint, parent);
    let signature = sign_message(&key.private_key, &message).unwrap();
    let request = Finalize {
        view,
        checkpoint,
        parent,
        by,
        signature: Some(&signature),
    };
    finalize(store, &request)
}

#[test]
fn it_takes_the_role_that_goes_with_the_key() {
    let t = Team::new(json!({}));
    t.write("a");
    let cp = t.now();
    let refused = |by: &str, key: &Keypair| {
        let verdict = t.try_as(by, key, &cp).unwrap();
        assert!(
            matches!(&verdict, Verdict::Refused(Refusal::Role { .. })),
            "{verdict:?}"
        );
        assert_eq!(t.head(), None);
    };
    refused("human:r", &t.reviewer);
    refused("human:m", &t.reviewer);
    refused("human:out", &keypair());
    // The other key of a maintainer.
    refused("human:m", &t.r.member("human:m", "reviewer"));
    // Without a signature, and with one of something else.
    let mut request = Finalize {
        view: "main",
        checkpoint: &cp,
        parent: None,
        by: "human:m",
        signature: None,
    };
    let role = |v| matches!(v, Ok(Verdict::Refused(Refusal::Role { .. })));
    assert!(role(finalize(&t.r.store, &request)));
    let message = finalize_message("other", &cp, None);
    let signature = sign_message(&t.maintainer.private_key, &message).unwrap();
    request.signature = Some(&signature);
    assert!(role(finalize(&t.r.store, &request)));

    let gone = t.r.member("human:n", "maintainer");
    t.r.revoke("human:n", "maintainer", &gone);
    refused("human:n", &gone);
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn only_the_head_that_was_seen_is_replaced() {
    let t = Team::new(json!({}));
    t.write("a");
    let first = t.now();
    assert_eq!(t.refusal(&first), None);
    t.write("b");
    let second = t.now();
    let ask = |parent| ask(&t.r.store, "human:m", &t.maintainer, &second, parent).unwrap();
    let moved = Refusal::HeadMoved {
        current: Some(first.clone()),
    };
    assert_eq!(ask(None), Verdict::Refused(moved.clone()));
    assert_eq!(ask(Some(&second)), Verdict::Refused(moved));
    t.r.protection(json!({ "allowForcePush": true }));
    // Not with a parent that would make the signature readable as one of something else.
    assert_ne!(ask(Some("a:b")), Verdict::Finalized);
    assert_eq!(ask(None), Verdict::Finalized);
    // Back to the first one.
    assert_eq!(t.refusal(&first), None);
}

#[test]
fn the_whole_history_has_to_be_here_and_to_count() {
    for protected in [true, false] {
        let t = Team::new(json!({}));
        if !protected {
            t.unprotect();
        }
        let gone = "operation_00000000000000000000000000000000";
        let waiting = t.after("w", &[gone], Some(&t.ai));
        let cp = t.r.checkpoint(&[&waiting], &t.r.tree_hash());
        let missing = [gone.to_owned()].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::Missing(missing)));

        // Nobody signed the operation at the bottom, and it is not in the tree either.
        let unsigned = t.after("same", &[], None);
        let middle = t.after("same", &[&unsigned], Some(&t.ai));
        let top = t.after("same", &[&middle], Some(&t.ai));
        let hash = |ops: &[&str]| {
            let r = Repo::new();
            for path in ops {
                r.write(path, "ai:a", None, json!({}));
            }
            let fold = fold_view(&r.unrooted(), "main", &FoldOptions::default());
            fold.unwrap().reduction.tree_hash
        };
        let cp = t.r.checkpoint(&[&top], &hash(&["same"]));
        let held = [unsigned.clone()].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::Quarantined(held)));
        t.r.promote(&unsigned, "human:r", &t.reviewer);
        assert_eq!(t.refusal(&cp), None, "{protected}");
    }
}

#[test]
fn what_a_checkpoint_names_has_to_be_an_operation_of_the_right_form() {
    let t = Team::new(json!({}));
    let blob = t.r.blob("x");
    let bad = t.r.put(
        json!({ "type": "operation", "actor": { "id": "ai:a" } }),
        Some(&t.ai),
    );
    let intent = t.r.put(json!({ "type": "intent", "title": 1 }), None);
    let mut op = json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
        "actor": { "kind": "ai_agent", "id": "ai:a" }, "line": "side",
        "target": { "entityKind": "file", "entityId": "f" }, "body": { "kind": "note" },
        "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" });
    op["effects"] = json!({ "breaksPublicApi": true });
    let breaking = t.r.put(op, Some(&t.ai));
    for oid in [blob, bad, breaking] {
        let cp = t.r.checkpoint(&[&oid], &t.r.tree_hash());
        let held = [oid].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::Quarantined(held)));
    }
}

#[test]
fn what_an_operation_was_built_on_has_to_be_an_operation() {
    let t = Team::new(json!({}));
    let admin = t.r.member("human:z", "admin");
    let blob = t.r.blob("x");
    let gone = t.r.blob("y");
    redact(&t, &gone, &admin);
    let intent = t.r.intent();
    for other in [&blob, &gone, &intent] {
        let op = t.after("a", &[other], Some(&t.ai));
        let cp = t.r.checkpoint(&[&op], &t.r.tree_hash());
        let held = [other.clone()].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::Quarantined(held)));
    }
}

#[test]
fn the_intents_of_the_history_have_to_be_here() {
    let t = Team::new(json!({}));
    let write = |intent: &str| {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "a" }, "body": { "kind": "note" },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(&t.ai),
        )
    };
    let late = json!({ "type": "intent", "title": "late", "owner": "o", "kind": "feature",
        "priority": "normal", "constraints": [], "successCriteria": [], "allowedScopes": [],
        "createdAt": "t" });
    let oid = t.r.put(late.clone(), None);
    t.r.store.delete_object(&oid).unwrap();
    // The last one is here, but no intent.
    for intent in [oid.clone(), String::new(), t.r.blob("x")] {
        let operation = write(&intent);
        // Below the head, too.
        let top = t.after("b", &[&operation], Some(&t.ai));
        let cp = t.r.checkpoint(&[&top], &t.r.tree_hash());
        let oid = intent;
        let named = [Named { operation, oid }].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::MissingIntents(named)));
    }
    let op = write(&oid);
    t.r.put(late, None);
    let hash = Repo::new().tree_hash();
    assert_eq!(t.refusal(&t.r.checkpoint(&[&op], &hash)), None);
}

/// Redact `blob` and return the oid of the redaction.
fn redact(t: &Team, blob: &str, admin: &Keypair) -> String {
    let oid = t.r.put(
        json!({ "type": "redaction", "blobOid": blob, "reason": "r", "by": "human:z",
            "createdAt": "t" }),
        Some(admin),
    );
    assert_eq!(apply_redactions(&t.r.store).unwrap().applied, 1);
    oid
}

fn stub(blob: avcs_objects::Blob) -> avcs_core::Value {
    avcs_objects::AnyObject::from(blob).to_value().unwrap()
}

#[test]
fn the_contents_of_the_history_have_to_be_what_they_were_stored_as() {
    let t = Team::new(json!({}));
    let admin = t.r.member("human:z", "admin");
    let (one, part) = (t.r.blob("one"), t.r.blob("part"));
    let whole = t.r.in_parts(&[&t.r.blob("other part"), &part]);
    let bottom = t.r.write_blob("a", &one, &[], &t.ai);
    // A content of the history counts, also if a later one took its place in the tree.
    let middle = t.r.write_blob("a", &whole, &[&bottom], &t.ai);
    t.r.write_blob("a", &t.r.blob("last"), &[&middle], &t.ai);
    let cp = t.now();
    let refuse = |blob: &str, operation: &str, named: &str, why: fn(_) -> Refusal| {
        let original = t.r.store.get(blob).unwrap();
        let (operation, oid) = (operation.to_owned(), named.to_owned());
        let named = [Named { operation, oid }].into_iter().collect();
        (original, why(named))
    };
    for (blob, op, named) in [(&one, &bottom, &one), (&part, &middle, &whole)] {
        let (original, damaged) = refuse(blob, op, named, Refusal::DamagedContents);
        t.r.alter(blob, "data", json!("YWJj"));
        assert_eq!(t.refusal(&cp), Some(damaged.clone()));
        // Damaged so that it has no longer the form of a content.
        t.r.alter(blob, "data", json!(1));
        assert_eq!(t.refusal(&cp), Some(damaged.clone()));

        // It says that it was redacted, but it was not, or not by this, or not like this.
        let elsewhere = t.r.put(
            json!({ "type": "redaction", "blobOid": "x", "reason": "r", "by": "human:z",
                "createdAt": "t" }),
            Some(&admin),
        );
        for by in [
            format!("redaction_{}", "0".repeat(32)),
            elsewhere,
            "x".into(),
        ] {
            let marked = stub(redacted_stub("r", &by));
            t.r.store.overwrite_at(blob, &marked).unwrap();
            assert_eq!(t.refusal(&cp), Some(damaged.clone()), "{by}");
        }
        let purged = stub(purged_stub("r", "undo_1"));
        t.r.store.overwrite_at(blob, &purged).unwrap();
        assert_eq!(t.refusal(&cp), Some(damaged.clone()));

        let (_, missing) = refuse(blob, op, named, Refusal::MissingContents);
        t.r.store.delete_object(blob).unwrap();
        assert_eq!(t.refusal(&cp), Some(missing));

        t.r.store.overwrite_at(blob, &original).unwrap();
        let redaction = redact(&t, blob, &admin);
        let marked = t.r.store.get(blob).unwrap();
        t.r.alter(blob, "data", json!("YWJj"));
        assert_eq!(t.refusal(&cp), Some(damaged.clone()));
        t.r.store.overwrite_at(blob, &marked).unwrap();
        // The redaction itself has to be what it says, too.
        let sound = t.r.store.get(&redaction).unwrap();
        t.r.alter(&redaction, "createdAt", json!("u"));
        assert_eq!(t.refusal(&cp), Some(damaged));
        t.r.store.overwrite_at(&redaction, &sound).unwrap();
    }
    // Both are redacted now, and stay so when the key of the admin is revoked.
    t.r.revoke("human:z", "admin", &admin);
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn contents_are_judged_without_their_signature() {
    for sig in [
        json!(1),
        json!(null),
        json!({}),
        json!({ "keyId": 1, "alg": "ed25519", "sig": "AAAA" }),
    ] {
        let t = Team::new(json!({}));
        // Whoever stores a content first may have put anything there.
        let first = |mut blob: Json| {
            let unsigned = blob.clone();
            blob["sig"] = sig.clone();
            let oid = t.r.put(blob, None);
            assert_eq!(t.r.put(unsigned, None), oid);
            let stored = t.r.store.get(&oid).unwrap();
            assert_eq!(stored.get("sig"), Some(&sig.clone().into()));
            oid
        };
        let blob = |data: Json| json!({ "type": "blob", "data": data, "encoding": "base64" });
        let in_parts = |parts: &[&String]| {
            let mut whole = blob(json!(""));
            whole["chunked"] = json!(true);
            whole["chunks"] = json!(parts);
            whole
        };
        let (one, part) = (first(blob(json!("b25l"))), first(blob(json!("cGFydA=="))));
        let whole = first(in_parts(&[&part]));
        let bottom = t.r.write_blob("a", &one, &[], &t.ai);
        let top = t.r.write_blob("b", &whole, &[&bottom], &t.ai);
        let cp = t.now();
        assert_eq!(t.refusal(&cp), None);

        // What the oid does cover still counts.
        let next = t.r.write_blob("c", &one, &[&top], &t.ai);
        let cp = t.now();
        for (changed, by) in [
            (&one, vec![(&bottom, &one), (&next, &one)]),
            (&part, vec![(&top, &whole)]),
            (&whole, vec![(&top, &whole)]),
        ] {
            let original = t.r.store.get(changed).unwrap();
            for data in [json!("YWJj"), json!(1)] {
                t.r.alter(changed, "data", data);
                let Some(Refusal::DamagedContents(named)) = t.refusal(&cp) else {
                    panic!("{changed}");
                };
                let mut named: Vec<_> = named.first.iter().collect();
                named.sort_by_key(|n| n.operation != *by[0].0);
                let named: Vec<_> = named.iter().map(|n| (&n.operation, &n.oid)).collect();
                assert_eq!(named, by);
            }
            t.r.store.overwrite_at(changed, &original).unwrap();
        }
        let bad = first(blob(json!(1)));
        for blob in [&bad, &first(in_parts(&[&bad]))] {
            let op = t.r.write_blob("d", blob, &[&next], &t.ai);
            let cp = t.r.checkpoint(&[&op], &t.r.tree_hash());
            let held = [op].into_iter().collect();
            assert_eq!(t.refusal(&cp), Some(Refusal::Quarantined(held)));
        }
        assert_eq!(t.refusal(&cp), None);
    }
}

#[test]
fn operations_with_a_malformed_content_are_held_back() {
    let t = Team::new(json!({}));
    let nested = t.r.in_parts(&[&t.r.in_parts(&[&t.r.blob("x")])]);
    let bad = t.r.put(json!({ "type": "blob", "data": 1 }), None);
    for blob in [&nested, &bad, &t.r.in_parts(&[&bad]), &"x".to_owned()] {
        let op = t.r.write_blob("a", blob, &[], &t.ai);
        // It is not in the tree, whatever it says.
        let top = t.after("a", &[&op], Some(&t.ai));
        let cp = t.r.checkpoint(&[&top], &t.r.tree_hash());
        let held = [op.clone()].into_iter().collect();
        assert_eq!(t.refusal(&cp), Some(Refusal::Quarantined(held)));
        t.r.store.delete_object(&op).unwrap();
        t.r.store.delete_object(&top).unwrap();
    }
}

#[test]
fn a_checkpoint_has_to_have_the_form_of_one() {
    let t = Team::new(json!({}));
    t.write("a");
    let good: Json = (&t.r.store.get(&t.now()).unwrap()).into();
    let with = |field: &str, value: Json| {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove("oid");
        bad[field] = value;
        t.r.put(bad, None)
    };
    let mut without = good.clone();
    let fields = without.as_object_mut().unwrap();
    fields.remove("oid");
    fields.remove("treeHash");
    let bad = [
        with("headOps", json!("x")),
        with("headOps", json!([1])),
        with("workspace", json!(1)),
        t.r.put(without, None),
        t.r.blob("x"),
    ];
    for cp in &bad {
        let err = t.try_as("human:m", &t.maintainer, cp).unwrap_err();
        assert!(
            matches!(&err, RepoError::Malformed { oid, .. } if oid == cp),
            "{err}"
        );
        assert_eq!(t.head(), None);
    }
}

#[test]
fn a_checkpoint_has_to_be_what_it_says() {
    let t = Team::new(json!({}));
    let op = t.write("a");
    let actual = t.r.tree_hash();
    let cp = t.r.checkpoint(&[&op], "another tree");
    assert_eq!(t.refusal(&cp), Some(Refusal::Tree { actual }));

    let cp = t.now();
    let changed = t.r.store.get(&cp).unwrap();
    t.r.alter(&cp, "headOps", json!([]));
    let err = t.try_as("human:m", &t.maintainer, &cp).unwrap_err();
    assert!(matches!(err, RepoError::Mismatch(oid) if oid == cp));
    t.r.store.overwrite_at(&cp, &changed).unwrap();

    t.r.alter(&cp, "workspace", json!("w"));
    let mut scoped: Json = (&t.r.store.get(&cp).unwrap()).into();
    scoped.as_object_mut().unwrap().remove("oid");
    let scoped = t.r.put(scoped, None);
    assert_eq!(t.refusal(&scoped), Some(Refusal::Workspace("w".into())));
    t.r.store.overwrite_at(&cp, &changed).unwrap();
    // Operations that arrive later do not matter.
    t.write("b");
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn an_operation_that_is_still_contended_may_hold_back_part_of_the_history() {
    let t = Team::new(json!({}));
    t.r.put(
        json!({ "type": "policy", "version": "1", "actorTrust": [], "createdAt": "t", "rules": [
            { "name": "ask", "when": { "onConflict": true }, "effect": { "type": "require_human" } }] }),
        None,
    );
    let policy = t.r.store.list_oids(Some("policy")).unwrap();
    t.r.store.set_ref("policy", &policy[0]).unwrap();
    let one = t.write("f");
    let other = t.r.write("f", "ci:x", Some(&t.ci), json!({ "reads": [] }));
    let top = t.after("g", &[&one], Some(&t.ai));
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_ne!(fold.reduction.statuses[&other], Accepted);
    assert_eq!(fold.reduction.head_ops, [top]);
    assert_eq!(fold.reduction.tree.keys().collect::<Vec<_>>(), ["g"]);
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn checks_have_to_have_passed_by_what_is_stored() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"] }));
    let op = t.write("a");
    // The checkpoint itself says that they did.
    let cp = t.now();
    assert_eq!(t.code(&cp), "check");
    let hash = t.r.tree_hash();
    let ci = Some(&t.ci);
    t.result(&op, "ci:x", None, json!({}));
    t.result(&op, "ci:x", ci, json!({ "kind": "lint" }));
    t.result(&op, "ci:x", ci, json!({ "treeHash": "another" }));
    t.result(&op, "ci:x", ci, json!({ "fromUntrustedRunner": true }));
    let ai = json!({ "producedBy": { "kind": "ai_agent", "id": "ci:x" } });
    t.result(&op, "ci:x", ci, ai);
    assert_eq!(t.code(&cp), "check");
    // By who wrote it, also under another name.
    t.result(&op, "ai:a", Some(&t.ai), json!({}));
    t.r.put(t.r.membership("ci:y", "proposer", &t.ai), Some(&t.r.root));
    t.result(&op, "ci:y", Some(&t.ai), json!({}));
    assert_eq!(t.code(&cp), "check");

    let pass = t.result(&op, "ci:x", ci, json!({}));
    let fail = t.result(
        &op,
        "ci:x",
        ci,
        json!({ "result": "fail", "createdAt": "2" }),
    );
    let check = avcs_objects::EvidenceKind::UnitTest;
    let refusal = |evidence| Refusal::Check {
        check: check.clone(),
        evidence,
    };
    assert_eq!(t.refusal(&cp), Some(refusal(Some(fail.clone()))));
    t.r.store.delete_object(&fail).unwrap();
    t.r.protection(json!({ "requiredChecks": ["unit_test"], "requireBoundEvidence": true }));
    let evidence = pass;
    assert_eq!(
        t.refusal(&cp),
        Some(Refusal::Unbound {
            check: check.clone(),
            evidence
        })
    );
    // What was found for this very tree counts, also if there is something later.
    t.result(&op, "ci:x", ci, json!({ "treeHash": hash }));
    t.result(
        &op,
        "ci:x",
        ci,
        json!({ "result": "fail", "createdAt": "3" }),
    );
    t.r.revoke("ci:x", "proposer", &t.ci);
    assert_eq!(t.refusal(&cp), Some(refusal(None)));
}

#[test]
fn evidence_for_this_very_tree_goes_before_the_rest() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"], "requireBoundEvidence": true }));
    let op = t.write("a");
    let hash = t.r.tree_hash();
    t.result(&op, "ci:x", Some(&t.ci), json!({ "treeHash": hash }));
    let later = json!({ "result": "fail", "createdAt": "3" });
    t.result(&op, "ci:x", Some(&t.ci), later);
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn an_admin_can_waive_a_check_for_a_time() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"] }));
    t.write("a");
    let cp = t.now();
    let admin = t.r.member("human:a", "admin");
    let waive = |by: &str, key: Option<&Keypair>, view: &str, until: &str| {
        t.r.put(
            json!({ "type": "override", "view": view, "waiveChecks": ["unit_test"], "reason": "r",
                "by": by, "expiresAt": until, "createdAt": "t" }),
            key,
        );
    };
    let late = "2999-01-01T00:00:00.000Z";
    waive("human:a", None, "main", late);
    waive("human:m", Some(&t.maintainer), "main", late);
    waive("human:a", Some(&admin), "other", late);
    waive("human:a", Some(&admin), "main", "2020-01-01T00:00:00.000Z");
    waive("human:a", Some(&admin), "main", "later");
    assert_eq!(t.code(&cp), "check");
    waive("human:a", Some(&admin), "main", late);
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn approvals_are_of_other_people_with_the_role_for_it() {
    let t = Team::new(json!({ "requiredApprovals": 2, "requireOwnerApproval": true }));
    t.write("a");
    let cp = t.now();
    let has = |n: usize| match t.refusal(&cp) {
        Some(Refusal::Approvals {
            needs: 2,
            approvals,
        }) => assert_eq!(approvals.count, n),
        other => panic!("{other:?}"),
    };
    let yes = |by: &str, key: Option<&Keypair>| t.approve(&cp, by, key, "approve", "1");
    has(0);
    yes("human:r", None);
    yes("ci:x", Some(&t.ci));
    // The key of a proposer, who is a reviewer with another one.
    yes("human:r", Some(&t.r.member("human:r", "proposer")));
    // The author, and the author under another name.
    let author = t.r.member("ai:a", "maintainer");
    yes("ai:a", Some(&author));
    t.r.put(
        t.r.membership("human:b", "reviewer", &t.ai),
        Some(&t.r.root),
    );
    yes("human:b", Some(&t.ai));
    has(0);
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "2");
    has(1);
    // The same reviewer under another name.
    t.r.put(
        t.r.membership("human:q", "reviewer", &t.reviewer),
        Some(&t.r.root),
    );
    yes("human:q", Some(&t.reviewer));
    has(1);
    let gone = t.r.member("human:g", "reviewer");
    yes("human:g", Some(&gone));
    assert_eq!(t.refusal(&cp), Some(Refusal::OwnerApproval));
    t.r.revoke("human:g", "reviewer", &gone);
    has(1);

    let no = t.approve(&cp, "human:m", Some(&t.maintainer), "request_changes", "1");
    let requests = [no].into_iter().collect();
    assert_eq!(t.refusal(&cp), Some(Refusal::ChangesRequested(requests)));
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "2");
    assert_eq!(t.refusal(&cp), None);

    // Whoever wrote only what the head already has may approve what is new.
    t.r.write("b", "ci:x", Some(&t.ci), json!({}));
    let cp = t.now();
    t.approve(&cp, "ai:a", Some(&author), "approve", "1");
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn malformed_rules_and_approvals_are_errors() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("a");
    let cp = t.now();
    let malformed = |oid: &str| {
        let err = t.try_as("human:m", &t.maintainer, &cp).unwrap_err();
        assert!(matches!(err, RepoError::Malformed { oid: o, .. } if o == oid));
        assert_eq!(t.head(), None);
    };
    let bad = t.r.put(
        json!({ "type": "approval", "checkpointOid": cp, "by": "human:r" }),
        Some(&t.reviewer),
    );
    malformed(&bad);
    for role in ["owner", "reader", "proposer", "reviewer"] {
        malformed(&t.r.protection(json!({ "finalizeRole": role })));
    }
    malformed(&t.r.protection(json!({ "requiredChecks": "unit_test" })));
}

/// Whether `verdict` is an error that tells why `oid` is not read.
fn is_unread(t: &Team, verdict: Result<Verdict, RepoError>, oid: &str) -> bool {
    let why = t.r.store.unread(oid).unwrap().unwrap();
    let err = verdict.unwrap_err();
    matches!(&err, RepoError::Malformed { oid: o, .. } if o == oid) && err.to_string().contains(why)
}

#[test]
fn an_operation_that_is_not_read_does_not_become_part_of_the_head() {
    for protected in [true, false] {
        let t = Team::new(json!({}));
        if !protected {
            t.unprotect();
        }
        t.write("a");
        let head = t.now();
        assert_eq!(t.refusal(&head), None);
        let actor = json!({ "kind": "ai_agent", "id": "ai:a" });
        let op = json!({ "type": "operation", "actor": actor });
        let heavy = t.r.put_heavy(op, Some(&t.ai));
        let on_it = t.after("b", &[&heavy], Some(&t.ai));
        for of in [&heavy, &on_it] {
            let cp = t.r.checkpoint(&[of], &t.r.tree_hash());
            let verdict = t.try_as("human:m", &t.maintainer, &cp);
            assert!(is_unread(&t, verdict, &heavy));
            assert_eq!(t.head().as_deref(), Some(&*head));
        }
    }
}

#[test]
fn an_operation_of_an_unknown_kind_does_not_become_part_of_the_head() {
    for protected in [true, false] {
        let t = Team::new(json!({}));
        if !protected {
            t.unprotect();
        }
        let good = t.write("a");
        let odd = t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "b" },
                "body": { "kind": "teleport_file", "path": "b" },
                "causalDeps": [good], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(&t.ai),
        );
        let tree = t.r.tree_hash();
        let checkpoint = t.r.checkpoint(&[&odd], &tree);
        let err = t.try_as("human:m", &t.maintainer, &checkpoint).unwrap_err();
        let of =
            matches!(err, RepoError::Reduce(ReduceError::UnknownKind { oid, .. }) if oid == odd);
        assert!(of && t.head().is_none());
        // It does not keep the rest from it.
        let checkpoint = t.r.checkpoint(&[&good], &tree);
        assert_eq!(t.refusal(&checkpoint), None);
    }

    // Without members the tree is not looked at.
    let r = Repo::new();
    let odd = json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
        "actor": { "kind": "ai_agent", "id": "ai:a" },
        "target": { "entityKind": "file", "entityId": "b" }, "body": { "kind": "teleport_file" },
        "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" });
    let odd = r.put(odd, None);
    let request = Finalize {
        view: "main",
        checkpoint: &r.checkpoint(&[&odd], "h"),
        parent: None,
        by: "anybody",
        signature: None,
    };
    let err = finalize(&r.unrooted(), &request).unwrap_err();
    assert!(matches!(err, RepoError::Reduce(ReduceError::UnknownKind { oid, .. }) if oid == odd));
}

#[test]
fn an_approval_that_is_not_read_matters_only_if_a_reviewer_gave_it() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("a");
    let cp = t.now();
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    let heavy = |of: &str, by: &str, verdict: &str, key: Option<&Keypair>| {
        let approval = json!({ "type": "approval", "checkpointOid": of, "by": by,
            "verdict": verdict, "createdAt": "2" });
        t.r.put_heavy(approval, key)
    };
    let changes = "request_changes";
    // Nobody signed these, or not who they name, or somebody without the role.
    heavy(&cp, "human:x", changes, None);
    heavy(&cp, "human:y", changes, Some(&keypair()));
    heavy(&cp, "human:m", changes, Some(&t.reviewer));
    heavy(&cp, "ai:a", changes, Some(&t.ai));
    // This one is about something else.
    heavy("checkpoint_0", "human:r", changes, Some(&t.reviewer));
    let first = t.now();
    assert_eq!(first, cp);
    assert_eq!(t.refusal(&cp), None);

    t.write("b");
    let next = t.now();
    t.approve(&next, "human:r", Some(&t.reviewer), "approve", "1");
    let other = t.r.member("human:o", "reviewer");
    let asked = heavy(&next, "human:o", changes, Some(&other));
    let stopped = || {
        let verdict = t.try_as("human:m", &t.maintainer, &next);
        assert!(is_unread(&t, verdict, &asked));
        assert_eq!(t.head().as_deref(), Some(&*cp));
    };
    stopped();
    // Also if only a copy in a pack has the signature.
    t.r.store.pack().unwrap();
    assert_eq!(heavy(&next, "human:o", changes, None), asked);
    stopped();
    // It says nothing any more once the key is revoked.
    t.r.revoke("human:o", "reviewer", &other);
    assert_eq!(t.refusal(&next), None);
}

#[test]
fn an_approval_that_was_changed_is_an_error_if_a_reviewer_signed_it() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("a");
    let cp = t.now();
    let changed = |by: &str, key: &Keypair| {
        let approval = json!({ "type": "approval", "checkpointOid": cp, "by": by,
            "verdict": "request_changes", "createdAt": "2" });
        let oid = t.r.put_heavy(approval, Some(key));
        let hex = &oid["approval_".len()..][..2];
        let file = t.r.store.root().join(format!("objects/{hex}/{oid}.json"));
        let mut raw = std::fs::read(&file).unwrap();
        let at = raw.windows(cp.len()).position(|w| w == cp.as_bytes());
        let last = at.unwrap() + cp.len() - 1;
        raw[last] = if raw[last] == b'0' { b'1' } else { b'0' };
        std::fs::write(&file, raw).unwrap();
    };
    changed("ai:a", &t.ai);
    assert_eq!(t.code(&cp), "approvals");
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    changed("human:m", &t.maintainer);
    let verdict = t.try_as("human:m", &t.maintainer, &cp);
    assert!(matches!(verdict, Err(RepoError::Store(_))), "{verdict:?}");
    assert_eq!(t.head(), None);
}

#[test]
fn contents_that_are_not_read_hold_the_operation_back() {
    let t = Team::new(json!({}));
    let blob = json!({ "type": "blob", "data": "", "encoding": "base64" });
    let blob = t.r.put_heavy(blob, None);
    let op = t.r.write_blob("a", &blob, &[], &t.ai);
    let cp = t.r.checkpoint(&[&op], &t.r.tree_hash());
    assert_eq!(t.code(&cp), "quarantined");
}

#[test]
fn without_members_only_an_unprotected_view_is_finalized() {
    let r = Repo::new();
    let op = r.write("a", "ai:a", None, json!({}));
    let cp = r.checkpoint(&[&op], "h");
    let request = Finalize {
        view: "main",
        checkpoint: &cp,
        parent: None,
        by: "anybody",
        signature: None,
    };
    // A root key says that there should be members.
    let role = |v| matches!(v, Ok(Verdict::Refused(Refusal::Role { .. })));
    assert!(role(finalize(&r.store, &request)));
    r.protection(json!({}));
    assert!(role(finalize(&r.unrooted(), &request)));
    std::fs::remove_dir_all(r.store.root().join("refs")).unwrap();
    std::fs::create_dir(r.store.root().join("refs")).unwrap();
    let gone = "operation_00000000000000000000000000000000";
    let checkpoint = r.checkpoint(&[&op, gone], "h");
    let request2 = Finalize {
        checkpoint: &checkpoint,
        ..request
    };
    let verdict = finalize(&r.unrooted(), &request2).unwrap();
    assert!(matches!(verdict, Verdict::Refused(Refusal::Missing(_))));
    assert_eq!(
        finalize(&r.unrooted(), &request).unwrap(),
        Verdict::Finalized
    );

    r.member("ai:a", "proposer");
    let err = finalize(&r.unrooted(), &request).unwrap_err();
    assert!(matches!(err, RepoError::NoRoot));
}

#[test]
fn what_was_promoted_stays_once_it_is_part_of_the_head() {
    let t = Team::new(json!({}));
    let old = t.after("a", &[], None);
    let top = t.after("b", &[&old], None);
    let late = t.after("c", &[], None);
    let both = json!({ "type": "promotion", "ops": [old, top, late], "by": "human:r",
        "createdAt": "t" });
    t.r.put(both, Some(&t.reviewer));
    let cp = t.r.checkpoint(&[&top], &{
        let r = Repo::new();
        for path in ["a", "b"] {
            r.write(path, "ai:a", None, json!({}));
        }
        let fold = fold_view(&r.unrooted(), "main", &FoldOptions::default());
        fold.unwrap().reduction.tree_hash
    });
    assert_eq!(t.refusal(&cp), None);
    t.r.revoke("human:r", "reviewer", &t.reviewer);
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    let status = |op: &String| fold.reduction.statuses[op].clone();
    assert_eq!([status(&old), status(&top)], [Accepted, Accepted]);
    assert_eq!(status(&late), Quarantined);
    // And the next head can be built on it.
    t.after("d", &[&top], Some(&t.ai));
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn a_view_without_a_protection_takes_a_maintainer() {
    let t = Team::new(json!({}));
    t.unprotect();
    t.view("side");
    t.write("a");
    let cp = t.now();
    let needs = avcs_objects::RoleName::Maintainer;
    for view in ["main", "side"] {
        for (by, key) in [("ai:a", &t.ai), ("human:r", &t.reviewer)] {
            let refused = Refusal::Role {
                by: by.into(),
                needs: needs.clone(),
            };
            assert_eq!(t.start(view, by, key, &cp), Verdict::Refused(refused));
        }
        let head = format!("head:{view}");
        assert_eq!(t.r.store.get_ref(&head).unwrap(), None);
        assert_eq!(
            t.start(view, "human:m", &t.maintainer, &cp),
            Verdict::Finalized
        );
    }
}

/// Another name for the person who has `key`.
fn alias(t: &Team, name: &str, role: &str, key: &Keypair) {
    let membership = t.r.membership(name, role, key);
    t.r.put(membership, Some(&t.r.root));
}

#[test]
fn whoever_promotes_what_no_member_signed_is_an_author_of_it() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:s", "reviewer");
    alias(&t, "human:t", "reviewer", &t.reviewer);
    let op = t.r.write("a", "human:out", None, json!({}));
    t.r.promote(&op, "human:r", &t.reviewer);
    t.r.promote(&op, "human:s", &second);
    let cp = t.now();
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    t.approve(&cp, "human:t", Some(&t.reviewer), "approve", "1");
    t.approve(&cp, "human:s", Some(&second), "approve", "1");
    let none = Refusal::Approvals {
        needs: 1,
        approvals: Default::default(),
    };
    assert_eq!(t.refusal(&cp), Some(none));
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);

    // For the checks the same goes, but a failure counts.
    t.r.protection(json!({ "requiredChecks": ["unit_test"] }));
    let op = t.r.write("b", "human:out", None, json!({}));
    t.r.promote(&op, "human:r", &t.reviewer);
    let cp = t.now();
    t.result(&op, "human:r", Some(&t.reviewer), json!({}));
    t.result(&op, "human:t", Some(&t.reviewer), json!({}));
    assert_eq!(t.code(&cp), "check");
    t.result(&op, "ci:x", Some(&t.ci), json!({}));
    let fail = json!({ "result": "fail", "createdAt": "2" });
    let fail = t.result(&op, "human:r", Some(&t.reviewer), fail);
    assert_eq!(t.code(&cp), "check");
    t.r.store.delete_object(&fail).unwrap();
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn a_contribution_takes_one_to_promote_it_and_another_to_approve_it() {
    let t = Team::new(json!({ "requiredApprovals": 1, "requiredChecks": ["unit_test"] }));
    let op = t.r.risky("a", "human:out", Some(&keypair()));
    t.r.promote(&op, "human:r", &t.reviewer);
    t.result(&op, "ci:x", Some(&t.ci), json!({}));
    let cp = t.now();
    assert_eq!(t.code(&cp), "approvals");
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn promoting_what_a_member_signed_makes_nobody_an_author() {
    let t = Team::new(json!({ "requiredApprovals": 1, "requiredChecks": ["unit_test"] }));
    let op = t.r.risky("a", "ai:a", Some(&t.ai));
    t.r.promote(&op, "human:r", &t.reviewer);
    t.result(&op, "human:r", Some(&t.reviewer), json!({}));
    let cp = t.now();
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn a_protected_view_takes_only_what_somebody_answers_for() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.view("side");
    let gone = t.r.member("human:g", "reviewer");
    let op = t.r.write("a", "human:out", None, json!({}));
    t.r.promote(&op, "human:g", &gone);
    let cp = t.now();
    let start = |view| t.start(view, "human:m", &t.maintainer, &cp);
    assert_eq!(start("side"), Verdict::Finalized);
    t.r.revoke("human:g", "reviewer", &gone);
    let again = t.r.member("human:g", "reviewer");
    t.approve(&cp, "human:g", Some(&again), "approve", "1");
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_eq!(fold.reduction.statuses[&op], Accepted);
    let unpromoted = [op.clone()].into_iter().collect();
    assert_eq!(t.refusal(&cp), Some(Refusal::Unpromoted(unpromoted)));

    // Without a protection it is enough to be part of another head.
    t.view("other");
    assert_eq!(start("other"), Verdict::Finalized);

    t.r.promote(&op, "human:g", &again);
    assert_eq!(t.code(&cp), "approvals");
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn an_old_repository_is_moved_by_one_person() {
    let t = Team::new(json!({}));
    let old = t.after("a", &[], None);
    let top = t.after("b", &[&old], None);
    let promote = |by: &str, key: &Keypair| {
        let all = json!({ "type": "promotion", "ops": [old, top], "by": by, "createdAt": "t" });
        t.r.put(all, Some(key));
    };
    promote("human:m", &t.maintainer);
    assert_eq!(t.refusal(&t.now()), None);
    let moved = t.head().unwrap();

    // What is part of the head is not new, whatever the rules are from now on.
    t.r.protection(json!({ "requiredApprovals": 1 }));
    t.after("c", &[&top], Some(&t.ai));
    let cp = t.now();
    assert_eq!(t.code(&cp), "approvals");
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);

    // Nor does it matter for this view that the key is revoked. For the first head of another
    // protected view everything is new, so somebody has to promote it again.
    let next = t.r.member("human:n", "maintainer");
    t.r.revoke("human:m", "maintainer", &t.maintainer);
    t.after("d", &[&top], Some(&t.ai));
    let cp = t.now();
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    let verdict = t.try_as("human:n", &next, &cp).unwrap();
    assert_eq!(verdict, Verdict::Finalized);

    t.view("release");
    let protection = t.r.store.get_ref("protection:main").unwrap().unwrap();
    let name = "protection:release";
    t.r.store.set_ref(name, &protection).unwrap();
    let start = || t.start("release", "human:n", &next, &cp);
    let mut both = [old.clone(), top.clone()];
    both.sort();
    let unpromoted = Refusal::Unpromoted(both.into_iter().collect());
    assert_eq!(start(), Verdict::Refused(unpromoted));
    promote("human:n", &next);
    assert_eq!(start(), Verdict::Finalized);
    assert_ne!(t.head(), Some(moved));
}

#[test]
fn of_requests_at_the_same_time_one_is_carried_out() {
    let t = Team::new(json!({}));
    for round in 0..5 {
        let parent = t.head();
        let checkpoints: Vec<String> = (0..6)
            .map(|n| {
                t.write(&format!("{round}-{n}"));
                t.now()
            })
            .collect();
        let verdicts: Vec<Verdict> = std::thread::scope(|s| {
            let each = checkpoints.iter().map(|cp| {
                let (store, parent) = (&t.r.store, parent.as_deref());
                let key = &t.maintainer;
                s.spawn(move || ask(store, "human:m", key, cp, parent).unwrap())
            });
            let each: Vec<_> = each.collect();
            each.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut won = checkpoints.iter().zip(&verdicts);
        let (winner, _) = won.find(|(_, v)| **v == Verdict::Finalized).unwrap();
        assert!(won.all(|(_, v)| *v != Verdict::Finalized));
        assert_eq!(t.head().as_ref(), Some(winner));
    }
}

/// Finalizes for ever, for the test below, which runs it in a process of its own.
#[test]
#[ignore = "run by another test"]
fn finalize_until_killed() {
    let Ok(plan) = std::env::var("AVCS_FINALIZE_PLAN") else {
        return;
    };
    let plan: Json = serde_json::from_str(&plan).unwrap();
    let text = |k: &str| plan[k].as_str().unwrap().to_owned();
    let key = Keypair {
        public_key: String::new(),
        private_key: text("key"),
    };
    let root = avcs_core::identity::PublicKey::from_pem(&text("root")).unwrap();
    let store = ObjectStore::new(text("dir")).with_roots([root]);
    let [a, b, bad] = ["a", "b", "bad"].map(text);
    loop {
        for cp in [&a, &bad, &b, &bad] {
            let parent = store.get_ref("head:main").unwrap();
            let verdict = ask(&store, "human:m", &key, cp, parent.as_deref()).unwrap();
            assert_eq!(verdict == Verdict::Finalized, *cp != bad);
        }
    }
}

#[test]
fn a_process_that_is_killed_leaves_a_head_that_was_judged() {
    // It goes back and forth between two checkpoints.
    let t = Team::new(json!({ "allowForcePush": true }));
    t.write("a");
    let a = t.now();
    t.write("b");
    let b = t.now();
    let bad = t.r.checkpoint(&[&t.after("c", &[], None)], "h");
    let plan = json!({ "dir": t.r.dir.0, "key": t.maintainer.private_key,
        "root": t.r.root.public_key, "a": a, "b": b, "bad": bad });
    let rounds: u64 = std::env::var("AVCS_KILLS").map_or(8, |n| n.parse().unwrap());
    let mut seen = std::collections::HashSet::new();
    for round in 0..rounds {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "finalize_until_killed"])
            .env("AVCS_FINALIZE_PLAN", plan.to_string())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // Until it is under way, and then a little longer each time.
        let before = t.head();
        for _ in 0..500 {
            if t.head() != before {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(t.head(), before);
        std::thread::sleep(Duration::from_millis(round * 7 % 40));
        child.kill().unwrap();
        child.wait().unwrap();
        let head = t.head().unwrap();
        assert!(head == a || head == b);
        seen.insert(head);
        // Its lock would expire by itself, but not soon.
        let _ = std::fs::remove_dir_all(t.r.store.root().join("locks"));
    }
    assert_eq!(t.code(&bad), "quarantined");
    assert!(!seen.is_empty());
}

/// Pick `op` by a decision of the reviewer.
fn decide(t: &Team, op: &str) {
    let decision = json!({ "type": "decision", "conflictId": "c", "chosenOps": [op],
        "rejectedOps": [], "decidedBy": { "kind": "human", "id": "human:r" }, "reason": "r",
        "createdAt": "t" });
    t.r.put(decision, Some(&t.reviewer));
}

/// Finalize `main` as it is, approved by the maintainer.
fn advance(t: &Team) -> String {
    let cp = t.now();
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
    cp
}

/// Two edits of the same line, on top of an operation of a member: one that no member signed and
/// the reviewer promoted, and one of a member. Both have `effects`.
fn overlap(t: &Team, effects: &Json) -> [String; 2] {
    let base = t.r.blob("base\n");
    let first = t.r.write_blob("a", &base, &[], &t.ai);
    let edit = |by: &str, content: &str, lamport: i64, key: Option<&Keypair>| {
        let blob = t.r.blob(content);
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "a" },
                "body": { "kind": "edit_file", "path": "a", "blobOid": blob, "baseBlobOid": base },
                "causalDeps": [first], "declaredPurpose": "p", "lamport": lamport,
                "createdAt": "t", "effects": effects }),
            key,
        )
    };
    let theirs = edit("human:out", "theirs\n", 3, None);
    t.r.promote(&theirs, "human:r", &t.reviewer);
    [theirs, edit("ai:a", "ours\n", 2, Some(&t.ai))]
}

/// What `main` has at `path` now.
fn content(t: &Team, path: &str) -> String {
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    let blob = &fold.reduction.tree[path];
    let stored = |oid: &str| {
        let blob = t.r.store.get(oid).unwrap();
        avcs_core::base64::decode_lenient(blob.str_field("data").unwrap())
    };
    let bytes = match fold.reduction.synth_blobs.get(blob) {
        Some(SynthBlob::Merged(content)) => content.clone(),
        Some(SynthBlob::Same(blob)) => stored(blob),
        None => stored(blob),
    };
    String::from_utf8(bytes).unwrap()
}

#[test]
fn what_is_set_aside_stays_so_when_the_rest_becomes_the_head() {
    let t = Team::new(json!({}));
    let other = t.r.member("ai:b", "proposer");
    let admin = t.r.member("human:z", "admin");
    let line = |n: usize| format!("line {n}");
    let text = |at: usize, new: &str| {
        let lines = (0..30).map(|n| if n == at { new.to_owned() } else { line(n) });
        lines.collect::<Vec<_>>().join("\n")
    };
    let base = t.r.blob(&text(30, ""));
    let first = t.r.write_blob("a", &base, &[], &t.ai);
    advance(&t);
    let edit = |by: &str, key: &Keypair, n: usize| {
        let blob = t.r.blob(&text(n, by));
        let op = t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "a" },
                "body": { "kind": "edit_file", "path": "a", "blobOid": blob, "baseBlobOid": base },
                "causalDeps": [first], "declaredPurpose": "p", "lamport": n, "createdAt": "t" }),
            Some(key),
        );
        (op, blob)
    };
    let mine: Vec<(String, String)> = (0..10).map(|n| edit("ai:a", &t.ai, 2 * n)).collect();
    let theirs = edit("ai:b", &other, 25).0;
    let look = || {
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        assert_eq!(fold.unmerged, []);
        let aside = fold.set_aside.into_iter().map(|a| a.operation);
        (content(&t, "a"), aside.collect::<Vec<_>>(), fold.reduction)
    };
    let before = look();
    assert_eq!(before.1, [mine[8].0.clone(), mine[9].0.clone()]);
    assert_eq!(before.0.lines().filter(|l| *l == "ai:a").count(), 8);
    assert!(before.0.contains("ai:b"));
    for op in &before.1 {
        assert!(!before.2.head_ops.contains(op));
    }
    assert!(before.2.head_ops.contains(&theirs));

    let checkpoint = advance(&t);
    assert_eq!(look(), before);
    assert_eq!(t.head(), Some(checkpoint));
    t.r.store.pack().unwrap();
    assert_eq!(look(), before);
    redact(&t, &mine[9].1, &admin);
    assert_eq!(look(), before);
    // More of the same person changes nothing about what is settled, nor does it if their key goes.
    edit("ai:a", &t.ai, 21);
    let after = look();
    assert_eq!((&after.0, after.1.len()), (&before.0, 3));
    t.r.revoke("ai:a", "proposer", &t.ai);
    let after = look();
    assert_eq!((after.0, after.1.len()), (before.0, 0));
}

#[test]
fn whoever_promoted_an_operation_does_not_make_its_lines_win() {
    for before in [true, false] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let [theirs, _] = overlap(&t, &json!({}));
        let ours = "ours\n";
        assert_eq!(content(&t, "a"), ours);
        let pass = || t.result(&theirs, "human:r", Some(&t.reviewer), json!({}));
        if before {
            pass();
        }
        advance(&t);
        assert_eq!(content(&t, "a"), ours, "{before}");
        pass();
        assert_eq!(content(&t, "a"), ours, "{before}");
        // Somebody else does.
        t.result(&theirs, "ci:x", Some(&t.ci), json!({}));
        assert_ne!(content(&t, "a"), ours, "{before}");
    }
}

#[test]
fn lines_of_operations_that_a_decision_picked_stay() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let both = overlap(&t, &json!({ "changesBehavior": true }));
    let other = t.r.member("human:s", "reviewer");
    let decision = json!({ "type": "decision", "conflictId": "c", "chosenOps": both,
        "rejectedOps": [], "decidedBy": { "kind": "human", "id": "human:s" }, "reason": "r",
        "createdAt": "t" });
    t.r.put(decision, Some(&other));
    assert_eq!(content(&t, "a"), "ours\n");
    advance(&t);
    assert_eq!(content(&t, "a"), "ours\n");
    t.result(&both[0], "human:r", Some(&t.reviewer), json!({}));
    assert_eq!(content(&t, "a"), "ours\n");
    t.result(&both[0], "ci:x", Some(&t.ci), json!({}));
    assert_eq!(content(&t, "a"), "theirs\n");
}

#[test]
fn whoever_promoted_an_operation_does_not_make_its_file_win() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let op = t.r.write("a", "human:out", None, json!({}));
    t.r.promote(&op, "human:r", &t.reviewer);
    advance(&t);
    let other = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
    let status = || {
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        [&op, &other].map(|o| fold.reduction.statuses[o].clone())
    };
    assert_eq!(status(), [NeedsDecision, NeedsDecision]);
    t.result(&op, "human:r", Some(&t.reviewer), json!({}));
    assert_eq!(status(), [NeedsDecision, NeedsDecision]);
    t.result(&op, "ci:x", Some(&t.ci), json!({}));
    assert_eq!(status(), [Accepted, Rejected]);
}

#[test]
fn the_tree_has_to_stay_once_the_checkpoint_is_the_head() {
    for protected in [true, false] {
        let t = Team::new(json!({}));
        if !protected {
            t.unprotect();
        }
        let outside = t.r.risky("a", "human:out", None);
        t.r.promote(&outside, "human:r", &t.reviewer);
        t.result(&outside, "human:r", Some(&t.reviewer), json!({}));
        t.after("b", &[&outside], Some(&t.ai));
        assert_eq!(paths(&t), ["b"]);
        let cp = t.now();
        match t.refusal(&cp) {
            Some(Refusal::TreeAsHead { changed, .. }) => {
                assert_eq!(changed, [outside.clone()].into_iter().collect());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(t.code(&t.now()), "tree_as_head");
        t.result(&outside, "ci:x", Some(&t.ci), json!({}));
        assert_eq!(t.code(&cp), "tree");
        assert_eq!(t.refusal(&t.now()), None);
        assert_eq!(paths(&t), ["a", "b"]);
    }
}

#[test]
fn the_head_does_not_go_back() {
    for protected in [true, false] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        if !protected {
            t.unprotect();
        }
        t.write("a");
        let first = advance(&t);
        let gone = t.r.member("ai:g", "proposer");
        let second = t.r.write("b", "ai:g", Some(&gone), json!({}));
        // One that was approved, but never was the head.
        let between = t.now();
        t.approve(&between, "human:m", Some(&t.maintainer), "approve", "1");
        let third = t.write("c");
        let top = advance(&t);
        let lost = |ops: &[&String]| {
            let mut ops: Vec<String> = ops.iter().map(|o| (*o).clone()).collect();
            ops.sort();
            Some(Refusal::Rollback(ops.into_iter().collect()))
        };
        assert_eq!(t.refusal(&first), lost(&[&second, &third]));
        assert_eq!(t.refusal(&between), lost(&[&third]));
        assert_eq!(t.refusal(&top), None);
        // Whether the key of an author still counts does not matter,
        t.r.revoke("ai:g", "proposer", &gone);
        assert_eq!(t.refusal(&first), lost(&[&second, &third]));
        // nor does it help if something is not here.
        let kept = t.r.store.get(&third).unwrap();
        t.r.store.delete_object(&third).unwrap();
        assert_eq!(t.refusal(&between), lost(&[&third]));
        t.r.store.put(&kept).unwrap();

        t.r.protection(json!({ "requiredApprovals": 1, "allowForcePush": true }));
        assert_eq!(t.refusal(&between), None);
        assert_eq!(t.refusal(&first), None);
    }
}

#[test]
fn what_was_built_on_something_missing_is_not_lost_in_silence() {
    let t = Team::new(json!({}));
    t.write("a");
    let first = advance(&t);
    let below = t.write("b");
    let above = t.after("c", &[&below], Some(&t.ai));
    advance(&t);
    t.r.store.delete_object(&below).unwrap();
    let mut both = [below, above];
    both.sort();
    let lost = both.into_iter().collect();
    assert_eq!(t.refusal(&first), Some(Refusal::Rollback(lost)));
}

#[test]
fn what_no_longer_counts_may_leave_the_head() {
    let decision = |t: &Team, chosen: &[&str], rejected: &[&str]| {
        let decision = json!({ "type": "decision", "conflictId": "c", "chosenOps": chosen,
            "rejectedOps": rejected, "decidedBy": { "kind": "human", "id": "human:r" },
            "reason": "r", "createdAt": "t" });
        t.r.put(decision, Some(&t.reviewer));
    };
    for protected in [true, false] {
        // Contended, and then lost to another operation.
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        if !protected {
            t.unprotect();
        }
        let op = t.write("a");
        t.write("b");
        advance(&t);
        let other = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
        advance(&t);
        assert_eq!(paths(&t), ["b"]);
        decision(&t, &[&other], &[]);
        advance(&t);
        assert_eq!(paths(&t), ["a", "b"]);
        assert_eq!(content(&t, "a"), "other");
        // Lost while it is part of the head.
        let third = t.r.write_blob("a", &t.r.blob("third"), &[], &t.ai);
        decision(&t, &[&third], &[&other, &op]);
        advance(&t);

        // Turned down.
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        if !protected {
            t.unprotect();
        }
        let op = t.write("a");
        t.write("b");
        advance(&t);
        decision(&t, &[], &[&op]);
        advance(&t);
        assert_eq!(paths(&t), ["b"]);
    }
}

#[test]
fn what_was_replaced_leaves_the_head_with_what_replaced_it() {
    for protected in [true, false] {
        for decided in [false, true] {
            let t = Team::new(json!({ "requiredApprovals": 1 }));
            if !protected {
                t.unprotect();
            }
            t.write("b");
            let below = t.write("a");
            let above = t.r.write_blob("a", &t.r.blob("above"), &[&below], &t.ai);
            advance(&t);
            let other = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
            if decided {
                decide(&t, &other);
            }
            let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
            let status = |op: &String| fold.reduction.statuses[op].clone();
            assert_eq!(status(&below), Superseded);
            let expected = if decided { Rejected } else { NeedsDecision };
            assert_eq!(status(&above), expected);
            advance(&t);
            let left: &[&str] = if decided { &["a", "b"] } else { &["b"] };
            assert_eq!(paths(&t), left);
        }
    }
}

#[test]
fn what_is_built_on_the_head_does_not_let_it_go_back() {
    for protected in [true, false] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        if !protected {
            t.unprotect();
        }
        t.write("b");
        let first = advance(&t);
        let below = t.write("a");
        advance(&t);
        // Not part of the head yet.
        t.r.write_blob("a", &t.r.blob("above"), &[&below], &t.ai);
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        assert_eq!(fold.reduction.statuses[&below], Superseded);
        let lost = [below].into_iter().collect();
        assert_eq!(t.refusal(&first), Some(Refusal::Rollback(lost)));
        advance(&t);
    }
}

/// The paths that `main` has now.
fn paths(t: &Team) -> Vec<String> {
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    fold.reduction.tree.into_keys().collect()
}

#[test]
fn what_was_finalized_stays_when_only_its_promoter_passed_it() {
    // Whether the operation is the head itself or below it, and whether it was promoted before
    // it was finalized or after.
    for (below, before) in [(false, true), (false, false), (true, true), (true, false)] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let gone = t.r.member("ai:g", "proposer");
        let op = t.r.risky("a", "ai:g", Some(&gone));
        t.result(&op, "human:r", Some(&t.reviewer), json!({}));
        if before {
            t.r.promote(&op, "human:r", &t.reviewer);
        }
        if below {
            t.after("b", &[&op], Some(&t.ai));
        }
        let finalize_now = || {
            let cp = t.now();
            t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
            assert_eq!(t.refusal(&cp), None, "{below} {before}");
        };
        finalize_now();
        let was = paths(&t);
        t.r.revoke("ai:g", "proposer", &gone);
        t.r.promote(&op, "human:r", &t.reviewer);
        assert_eq!(paths(&t), was, "{below} {before}");
        // Whether there is a protection makes no difference.
        let rules = t.r.store.get_ref("protection:main").unwrap().unwrap();
        t.unprotect();
        assert_eq!(paths(&t), was, "{below} {before}");
        t.r.store.set_ref("protection:main", &rules).unwrap();

        t.write("c");
        finalize_now();
        assert_eq!(paths(&t), [was, vec!["c".to_owned()]].concat());
    }
}

#[test]
fn new_operations_that_no_member_signed_have_to_be_accepted() {
    let rules = [
        json!({ "requiredApprovals": 1 }),
        json!({ "requireOwnerApproval": true }),
        json!({ "requiredChecks": ["lint"] }),
    ];
    for rules in rules {
        for decided in [false, true] {
            let t = Team::new(rules.clone());
            let outside = t.r.risky("a", "human:out", None);
            t.r.promote(&outside, "human:r", &t.reviewer);
            let top = t.after("b", &[&outside], Some(&t.ai));
            t.result(&top, "ci:x", Some(&t.ci), json!({ "kind": "lint" }));
            let approved = |by: &str, key: &Keypair| {
                let cp = t.now();
                t.approve(&cp, by, Some(key), "approve", "1");
                t.refusal(&cp)
            };
            let unaccepted = Refusal::Unaccepted([outside.clone()].into_iter().collect());
            assert_eq!(unaccepted.code(), "unaccepted");
            assert_eq!(approved("human:m", &t.maintainer), Some(unaccepted.clone()));

            // The word of whoever promoted it does not change that.
            t.result(&outside, "human:r", Some(&t.reviewer), json!({}));
            assert_eq!(approved("human:r", &t.reviewer), Some(unaccepted));
            assert_eq!(paths(&t), ["b"]);
            if decided {
                // Picked by a decision it is in the tree, for others to approve.
                decide(&t, &outside);
                if rules.get("requiredChecks").is_none() {
                    let code = approved("human:r", &t.reviewer).map(|r| r.code());
                    let needs = ["approvals", "owner_approval"];
                    assert!(code.is_some_and(|c| needs.contains(&c)), "{code:?}");
                }
            } else {
                t.result(&outside, "ci:x", Some(&t.ci), json!({}));
            }
            assert_eq!(paths(&t), ["a", "b"]);
            assert_eq!(approved("human:m", &t.maintainer), None);
        }
    }
}

#[test]
fn which_operations_have_to_be_accepted() {
    // One that a later operation superseded is fine.
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let outside = t.r.risky("a", "human:out", None);
    t.r.promote(&outside, "human:r", &t.reviewer);
    t.after("a", &[&outside], Some(&t.ai));
    let cp = t.now();
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);

    // One that a member signed is not looked at, nor is any if nothing is asked for.
    for (rules, signed) in [
        (json!({ "requiredApprovals": 1 }), true),
        (json!({}), false),
    ] {
        let t = Team::new(rules);
        let op = t.r.risky("a", "ai:a", signed.then_some(&t.ai));
        t.r.promote(&op, "human:r", &t.reviewer);
        t.after("b", &[&op], Some(&t.ai));
        let cp = t.now();
        t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
        assert_eq!(t.refusal(&cp), None);

        // What is part of the head is not asked about again.
        t.r.revoke("ai:a", "proposer", &t.ai);
        t.r.protection(json!({ "requiredApprovals": 1 }));
        t.r.write("c", "ci:x", Some(&t.ci), json!({}));
        let cp = t.now();
        t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
        assert_eq!(t.refusal(&cp), None);
    }
}

#[test]
fn what_waits_for_its_content_holds_up_only_what_needs_it() {
    let t = Team::new(json!({}));
    let first = t.write("a");
    let blob = t.r.blob("late");
    let late = t.r.write_blob("late", &blob, &[], &t.ai);
    t.r.store.delete_object(&blob).unwrap();
    let fold = || fold_view(&t.r.store, "main", &FoldOptions::default());
    assert_eq!(fold().unwrap().pending, std::slice::from_ref(&late));
    assert_eq!(t.refusal(&t.now()), None);
    let hash = t.r.tree_hash();
    let refused = t.refusal(&t.r.checkpoint(&[&first, &late], &hash)).unwrap();
    assert_eq!(refused.code(), "missing_contents");

    // Once it is part of a head, also that of another view, it is not left out in silence.
    t.view("other");
    let head = t.r.checkpoint(&[&late], &hash);
    t.r.store.set_ref("head:other", &head).unwrap();
    assert!(matches!(fold(), Err(RepoError::Content { operation, .. }) if operation == late));
}

/// A decision of `by`, signed with `key`.
fn decision(by: &str, chosen: &[&String], rejected: &[&String]) -> Json {
    json!({ "type": "decision", "conflictId": "c", "chosenOps": chosen, "rejectedOps": rejected,
        "decidedBy": { "kind": "human", "id": by }, "reason": "r", "createdAt": "t" })
}

/// What becomes of `main` as it is now if only `by` approves it.
fn approved_by(t: &Team, by: &str, key: &Keypair) -> &'static str {
    let cp = t.now();
    t.approve(&cp, by, Some(key), "approve", "1");
    t.code(&cp)
}

#[test]
fn what_is_in_the_tree_is_in_the_history() {
    // Another file, and another content of the same file.
    for path in ["b", "a"] {
        let t = Team::new(json!({}));
        let first = t.write("a");
        t.r.write_blob(path, &t.r.blob("new"), &[&first], &t.ai);
        let cp = t.r.checkpoint(&[&first], &t.r.tree_hash());
        assert_eq!(t.code(&cp), "tree", "{path}");
        assert_eq!(t.refusal(&t.now()), None);
    }

    // One that a decision picked.
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let base = t.write("b");
    t.write("a");
    let own = t.r.blob("own");
    let own = t.r.write_blob("a", &own, &[], &t.ai);
    t.r.put(decision("human:r", &[&own], &[]), Some(&t.reviewer));
    let cp = t.r.checkpoint(&[&base], &t.r.tree_hash());
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    assert_eq!(t.code(&cp), "tree");
}

fn weakened(t: &Team) -> Vec<String> {
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    fold.weakened.first
}

#[test]
fn files_of_the_head_do_not_change_because_a_key_is_revoked() {
    for protected in [true, false] {
        for by_decision in [false, true] {
            let t = Team::new(json!({}));
            if !protected {
                t.unprotect();
            }
            let gone = t.r.member("ci:g", "proposer");
            let op = t.r.risky("a", "ai:a", Some(&t.ai));
            t.result(&op, "ci:g", Some(&gone), json!({}));
            t.write("b");
            assert_eq!(t.refusal(&t.now()), None);
            assert!(weakened(&t).is_empty());
            t.r.revoke("ci:g", "proposer", &gone);
            assert_eq!(paths(&t), ["b"]);
            assert_eq!(weakened(&t), std::slice::from_ref(&op));
            t.write("c");
            let expected = Refusal::Weakened([op.clone()].into_iter().collect());
            assert_eq!(expected.code(), "weakened");
            assert_eq!(t.refusal(&t.now()), Some(expected));
            if by_decision {
                decide(&t, &op);
            } else {
                t.result(&op, "ci:x", Some(&t.ci), json!({}));
            }
            assert!(weakened(&t).is_empty());
            assert_eq!(t.refusal(&t.now()), None);
            assert_eq!(paths(&t), ["a", "b", "c"]);
        }
    }
}

#[test]
fn what_a_rule_demands_of_the_head_stays_whatever_the_result() {
    for demanded in ["fail", "partial", "pass"] {
        let t = Team::new(json!({}));
        let policy = json!({ "type": "policy", "version": "v", "createdAt": "t",
            "actorTrust": ["ai_agent", "ci_bot", "human"],
            "rules": [{ "name": "n", "when": { "changesBehavior": true },
                "effect": { "type": "require_evidence", "evidence": "lint",
                    "result": demanded } }] });
        let policy = t.r.put(policy, None);
        t.r.store.set_ref("policy", &policy).unwrap();
        let gone = t.r.member("ci:g", "proposer");
        let op = t.r.risky("a", "ai:a", Some(&t.ai));
        let report = |by: &str, key: &Keypair, kind: &str, result: &str| {
            t.result(
                &op,
                by,
                Some(key),
                json!({ "kind": kind, "result": result }),
            );
        };
        report("ci:g", &gone, "lint", demanded);
        t.write("b");
        assert_eq!(t.refusal(&t.now()), None);
        assert_eq!(paths(&t), ["a", "b"], "{demanded}");
        t.r.revoke("ci:g", "proposer", &gone);
        assert_eq!(paths(&t), ["b"], "{demanded}");
        assert_eq!(weakened(&t), std::slice::from_ref(&op), "{demanded}");
        assert_eq!(t.code(&t.now()), "weakened", "{demanded}");
        // Neither another result nor another kind stands in for it.
        let other = if demanded == "pass" { "fail" } else { "pass" };
        report("ci:x", &t.ci, "lint", other);
        report("ci:x", &t.ci, "unit_test", demanded);
        assert_eq!(weakened(&t), std::slice::from_ref(&op), "{demanded}");
        report("ci:x", &t.ci, "lint", demanded);
        assert!(weakened(&t).is_empty(), "{demanded}");
        assert_eq!(t.refusal(&t.now()), None);
        assert_eq!(paths(&t), ["a", "b"], "{demanded}");
    }
}

#[test]
fn a_rule_that_demands_two_results_is_not_met_by_one_of_them() {
    for (gone_says, stays) in [("pass", "fail"), ("fail", "pass")] {
        let t = Team::new(json!({}));
        let rule = |result: &str| {
            json!({ "name": result, "when": { "changesBehavior": true },
                "effect": { "type": "require_evidence", "evidence": "lint", "result": result } })
        };
        let policy = json!({ "type": "policy", "version": "v", "createdAt": "t",
            "actorTrust": ["ai_agent", "ci_bot", "human"],
            "rules": [rule("pass"), rule("fail")] });
        let policy = t.r.put(policy, None);
        t.r.store.set_ref("policy", &policy).unwrap();
        let gone = t.r.member("ci:g", "proposer");
        let op = t.r.risky("a", "ai:a", Some(&t.ai));
        // The author stands as high as possible anyway.
        for n in 0..4 {
            let more = json!({ "kind": "other", "createdAt": n.to_string() });
            t.result(&op, "ci:x", Some(&t.ci), more);
        }
        let lint = |result: &str| json!({ "kind": "lint", "result": result });
        t.result(&op, "ci:x", Some(&t.ci), lint(stays));
        t.result(&op, "ci:g", Some(&gone), lint(gone_says));
        t.write("b");
        assert_eq!(t.refusal(&t.now()), None);
        assert_eq!(paths(&t), ["a", "b"], "{gone_says}");
        t.r.revoke("ci:g", "proposer", &gone);
        assert_eq!(paths(&t), ["b"], "{gone_says}");
        assert_eq!(weakened(&t), std::slice::from_ref(&op), "{gone_says}");
    }
}

#[test]
fn lines_of_the_head_do_not_change_because_a_key_is_revoked() {
    let t = Team::new(json!({}));
    let gone = t.r.member("ci:g", "proposer");
    let [theirs, _] = overlap(&t, &json!({}));
    t.result(&theirs, "ci:g", Some(&gone), json!({}));
    assert_eq!(content(&t, "a"), "theirs\n");
    assert_eq!(t.refusal(&t.now()), None);
    t.r.revoke("ci:g", "proposer", &gone);
    assert_eq!(content(&t, "a"), "ours\n");
    assert_eq!(weakened(&t), std::slice::from_ref(&theirs));
    assert_eq!(t.code(&t.now()), "weakened");
    t.result(&theirs, "ci:x", Some(&t.ci), json!({}));
    assert!(weakened(&t).is_empty());
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn another_pass_settles_lines_only_if_they_stay() {
    let t = Team::new(json!({}));
    let gone = t.r.member("ci:g", "proposer");
    let [theirs, ours] = overlap(&t, &json!({}));
    for op in [&theirs, &ours] {
        t.result(op, "ci:x", Some(&t.ci), json!({}));
    }
    t.result(&theirs, "ci:g", Some(&gone), json!({}));
    assert_eq!(content(&t, "a"), "theirs\n");
    assert_eq!(t.refusal(&t.now()), None);
    t.r.revoke("ci:g", "proposer", &gone);
    assert_eq!(content(&t, "a"), "ours\n");
    assert_eq!(weakened(&t), std::slice::from_ref(&theirs));
    assert_eq!(t.code(&t.now()), "weakened");
    t.result(&theirs, "ci:x", Some(&t.ci), json!({ "createdAt": "2" }));
    assert_eq!(content(&t, "a"), "theirs\n");
    assert!(weakened(&t).is_empty());
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn a_decision_settles_lines_that_a_revoked_key_had_passed() {
    let t = Team::new(json!({}));
    let gone = t.r.member("ci:g", "proposer");
    let [theirs, ours] = overlap(&t, &json!({}));
    t.result(&theirs, "ci:g", Some(&gone), json!({}));
    assert_eq!(t.refusal(&t.now()), None);
    t.r.revoke("ci:g", "proposer", &gone);
    assert_eq!(t.code(&t.now()), "weakened");
    // Picking both leaves it open whose lines win.
    t.r.put(
        decision("human:r", &[&theirs, &ours], &[]),
        Some(&t.reviewer),
    );
    assert!(weakened(&t).is_empty());
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn a_revoked_key_that_changed_no_file_is_no_matter() {
    let t = Team::new(json!({}));
    let gone = t.r.member("ci:g", "proposer");
    let op = t.write("a");
    t.result(&op, "ci:g", Some(&gone), json!({}));
    assert_eq!(t.refusal(&t.now()), None);
    // Nor is one about what is not part of the head.
    let new = t.r.risky("b", "ai:a", Some(&t.ai));
    t.result(&new, "ci:g", Some(&gone), json!({}));
    t.r.revoke("ci:g", "proposer", &gone);
    assert!(weakened(&t).is_empty());
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn whoever_decides_against_the_head_does_not_approve_that() {
    // Whether the decision names what is part of the head, or only what replaces it.
    for named in [true, false] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        t.write("b");
        let old = t.write("a");
        advance(&t);
        let new = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
        let rejected: &[&String] = if named { &[&old] } else { &[] };
        t.r.put(decision("human:r", &[&new], rejected), Some(&t.reviewer));
        assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
        assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
        // That is settled now.
        t.write("c");
        assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
    }

    // One about new operations only makes nobody an author.
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("b");
    advance(&t);
    let [one, other] = ["one", "other"].map(|c| t.r.write_blob("a", &t.r.blob(c), &[], &t.ai));
    t.r.put(decision("human:r", &[&one], &[&other]), Some(&t.reviewer));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn a_decision_that_changes_the_files_of_the_head_is_approved_by_somebody_else() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let op = t.r.risky("a", "ai:a", Some(&t.ai));
    t.after("b", &[&op], Some(&t.ai));
    advance(&t);
    assert_eq!(paths(&t), ["b"]);
    t.r.put(decision("human:r", &[&op], &[]), Some(&t.reviewer));
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
}

#[test]
fn what_somebody_said_about_many_files_is_looked_at_together() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let other = t.r.member("ai:b", "proposer");
    let of = |by: &str, key: &Keypair, path: &str, risky: bool| {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": t.r.blob(by) },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": { "changesBehavior": risky } }),
            Some(key),
        )
    };
    let first = of("ai:a", &t.ai, "f", false);
    let second = of("ai:b", &other, "f", false);
    // These lack a test, so they are not accepted either way.
    let more = |by: &str, key: &Keypair| -> Vec<String> {
        let paths = (0..3).map(|n| format!("{by}{n}"));
        paths.map(|path| of(by, key, &path, true)).collect()
    };
    let (own, others) = (more("ai:a", &t.ai), more("ai:b", &other));
    let all = [&first, &second].into_iter().chain(&own).chain(&others);
    let all: Vec<&str> = all.map(String::as_str).collect();
    t.after("kept", &all, Some(&t.ai));
    for by in ["ci:x", "human:m"] {
        let key = if by == "ci:x" { &t.ci } else { &t.maintainer };
        t.result(&first, by, Some(key), json!({ "kind": "lint" }));
    }
    let status = |op: &String| {
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        fold.reduction.statuses[op].clone()
    };
    let reject = |ops: &[String]| {
        for op in ops {
            t.r.put(decision("human:r", &[], &[op]), Some(&t.reviewer));
        }
    };
    reject(&own);
    assert_eq!(status(&second), Accepted);
    advance(&t);
    reject(&others);
    assert_eq!(status(&first), Accepted);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "ci:x", &t.ci), "approvals");
    let third = t.r.member("human:z", "reviewer");
    assert_eq!(approved_by(&t, "human:z", &third), "finalized");
}

#[test]
fn whoever_contends_with_the_head_does_not_approve_that_it_goes() {
    let rename = json!({ "kind": "rename_file", "fromPath": "z", "path": "a" });
    for (renamed, promoted) in [(false, false), (true, false), (false, true)] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        t.write("b");
        let old = t.write("a");
        advance(&t);
        let body = match renamed {
            true => rename.clone(),
            false => json!({ "kind": "put_file", "path": "a", "blobOid": t.r.blob("other") }),
        };
        let by = if promoted { "human:out" } else { "human:r" };
        let op = t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "human", "id": by },
                "target": { "entityKind": "file", "entityId": "a" }, "body": body,
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            (!promoted).then_some(&t.reviewer),
        );
        if promoted {
            t.r.promote(&op, "human:r", &t.reviewer);
        }
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        assert_ne!(fold.reduction.statuses[&old], Accepted);
        let own = approved_by(&t, "human:r", &t.reviewer);
        assert_eq!(own, "approvals", "{renamed} {promoted}");
        let other = approved_by(&t, "human:m", &t.maintainer);
        assert_eq!(other, "finalized", "{renamed} {promoted}");
    }
}

/// Write `path` as `by`, signed with `key`.
fn write_as(t: &Team, path: &str, content: &str, by: &str, key: Option<&Keypair>) -> String {
    t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": "human", "id": by },
            "target": { "entityKind": "file", "entityId": path },
            "body": { "kind": "put_file", "path": path, "blobOid": t.r.blob(content) },
            "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
        key,
    )
}

#[test]
fn whoever_contends_with_the_head_and_is_not_picked_does_not_approve_either() {
    for promoted in [false, true] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let writer = t.r.member("human:w", "reviewer");
        t.write("b");
        let old = write_as(&t, "a", "old", "human:w", Some(&writer));
        advance(&t);
        let new = if promoted {
            let new = write_as(&t, "a", "new", "human:out", None);
            t.r.promote(&new, "human:r", &t.reviewer);
            new
        } else {
            write_as(&t, "a", "new", "human:r", Some(&t.reviewer))
        };
        let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
        assert_eq!(fold.reduction.statuses[&old], NeedsDecision);
        assert_eq!(fold.reduction.statuses[&new], NeedsDecision);
        assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
        assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
    }
}

#[test]
fn whoever_contends_about_another_file_may_approve() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let writer = t.r.member("human:w", "reviewer");
    t.write("b");
    let old = write_as(&t, "a", "old", "human:w", Some(&writer));
    advance(&t);
    write_as(&t, "a", "new", "human:m", Some(&t.maintainer));
    write_as(&t, "c", "one", "human:w", Some(&writer));
    let other = write_as(&t, "c", "two", "human:r", Some(&t.reviewer));
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_ne!(fold.reduction.statuses[&old], Accepted);
    assert_eq!(fold.reduction.statuses[&other], NeedsDecision);
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "approvals");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn a_decision_that_is_not_read_matters_for_what_the_head_loses() {
    let t = Team::new(json!({}));
    t.write("b");
    let old = t.write("a");
    assert_eq!(t.refusal(&t.now()), None);
    write_as(&t, "a", "new", "human:r", Some(&t.reviewer));
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_ne!(fold.reduction.statuses[&old], Accepted);
    let cp = t.now();
    let unread = decision("human:r", &[&old], &[]);
    let unread = t.r.put_deep(unread, Some(&t.reviewer));
    let verdict = t.try_as("human:m", &t.maintainer, &cp);
    assert!(is_unread(&t, verdict, &unread));
}

#[test]
fn whoever_passed_what_they_promoted_does_not_approve_that_it_appears() {
    let t = Team::new(json!({}));
    let outside = t.r.risky("a", "human:out", None);
    t.r.promote(&outside, "human:r", &t.reviewer);
    t.after("b", &[&outside], Some(&t.ai));
    assert_eq!(t.refusal(&t.now()), None);
    assert_eq!(paths(&t), ["b"]);
    t.result(&outside, "human:r", Some(&t.reviewer), json!({}));
    assert_eq!(paths(&t), ["a", "b"]);
    t.r.protection(json!({ "requiredApprovals": 1 }));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
}

/// What the maintainer gets who keeps the history of the head but takes the files of the view as
/// it is now, if only `by` approves it.
fn same_history_approved_by(t: &Team, by: &str, key: &Keypair) -> &'static str {
    let head = t.r.store.get(&t.head().unwrap()).unwrap();
    let head = serde_json::to_value(&head).unwrap();
    let ops: Vec<&str> = head["headOps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o.as_str().unwrap())
        .collect();
    let cp = t.r.checkpoint(&ops, &t.r.tree_hash());
    t.approve(&cp, by, Some(key), "approve", "1");
    t.code(&cp)
}

#[test]
fn whoever_contends_with_a_head_that_stays_in_the_history_does_not_approve_either() {
    let base = |t: &Team| t.r.blob("base");
    let bodies = |t: &Team| {
        [
            json!({ "kind": "put_file", "path": "a", "blobOid": t.r.blob("other") }),
            json!({ "kind": "delete_file", "path": "a" }),
            json!({ "kind": "rename_file", "fromPath": "z", "path": "a" }),
            json!({ "kind": "rename_file", "fromPath": "a", "path": "z" }),
            json!({ "kind": "edit_file", "path": "a", "blobOid": t.r.blob("more"),
                "baseBlobOid": base(t) }),
        ]
    };
    for n in 0..5 {
        for promoted in [false, true] {
            let t = Team::new(json!({ "requiredApprovals": 1 }));
            let writer = t.r.member("human:w", "reviewer");
            t.write("b");
            let old = write_as(&t, "a", "old", "human:w", Some(&writer));
            advance(&t);
            let by = if promoted { "human:out" } else { "human:r" };
            let new = t.r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                    "actor": { "kind": "human", "id": by },
                    "target": { "entityKind": "file", "entityId": "a" }, "body": bodies(&t)[n],
                    "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
                (!promoted).then_some(&t.reviewer),
            );
            if promoted {
                t.r.promote(&new, "human:r", &t.reviewer);
            }
            let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
            assert_eq!(fold.reduction.statuses[&old], NeedsDecision);
            let own = same_history_approved_by(&t, "human:r", &t.reviewer);
            assert_eq!(own, "approvals", "{n} {promoted}");
            let other = same_history_approved_by(&t, "human:m", &t.maintainer);
            assert_eq!(other, "finalized", "{n} {promoted}");
        }
    }
}

#[test]
fn whoever_decides_against_a_head_that_stays_in_the_history_does_not_approve_that() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("b");
    t.write("a");
    advance(&t);
    let new = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
    t.r.put(decision("human:r", &[], &[&new]), Some(&t.reviewer));
    assert_eq!(
        same_history_approved_by(&t, "human:r", &t.reviewer),
        "finalized"
    );
    let other = t.r.write_blob("a", &t.r.blob("third"), &[], &t.ai);
    assert_eq!(paths(&t), ["b"]);
    assert_eq!(
        same_history_approved_by(&t, "human:r", &t.reviewer),
        "approvals"
    );
    t.r.put(decision("human:m", &[], &[&other]), Some(&t.maintainer));
    assert_eq!(paths(&t), ["a", "b"]);
}

#[test]
fn what_the_head_was_without_already_makes_nobody_an_author() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let old = t.write("a");
    t.after("b", &[&old], Some(&t.ai));
    t.r.put(decision("human:r", &[], &[&old]), Some(&t.reviewer));
    advance(&t);
    assert_eq!(paths(&t), ["b"]);
    // Something new is contended, so that it takes the whole view.
    let head = t.r.store.get(&t.head().unwrap()).unwrap();
    let head = serde_json::to_value(&head).unwrap();
    let below = head["headOps"][0].as_str().unwrap();
    let [one, _] = ["one", "two"].map(|c| t.r.write_blob("c", &t.r.blob(c), &[], &t.ai));
    let cp = t.r.checkpoint(&[below, &one], &t.r.tree_hash());
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    assert_eq!(t.code(&cp), "finalized");
}

#[test]
fn whoever_decided_about_what_was_replaced_in_the_head_may_approve() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let first = t.write("d");
    t.r.write_blob("d", &t.r.blob("later"), &[&first], &t.ai);
    t.r.put(decision("human:w", &[&first], &[]), Some(&second));
    write_as(&t, "a", "old", "human:w", Some(&second));
    advance(&t);
    write_as(&t, "a", "new", "human:r", Some(&t.reviewer));
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_eq!(fold.reduction.statuses[&first], Superseded);
    assert_eq!(
        same_history_approved_by(&t, "human:r", &t.reviewer),
        "approvals"
    );
    assert_eq!(
        same_history_approved_by(&t, "human:w", &second),
        "finalized"
    );
}

/// A head that is without the file `a`, for `risky` takes a passing test or a decision.
fn without_a() -> (Team, String, Keypair) {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let risky = t.r.risky("a", "ai:a", Some(&t.ai));
    t.after("b", &[&risky], Some(&t.ai));
    (t, risky, second)
}

#[test]
fn a_decision_that_changes_nothing_makes_nobody_an_author() {
    let (t, risky, second) = without_a();
    // One that was picked but would be there anyway, one that others replaced, and one that is
    // not in the head at all.
    let [one, other] = ["one", "other"].map(|c| t.r.write_blob("c", &t.r.blob(c), &[], &t.ai));
    t.r.put(decision("human:w", &[&one], &[&other]), Some(&second));
    let first = t.write("d");
    t.r.write_blob("d", &t.r.blob("later"), &[&first], &t.ai);
    t.r.put(decision("human:w", &[&first], &[]), Some(&second));
    advance(&t);
    t.r.put(decision("human:r", &[&risky], &[]), Some(&t.reviewer));
    assert_eq!(paths(&t), ["a", "b", "c", "d"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn nobody_approves_what_they_decided_because_others_decided_the_same() {
    let (t, risky, second) = without_a();
    advance(&t);
    t.r.put(decision("human:r", &[&risky], &[]), Some(&t.reviewer));
    t.r.put(decision("human:w", &[&risky], &[]), Some(&second));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");

    // One picks an operation, and the other one rejects what contends with it.
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let [one, other] = ["one", "other"].map(|c| t.r.write_blob("a", &t.r.blob(c), &[], &t.ai));
    t.after("b", &[&one, &other], Some(&t.ai));
    advance(&t);
    assert_eq!(paths(&t), ["b"]);
    t.r.put(decision("human:r", &[&one], &[]), Some(&t.reviewer));
    t.r.put(decision("human:w", &[], &[&other]), Some(&second));
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
}

#[test]
fn whoever_rejects_what_somebody_picked_does_not_approve_that() {
    for all in [true, false] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let [one, other] = ["one", "other"].map(|c| t.r.write_blob("a", &t.r.blob(c), &[], &t.ai));
        t.after("b", &[&one, &other], Some(&t.ai));
        t.r.put(decision("human:w", &[&one], &[]), Some(&second));
        advance(&t);
        assert_eq!(paths(&t), ["a", "b"]);
        let rejected: &[&String] = if all { &[&one, &other] } else { &[&one] };
        let mut later = decision("human:r", &[], rejected);
        later["createdAt"] = json!("u");
        t.r.put(later, Some(&t.reviewer));
        assert_eq!(paths(&t).len(), if all { 1 } else { 2 });
        assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
        assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
    }
}

#[test]
fn whoever_passes_what_changes_the_files_of_the_head_does_not_approve_that() {
    // Alone, together with somebody else, and with a decision besides.
    for case in 0..4 {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let (w, v) = (
            t.r.member("human:w", "reviewer"),
            t.r.member("human:v", "reviewer"),
        );
        let [theirs, _] = overlap(&t, &json!({}));
        advance(&t);
        assert_eq!(content(&t, "a"), "ours\n");
        t.result(&theirs, "human:w", Some(&w), json!({}));
        match case {
            0 => (),
            1 => _ = t.result(&theirs, "human:v", Some(&v), json!({})),
            2 => _ = t.result(&theirs, "human:v", Some(&v), json!({ "kind": "e2e_test" })),
            _ => _ = t.r.put(decision("human:w", &[&theirs], &[]), Some(&w)),
        }
        assert_eq!(content(&t, "a"), "theirs\n");
        assert_eq!(approved_by(&t, "human:w", &w), "approvals", "{case}");
        let expected = match case {
            1 | 2 => "approvals",
            _ => "finalized",
        };
        assert_eq!(approved_by(&t, "human:v", &v), expected, "{case}");
        if expected == "approvals" {
            assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
        }
    }
}

#[test]
fn a_pass_and_a_decision_that_come_down_to_the_same_are_both_answered_for() {
    let (t, risky, second) = without_a();
    advance(&t);
    t.r.put(decision("human:r", &[&risky], &[]), Some(&t.reviewer));
    t.result(&risky, "human:w", Some(&second), json!({}));
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");

    // The same person said both, and neither would be missed by itself.
    let (t, risky, second) = without_a();
    advance(&t);
    t.r.put(decision("human:w", &[&risky], &[]), Some(&second));
    t.result(&risky, "human:w", Some(&second), json!({}));
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn whoever_checks_a_view_may_have_passed_what_changes_its_head() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let risky = t.r.risky("a", "ai:a", Some(&t.ai));
    let above = t.after("b", &[&risky], Some(&t.ai));
    advance(&t);
    assert_eq!(paths(&t), ["b"]);
    t.r.protection(json!({ "requiredApprovals": 1, "requiredChecks": ["unit_test"] }));
    t.result(&risky, "ci:x", Some(&t.ci), json!({}));
    t.result(&above, "ci:x", Some(&t.ci), json!({}));
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");

    // A pass that changes nothing keeps nobody from approving.
    let new = t.write("c");
    t.result(&new, "human:r", Some(&t.reviewer), json!({}));
    t.result(&above, "human:r", Some(&t.reviewer), json!({}));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn whoever_passed_what_others_rejected_may_approve() {
    let (t, risky, second) = without_a();
    let [one, other] = ["one", "other"].map(|c| t.r.write_blob("c", &t.r.blob(c), &[], &t.ai));
    t.after("d", &[&one, &other], Some(&t.ai));
    advance(&t);
    t.r.put(decision("human:r", &[&risky], &[&one]), Some(&t.reviewer));
    t.r.put(decision("human:m", &[], &[&other]), Some(&t.maintainer));
    t.result(&one, "human:w", Some(&second), json!({}));
    assert_eq!(paths(&t), ["a", "b", "d"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn a_view_that_shows_more_than_what_is_accepted_has_no_head() {
    let t = Team::new(json!({}));
    t.write("a");
    let shows = |statuses: Json| {
        let view = json!({ "type": "view", "name": "main", "baseViewOid": null, "createdAt": "t",
            "query": { "includeStatuses": statuses } });
        let oid = t.r.put(view, None);
        t.r.store.set_ref("view:main", &oid).unwrap();
    };
    for statuses in [json!(["accepted", "needs_decision"]), json!([])] {
        shows(statuses);
        assert_eq!(t.code(&t.now()), "statuses");
    }
    shows(json!(["accepted"]));
    assert_eq!(t.code(&t.now()), "finalized");
}

#[test]
fn the_head_of_another_view_that_is_not_read_stops_no_fold() {
    let t = Team::new(json!({}));
    let gone = t.r.member("ai:a", "proposer");
    let old = t.r.risky("a", "ai:a", Some(&gone));
    let ci = t.r.member("ci:g", "proposer");
    t.result(&old, "ci:g", Some(&ci), json!({}));
    assert_eq!(t.code(&t.now()), "finalized");
    // Not in this view, so it is only followed.
    let other = t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(), "line": "x",
            "actor": { "kind": "ai_agent", "id": "ai:a" },
            "target": { "entityKind": "file", "entityId": "z" },
            "body": { "kind": "put_file", "path": "z", "blobOid": t.r.blob("z") },
            "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
        Some(&t.ai),
    );
    let checkpoint = t.r.checkpoint(&[&other], "h");
    t.r.store.set_ref("head:other", &checkpoint).unwrap();
    t.r.revoke("ai:a", "proposer", &gone);
    t.r.revoke("ci:g", "proposer", &ci);
    let sound = t.now();
    t.r.put_raw(&other, b"{");
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_eq!(fold.absent_elsewhere.first[0].oid, other);
    assert_eq!(fold.weakened.first, [old]);
    // But nothing becomes a head by that.
    let verdict = t.try_as("human:m", &t.maintainer, &sound);
    assert!(verdict.is_err(), "{verdict:?}");
}

#[test]
fn whoever_overrules_a_decision_does_not_approve_that_but_who_was_overruled_may() {
    for by in ["human:r", "human:w", "human:v"] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let (w, v) = (
            t.r.member("human:w", "reviewer"),
            t.r.member("human:v", "reviewer"),
        );
        let op = t.write("a");
        t.after("b", &[&op], Some(&t.ai));
        t.r.put(decision("human:r", &[], &[&op]), Some(&t.reviewer));
        advance(&t);
        assert_eq!(paths(&t), ["b"]);
        for (name, key) in [("human:w", &w), ("human:v", &v)] {
            let mut later = decision(name, &[&op], &[]);
            later["createdAt"] = json!("u");
            t.r.put(later, Some(key));
        }
        assert_eq!(paths(&t), ["a", "b"]);
        let (key, expected) = match by {
            "human:r" => (&t.reviewer, "finalized"),
            "human:w" => (&w, "approvals"),
            _ => (&v, "approvals"),
        };
        assert_eq!(approved_by(&t, by, key), expected, "{by}");
    }
}

#[test]
fn whoever_was_overruled_is_no_author_for_what_others_picked_since() {
    let (t, risky, second) = without_a();
    let one = t.r.write_blob("c", &t.r.blob("one"), &[], &t.ai);
    let other = t.after("c", &[], Some(&t.ai));
    t.after("d", &[&one, &other], Some(&t.ai));
    t.r.put(decision("human:r", &[], &[&one]), Some(&t.reviewer));
    advance(&t);
    assert_eq!(content(&t, "c"), "c");
    let mut both = decision("human:w", &[&one, &other, &risky], &[]);
    both["createdAt"] = json!("u");
    t.r.put(both, Some(&second));
    assert_eq!(paths(&t), ["a", "b", "c", "d"]);
    assert_eq!(content(&t, "c"), "c");
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn a_decision_that_changes_whose_lines_win_counts_as_one_that_changes_the_files() {
    for author in ["ai:a", "human:out"] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        // What is decided about it no longer matters for its own file.
        let past = write_as(&t, "z", "past", author, None);
        t.r.promote(&past, "human:m", &t.maintainer);
        t.r.write_blob("z", &t.r.blob("now"), &[&past], &t.ai);
        overlap(&t, &json!({}));
        let cp = t.now();
        let other = t.r.member("human:w", "reviewer");
        t.approve(&cp, "human:w", Some(&other), "approve", "1");
        assert_eq!(t.refusal(&cp), None);
        let before = content(&t, "a");
        t.r.put(decision("human:r", &[], &[&past]), Some(&t.reviewer));
        let expected = match content(&t, "a") == before {
            true => "finalized",
            false => "approvals",
        };
        // The lines of one of the two win if both stand the same.
        assert_eq!(
            expected == "approvals",
            before
                == if author == "ai:a" {
                    "ours\n"
                } else {
                    "theirs\n"
                }
        );
        t.write("c");
        assert_eq!(
            approved_by(&t, "human:r", &t.reviewer),
            expected,
            "{author}"
        );
    }
}

/// Evidence of `ci:x` that is not read.
fn unread_result(t: &Team, ops: &[&str], key: Option<&Keypair>, fields: Json) -> String {
    let mut e = json!({ "type": "evidence", "forOps": ops, "kind": "unit_test", "result": "fail",
        "producedBy": { "kind": "ci_bot", "id": "ci:x" }, "createdAt": "2" });
    let set = e.as_object_mut().unwrap();
    set.extend(fields.as_object().unwrap().clone());
    let oid = t.r.put_deep(e, key);
    assert!(t.r.store.unread(&oid).unwrap().is_some());
    oid
}

/// A view that takes a test, with one operation that passed it.
fn tested() -> (Team, String) {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"] }));
    let op = t.write("a");
    t.result(&op, "ci:x", Some(&t.ci), json!({}));
    (t, op)
}

#[test]
fn a_failure_that_is_not_read_is_no_matter_if_it_would_not_count() {
    let (t, op) = tested();
    let agent = json!({ "producedBy": { "kind": "ai_agent", "id": "ci:x" } });
    unread_result(&t, &[&op], None, json!({}));
    unread_result(&t, &[&op], Some(&keypair()), json!({ "createdAt": "3" }));
    unread_result(&t, &["operation_0"], Some(&t.ci), json!({}));
    unread_result(&t, &[&op], Some(&t.ci), json!({ "kind": "lint" }));
    unread_result(&t, &[&op], Some(&t.ci), json!({ "treeHash": "another" }));
    unread_result(&t, &[&op], Some(&t.ci), json!({ "createdAt": "0" }));
    unread_result(&t, &[&op], Some(&t.ci), agent);
    assert_eq!(t.refusal(&t.now()), None);
}

#[test]
fn a_failure_that_is_not_read_counts_if_a_member_reported_it() {
    let many: Vec<String> = (0..2000).map(|i| format!("operation_{i:032}")).collect();
    for (first, bound) in [(true, false), (false, false), (true, true)] {
        // One for no tree counts for any, like one that names none.
        let (t, op) = tested();
        unread_result(&t, &[&op], Some(&t.ci), json!({ "treeHash": "" }));
        assert_eq!(t.code(&t.now()), "check");

        let (t, op) = tested();
        let mut ops: Vec<&str> = many.iter().map(String::as_str).collect();
        ops.insert(if first { 0 } else { ops.len() }, &op);
        let at = |time: &str, result: &str| match bound {
            true => {
                json!({ "createdAt": time, "result": result, "treeHash": t.r.tree_hash() })
            }
            false => json!({ "createdAt": time, "result": result }),
        };
        unread_result(&t, &ops, Some(&t.ci), at("2", "fail"));
        // One that is not read does not say that it passes.
        unread_result(&t, &[&op], Some(&t.ci), at("3", "pass"));
        assert_eq!(t.code(&t.now()), "check", "{first} {bound}");
        t.result(&op, "ci:x", Some(&t.ci), at("4", "pass"));
        assert_eq!(t.refusal(&t.now()), None, "{first} {bound}");
    }
}

#[test]
fn a_decision_that_is_not_read_matters_only_if_a_reviewer_made_it() {
    for chosen in [true, false] {
        for of_head in [true, false] {
            let t = Team::new(json!({}));
            let old = t.write("a");
            assert_eq!(t.refusal(&t.now()), None);
            let head = t.head();
            let new = t.after("a", &[&old], Some(&t.ai));
            let unread = |by: &str, op: &String, key: Option<&Keypair>| {
                let ops: &[&String] = &[op];
                let (yes, no) = if chosen {
                    (ops, &[][..])
                } else {
                    (&[][..], ops)
                };
                t.r.put_deep(decision(by, yes, no), key)
            };
            let elsewhere = "operation_0".to_owned();
            unread("human:r", &new, None);
            unread("ai:a", &new, Some(&t.ai));
            unread("human:m", &new, Some(&t.reviewer));
            unread("human:r", &elsewhere, Some(&t.reviewer));
            assert_eq!(t.refusal(&t.now()), None);

            let newer = t.write("b");
            let about = if of_head { &old } else { &newer };
            let other = t.r.member("human:o", "reviewer");
            let oid = unread("human:o", about, Some(&other));
            let before = t.head();
            assert_ne!(before, head);
            let verdict = t.try_as("human:m", &t.maintainer, &t.now());
            assert!(is_unread(&t, verdict, &oid), "{chosen} {of_head}");
            assert_eq!(t.head(), before);
            t.r.revoke("human:o", "reviewer", &other);
            assert_eq!(t.refusal(&t.now()), None);
        }
    }
}

#[test]
fn an_approval_counts_if_any_copy_is_signed() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("a");
    let cp = t.now();
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    let asked = t.approve(&cp, "human:r", Some(&t.reviewer), "request_changes", "1");
    t.r.store.pack().unwrap();
    let mut copy = t.r.store.get(&asked).unwrap();
    let avcs_core::Value::Obj(fields) = &mut copy else {
        panic!()
    };
    fields.remove("sig").unwrap();
    t.r.put_raw(&asked, &avcs_core::encode_cbor(&copy).unwrap());
    assert!(t.r.store.get(&asked).unwrap().get("sig").is_none());
    assert_eq!(t.code(&cp), "changes_requested");
    t.r.revoke("human:r", "reviewer", &t.reviewer);
    assert_eq!(t.refusal(&cp), None);
}

/// Write `path` as an actor of the given kind.
fn write_of(t: &Team, path: &str, content: &str, kind: &str, by: &str, key: &Keypair) -> String {
    t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": kind, "id": by },
            "target": { "entityKind": "file", "entityId": path },
            "body": { "kind": "put_file", "path": path, "blobOid": t.r.blob(content) },
            "causalDeps": [], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
        Some(key),
    )
}

/// Say something about one of two operations, and later something else.
#[derive(Clone, Copy, Debug)]
enum Say {
    Pick,
    PickOnly,
    RejectOther,
    Pass,
}

impl Say {
    /// In favor of `this` against `that`.
    fn of(self, t: &Team, by: &str, key: &Keypair, [this, that]: [&String; 2], at: &str) {
        let mut said = match self {
            Say::Pick => decision(by, &[this], &[]),
            Say::PickOnly => decision(by, &[this], &[that]),
            Say::RejectOther => decision(by, &[], &[that]),
            Say::Pass => {
                t.result(this, by, Some(key), json!({ "createdAt": at }));
                return;
            }
        };
        said["createdAt"] = json!(at);
        t.r.put(said, Some(key));
    }
}

#[test]
fn whoever_said_something_else_before_answers_for_what_counts_now() {
    use Say::{Pass, Pick, PickOnly, RejectOther};
    let cases = [
        (Pick, Pick),
        (Pick, PickOnly),
        (PickOnly, PickOnly),
        (Pick, RejectOther),
        (PickOnly, RejectOther),
        (Pass, Pass),
        (Pass, Pick),
        (Pass, RejectOther),
    ];
    for (first, then) in cases {
        // Who wrote the second one, and how often it is said.
        for (own, times) in [(false, 1), (true, 1), (false, 2)] {
            // What somebody passes of their own does not count.
            if own && matches!(then, Pass) {
                continue;
            }
            // Somebody else may say it instead.
            for same in [true, false] {
                let t = Team::new(json!({ "requiredApprovals": 1 }));
                let second = t.r.member("human:w", "reviewer");
                let one = t.r.write_blob("a", &t.r.blob("one"), &[], &t.ai);
                // It wins as long as nobody says anything.
                let (by, key) = match own {
                    true => ("human:r", &t.reviewer),
                    false => ("ci:x", &t.ci),
                };
                let other = write_of(&t, "a", "other", "ci_bot", by, key);
                t.after("b", &[&one, &other], Some(&t.ai));
                assert_eq!(content(&t, "a"), "other", "{first:?} {then:?} {own}");
                first.of(&t, "human:r", &t.reviewer, [&one, &other], "1");
                advance(&t);
                assert_eq!(content(&t, "a"), "one", "{first:?}");
                let (by, key, may, may_key) = match same {
                    true => ("human:r", &t.reviewer, "human:w", &second),
                    false => ("human:w", &second, "human:r", &t.reviewer),
                };
                for n in 0..times {
                    then.of(&t, by, key, [&other, &one], &format!("2{n}"));
                }
                let what = format!("{first:?} {then:?} {own} {times} {same}");
                // Once both are rejected there is no such file.
                let gone = matches!((first, then), (PickOnly, RejectOther));
                assert_eq!(paths(&t).contains(&"a".into()), !gone, "{what}");
                assert!(gone || content(&t, "a") == "other", "{what}");
                assert_eq!(approved_by(&t, by, key), "approvals", "{what}");
                // It takes both to do without the file.
                let expected = if gone && !same {
                    "approvals"
                } else {
                    "finalized"
                };
                assert_eq!(approved_by(&t, may, may_key), expected, "{what}");
            }
        }
    }
}

#[test]
fn whoever_said_the_same_as_others_answers_for_it_whatever_they_said_before() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let one = t.r.write_blob("a", &t.r.blob("one"), &[], &t.ai);
    let other = write_of(&t, "a", "other", "ci_bot", "ci:x", &t.ci);
    t.after("b", &[&one, &other], Some(&t.ai));
    Say::Pick.of(&t, "human:r", &t.reviewer, [&one, &other], "1");
    advance(&t);
    Say::Pick.of(&t, "human:r", &t.reviewer, [&other, &one], "2");
    Say::Pick.of(&t, "human:w", &second, [&other, &one], "3");
    assert_eq!(content(&t, "a"), "other");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:m", &t.maintainer), "finalized");
}

#[test]
fn whoever_decided_before_may_approve_what_others_change() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let risky = t.r.risky("a", "ai:a", Some(&t.ai));
    let pairs = ["c", "d"]
        .map(|path| ["one", "other"].map(|c| t.r.write_blob(path, &t.r.blob(c), &[], &t.ai)));
    let [[one, other], [left, right]] = &pairs;
    t.after("b", &[&risky, one, other, left, right], Some(&t.ai));
    // Others have overruled all that they said.
    Say::PickOnly.of(&t, "human:r", &t.reviewer, [one, other], "1");
    Say::PickOnly.of(&t, "human:m", &t.maintainer, [other, one], "2");
    Say::RejectOther.of(&t, "human:r", &t.reviewer, [left, right], "3");
    Say::PickOnly.of(&t, "human:m", &t.maintainer, [right, left], "4");
    Say::Pass.of(&t, "human:r", &t.reviewer, [one, other], "5");
    advance(&t);
    t.r.put(decision("human:w", &[&risky], &[]), Some(&second));
    assert_eq!(paths(&t), ["a", "b", "c", "d"]);
    assert_eq!(approved_by(&t, "human:w", &second), "approvals");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized");
}

#[test]
fn whoever_rejects_things_in_several_files_answers_for_each_of_them() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let ai = t.r.member("ai:b", "proposer");
    let first = write_of(&t, "a", "one", "ai_agent", "ai:a", &t.ai);
    let more = write_of(&t, "a", "two", "ai_agent", "ai:a", &t.ai);
    let other = write_of(&t, "a", "other", "ai_agent", "ai:b", &ai);
    let elsewhere = t.r.risky("c", "ai:b", Some(&ai));
    t.after("b", &[&first, &more, &other, &elsewhere], Some(&t.ai));
    t.r.put(decision("human:r", &[], &[&first]), Some(&t.reviewer));
    advance(&t);
    assert_eq!(content(&t, "a"), "other");
    t.r.put(decision("human:r", &[], &[&elsewhere]), Some(&t.reviewer));
    assert_eq!(paths(&t), ["b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn whoever_moves_the_standing_of_authors_answers_for_what_comes_of_it() {
    let ways = [
        (3, false),
        (4, false),
        (5, false),
        (3, true),
        (4, true),
        (5, true),
        (0, false),
    ];
    for (n, contends) in ways {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let ai = t.r.member("ai:b", "proposer");
        let first = write_of(&t, "a", "one", "ai_agent", "ai:a", &t.ai);
        let other = write_of(&t, "a", "other", "ai_agent", "ai:b", &ai);
        let same = write_of(&t, "a", "other", "ai_agent", "ai:a", &t.ai);
        let elsewhere = |by: &str, key, n: usize| -> Vec<String> {
            let path = |i| format!("{by}{i}");
            (0..n).map(|i| t.r.risky(&path(i), by, Some(key))).collect()
        };
        let (theirs, own) = (elsewhere("ai:b", &ai, 4), elsewhere("ai:a", &t.ai, n));
        let mut all = vec![&first, &other, &same];
        all.extend(theirs.iter().chain(&own));
        let rivals: Vec<String> = (0..if contends { n } else { 0 })
            .map(|i| write_of(&t, &format!("ai:a{i}"), "rival", "ai_agent", "ai:b", &ai))
            .collect();
        all.extend(&rivals);
        let all: Vec<&str> = all.into_iter().map(String::as_str).collect();
        t.after("b", &all, Some(&t.ai));
        t.result(&same, "ci:x", Some(&t.ci), json!({}));
        let member = t.r.member("ci:y", "proposer");
        for op in &theirs[..2] {
            t.result(op, "ci:y", Some(&member), json!({ "kind": "lint" }));
        }
        let reject = |ops: &[String]| {
            for op in ops {
                t.r.put(decision("human:r", &[], &[op]), Some(&t.reviewer));
            }
        };
        reject(std::slice::from_ref(&same));
        reject(&theirs);
        assert_eq!(content(&t, "a"), "one", "{n} {contends}");
        advance(&t);
        reject(&own);
        for at in ["1", "2", "3"].into_iter().filter(|_| n == 0) {
            let mut again = decision("human:r", &[], &[&same]);
            again["createdAt"] = json!(at);
            t.r.put(again, Some(&t.reviewer));
        }
        assert_eq!(content(&t, "a"), "other", "{n} {contends}");
        let by = |by, key| approved_by(&t, by, key);
        assert_eq!(by("human:r", &t.reviewer), "approvals", "{n} {contends}");
        assert_eq!(by("human:w", &second), "finalized", "{n} {contends}");
    }
}

#[test]
fn whoever_moves_the_standing_of_authors_answers_for_what_is_between() {
    for (n, edits) in [(1, false), (2, false), (1, true), (2, true)] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let [b, c] = ["ai:b", "ai:c"].map(|by| t.r.member(by, "proposer"));
        let base = t.r.blob("one\ntwo\n");
        let write = |content: &str, by: &str, key: &Keypair, lines: bool| {
            let body = match lines {
                true => json!({ "kind": "edit_file", "path": "a", "blobOid": t.r.blob(content),
                    "baseBlobOid": base }),
                false => json!({ "kind": "put_file", "path": "a", "blobOid": t.r.blob(content) }),
            };
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "a" }, "body": body,
                "causalDeps": [], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" });
            t.r.put(op, Some(key))
        };
        let one = write("same\ntwo\n", "ai:a", &t.ai, edits);
        let other = write("same\ntwo\n", "ai:b", &b, false);
        let third = write("third\ntwo\n", "ai:c", &c, edits);
        let elsewhere = |by: &str, key, n: usize| -> Vec<String> {
            let path = |i| format!("{by}{i}");
            (0..n).map(|i| t.r.risky(&path(i), by, Some(key))).collect()
        };
        let (firsts, theirs) = (elsewhere("ai:a", &t.ai, 3), elsewhere("ai:b", &b, 1 + n));
        let mut all = vec![&one, &other, &third];
        all.extend(firsts.iter().chain(&theirs));
        let all: Vec<&str> = all.into_iter().map(String::as_str).collect();
        t.after("b", &all, Some(&t.ai));
        for op in [&one, &other] {
            t.result(op, "ci:x", Some(&t.ci), json!({}));
        }
        let member = t.r.member("ci:y", "proposer");
        t.result(&firsts[2], "ci:y", Some(&member), json!({ "kind": "lint" }));
        let reject = |ops: &[String]| {
            for op in ops {
                t.r.put(decision("human:r", &[], &[op]), Some(&t.reviewer));
            }
        };
        reject(&firsts[..2]);
        reject(&theirs[..1]);
        assert!(!paths(&t).contains(&"a".to_owned()), "{n} {edits}");
        advance(&t);
        reject(&theirs[1..]);
        assert_eq!(content(&t, "a"), "same\ntwo\n", "{n} {edits}");
        let by = |by, key| approved_by(&t, by, key);
        assert_eq!(by("human:r", &t.reviewer), "approvals", "{n} {edits}");
        assert_eq!(by("human:w", &second), "finalized", "{n} {edits}");
    }
}

#[test]
fn results_that_a_rule_demands_are_answered_for_whatever_they_are() {
    for demanded in ["fail", "pass"] {
        let (t, risky, second) = without_a();
        let policy = json!({ "type": "policy", "version": "v", "createdAt": "t",
            "actorTrust": ["ai_agent", "ci_bot", "human"],
            "rules": [{ "name": "n", "when": { "changesBehavior": true },
                "effect": { "type": "require_evidence", "evidence": "lint",
                    "result": demanded } }] });
        let policy = t.r.put(policy, None);
        t.r.store.set_ref("policy", &policy).unwrap();
        advance(&t);
        assert_eq!(paths(&t), ["b"], "{demanded}");
        // The other result changes nothing, whoever reports it.
        let other = if demanded == "fail" { "pass" } else { "fail" };
        let report = |by: &str, key: &Keypair, result: &str| {
            let fields = json!({ "kind": "lint", "result": result });
            t.result(&risky, by, Some(key), fields);
        };
        report("human:m", &t.maintainer, other);
        assert_eq!(paths(&t), ["b"], "{demanded}");
        report("human:r", &t.reviewer, demanded);
        report("human:w", &second, demanded);
        assert_eq!(paths(&t), ["a", "b"], "{demanded}");
        assert_eq!(
            approved_by(&t, "human:r", &t.reviewer),
            "approvals",
            "{demanded}"
        );
        assert_eq!(
            approved_by(&t, "human:w", &second),
            "approvals",
            "{demanded}"
        );
        assert_eq!(
            approved_by(&t, "human:m", &t.maintainer),
            "finalized",
            "{demanded}"
        );
    }
}

#[test]
fn a_result_that_no_rule_demands_keeps_nobody_from_approving() {
    let (t, risky, second) = without_a();
    advance(&t);
    t.r.put(decision("human:r", &[&risky], &[]), Some(&t.reviewer));
    t.result(
        &risky,
        "human:w",
        Some(&second),
        json!({ "result": "fail" }),
    );
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn finalizing_stops_wherever_it_is_told_to() {
    use std::cell::Cell;

    let (t, risky, second) = without_a();
    advance(&t);
    let gone = t.r.member("ci:g", "proposer");
    t.result(&risky, "ci:g", Some(&gone), json!({}));
    t.r.revoke("ci:g", "proposer", &gone);
    t.r.put(decision("human:r", &[&risky], &[]), Some(&t.reviewer));
    t.r.put(decision("human:w", &[&risky], &[]), Some(&second));
    t.result(&risky, "ci:x", Some(&t.ci), json!({}));
    let cp = t.now();
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    // It takes a look at what they said to find out that theirs does not count.
    t.approve(&cp, "human:r", Some(&t.reviewer), "approve", "1");
    let parent = t.head();
    let message = finalize_message("main", &cp, parent.as_deref());
    let signature = sign_message(&t.maintainer.private_key, &message).unwrap();
    let request = Finalize {
        view: "main",
        checkpoint: &cp,
        parent: parent.as_deref(),
        by: "human:m",
        signature: Some(&signature),
    };
    let asked = Cell::new(0);
    let until = |times: usize| {
        asked.set(0);
        let stop = || asked.replace(asked.get() + 1) >= times;
        finalize_until(&t.r.store, &request, &stop)
    };
    let stored = || {
        let refs = t.r.store.list_refs().unwrap();
        (refs, t.r.store.list_oids(None).unwrap())
    };
    let before = stored();
    let at_once = LockOptions {
        max_wait: Duration::ZERO,
        ..LockOptions::default()
    };
    let mut times = 0;
    loop {
        let e = match until(times) {
            Ok(verdict) => {
                assert_eq!(verdict, Verdict::Finalized);
                break;
            }
            Err(e) => e,
        };
        assert!(e.is_stopped(), "{times}: {e}");
        assert_eq!(asked.get(), times + 1);
        assert_eq!(stored(), before);
        // Nobody has to wait for it.
        drop(t.r.store.lock("finalize:main", &at_once).unwrap());
        times += 1;
    }
    // Up to the moment that the head was written.
    assert!(times > 100 && asked.get() == times, "{times}");
    assert_eq!(t.head(), Some(cp.clone()));

    // Also while somebody else holds the lock.
    let lock = t.r.store.lock("finalize:main", &at_once).unwrap();
    let since = std::time::Instant::now();
    let stop = || since.elapsed() > Duration::from_millis(300);
    let e = finalize_until(&t.r.store, &request, &stop).unwrap_err();
    assert!(e.is_stopped(), "{e}");
    assert!(since.elapsed() < Duration::from_secs(5));
    assert!(lock.is_held());
}

/// Make a head of `b`, and then one of `a`, `b` and `c`. Returns a checkpoint without `a`, the
/// operation that wrote `a`, and the head. `meanwhile` happens to the first of these before the
/// last is the head.
fn replaced(t: &Team, meanwhile: impl Fn(&str)) -> [String; 3] {
    let b = t.write("b");
    advance(t);
    let c = t.write("c");
    let without = t.r.checkpoint(&[&b, &c], &t.r.tree_hash());
    let old = t.r.write_blob("a", &t.r.blob("base"), &[], &t.ai);
    let cp = t.now();
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    meanwhile(&without);
    assert_eq!(t.refusal(&cp), None);
    [without, old, cp]
}

/// `body` in an operation of the reviewer, for `a`.
fn contend(t: &Team, body: Json) -> String {
    t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": "human", "id": "human:r" },
            "target": { "entityKind": "file", "entityId": "a" }, "body": body,
            "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
        Some(&t.reviewer),
    )
}

fn approval_for(cp: &str, by: &str, at: &str, replaces: Json) -> Json {
    let mut approval = approval(cp, by, "approve", at);
    approval["replaces"] = replaces;
    approval
}

#[test]
fn an_approval_says_which_head_it_replaces() {
    // However an operation of the head comes to leave.
    for n in 0..7 {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let was = std::cell::RefCell::new(Vec::new());
        let [without, old, head] = replaced(&t, |cp| {
            let maintainer = Some(&t.maintainer);
            // One that names the head of then, and one that names none.
            let named = t.approve(cp, "human:m", maintainer, "approve", "2");
            let unnamed = t.r.put(approval(cp, "human:m", "approve", "3"), maintainer);
            was.borrow_mut().extend([named, unnamed]);
        });
        let none = Leaving {
            head: Some(head.clone()),
            operations: Listed::default(),
            needs_replaces: false,
        };
        assert_eq!(leaving(&t.r.store, "main", &head).unwrap(), Ok(none));
        let lost = [old.clone()].into_iter().collect();
        let refused = Refusal::Rollback(lost);
        assert_eq!(leaving(&t.r.store, "main", &without).unwrap(), Err(refused));

        let base = t.r.blob("base");
        let other = t.r.blob("other");
        match n {
            0 => {
                _ = contend(
                    &t,
                    json!({ "kind": "put_file", "path": "a", "blobOid": other }),
                )
            }
            1 => _ = contend(&t, json!({ "kind": "delete_file", "path": "a" })),
            2 => {
                _ = contend(
                    &t,
                    json!({ "kind": "rename_file", "fromPath": "z", "path": "a" }),
                )
            }
            3 => {
                _ = contend(
                    &t,
                    json!({ "kind": "rename_file", "fromPath": "a", "path": "z" }),
                )
            }
            4 => {
                let body = json!({ "kind": "edit_file", "path": "a", "blobOid": other,
                    "baseBlobOid": base });
                contend(&t, body);
            }
            5 => {
                // One of two others was picked, so that neither the head nor the pick is there.
                contend(
                    &t,
                    json!({ "kind": "put_file", "path": "a", "blobOid": other }),
                );
                write_of(&t, "a", "third", "human", "human:r", &t.reviewer);
            }
            _ => {
                _ =
                    t.r.put(decision("human:r", &[], &[&old]), Some(&t.reviewer))
            }
        }
        let gone = Leaving {
            head: Some(head.clone()),
            operations: [old.clone()].into_iter().collect(),
            needs_replaces: true,
        };
        assert_eq!(
            leaving(&t.r.store, "main", &without).unwrap(),
            Ok(gone),
            "{n}"
        );
        let refused = Refusal::Replaces {
            head: head.clone(),
            needs: 1,
            approvals: Listed::default(),
            others: [was.borrow()[1].clone()].into_iter().collect(),
        };
        assert_eq!(t.refusal(&without), Some(refused), "{n}");
        // Whoever brought it about does not approve it with that either.
        t.approve(&without, "human:r", Some(&t.reviewer), "approve", "4");
        assert_eq!(t.code(&without), "replaces", "{n}");
        t.approve(&without, "human:m", Some(&t.maintainer), "approve", "1");
        assert_eq!(t.refusal(&without), None, "{n}");
    }
}

#[test]
fn an_approval_says_so_too_if_the_history_stays() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let old = t.write("a");
    let above = t.after("b", &[&old], Some(&t.ai));
    advance(&t);
    t.r.put(decision("human:r", &[], &[&old]), Some(&t.reviewer));
    assert_eq!(paths(&t), ["b"]);
    let cp = t.r.checkpoint(&[&above], &t.r.tree_hash());
    let gone = leaving(&t.r.store, "main", &cp).unwrap().unwrap();
    assert_eq!(gone.operations, [old].into_iter().collect());
    let unnamed = approval(&cp, "human:m", "approve", "1");
    t.r.put(unnamed, Some(&t.maintainer));
    assert_eq!(t.code(&cp), "replaces");
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "1");
    assert_eq!(t.refusal(&cp), None);
    // From now on the files of the head are without it, so it does not leave again.
    let c = t.after("c", &[&above], Some(&t.ai));
    let next = t.r.checkpoint(&[&c], &t.r.tree_hash());
    let gone = leaving(&t.r.store, "main", &next).unwrap().unwrap();
    assert_eq!(gone.operations, Listed::default());
    assert!(!gone.needs_replaces);
    let unnamed = approval(&next, "human:m", "approve", "1");
    t.r.put(unnamed, Some(&t.maintainer));
    assert_eq!(t.refusal(&next), None);
}

#[test]
fn an_approval_may_name_anything_if_nothing_leaves() {
    let odd = [
        None,
        Some(json!("checkpoint_00000000000000000000000000000000")),
        Some(json!("no oid")),
        Some(json!(1)),
        Some(json!([{}])),
        Some(json!(null)),
    ];
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    t.write("a");
    advance(&t);
    for (n, odd) in odd.into_iter().enumerate() {
        t.write(&format!("b{n}"));
        let cp = t.now();
        let approval = match odd {
            Some(odd) => approval_for(&cp, "human:m", "1", odd),
            None => approval(&cp, "human:m", "approve", "1"),
        };
        t.r.put(approval, Some(&t.maintainer));
        assert_eq!(t.refusal(&cp), None, "{n}");
    }
}

#[test]
fn only_an_approval_that_names_the_head_counts_if_something_leaves() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let [cp, _, head] = replaced(&t, |_| ());
    contend(&t, json!({ "kind": "delete_file", "path": "a" }));
    assert_eq!(t.code(&cp), "approvals");
    let maintainer = Some(&t.maintainer);
    let odd = [
        json!("checkpoint_00000000000000000000000000000000"),
        json!(cp),
        json!("no oid"),
        json!(""),
        json!(format!("{head} ")),
        json!([head]),
        json!({ "oid": head }),
        json!(1),
        json!(null),
    ];
    for odd in odd {
        t.r.put(approval_for(&cp, "human:m", "2", odd.clone()), maintainer);
        assert_eq!(t.code(&cp), "replaces", "{odd}");
    }
    // One that says so only since it was signed.
    let mut changed = approval_for(&cp, "human:m", "3", json!(null));
    let signed = t.r.put(changed.clone(), maintainer);
    let sig = serde_json::to_value(t.r.store.get(&signed).unwrap()).unwrap();
    changed["replaces"] = json!(head);
    changed["sig"] = sig["sig"].clone();
    t.r.put(changed, None);
    assert_eq!(t.code(&cp), "replaces");

    // A request for changes always counts, whatever it names, and only what counts takes it back.
    let mut request = approval_for(&cp, "human:m", "4", json!(1));
    request["verdict"] = json!("request_changes");
    t.r.put(request, maintainer);
    assert_eq!(t.code(&cp), "changes_requested");
    t.r.put(approval(&cp, "human:m", "approve", "5"), maintainer);
    assert_eq!(t.code(&cp), "changes_requested");
    t.approve(&cp, "human:m", maintainer, "approve", "6");
    // What does not count does not take back what does either.
    t.r.put(approval(&cp, "human:m", "approve", "7"), maintainer);
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn an_approval_that_was_changed_in_place_does_not_count() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let [cp, _, head] = replaced(&t, |_| ());
    contend(&t, json!({ "kind": "delete_file", "path": "a" }));
    let unnamed = approval(&cp, "human:m", "approve", "1");
    let oid = t.r.put(unnamed, Some(&t.maintainer));
    t.r.alter(&oid, "replaces", json!(head));
    let verdict = t.try_as("human:m", &t.maintainer, &cp);
    assert!(!matches!(verdict, Ok(Verdict::Finalized)), "{verdict:?}");
    assert_eq!(t.head(), Some(head));
}

#[test]
fn approvals_name_no_head_if_the_view_allows_to_force() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let [cp, _, _] = replaced(&t, |_| ());
    contend(&t, json!({ "kind": "delete_file", "path": "a" }));
    t.r.put(
        approval(&cp, "human:m", "approve", "1"),
        Some(&t.maintainer),
    );
    assert_eq!(t.code(&cp), "replaces");
    t.r.protection(json!({ "requiredApprovals": 1, "allowForcePush": true }));
    assert_eq!(t.refusal(&cp), None);
}

#[test]
fn whose_approvals_do_not_name_the_head_is_told() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let [cp, _, head] = replaced(&t, |_| ());
    let w = t.r.member("human:w", "reviewer");
    contend(&t, json!({ "kind": "delete_file", "path": "a" }));
    let unnamed = |by: &str, key: &Keypair| t.r.put(approval(&cp, by, "approve", "1"), Some(key));
    let refusal = |needs: i64, by_owner: bool| {
        t.r.protection(json!({ "requiredApprovals": needs, "requireOwnerApproval": by_owner }));
        t.refusal(&cp)
    };
    let replaces = |needs: i64, approvals: &[&String], others: &[&String]| {
        let list = |oids: &[&String]| oids.iter().map(|o| (*o).clone()).collect();
        Some(Refusal::Replaces {
            head: head.clone(),
            needs,
            approvals: list(approvals),
            others: list(others),
        })
    };
    // The reviewer wrote what contends, so theirs would not count anyway.
    unnamed("human:r", &t.reviewer);
    assert_eq!(refusal(1, false).unwrap().code(), "approvals");
    let of_w = unnamed("human:w", &w);
    assert_eq!(refusal(1, false), replaces(1, &[], &[&of_w]));
    assert_eq!(refusal(0, true), Some(Refusal::OwnerApproval));
    let of_m = unnamed("human:m", &t.maintainer);
    assert_eq!(refusal(0, true), replaces(0, &[], &[&of_m]));
    let named = t.approve(&cp, "human:w", Some(&w), "approve", "2");
    assert_eq!(refusal(2, false), replaces(2, &[&named], &[&of_m]));
    assert_eq!(refusal(1, true), replaces(1, &[&named], &[&of_m]));
    assert_eq!(refusal(1, false), None);
}

#[test]
fn an_approval_that_names_the_head_counts_if_any_copy_is_signed() {
    for named in [false, true] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let [cp, _, _] = replaced(&t, |_| ());
        contend(&t, json!({ "kind": "delete_file", "path": "a" }));
        let maintainer = Some(&t.maintainer);
        let oid = match named {
            true => t.approve(&cp, "human:m", maintainer, "approve", "1"),
            false => {
                t.r.put(approval(&cp, "human:m", "approve", "1"), maintainer)
            }
        };
        t.r.store.pack().unwrap();
        let mut copy = t.r.store.get(&oid).unwrap();
        let avcs_core::Value::Obj(fields) = &mut copy else {
            panic!()
        };
        fields.remove("sig").unwrap();
        t.r.put_raw(&oid, &avcs_core::encode_cbor(&copy).unwrap());
        assert_eq!(t.code(&cp), if named { "finalized" } else { "replaces" });
    }
}

#[test]
fn an_approval_says_so_too_if_only_the_files_change() {
    let (t, risky, second) = without_a();
    let say = |by: &str, key: &Keypair, chosen: &[&String], rejected: &[&String], at: &str| {
        let mut said = decision(by, chosen, rejected);
        said["createdAt"] = json!(at);
        t.r.put(said, Some(key));
    };
    say("human:w", &second, &[&risky], &[], "1");
    let cp = t.now();
    let unnamed = t.r.put(
        approval(&cp, "human:m", "approve", "1"),
        Some(&t.maintainer),
    );
    say("human:r", &t.reviewer, &[], &[&risky], "2");
    assert_eq!(paths(&t), ["b"]);
    let head = advance(&t);
    let needs = |cp: &str| {
        let leaving = leaving(&t.r.store, "main", cp).unwrap().unwrap();
        assert_eq!(leaving.operations, Listed::default());
        assert_eq!(leaving.head.as_ref(), t.head().as_ref());
        leaving.needs_replaces
    };
    assert!(!needs(&head));
    let owner = t.r.member("human:o", "maintainer");
    say("human:o", &owner, &[&risky], &[], "4");
    assert_eq!(paths(&t), ["a", "b"]);
    assert!(needs(&cp));
    let refused = Refusal::Replaces {
        head: head.clone(),
        needs: 1,
        approvals: Listed::default(),
        others: [unnamed].into_iter().collect(),
    };
    let ask = || t.try_as("human:o", &owner, &cp).unwrap();
    assert_eq!(ask(), Verdict::Refused(refused.clone()));
    // Whoever brought it about does not approve it by naming the head.
    t.approve(&cp, "human:o", Some(&owner), "approve", "2");
    assert_eq!(ask(), Verdict::Refused(refused));
    // It is no matter if the view allows to force, or has no protection.
    let rules = |force: bool| {
        t.r.protection(json!({ "requiredApprovals": 1, "allowForcePush": force }));
    };
    rules(true);
    assert!(!needs(&cp));
    t.unprotect();
    assert!(!needs(&cp));
    rules(false);
    assert!(needs(&cp));
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "3");
    assert_eq!(ask(), Verdict::Finalized);
    assert!(!needs(&cp));
}

#[test]
fn an_approval_says_so_too_if_a_decision_about_the_head_no_longer_counts() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let old = t.write("a");
    t.after("b", &[&old], Some(&t.ai));
    let cp = t.now();
    t.r.put(
        approval(&cp, "human:m", "approve", "1"),
        Some(&t.maintainer),
    );
    t.r.put(decision("human:w", &[], &[&old]), Some(&second));
    assert_eq!(paths(&t), ["b"]);
    advance(&t);
    t.r.revoke("human:w", "reviewer", &second);
    assert_eq!(paths(&t), ["a", "b"]);
    assert_eq!(t.code(&cp), "replaces");
    assert!(
        leaving(&t.r.store, "main", &cp)
            .unwrap()
            .unwrap()
            .needs_replaces
    );
    t.approve(&cp, "human:m", Some(&t.maintainer), "approve", "2");
    assert_eq!(t.refusal(&cp), None);
}

/// Finalize with everything in the history, what loses included, if only `by` approves it.
fn all_approved_by(t: &Team, ops: &[&str], by: &str, key: &Keypair) -> &'static str {
    let cp = t.r.checkpoint(ops, &t.r.tree_hash());
    t.approve(&cp, by, Some(key), "approve", "1");
    t.code(&cp)
}

#[test]
fn whoever_decides_against_the_head_does_not_approve_that_if_its_history_stays() {
    for n in 0..4 {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let b = t.write("b");
        let old = t.write("a");
        advance(&t);
        let new = t.r.write_blob("a", &t.r.blob("other"), &[], &t.ai);
        // Decisions about other files keep nobody from approving.
        let [one, other] = ["one", "two"].map(|c| t.r.write_blob("c", &t.r.blob(c), &[], &t.ai));
        t.r.put(decision("human:w", &[&one], &[&other]), Some(&second));
        let said = match n {
            0 => decision("human:r", &[&new], &[]),
            1 => decision("human:r", &[&new], &[&old]),
            2 => decision("human:r", &[], &[&old]),
            _ => {
                t.r.put(decision("human:m", &[&new], &[]), Some(&t.maintainer));
                decision("human:r", &[&new], &[])
            }
        };
        t.r.put(said, Some(&t.reviewer));
        assert_eq!(content(&t, "a"), "other", "{n}");
        let ops = [&b, &old, &new, &one].map(String::as_str);
        let by = |by, key| all_approved_by(&t, &ops, by, key);
        assert_eq!(by("human:r", &t.reviewer), "approvals", "{n}");
        if n == 3 {
            assert_eq!(by("human:m", &t.maintainer), "approvals", "{n}");
        }
        assert_eq!(by("human:w", &second), "finalized", "{n}");
    }
}

/// Reject `ops` as `by`.
fn reject(t: &Team, by: &str, key: &Keypair, ops: &[&String]) {
    t.r.put(decision(by, &[], ops), Some(key));
}

/// What `people` get who approve alone, each with what is in the history now and with all of `ops`.
fn alone(t: &Team, ops: &[&str], people: &[(&str, &Keypair, &str)]) {
    for (by, key, expected) in people {
        let head = t.head().unwrap();
        assert_eq!(approved_by(t, by, key), *expected, "{by}");
        t.r.store.set_ref("head:main", &head).unwrap();
        assert_eq!(all_approved_by(t, ops, by, key), *expected, "{by}");
        t.r.store.set_ref("head:main", &head).unwrap();
    }
}

#[test]
fn whoever_brings_about_what_leaves_does_not_approve_that() {
    for both in [false, true] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let third = t.r.member("human:v", "reviewer");
        let ai = t.r.member("ai:b", "proposer");
        let b = t.write("b");
        let old = t.write("a");
        t.r.passes(&old, "ci:x", Some(&t.ci));
        advance(&t);
        let new = write_of(&t, "a", "new", "ai_agent", "ai:b", &ai);
        t.r.passes(&new, "ci:x", Some(&t.ci));
        let more = ["x", "y", "z"].map(|path| t.write(path));
        // Whoever says what makes no difference may approve.
        let other = t.write("c");
        t.result(&other, "human:v", Some(&third), json!({ "kind": "lint" }));
        let more: Vec<&String> = more.iter().collect();
        reject(&t, "human:r", &t.reviewer, &more);
        if both {
            reject(&t, "human:w", &second, &more);
        }
        assert_eq!(content(&t, "a"), "new");
        let ops = [&b, &old, &new, &other].map(String::as_str);
        let expected = if both { "approvals" } else { "finalized" };
        alone(
            &t,
            &ops,
            &[
                ("human:r", &t.reviewer, "approvals"),
                ("human:w", &second, expected),
                ("human:v", &third, "finalized"),
                ("human:m", &t.maintainer, "finalized"),
            ],
        );
    }
}

#[test]
fn whoever_brings_it_about_by_checks_does_not_approve_that_but_these_count() {
    let checks = [json!([]), json!(["unit_test"])];
    for (both, checks) in [false, true]
        .iter()
        .flat_map(|b| checks.iter().map(move |c| (*b, c)))
    {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let ai = t.r.member("ai:b", "proposer");
        let b = t.write("b");
        let old = t.write("a");
        t.r.passes(&old, "ci:x", Some(&t.ci));
        advance(&t);
        let new = write_of(&t, "a", "new", "ai_agent", "ai:b", &ai);
        let more = write_of(&t, "x", "more", "ai_agent", "ai:b", &ai);
        for op in [&new, &more] {
            t.result(op, "human:r", Some(&t.reviewer), json!({}));
            if both {
                t.result(op, "human:w", Some(&second), json!({}));
            }
        }
        assert_eq!(content(&t, "a"), "new");
        let ops = [&b, &old, &new, &more].map(String::as_str);
        let expected = if both { "approvals" } else { "finalized" };
        t.r.protection(json!({ "requiredApprovals": 1, "requiredChecks": checks }));
        alone(
            &t,
            &ops,
            &[
                ("human:r", &t.reviewer, "approvals"),
                ("human:w", &second, expected),
                ("human:m", &t.maintainer, "finalized"),
            ],
        );
    }
}

#[test]
fn whoever_brings_it_about_does_not_approve_that_however_the_head_was_made() {
    for both in [false, true] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let [ai, last] = ["ai:b", "ai:c"].map(|by| t.r.member(by, "proposer"));
        let first = write_of(&t, "a", "same", "ai_agent", "ai:a", &t.ai);
        t.r.passes(&first, "ci:x", Some(&t.ci));
        let twin = write_of(&t, "a", "same", "ai_agent", "ai:c", &last);
        let b = t.after("b", &[&first, &twin], Some(&t.ai));
        advance(&t);
        let new = write_of(&t, "a", "new", "ai_agent", "ai:b", &ai);
        t.result(&new, "ci:x", Some(&t.ci), json!({ "kind": "lint" }));
        assert_eq!(content(&t, "a"), "same");
        reject(&t, "human:r", &t.reviewer, &[&first]);
        if both {
            reject(&t, "human:w", &second, &[&first]);
        }
        assert_eq!(content(&t, "a"), "new");
        let expected = if both { "approvals" } else { "finalized" };
        for (by, key, expected) in [
            ("human:r", &t.reviewer, "approvals"),
            ("human:w", &second, expected),
            ("human:m", &t.maintainer, "finalized"),
        ] {
            let head = t.head().unwrap();
            assert_eq!(all_approved_by(&t, &[&b, &new], by, key), expected, "{by}");
            t.r.store.set_ref("head:main", &head).unwrap();
        }
    }
}

/// An edit of the file "a", built on `deps`, that makes `[from, to]` of its contents.
fn edit(t: &Team, [from, to]: [&str; 2], deps: &[&str], (by, key): (&str, &Keypair)) -> String {
    let [base, blob] = [from, to].map(|content| t.r.blob(content));
    // What knows of more comes later.
    let lamport = 2 + i64::from(from != LINES);
    t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": "ai_agent", "id": by },
            "target": { "entityKind": "file", "entityId": "a" },
            "body": { "kind": "edit_file", "path": "a", "blobOid": blob, "baseBlobOid": base },
            "causalDeps": deps, "declaredPurpose": "p", "lamport": lamport, "createdAt": "t" }),
        Some(key),
    )
}

const LINES: &str = "1\n2\n3\n4\n5\n";

/// `LINES` where `n` is something else.
fn with(n: &str, to: &str) -> String {
    LINES.replace(n, to)
}

/// A head with an edit of the second line, which passed, and the operation that it was built on.
fn edited() -> (Team, Keypair, Keypair, [String; 2]) {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let ai = t.r.member("ai:b", "proposer");
    let first = t.r.write_blob("a", &t.r.blob(LINES), &[], &t.ai);
    let old = edit(&t, [LINES, &with("2", "ours")], &[&first], ("ai:a", &t.ai));
    (t, second, ai, [first, old])
}

/// The operations of the head that leave it with a checkpoint of `main` as it is, and whether an
/// approval has to name it.
fn leaves(t: &Team) -> (Vec<String>, bool) {
    let leaving = leaving(&t.r.store, "main", &t.now()).unwrap().unwrap();
    (leaving.operations.first, leaving.needs_replaces)
}

#[test]
fn whoever_makes_others_lines_win_does_not_approve_that() {
    for (rejects, both, known) in (0..8).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0)) {
        let case = format!("{rejects} {both} {known}");
        let (t, second, ai, [first, old]) = edited();
        let other = t.write("b");
        for op in [&old, &other] {
            t.r.passes(op, "ci:x", Some(&t.ci));
        }
        let new = || edit(&t, [LINES, &with("2", "new")], &[&first], ("ai:b", &ai));
        // The head can have both.
        if known {
            new();
        }
        advance(&t);
        let new = new();
        t.r.passes(&new, "ci:x", Some(&t.ci));
        assert!(
            content(&t, "a").contains("ours"),
            "{case}: {}",
            content(&t, "a")
        );
        let mut people = vec![("human:r", &t.reviewer)];
        people.extend(both.then_some(("human:w", &second)));
        for (by, key) in people {
            if rejects {
                reject(&t, by, key, &[&other]);
            } else {
                for kind in ["unit_test", "lint"] {
                    t.result(&new, by, Some(key), json!({ "kind": kind }));
                }
            }
        }
        assert!(content(&t, "a").contains("new"), "{case}");
        let gone = leaves(&t);
        // What the head has by itself does not leave it, but its tree is another one.
        assert!(gone.0.contains(&old) != known && gone.1, "{case}: {gone:?}");
        let head = t.head().unwrap();
        let expected = if both { "approvals" } else { "finalized" };
        for (by, key, expected) in [
            ("human:r", &t.reviewer, "approvals"),
            ("human:w", &second, expected),
            ("human:m", &t.maintainer, "finalized"),
        ] {
            assert_eq!(approved_by(&t, by, key), expected, "{case} {by}");
            t.r.store.set_ref("head:main", &head).unwrap();
        }
        // An approval has to name the head.
        t.write("c");
        let cp = t.now();
        t.r.put(
            approval(&cp, "human:m", "approve", "1"),
            Some(&t.maintainer),
        );
        assert_eq!(t.code(&cp), "replaces", "{case}");
    }
}

#[test]
fn whoever_changes_no_lines_of_the_head_may_approve() {
    for n in 0..5 {
        let (t, _, ai, [first, old]) = edited();
        t.r.passes(&old, "ci:x", Some(&t.ci));
        let by = ("ai:b", &ai);
        let on_first = [first.as_str()];
        let edit = |from: &str, to: &str, deps: &[&str]| edit(&t, [from, to], deps, by);
        let ours = with("2", "ours");
        if n == 0 {
            // The head did without it already.
            let won = edit(LINES, &with("2", "won"), &on_first);
            for by in ["ci:x", "human:m"] {
                let key = if by == "ci:x" { &t.ci } else { &t.maintainer };
                t.r.passes(&won, by, Some(key));
            }
            assert!(content(&t, "a").contains("won"));
        }
        advance(&t);
        let new = match n {
            0 => edit(LINES, &with("4", "next"), &on_first),
            // Next to it.
            1 => edit(LINES, &with("3", "next"), &on_first),
            2 => edit(LINES, &with("4\n", "4\nnext\n"), &on_first),
            // Another one of the same line, that does not win.
            3 => edit(LINES, &with("2", "next"), &on_first),
            // Whoever knew of it changes it, and somebody else something else.
            _ => {
                edit(&ours, &ours.replace('5', "far"), &[&old]);
                edit(&ours, &ours.replace("ours", "next"), &[&old])
            }
        };
        t.result(
            &new,
            "human:r",
            Some(&t.reviewer),
            json!({ "kind": "lint" }),
        );
        if n == 3 {
            assert!(content(&t, "a").contains("ours"));
        } else {
            assert!(
                content(&t, "a").contains("next"),
                "{n}: {}",
                content(&t, "a")
            );
        }
        assert_eq!(leaves(&t), (vec![], false), "{n}");
        assert_eq!(approved_by(&t, "human:r", &t.reviewer), "finalized", "{n}");
    }
}

#[test]
fn lines_of_the_head_are_looked_at_whatever_is_built_on_them() {
    for n in 0..2 {
        let (t, _, ai, [first, old]) = edited();
        advance(&t);
        let ours = with("2", "ours");
        let to = if n == 0 { "5" } else { "ours" };
        let next = edit(
            &t,
            [&ours, &ours.replace(to, "next")],
            &[&old],
            ("ai:a", &t.ai),
        );
        assert_eq!(leaves(&t), (vec![], false), "{n}");
        // Its author knew nothing of the head.
        let new = edit(&t, [LINES, &with("2", "new")], &[&first], ("ai:b", &ai));
        t.r.passes([&next, &new][n], "ci:x", Some(&t.ci));
        let now = content(&t, "a");
        let stays = now.contains("ours") || now.contains("next") && n == 1;
        assert!(!stays, "{n}: {now}");
        assert_eq!(leaves(&t), (vec![old], true), "{n}: {now}");
    }
}

#[test]
fn whoever_moves_the_standing_of_authors_does_not_approve_by_that_alone() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let [b, c] = ["ai:b", "ai:c"].map(|by| t.r.member(by, "proposer"));
    let write = |path: &str, content: &str, by: &str, key: &Keypair, risky: bool| {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": t.r.blob(content) },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": { "changesBehavior": risky } }),
            Some(key),
        )
    };
    let one = write("a", "same", "ai:a", &t.ai, false);
    let other = write("a", "same", "ai:b", &b, false);
    let third = write("a", "third", "ai:c", &c, true);
    let next = [("ai:a", &t.ai), ("ai:b", &b), ("ai:c", &c)]
        .map(|(by, key)| write(by, by, by, key, false));
    let all: Vec<&str> = [&one, &other, &third].map(String::as_str).into();
    t.after("b", &all, Some(&t.ai));
    let lint = || json!({ "kind": "lint" });
    let own = |op: &str, fields| t.result(op, "human:r", Some(&t.reviewer), fields);
    own(&third, json!({}));
    own(&one, json!({}));
    t.result(&other, "ci:x", Some(&t.ci), json!({}));
    for op in &next[..2] {
        t.result(op, "ci:x", Some(&t.ci), lint());
    }
    reject(&t, "human:m", &t.maintainer, &[&next[2]]);
    assert!(!paths(&t).contains(&"a".to_owned()));
    advance(&t);
    own(&other, lint());
    assert_eq!(content(&t, "a"), "same");
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn whoever_moves_the_standing_of_authors_answers_for_the_lines_of_all_edits() {
    // Which lines count also depends on the order of the operations, and so on what `n` is.
    for (way, n) in [(0, 0), (0, 2), (1, 7), (1, 10)] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let [second, third] = ["human:w", "human:v"].map(|by| t.r.member(by, "reviewer"));
        let [b, c] = ["ai:b", "ai:c"].map(|by| t.r.member(by, "proposer"));
        let base = t.r.blob("1\n2\n");
        let edit = |content: &str, by: &str, key: &Keypair, risky: bool| {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "a" },
                "body": { "kind": "edit_file", "path": "a", "blobOid": t.r.blob(content),
                    "baseBlobOid": base },
                "effects": { "changesBehavior": risky }, "causalDeps": [],
                "declaredPurpose": n.to_string(), "lamport": 2, "createdAt": "t" });
            t.r.put(op, Some(key))
        };
        let own = match way {
            0 => ["x\n2\n", "x\nx\n", "1\nx\n"],
            _ => ["x\nx\n", "x\n2\n", "x\n2\n"],
        };
        let edits = [
            edit(own[0], "ai:a", &t.ai, false),
            edit(own[1], "ai:c", &c, false),
            edit(own[2], "ai:c", &c, true),
            edit("1\nx\n", "ai:b", &b, false),
        ];
        let others = [("d", "ai:a", &t.ai), ("e", "ai:c", &c), ("f", "ai:c", &c)];
        let others = others.map(|(path, by, key)| t.r.risky(path, by, Some(key)));
        let all: Vec<&str> = edits.iter().chain(&others).map(String::as_str).collect();
        t.after("b", &all, Some(&t.ai));
        let r = ("human:r", &t.reviewer);
        let pass = |op: &str, (by, key): (&str, &Keypair), kind: &str| {
            t.result(op, by, Some(key), json!({ "kind": kind }));
        };
        let reject = |op: &String, (by, key): (&str, &Keypair), at: &str| {
            let mut said = decision(by, &[], &[op]);
            said["createdAt"] = json!(at);
            t.r.put(said, Some(key));
        };
        if way == 0 {
            pass(&edits[3], r, "unit_test");
            pass(&edits[3], r, "lint");
            pass(&others[1], r, "lint");
        } else {
            let w = ("human:w", &second);
            reject(&others[1], w, "1");
            pass(&others[1], w, "lint");
            reject(&others[0], r, "1");
            reject(&others[2], r, "1");
        }
        let before = content(&t, "a");
        advance(&t);
        match way {
            0 => reject(&others[1], r, "2"),
            _ => reject(&others[0], r, "2"),
        }
        assert_ne!(content(&t, "a"), before, "{way} {n}");
        let by = |by, key| approved_by(&t, by, key);
        assert_eq!(by("human:r", &t.reviewer), "approvals", "{way} {n}");
        assert_eq!(by("human:v", &third), "finalized", "{way} {n}");
    }
}

#[test]
fn whoever_makes_an_operation_leave_does_not_approve_that_whatever_the_files_hold() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let second = t.r.member("human:w", "reviewer");
    let b = t.r.member("ai:b", "proposer");
    let first = t.write("z");
    let rename = |to: &str, by: &str, key: &Keypair| {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "y" },
                "body": { "kind": "rename_file", "fromPath": "y", "path": to },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            Some(key),
        )
    };
    let old = rename("x", "ai:a", &t.ai);
    t.r.passes(&first, "ci:x", Some(&t.ci));
    advance(&t);
    rename("w", "ai:b", &b);
    let elsewhere = ["b", "c"].map(|path| t.r.write(path, "ai:b", Some(&b), json!({})));
    let tree = |t: &Team| paths(t);
    let before = tree(&t);
    assert_eq!(leaves(&t).0, Vec::<String>::new());
    for op in &elsewhere {
        for kind in ["unit_test", "lint"] {
            t.result(op, "human:r", Some(&t.reviewer), json!({ "kind": kind }));
        }
    }
    assert_eq!(tree(&t), before);
    assert_eq!(leaves(&t), (vec![old], true));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn whoever_decides_about_what_is_not_in_the_history_answers_for_the_lines_too() {
    let (t, second, ai, [first, old]) = edited();
    t.r.passes(&old, "ci:x", Some(&t.ci));
    advance(&t);
    let new = edit(&t, [LINES, &with("2", "new")], &[&first], ("ai:b", &ai));
    let other = t.write("b");
    for (op, kinds) in [
        (&new, &["unit_test", "lint"][..]),
        (&other, &["unit_test", "lint"]),
    ] {
        for kind in kinds {
            t.result(op, "ci:x", Some(&t.ci), json!({ "kind": kind }));
        }
    }
    assert!(content(&t, "a").contains("ours"), "{}", content(&t, "a"));
    reject(&t, "human:r", &t.reviewer, &[&other]);
    assert!(content(&t, "a").contains("new"), "{}", content(&t, "a"));
    assert_eq!(leaves(&t), (vec![old], true));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn whoever_makes_one_edit_of_the_head_win_over_another_answers_for_it() {
    let (t, second, ai, [first, old]) = edited();
    let new = edit(&t, [LINES, &with("2", "new")], &[&first], ("ai:b", &ai));
    for op in [&old, &new, &t.write("b")] {
        t.r.passes(op, "ci:x", Some(&t.ci));
    }
    advance(&t);
    assert!(content(&t, "a").contains("ours"), "{}", content(&t, "a"));
    let other = t.write("c");
    reject(&t, "human:r", &t.reviewer, &[&other]);
    assert!(content(&t, "a").contains("new"), "{}", content(&t, "a"));
    assert_eq!(leaves(&t), (vec![old], true));
    assert_eq!(approved_by(&t, "human:r", &t.reviewer), "approvals");
    assert_eq!(approved_by(&t, "human:w", &second), "finalized");
}

#[test]
fn what_leaves_is_told_line_by_line_where_edits_are_set_aside() {
    let (t, _, ai, [first, old]) = edited();
    t.r.passes(&old, "ci:x", Some(&t.ci));
    advance(&t);
    // More than count of one person.
    let many: Vec<String> = (0..10)
        .map(|n| {
            let to = with("5", &format!("5\n{n}"));
            edit(&t, [LINES, &to], &[&first], ("ai:b", &ai))
        })
        .collect();
    let fold = || fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    let aside =
        |fold: &avcs_repo::Fold| fold.set_aside.iter().map(|a| a.operation.clone()).collect();
    let before: Vec<String> = aside(&fold());
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|op| many.contains(op)));
    assert!(content(&t, "a").contains("ours"));
    assert_eq!(leaves(&t), (vec![], false));

    let c = t.r.member("ai:c", "proposer");
    let new = edit(&t, [LINES, &with("2", "new")], &[&first], ("ai:c", &c));
    for kind in ["unit_test", "lint"] {
        t.result(&new, "human:r", Some(&t.reviewer), json!({ "kind": kind }));
    }
    assert_eq!(aside(&fold()), before);
    assert!(content(&t, "a").contains("new"), "{}", content(&t, "a"));
    assert_eq!(leaves(&t), (vec![old], true));
}

/// Another edit of `path` by `by`, which takes a passing test if it is `risky`.
fn edit_of(
    t: &Team,
    path: &str,
    [from, to]: [&str; 2],
    deps: &[&str],
    ((by, key), lamport, risky): ((&str, &Keypair), i64, bool),
) -> String {
    let [base, blob] = [from, to].map(|content| t.r.blob(content));
    t.r.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": "ai_agent", "id": by },
            "target": { "entityKind": "file", "entityId": path },
            "body": { "kind": "edit_file", "path": path, "blobOid": blob, "baseBlobOid": base },
            "causalDeps": deps, "declaredPurpose": "p", "lamport": lamport, "createdAt": "t",
            "effects": { "changesBehavior": risky } }),
        Some(key),
    )
}

/// `human:r` makes the lines of `new` win over those of `old`, which is part of the head, and only
/// somebody else can approve that.
fn answered_for(t: &Team, second: &Keypair, [old, new]: [&str; 2], case: &str) {
    let before = content(t, "a");
    for kind in ["unit_test", "lint"] {
        t.result(new, "human:r", Some(&t.reviewer), json!({ "kind": kind }));
    }
    let now = content(t, "a");
    assert_ne!(now, before, "{case}");
    let gone = leaves(t);
    assert!(
        gone.0.contains(&old.to_owned()) && gone.1,
        "{case}: {gone:?} {now:?}"
    );
    let head = t.head().unwrap();
    assert_eq!(
        approved_by(t, "human:r", &t.reviewer),
        "approvals",
        "{case}"
    );
    assert_eq!(approved_by(t, "human:w", second), "finalized", "{case}");
    t.r.store.set_ref("head:main", &head).unwrap();
}

#[test]
fn whoever_makes_lines_win_answers_for_it_whatever_other_files_hold() {
    for (n, ours) in [with("2", "ours"), with("2\n", "")].iter().enumerate() {
        for other in [LINES, &with("2", "ours"), "else"] {
            let t = Team::new(json!({ "requiredApprovals": 1 }));
            let second = t.r.member("human:w", "reviewer");
            let ai = t.r.member("ai:b", "proposer");
            let first = t.r.write_blob("a", &t.r.blob(other), &[], &t.ai);
            let moved = t.r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                    "actor": { "kind": "ai_agent", "id": "ai:a" },
                    "target": { "entityKind": "file", "entityId": "a" },
                    "body": { "kind": "rename_file", "fromPath": "a", "path": "q" },
                    "causalDeps": [first], "declaredPurpose": "p", "lamport": 2,
                    "createdAt": "t" }),
                Some(&t.ai),
            );
            let again = t.r.write_blob("a", &t.r.blob(LINES), &[&moved], &t.ai);
            let by = (("ai:a", &t.ai), 3, false);
            let old = edit_of(&t, "a", [LINES, ours], &[&again], by);
            t.r.passes(&old, "ci:x", Some(&t.ci));
            advance(&t);
            let by = (("ai:b", &ai), 3, false);
            let new = edit_of(&t, "a", [LINES, &with("2", "new")], &[&again], by);
            assert_eq!(content(&t, "q"), other);
            assert_eq!(&content(&t, "a"), ours);
            answered_for(&t, &second, [&old, &new], &format!("{n} {other:?}"));
        }
    }
}

#[test]
fn whoever_makes_lines_win_answers_for_it_whatever_they_are() {
    let texts = [
        ("check\nrun", "check\nlog\nrun", "log\nrun"),
        ("check\nrun", "log\ncheck\nrun", "log\nrun"),
        ("{\n}\n}\n", "{\n}\n}\n}\n", "{\n}\n;\n"),
        ("\n\nx\n\n", "\n\n\nx\n\n", "\nx\n\n"),
        ("1\n2\n3", "1\n3", "1\n2\n2\n3"),
    ];
    for (base, ours, theirs) in texts {
        for order in [2, 3] {
            let t = Team::new(json!({ "requiredApprovals": 1 }));
            let second = t.r.member("human:w", "reviewer");
            let ai = t.r.member("ai:b", "proposer");
            let first = t.r.write_blob("a", &t.r.blob(base), &[], &t.ai);
            let by = (("ai:a", &t.ai), 2, false);
            let old = edit_of(&t, "a", [base, ours], &[&first], by);
            t.r.passes(&old, "ci:x", Some(&t.ci));
            advance(&t);
            let by = (("ai:b", &ai), order, true);
            let new = edit_of(&t, "a", [base, theirs], &[&first], by);
            assert_eq!(content(&t, "a"), ours);
            answered_for(
                &t,
                &second,
                [&old, &new],
                &format!("{ours:?} {theirs:?} {order}"),
            );
        }
    }
}

#[test]
fn whoever_makes_lines_win_answers_for_it_however_the_others_were_written() {
    for (n, order) in (0..6).map(|n| (n % 3, [2, 5][n / 3])) {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let ai = t.r.member("ai:b", "proposer");
        let first = t.r.write_blob("a", &t.r.blob(LINES), &[], &t.ai);
        let ours = with("2", "ours");
        let old = match n {
            2 => edit_of(
                &t,
                "a",
                [LINES, &ours],
                &[&first],
                (("ai:a", &t.ai), 2, false),
            ),
            _ => t.r.write_blob("a", &t.r.blob(&ours), &[&first], &t.ai),
        };
        let mut last = old.clone();
        // Others that were built on it say the same about the line.
        for line in ["5", "4"].iter().take(if n == 1 { 2 } else { 1 }) {
            let from = content(&t, "a");
            let to = from.replace(line, "far");
            last = edit_of(&t, "a", [&from, &to], &[&last], (("ai:a", &t.ai), 3, false));
        }
        t.r.passes(&last, "ci:x", Some(&t.ci));
        advance(&t);
        let by = (("ai:b", &ai), order, true);
        let new = edit_of(&t, "a", [LINES, &with("2", "new")], &[&first], by);
        assert!(content(&t, "a").contains("ours"));
        answered_for(&t, &second, [&old, &new], &format!("{n} {order}"));
    }
}

#[test]
fn whoever_makes_lines_win_answers_for_it_whatever_the_head_had_lost() {
    for order in [2, 5] {
        let t = Team::new(json!({ "requiredApprovals": 1 }));
        let second = t.r.member("human:w", "reviewer");
        let ai = t.r.member("ai:b", "proposer");
        let [base, ours] = ["1\n2\n3\n4\n5", "1\n2\n3\n4\nours\n5"];
        let first = t.r.write_blob("q", &t.r.blob(base), &[], &t.ai);
        let first = t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "q" },
                "body": { "kind": "rename_file", "fromPath": "q", "path": "a" },
                "causalDeps": [first], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            Some(&t.ai),
        );
        let by = |lamport| (("ai:a", &t.ai), lamport, false);
        let old = edit_of(&t, "a", [base, ours], &[&first], by(2));
        // Of these two one loses its lines, but not those of what both were built on.
        let one = "1\n2\none\none\nours\n5";
        let one = edit_of(&t, "a", [ours, one], &[&old], by(3));
        let two = "1\n2\ntwo\n3\n4\nours\n5";
        let two = edit_of(&t, "a", [ours, two], &[&old], by(4));
        t.r.passes(&two, "ci:x", Some(&t.ci));
        advance(&t);
        assert_eq!(content(&t, "a"), "1\n2\ntwo\n3\n4\nours\n5");
        let by = (("ai:b", &ai), order, true);
        let new = edit_of(&t, "a", [base, "1\n2\n4"], &[&first], by);
        assert!(content(&t, "a").contains("ours"));
        answered_for(&t, &second, [&old, &new], &format!("{one} {order}"));
        assert!(!content(&t, "a").contains("ours"));
    }
}

#[test]
fn whoever_makes_lines_win_answers_for_it_in_whatever_order() {
    let all = "allow_all\ncheck\nrun\na\nb\nc\nend";
    let new = |line: &str| format!("{line}\n{all}");
    let removed = &all["allow_all\n".len()..];
    let texts = [
        (all, removed, new("check")),
        (all, removed, new("other")),
        ("1\n2\n3\nend", "1\n3\nend", "1\n\n3\nend".to_owned()),
        ("1\n2\n3\nend", "1\n\n3\nend", "1\n3\nend".to_owned()),
    ];
    for (n, (base, ours, theirs)) in texts.iter().enumerate() {
        for [one, two, order] in [[3, 4, 2], [5, 6, 2], [3, 6, 2]] {
            for (alone, whole) in [(false, false), (false, true), (true, false)] {
                // What follows says again what is lost here, or it is not lost by the line.
                if alone && n < 2 {
                    continue;
                }
                let t = Team::new(json!({ "requiredApprovals": 1 }));
                let second = t.r.member("human:w", "reviewer");
                let ai = t.r.member("ai:b", "proposer");
                let first = t.r.write_blob("a", &t.r.blob(base), &[], &t.ai);
                let by = |lamport| (("ai:a", &t.ai), lamport, false);
                let old = match whole {
                    true => t.r.write_blob("a", &t.r.blob(ours), &[&first], &t.ai),
                    false => edit_of(&t, "a", [base, ours], &[&first], by(one)),
                };
                let mut last = old.clone();
                if !alone {
                    let to = ours.replace("end", "far");
                    last = edit_of(&t, "a", [ours, &to], &[&old], by(two));
                }
                t.r.passes(&last, "ci:x", Some(&t.ci));
                advance(&t);
                let by = (("ai:b", &ai), order, true);
                let new = edit_of(&t, "a", [base, theirs], &[&first], by);
                let case = format!("{n} {alone} {whole} {one} {two}");
                answered_for(&t, &second, [&old, &new], &case);
            }
        }
    }
}

/// Who wrote an operation, its kind, its path, its other path or the lines it puts there, whether
/// that takes a passing test, and on which of the operations before it is built.
type Written<'a> = (&'a str, &'a str, &'a str, &'a str, bool, &'a [usize]);

/// `human:r` says the last of what is `said` about the operations that are `written`, which makes
/// their files others, and only somebody else can approve that. Which lines count also depends on the
/// order of the operations, and so on what `n` is.
fn last_word(written: &[Written], said: &[(&str, &str, &[usize])], n: usize) {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let [second, third] = ["human:w", "human:v"].map(|by| t.r.member(by, "reviewer"));
    let more = ["ai:b", "ai:c", "ai:d"].map(|by| (by, t.r.member(by, "proposer")));
    let base = t.r.blob("1\n2\n");
    let mut ops: Vec<String> = Vec::new();
    for (by, kind, path, what, risky, deps) in written {
        let other = more.iter().find(|(name, _)| name == by);
        let key = other.map_or(&t.ai, |(_, key)| key);
        let mut body = json!({ "kind": kind, "path": path });
        match *kind {
            "rename_file" => {
                body["fromPath"] = json!(path);
                body["path"] = json!(what);
            }
            _ => body["blobOid"] = json!(t.r.blob(what)),
        }
        if *kind == "edit_file" {
            body["baseBlobOid"] = json!(base);
        }
        let deps: Vec<&String> = deps.iter().map(|i| &ops[*i]).collect();
        let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
            "actor": { "kind": "ai_agent", "id": by },
            "target": { "entityKind": "file", "entityId": path }, "body": body,
            "effects": { "changesBehavior": risky }, "causalDeps": deps,
            "declaredPurpose": n.to_string(), "lamport": 1 + deps.len(), "createdAt": "t" });
        ops.push(t.r.put(op, Some(key)));
    }
    let all: Vec<&str> = ops.iter().map(String::as_str).collect();
    t.after("z", &all, Some(&t.ai));
    let mut before = String::new();
    for (at, (by, what, about)) in said.iter().enumerate() {
        if at + 1 == said.len() {
            before = t.r.tree_hash();
            advance(&t);
        }
        let key = if *by == "human:r" {
            &t.reviewer
        } else {
            &second
        };
        let about: Vec<&String> = about.iter().map(|i| &ops[*i]).collect();
        let mut said = match *what {
            "reject" => decision(by, &[], &about),
            kind => json!({ "type": "evidence", "forOps": about, "kind": kind, "result": "pass",
                "producedBy": { "kind": "human", "id": by } }),
        };
        said["createdAt"] = json!(at.to_string());
        t.r.put(said, Some(key));
    }
    assert_ne!(t.r.tree_hash(), before, "{n} {said:?}");
    let by = |by, key| approved_by(&t, by, key);
    assert_eq!(by("human:r", &t.reviewer), "approvals", "{n} {said:?}");
    assert_eq!(by("human:v", &third), "finalized", "{n} {said:?}");
}

#[test]
fn whoever_has_the_last_word_about_several_files_answers_for_all_of_them() {
    let edit = |by, path, what, risky| (by, "edit_file", path, what, risky, &[][..]);
    let other = |by, path| (by, "put_file", path, "1\n2\n", true, &[][..]);
    let written = [
        edit("ai:b", "a", "1\nx\n", false),
        edit("ai:a", "a", "y\nx\n", false),
        edit("ai:a", "a", "1\nx\n", true),
        edit("ai:a", "b", "y\nx\n", false),
        edit("ai:b", "b", "1\nx\n", false),
        edit("ai:b", "b", "y\n2\n", false),
        edit("ai:b", "b", "x\n2\n", true),
        other("ai:b", "c"),
    ];
    let said: [(&str, &str, &[usize]); 5] = [
        ("human:r", "lint", &[3]),
        ("human:r", "e2e_test", &[7]),
        ("human:w", "unit_test", &[2]),
        ("human:r", "e2e_test", &[4]),
        ("human:r", "lint", &[7]),
    ];
    for n in [1, 6] {
        last_word(&written, &said, n);
    }
    let written = [
        edit("ai:c", "a", "1\ny\n", false),
        edit("ai:b", "a", "x\n2\n", false),
        edit("ai:b", "b", "x\n2\n", false),
        edit("ai:b", "b", "y\n2\n", false),
        edit("ai:b", "b", "1\nx\n", false),
        edit("ai:c", "b", "y\nx\n", false),
        edit("ai:d", "c", "x\n2\n", false),
        edit("ai:c", "c", "x\n2\n", false),
        other("ai:d", "d"),
    ];
    let said: [(&str, &str, &[usize]); 4] = [
        ("human:r", "e2e_test", &[4]),
        ("human:w", "lint", &[8]),
        ("human:r", "lint", &[5]),
        ("human:r", "lint", &[4]),
    ];
    for n in [88, 125] {
        last_word(&written, &said, n);
    }
}

#[test]
fn whoever_has_the_last_word_about_a_file_answers_for_it_wherever_it_was() {
    let said: [(&str, &str, &[usize]); 5] = [
        ("human:r", "unit_test", &[1]),
        ("human:r", "unit_test", &[2, 1]),
        ("human:w", "lint", &[2]),
        ("human:r", "lint", &[1]),
        ("human:r", "unit_test", &[0]),
    ];
    let one = [
        ("ai:a", "put_file", "a", "y\nx\n", false, &[][..]),
        ("ai:a", "rename_file", "a", "b", false, &[0]),
        ("ai:a", "edit_file", "b", "y\n2\n", false, &[1]),
    ];
    last_word(&one, &said, 0);
    let said: [(&str, &str, &[usize]); 4] = [
        ("human:r", "unit_test", &[1]),
        ("human:r", "e2e_test", &[2]),
        ("human:r", "lint", &[2]),
        ("human:r", "e2e_test", &[0]),
    ];
    let several = [
        ("ai:c", "put_file", "a", "y\n2\n", false, &[][..]),
        ("ai:b", "rename_file", "a", "b", false, &[0]),
        ("ai:c", "edit_file", "b", "x\nx\n", false, &[1]),
    ];
    last_word(&several, &said, 0);
}
