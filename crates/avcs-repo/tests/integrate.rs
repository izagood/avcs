//! Which checkpoints are joined with the protected head of a view, and how.

mod common;

use std::time::{Duration, SystemTime};

use avcs_core::identity::{Keypair, sign_message};
use avcs_objects::{Checkpoint, EvidenceKind, EvidenceResult, Integration};
use avcs_repo::{
    FoldOptions, Integrate, Integrated, Refusal, RepoError, fold_view, integrate,
    integrate_message, integrate_until, iso, ticket_of,
};
use common::{Repo, keypair};
use serde_json::{Value as Json, json};

struct Team {
    r: Repo,
    ai: Keypair,
    human: Keypair,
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
            human: r.member("human:b", "proposer"),
            ci: r.member("ci:x", "proposer"),
            reviewer: r.member("human:r", "reviewer"),
            maintainer: r.member("human:m", "maintainer"),
            r,
        }
    }

    /// Write `content` to `path`, as a person or not.
    fn put(&self, path: &str, content: &str, human: bool, deps: &[&str]) -> String {
        let (kind, id, key) = match human {
            true => ("human", "human:b", &self.human),
            false => ("ai_agent", "ai:a", &self.ai),
        };
        self.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": self.r.intent(),
                "actor": { "kind": kind, "id": id },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": self.r.blob(content) },
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(key),
        )
    }

    /// The hash of a tree with these files.
    fn tree(files: &[(&str, &str)]) -> String {
        let r = Repo::new();
        for (path, content) in files {
            let blob = r.blob(content);
            r.write_blob(path, &blob, &[], &keypair());
        }
        let fold = fold_view(&r.unrooted(), "main", &FoldOptions::default());
        fold.unwrap().reduction.tree_hash
    }

    /// A checkpoint of `ops` with these files.
    fn checkpoint(&self, ops: &[&str], files: &[(&str, &str)]) -> String {
        self.r.checkpoint(ops, &Self::tree(files))
    }

    fn ask_as(
        &self,
        by: &str,
        key: &Keypair,
        checkpoint: &str,
        ticket: Option<&str>,
        dry_run: bool,
    ) -> Result<Integrated, RepoError> {
        let message = integrate_message("main", checkpoint, ticket);
        let signature = sign_message(&key.private_key, &message).unwrap();
        let request = Integrate {
            view: "main",
            checkpoint,
            by,
            signature: Some(&signature),
            ticket,
            dry_run,
        };
        integrate(&self.r.store, &request)
    }

    fn ask(&self, checkpoint: &str) -> Integrated {
        self.ask_as("human:m", &self.maintainer, checkpoint, None, false)
            .unwrap()
    }

    /// Integrate `checkpoint`; returns the head.
    fn advance(&self, checkpoint: &str) -> String {
        match self.ask(checkpoint) {
            Integrated::Advanced { head, .. } => {
                assert_eq!(self.head(), Some(head.clone()));
                head
            }
            other => panic!("{other:?}"),
        }
    }

    fn refusal(&self, checkpoint: &str) -> Refusal {
        let before = self.head();
        let Integrated::Refused { why, integration } = self.ask(checkpoint) else {
            panic!("not refused")
        };
        let record = self.record(&integration.unwrap());
        assert_eq!(record.verdict, "rejected");
        assert_eq!(record.reason, Some(why.to_string()));
        assert_eq!(self.head(), before);
        why
    }

    fn head(&self) -> Option<String> {
        self.r.store.get_ref("head:main").unwrap()
    }

    fn record(&self, oid: &str) -> Integration {
        self.r.store.get(oid).unwrap().to_typed().unwrap()
    }

    fn records(&self) -> usize {
        self.r.store.list_oids(Some("integration")).unwrap().len()
    }

    fn read(&self, checkpoint: &str) -> Checkpoint {
        self.r.store.get(checkpoint).unwrap().to_typed().unwrap()
    }

    fn held(&self) -> Json {
        let held = self.r.store.read_aux("queue/main.json").unwrap();
        held.map_or(Json::Null, |raw| serde_json::from_slice(&raw).unwrap())
    }

    /// A test of `ops` passes, for the tree `tree` if given.
    fn pass(&self, ops: &[&str], tree: Option<&str>, by: &str, key: &Keypair) {
        let mut e = json!({ "type": "evidence", "forOps": ops, "kind": "unit_test",
            "result": "pass", "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": "1" });
        if let Some(tree) = tree {
            e["treeHash"] = json!(tree);
        }
        self.r.put(e, Some(key));
    }

    fn approve(&self, checkpoint: &str, by: &str, key: &Keypair, replaces: Option<&str>) {
        let mut a = json!({ "type": "approval", "checkpointOid": checkpoint, "by": by,
            "verdict": "approve", "createdAt": "1" });
        if let Some(head) = replaces {
            a["replaces"] = json!(head);
        }
        self.r.put(a, Some(key));
    }
}

