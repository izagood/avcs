//! Which checkpoints become the protected head of a view.

mod common;

use std::process::{Command, Stdio};
use std::time::Duration;

use avcs_core::identity::{Keypair, sign_message};
use avcs_objects::OperationStatus::{Accepted, Quarantined};
use avcs_repo::{
    Finalize, FoldOptions, Refusal, RepoError, Verdict, finalize, finalize_message, fold_view,
};
use avcs_store::ObjectStore;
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
            json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            signer,
        )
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

    fn approve(
        &self,
        cp: &str,
        by: &str,
        key: Option<&Keypair>,
        verdict: &str,
        at: &str,
    ) -> String {
        self.r.put(
            json!({ "type": "approval", "checkpointOid": cp, "by": by, "verdict": verdict,
                "createdAt": at }),
            key,
        )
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

fn ask(
    store: &ObjectStore,
    by: &str,
    key: &Keypair,
    checkpoint: &str,
    parent: Option<&str>,
) -> Result<Verdict, RepoError> {
    let message = finalize_message("main", checkpoint, parent);
    let signature = sign_message(&key.private_key, &message).unwrap();
    let request = Finalize {
        view: "main",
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
            for file in std::fs::read_dir(t.r.store.root().join("refs")).unwrap() {
                std::fs::remove_file(file.unwrap().path()).unwrap();
            }
            assert_eq!(t.r.store.get_ref("protection:main").unwrap(), None);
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
    malformed(&t.r.protection(json!({ "finalizeRole": "owner" })));
    malformed(&t.r.protection(json!({ "requiredChecks": "unit_test" })));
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
    let t = Team::new(json!({}));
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