#[test]
fn a_checkpoint_that_contains_the_head_becomes_it_once() {
    let t = Team::new(json!({}));
    let a = t.put("a", "1", false, &[]);
    let first = t.checkpoint(&[&a], &[("a", "1")]);
    assert_eq!(t.advance(&first), first);
    let ticket = ticket_of("main", &first);
    let name = format!("integration:main:{ticket}");
    let record = t.record(&t.r.store.get_ref(&name).unwrap().unwrap());
    assert_eq!(
        (record.verdict.as_str(), record.base_head),
        ("advanced", None)
    );
    assert_eq!(record.result_checkpoint, None);

    let b = t.put("b", "2", false, &[&a]);
    let second = t.checkpoint(&[&b], &[("a", "1"), ("b", "2")]);
    assert_eq!(t.advance(&second), second);
    // The first request again: the same answer, and nothing happens.
    let Integrated::Advanced { head, integration } = t.ask(&first) else {
        panic!()
    };
    assert_eq!((head, integration.is_some()), (first, true));
    assert_eq!((t.head(), t.records()), (Some(second), 2));
}

#[test]
fn it_takes_the_role_and_the_signature_of_this_very_request() {
    let t = Team::new(json!({}));
    let a = t.put("a", "1", false, &[]);
    let cp = t.checkpoint(&[&a], &[("a", "1")]);
    let role = |by: &str, key: &Keypair| match t.ask_as(by, key, &cp, None, false).unwrap() {
        Integrated::Refused {
            why: Refusal::Role { .. },
            integration,
        } => integration.is_some(),
        other => panic!("{other:?}"),
    };
    // Only what a member asked for is recorded.
    assert!(!role("human:out", &keypair()));
    assert!(!role("human:m", &t.reviewer));
    assert_eq!(t.records(), 0);
    assert!(role("human:r", &t.reviewer));

    let message = integrate_message("main", &cp, Some("one"));
    let signature = sign_message(&t.maintainer.private_key, &message).unwrap();
    let mut request = Integrate {
        view: "main",
        checkpoint: &cp,
        by: "human:m",
        signature: Some(&signature),
        ticket: Some("other"),
        dry_run: false,
    };
    let answer = integrate(&t.r.store, &request).unwrap();
    assert!(matches!(
        answer,
        Integrated::Refused {
            integration: None,
            ..
        }
    ));
    let long = "x".repeat(129);
    for ticket in ["", "a:b", "a/b", &long] {
        request.ticket = Some(ticket);
        assert!(integrate(&t.r.store, &request).is_err());
    }
    request.ticket = Some("one");
    let stopped = integrate_until(&t.r.store, &request, &|| true).unwrap_err();
    assert!(stopped.is_stopped());
    assert_eq!(t.head(), None);
    let answer = integrate(&t.r.store, &request).unwrap();
    assert!(matches!(answer, Integrated::Advanced { .. }));
}

/// A head that wrote `a`, and an operation beside it that wrote `b`, with a checkpoint of each.
fn beside(t: &Team) -> (String, String, String, String) {
    let a = t.put("a", "1", false, &[]);
    t.pass(&[&a], None, "ci:x", &t.ci);
    let head = t.checkpoint(&[&a], &[("a", "1")]);
    assert_eq!(t.advance(&head), head);
    let b = t.put("b", "2", false, &[]);
    let cp = t.checkpoint(&[&b], &[("b", "2")]);
    (a, head, b, cp)
}

#[test]
fn what_changed_other_files_keeps_its_checks() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"] }));
    let (a, before, b, cp) = beside(&t);
    // What the checkpoint says itself does not count.
    let claimed = t.read(&cp).evidence;
    assert_eq!(claimed.get("unit_test"), Some(&EvidenceResult::Pass));
    assert!(matches!(t.refusal(&cp), Refusal::Check { .. }));
    // Nor does what its author says.
    t.pass(&[&b], None, "ai:a", &t.ai);
    assert!(matches!(t.refusal(&cp), Refusal::Check { .. }));

    t.pass(&[&b], None, "ci:x", &t.ci);
    let head = t.advance(&cp);
    let made = t.read(&head);
    let mut both = [a, b];
    both.sort();
    let mut heads = made.head_ops.clone();
    heads.sort();
    assert_eq!(heads, both);
    assert_eq!(made.tree_hash, Team::tree(&[("a", "1"), ("b", "2")]));
    assert_eq!(made.evidence_binding.unwrap()["unit_test"], "carried");
    let name = format!("integration:main:{}", ticket_of("main", &cp));
    let record = t.record(&t.r.store.get_ref(&name).unwrap().unwrap());
    assert_eq!(record.evidence_binding.as_deref(), Some("carried"));
    assert_eq!(record.base_head, Some(before));
    assert_eq!(record.result_checkpoint, Some(head));
}

#[test]
fn one_waits_for_the_checks_of_the_common_tree_and_the_others_for_it() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"],
        "integration": { "evidenceMode": "fresh" } }));
    let (a, _, b, cp) = beside(&t);
    t.pass(&[&b], None, "ci:x", &t.ci);
    let wait = |answer| match answer {
        Integrated::NeedsEvidence {
            ticket,
            checkpoint,
            tree_hash,
            required_checks,
            missing_locally,
            ..
        } => {
            assert_eq!(required_checks, [EvidenceKind::UnitTest]);
            let mut missing = vec![a.clone(), t.r.blob("1")];
            missing.sort();
            assert_eq!(missing_locally, missing);
            (ticket, checkpoint, tree_hash)
        }
        other => panic!("{other:?}"),
    };
    let (ticket, draft, tree) = wait(t.ask(&cp));
    assert_eq!(ticket, ticket_of("main", &cp));
    assert_eq!(tree, Team::tree(&[("a", "1"), ("b", "2")]));
    assert_eq!(t.held()["ticketId"], json!(ticket));
    // Asked again, it is still the same checkpoint.
    assert_eq!(wait(t.ask(&cp)).1, draft);

    let c = t.put("c", "3", false, &[&a]);
    t.pass(&[&c], None, "ci:x", &t.ci);
    let other = t.checkpoint(&[&c], &[("a", "1"), ("c", "3")]);
    let before = t.records();
    let Integrated::Queued { behind, .. } = t.ask(&other) else {
        panic!()
    };
    assert_eq!((behind, t.records()), (ticket, before));

    // Evidence for another tree does not do.
    t.pass(&[&b], Some("another"), "ci:x", &t.ci);
    wait(t.ask(&cp));
    t.pass(&[&b], Some(&tree), "ci:x", &t.ci);
    let made = t.read(&t.advance(&cp));
    assert_eq!(made.tree_hash, tree);
    assert_eq!(made.evidence_binding.unwrap()["unit_test"], "bound");
    assert_eq!(t.held(), Json::Null);
    assert!(!matches!(t.ask(&other), Integrated::Queued { .. }));
}

#[test]
fn whoever_waits_for_too_long_makes_room() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"],
        "integration": { "evidenceMode": "fresh", "reserveTtlMs": 0 } }));
    let (_, _, _, cp) = beside(&t);
    assert!(matches!(t.ask(&cp), Integrated::NeedsEvidence { .. }));
    let c = t.put("c", "3", false, &[]);
    let other = t.checkpoint(&[&c], &[("c", "3")]);
    // Nobody makes room for it without being a member.
    let unsigned = t.ask_as("human:m", &keypair(), &other, None, false);
    assert!(matches!(unsigned, Ok(Integrated::Refused { .. })));
    assert_eq!(t.held()["submittedCheckpoint"], json!(cp));
    assert!(matches!(t.ask(&other), Integrated::NeedsEvidence { .. }));
    assert_eq!(t.held()["submittedCheckpoint"], json!(other));
    let name = format!("integration:main:{}", ticket_of("main", &cp));
    let record = t.record(&t.r.store.get_ref(&name).unwrap().unwrap());
    assert_eq!(record.verdict, "expired");
}

#[test]
fn a_dry_run_changes_nothing() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"],
        "integration": { "evidenceMode": "fresh" } }));
    let (_, head, _, cp) = beside(&t);
    let refs = t.r.store.list_refs().unwrap();
    let records = t.records();
    let answer = t.ask_as("human:m", &t.maintainer, &cp, None, true).unwrap();
    let Integrated::NeedsEvidence {
        checkpoint,
        integration,
        ..
    } = answer
    else {
        panic!()
    };
    assert_eq!(integration, None);
    assert!(t.r.store.has(&checkpoint).unwrap());
    assert_eq!((t.head(), t.held()), (Some(head), Json::Null));
    assert_eq!(
        (t.r.store.list_refs().unwrap(), t.records()),
        (refs, records)
    );
}

#[test]
fn what_contradicts_the_head_has_to_be_decided() {
    let t = Team::new(json!({}));
    let one = t.put("a", "1", true, &[]);
    let head = t.checkpoint(&[&one], &[("a", "1")]);
    assert_eq!(t.advance(&head), head);
    let two = t.put("a", "2", true, &[]);
    let cp = t.checkpoint(&[&two], &[("a", "2")]);
    let decide = |id: &str, op: &str, reason: &str, by: &str, key: &Keypair| {
        t.r.put(
            json!({ "type": "decision", "conflictId": id, "chosenOps": [op], "rejectedOps": [],
                "reason": reason, "decidedBy": { "kind": "human", "id": by }, "createdAt": "t" }),
            Some(key),
        );
    };
    // About other operations. Only what a reviewer said is shown.
    decide("file:a", "operation_x", "before", "human:r", &t.reviewer);
    decide("file:a", "operation_x", "nobody", "ai:a", &t.ai);
    let Integrated::Conflict {
        conflicts,
        integration,
    } = t.ask(&cp)
    else {
        panic!()
    };
    let [conflict] = &conflicts[..] else { panic!() };
    assert_eq!(conflict.key, "file:a");
    let mut ops: Vec<&str> = conflict.options.iter().map(|o| o.op.as_str()).collect();
    ops.sort();
    let mut both = [one.as_str(), two.as_str()];
    both.sort();
    assert_eq!(ops, both);
    let told: Vec<_> = conflict.prior_decisions.iter().map(|d| &d.reason).collect();
    assert_eq!(told, ["before"]);
    let record = t.record(&integration.unwrap());
    assert_eq!(record.conflict_keys, Some(vec!["file:a".to_owned()]));
    assert_eq!(t.head(), Some(head));
}

#[test]
fn approvals_are_those_of_the_checkpoint_that_was_asked_for() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let a = t.put("a", "1", false, &[]);
    let head = t.checkpoint(&[&a], &[("a", "1")]);
    assert!(matches!(t.refusal(&head), Refusal::Approvals { .. }));
    t.approve(&head, "human:r", &t.reviewer, None);
    assert_eq!(t.advance(&head), head);

    let b = t.put("b", "2", false, &[]);
    let cp = t.checkpoint(&[&b], &[("b", "2")]);
    let false_tree = t.checkpoint(&[&b], &[("b", "3")]);
    let author = t.r.member("ai:a", "reviewer");
    t.approve(&cp, "ai:a", &author, None);
    assert!(matches!(t.refusal(&cp), Refusal::Approvals { .. }));
    // Whoever approved this one saw something else.
    t.approve(&false_tree, "human:r", &t.reviewer, None);
    assert!(matches!(t.refusal(&false_tree), Refusal::Tree { .. }));
    t.approve(&cp, "human:r", &t.reviewer, None);
    t.advance(&cp);
    let name = format!("integration:main:{}", ticket_of("main", &cp));
    let record = t.record(&t.r.store.get_ref(&name).unwrap().unwrap());
    assert_eq!(record.carried_approvals.map(|a| a.len()), Some(2));
}

#[test]
fn approvals_name_the_head_if_something_of_it_goes() {
    let t = Team::new(json!({ "requiredApprovals": 1 }));
    let ai = t.put("a", "1", false, &[]);
    let head = t.checkpoint(&[&ai], &[("a", "1")]);
    t.approve(&head, "human:r", &t.reviewer, None);
    t.advance(&head);
    // The word of a person goes before that of an agent.
    let person = t.put("a", "2", true, &[]);
    let cp = t.checkpoint(&[&person], &[("a", "2")]);
    t.approve(&cp, "human:r", &t.reviewer, None);
    assert!(matches!(t.refusal(&cp), Refusal::Replaces { .. }));
    t.approve(&cp, "human:r", &t.reviewer, Some(&head));
    let made = t.read(&t.advance(&cp));
    assert_eq!(made.tree_hash, Team::tree(&[("a", "2")]));
}

#[test]
fn nothing_is_left_out_for_there_being_too_much() {
    let t = Team::new(json!({}));
    let line = |n: usize, text: &str| -> String {
        let lines = (0..40).map(|i| {
            if i == n {
                text.to_owned()
            } else {
                i.to_string()
            }
        });
        lines.collect::<Vec<_>>().join("\n")
    };
    let blob = t.r.blob(&line(99, ""));
    let base = t.r.write_blob("f", &blob, &[], &t.ai);
    let edit = |n: usize| {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "edit_file", "path": "f", "baseBlobOid": blob,
                    "blobOid": t.r.blob(&line(4 * n, "new")) },
                "causalDeps": [base], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            Some(&t.ai),
        )
    };
    let of = |ops: &[String], tree: &str| {
        let ops: Vec<&str> = ops.iter().map(String::as_str).collect();
        t.r.checkpoint(&ops, tree)
    };
    let first: Vec<String> = (0..5).map(edit).collect();
    t.advance(&of(&first, &t.r.tree_hash()));
    let more: Vec<String> = (5..10).map(edit).collect();
    // Nobody approved these, so nobody looked at their tree.
    let Refusal::Unmerged { operations, .. } = t.refusal(&of(&more, "")) else {
        panic!()
    };
    assert!(!operations.is_empty());
    assert!(operations.first.iter().all(|op| more.contains(op)));
    let head = t.read(&t.advance(&of(&more[..3], "")));
    assert_eq!(head.head_ops.len(), 8);
}

#[test]
fn what_is_left_out_beside_the_history_holds_nobody_up() {
    let t = Team::new(json!({}));
    let text = |n: usize| -> String {
        let lines = (0..40).map(|i| format!("{}{i}\n", if i == n { "new " } else { "" }));
        lines.collect()
    };
    let blob = t.r.blob(&text(99));
    let base = t.r.write_blob("f", &blob, &[], &t.ai);
    t.advance(&t.r.checkpoint(&[&base], &t.r.tree_hash()));
    for n in 0..9 {
        t.r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": t.r.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "edit_file", "path": "f", "baseBlobOid": blob,
                    "blobOid": t.r.blob(&text(4 * n)) },
                "causalDeps": [base], "declaredPurpose": "p", "lamport": 2, "createdAt": "t" }),
            Some(&t.ai),
        );
    }
    // Something else waits for a decision, so it takes the whole view to get the tree.
    let x = t.put("x", "1", false, &[]);
    t.put("x", "2", false, &[]);
    t.put("c", "3", false, &[&x]);
    let fold = fold_view(&t.r.store, "main", &FoldOptions::default()).unwrap();
    assert_eq!(fold.set_aside.len(), 1);
    let aside = &fold.set_aside[0].operation;
    let mut heads: Vec<&str> = fold.reduction.head_ops.iter().map(String::as_str).collect();
    let cp = t.r.checkpoint(&heads, &fold.reduction.tree_hash);
    heads.push(aside);
    let more = t.r.checkpoint(&heads, &fold.reduction.tree_hash);
    let expected = Refusal::Unmerged {
        operations: [aside.clone()].into_iter().collect(),
        files: Vec::new().into_iter().collect(),
    };
    assert_eq!(t.refusal(&more), expected);
    assert_eq!(t.advance(&cp), cp);
}

#[test]
fn a_workspace_has_to_land_first() {
    let t = Team::new(json!({}));
    let a = t.put("a", "1", false, &[]);
    let cp = t.checkpoint(&[&a], &[("a", "1")]);
    let mut cp = Json::from(&t.r.store.get(&cp).unwrap());
    cp["workspace"] = json!("w");
    cp.as_object_mut().unwrap().remove("oid");
    let cp = t.r.put(cp, None);
    assert_eq!(t.refusal(&cp), Refusal::Workspace("w".into()));
}

#[test]
fn without_members_anybody_may_ask() {
    let r = Repo::new();
    let store = r.unrooted();
    let a = r.write("a", "ai:a", None, json!({}));
    let b = r.write("b", "ai:a", None, json!({}));
    let ask = |op: &str| {
        let cp = r.checkpoint(&[op], "not looked at");
        let request = Integrate {
            view: "main",
            checkpoint: &cp,
            by: "human:h",
            signature: None,
            ticket: None,
            dry_run: false,
        };
        match integrate(&store, &request).unwrap() {
            Integrated::Advanced { head, .. } => head,
            other => panic!("{other:?}"),
        }
    };
    ask(&a);
    let made: Checkpoint = store.get(&ask(&b)).unwrap().to_typed().unwrap();
    let now = fold_view(&store, "main", &FoldOptions::default()).unwrap();
    assert_eq!(made.tree_hash, now.reduction.tree_hash);
    assert_eq!(made.head_ops.len(), 2);
}

#[test]
fn evidence_that_is_dated_later_than_now_is_waited_for() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"],
        "integration": { "evidenceMode": "fresh" } }));
    let (_, _, b, cp) = beside(&t);
    let late = iso(SystemTime::now() + Duration::from_secs(600));
    let report = |result: &str, at: &str, tree: Option<&str>| {
        let mut e = json!({ "type": "evidence", "forOps": [b], "kind": "unit_test",
            "result": result, "producedBy": { "kind": "ci_bot", "id": "ci:x" }, "createdAt": at });
        if let Some(tree) = tree {
            e["treeHash"] = json!(tree);
        }
        t.r.put(e, Some(&t.ci))
    };
    let wait = || match t.ask(&cp) {
        Integrated::NeedsEvidence {
            tree_hash,
            left_out,
            integration,
            ..
        } => {
            let reason = t.record(&integration.unwrap()).reason;
            assert_eq!(reason.is_some(), !left_out.is_empty());
            for early in &left_out.first {
                let reason = reason.as_ref().unwrap();
                assert!(reason.contains(&early.oid) && reason.contains(&early.created_at));
            }
            let oids: Vec<String> = left_out.first.into_iter().map(|e| e.oid).collect();
            (tree_hash, oids)
        }
        other => panic!("{other:?}"),
    };
    let (tree, left_out) = wait();
    assert!(left_out.is_empty());
    // One that is not for the tree would not do anyway.
    report("pass", &late, None);
    assert!(wait().1.is_empty());
    let early = report("pass", &late, Some(&tree));
    assert_eq!(wait().1, std::slice::from_ref(&early));
    // A failure takes back what passed.
    report("pass", "1", Some(&tree));
    let fail = report("fail", &late, Some(&tree));
    let (mut told, mut both) = (wait().1, [early, fail.clone()]);
    told.sort();
    both.sort();
    assert_eq!(told, both);
    t.r.store.delete_object(&fail).unwrap();
    t.advance(&cp);
}

#[test]
fn checks_that_are_carried_are_not_dated_later_than_now() {
    let t = Team::new(json!({ "requiredChecks": ["unit_test"] }));
    let (_, _, b, cp) = beside(&t);
    let late = iso(SystemTime::now() + Duration::from_secs(600));
    let pass = json!({ "type": "evidence", "forOps": [b], "kind": "unit_test", "result": "pass",
        "producedBy": { "kind": "ci_bot", "id": "ci:x" }, "createdAt": late });
    let early = t.r.put(pass, Some(&t.ci));
    let Refusal::Early { why, left_out } = t.refusal(&cp) else {
        panic!()
    };
    assert_eq!((why.code(), &left_out.first[0].oid), ("check", &early));
    t.pass(&[&b], None, "ci:x", &t.ci);
    t.advance(&cp);
}
