//! What is written, and what is not. `test/cross/write.test.ts` compares the objects with those of
//! the reference implementation.

mod common;

use std::time::{Duration, SystemTime};

use avcs_core::Value;
use avcs_core::identity::Keypair;
use avcs_objects::{
    Actor, ActorKind, Approval, Decision, Evidence, EvidenceKind, EvidenceResult, Intent, Lease,
    Operation, OperationKind, RoleName, Session,
};
use avcs_repo::{
    Concern, RepoError, Signer, WriteError, Writer, active_leases, contention, fold_view,
    missing_role, scopes_overlap,
};
use avcs_store::ObjectStore;
use common::Repo;

fn human(id: &str) -> Actor {
    Actor::new(ActorKind::Human, id)
}

fn signer(key: &Keypair) -> Signer {
    Signer {
        key_id: "k".into(),
        private_key: key.private_key.clone(),
    }
}

/// A repository without members or a root key.
fn alone() -> (common::Dir, ObjectStore) {
    let dir = common::Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    (dir, store)
}

/// An intent and a session of `actor`, written.
fn begin(store: &ObjectStore, actor: &str) -> (String, String) {
    let mut to = Writer::new(store);
    let intent = to.intent(Intent::new("one", actor)).unwrap();
    let session = to.session(Session::new(&intent, human(actor))).unwrap();
    to.flush().unwrap();
    (session, intent)
}

/// Put `text` at `path`, after `deps`.
fn put(to: &mut Writer, by: &str, path: &str, text: &str, deps: &[&str]) -> String {
    let blob = to.blob(text.as_bytes()).unwrap();
    let mut op = Operation::on_file("s", "i", human(by), OperationKind::PutFile, path);
    op.body.blob_oid = Some(blob);
    op.causal_deps = deps
        .iter()
        .map(|d| d.to_string())
        .collect::<Vec<_>>()
        .into();
    to.operation(op).unwrap()
}

#[test]
fn nothing_is_written_until_it_is_flushed() {
    let repo = Repo::new();
    let (session, intent) = begin(&repo.store, "human:a");
    let before = repo.store.list_oids(None).unwrap().len();
    let mut to = Writer::new(&repo.store);
    let blob = to.blob(b"x").unwrap();
    let mut op = Operation::on_file(session, intent, human("a"), OperationKind::PutFile, "a.ts");
    op.body.blob_oid = Some(blob.clone());
    let oid = to.operation(op).unwrap();
    assert_eq!(repo.store.list_oids(None).unwrap().len(), before);

    to.flush().unwrap();
    assert!(repo.store.has(&blob).unwrap() && repo.store.has(&oid).unwrap());
    let index = repo.store.read_entity_index("file:a.ts").unwrap();
    assert_eq!(index, [oid]);
}

#[test]
fn a_file_stays_inside_of_the_repository() {
    let repo = Repo::new();
    let mut to = Writer::new(&repo.store);
    let mut operate = |kind, path: &str, from: Option<&str>| {
        let mut op = Operation::on_file("s", "i", human("a"), kind, path);
        op.body.from_path = from.map(str::to_owned);
        to.operation(op)
    };
    use OperationKind::{DeleteFile, EditFile, PutFile, RenameFile};
    for kind in [PutFile, EditFile, RenameFile] {
        let refused = operate(kind, "../a", Some("a"));
        assert!(matches!(refused, Err(WriteError::Path(p)) if p == "../a"));
    }
    // One that got there can be taken away.
    operate(DeleteFile, "../a", None).unwrap();
    operate(RenameFile, "a", Some("../a")).unwrap();

    // The path may be told by the target alone.
    let mut op = Operation::on_file("s", "i", human("a"), PutFile, "/a");
    op.body.path = None;
    assert!(matches!(to.operation(op), Err(WriteError::Path(_))));
    let unknown = Operation::on_file("s", "i", human("a"), "symlink".into(), "a");
    assert!(to.operation(unknown).is_err());
}

#[test]
fn operations_come_after_all_that_are_here() {
    let repo = Repo::new();
    let lamport = |oid: &str| {
        let op = repo.store.get(oid).unwrap();
        op.get("lamport").unwrap().as_int().unwrap()
    };
    let mut to = Writer::new(&repo.store);
    let ops = [(); 2].map(|()| put(&mut to, "a", "a.ts", "x", &[]));
    to.flush().unwrap();
    assert_eq!(ops.each_ref().map(|op| lamport(op)), [1, 2]);
    // Somebody else writes meanwhile.
    let mut other = Writer::new(&repo.store);
    put(&mut other, "b", "b.ts", "x", &[]);
    other.flush().unwrap();
    let next = put(&mut to, "a", "a.ts", "y", &[]);
    to.flush().unwrap();
    assert_eq!(lamport(&next), 4);

    // The log can be missing, or have nothing but oids.
    let log = repo.store.root().join("oplog");
    std::fs::remove_file(&log).unwrap();
    let next = put(&mut to, "a", "a.ts", "z", &[]);
    to.flush().unwrap();
    assert_eq!(lamport(&next), 5);
    std::fs::write(&log, format!("{next}\n")).unwrap();
    let next = put(&mut to, "a", "a.ts", "0", &[]);
    to.flush().unwrap();
    assert_eq!(lamport(&next), 6);
}

#[test]
fn there_is_a_last_time_that_operations_share() {
    let repo = Repo::new();
    let last = 9_007_199_254_740_991_i64;
    let mut to = Writer::new(&repo.store);
    let first = put(&mut to, "a", "a.ts", "x", &[]);
    to.flush().unwrap();
    let mut op: serde_json::Value = (&repo.store.get(&first).unwrap()).into();
    op["lamport"] = last.into();
    op.as_object_mut().unwrap().remove("oid");
    let late = repo.put(op, None);
    let next = put(&mut to, "a", "a.ts", "y", &[&late]);
    to.flush().unwrap();
    let next = repo.store.get(&next).unwrap();
    assert_eq!(next.get("lamport").unwrap().as_int(), Some(last));
}

#[test]
fn only_a_reviewer_approves() {
    let repo = Repo::new();
    let (reviewer, proposer) = (
        repo.member("human:r", "reviewer"),
        repo.member("ai:p", "proposer"),
    );
    let approve = |store: &ObjectStore, by: &str, key: Option<&Keypair>| {
        let mut to = Writer::new(store);
        if let Some(key) = key {
            to = to.signed_by(signer(key));
        }
        let mut approval = Approval::new("checkpoint_0", by, "approve");
        approval.replaces = Some("checkpoint_1".into());
        let oid = to.approval(approval)?;
        to.flush()?;
        Ok::<_, WriteError>(oid)
    };
    let is_refused = |r: Result<String, WriteError>| matches!(r, Err(WriteError::Role { needs, .. }) if needs == RoleName::Reviewer);
    assert!(is_refused(approve(&repo.store, "human:r", None)));
    assert!(is_refused(approve(&repo.store, "human:r", Some(&proposer))));
    assert!(is_refused(approve(&repo.store, "ai:p", Some(&proposer))));
    let unrooted = approve(&repo.unrooted(), "human:r", Some(&reviewer));
    assert!(matches!(unrooted, Err(WriteError::Repo(RepoError::NoRoot))));
    assert!(repo.store.list_oids(Some("approval")).unwrap().is_empty());

    let oid = approve(&repo.store, "human:r", Some(&reviewer)).unwrap();
    let stored = repo.store.get(&oid).unwrap();
    assert_eq!(stored.str_field("replaces"), Some("checkpoint_1"));

    repo.revoke("human:r", "reviewer", &reviewer);
    assert!(is_refused(approve(&repo.store, "human:r", Some(&reviewer))));

    // Nobody is a reviewer where there are no members.
    let (_dir, store) = alone();
    assert!(is_refused(approve(&store, "human:r", Some(&reviewer))));
}

#[test]
fn a_checkpoint_names_the_checks_of_members() {
    let repo = Repo::new();
    let (a, ci) = (repo.member("a", "proposer"), repo.member("ci", "proposer"));
    let mut to = Writer::new(&repo.store).signed_by(signer(&a));
    let op = put(&mut to, "a", "a.ts", "x", &[]);
    to.flush().unwrap();
    let check = |kind: EvidenceKind, key: Option<&Keypair>| {
        let mut to = Writer::new(&repo.store);
        if let Some(key) = key {
            to = to.signed_by(signer(key));
        }
        let by = Actor::new(ActorKind::CiBot, "ci");
        to.evidence(Evidence::new(
            vec![op.clone()],
            kind,
            EvidenceResult::Pass,
            by,
        ))
        .unwrap();
        to.flush().unwrap();
    };
    check(EvidenceKind::Lint, None);
    check(EvidenceKind::UnitTest, Some(&ci));
    let checkpoint = to.checkpoint("main", "one", None).unwrap();
    let checkpoint = repo.store.get(&checkpoint).unwrap();
    let evidence: serde_json::Value = checkpoint.get("evidence").unwrap().into();
    assert_eq!(evidence, serde_json::json!({ "unit_test": "pass" }));
    // What a checkpoint is about is there, also in a repository that had neither.
    for named in ["viewOid", "policyOid"] {
        assert!(
            repo.store
                .has(checkpoint.str_field(named).unwrap())
                .unwrap()
        );
    }
}

#[test]
fn a_state_that_leaves_edits_out_is_a_draft() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let lines = |at: usize| {
        let text = (0..400).map(|i| {
            if i == at {
                "x\n".into()
            } else {
                format!("{i}\n")
            }
        });
        text.collect::<String>()
    };
    let base = put(&mut to, "a", "a.txt", &lines(1_000), &[]);
    let base_blob = to.blob(lines(1_000).as_bytes()).unwrap();
    let mut edits = 0;
    let fold = loop {
        for _ in 0..40 {
            let blob = to.blob(lines(edits * 2).as_bytes()).unwrap();
            let kind = OperationKind::EditFile;
            let mut op = Operation::on_file("s", "i", human("a"), kind, "a.txt");
            op.body.blob_oid = Some(blob);
            op.body.base_blob_oid = Some(base_blob.clone());
            op.causal_deps = vec![base.clone()].into();
            to.operation(op).unwrap();
            edits += 1;
        }
        to.flush().unwrap();
        let fold = fold_view(&store, "main", &Default::default()).unwrap();
        if !fold.set_aside.is_empty() || edits >= 200 {
            break fold;
        }
    };
    assert!(!fold.set_aside.is_empty() && fold.reduction.conflicts.is_empty());
    let checkpoint = to.checkpoint("main", "one", None).unwrap();
    let checkpoint = store.get(&checkpoint).unwrap();
    assert_eq!(checkpoint.str_field("status"), Some("draft"));
}

#[test]
fn a_line_is_forked_once_and_only_off_a_checkpoint() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let op = put(&mut to, "a", "a.ts", "x", &[]);
    assert!(to.line("v1", "main", Some(&op)).is_err());
    // The operation, which was not flushed, is part of the line.
    to.line("v1", "main", None).unwrap();
    let again = to.line("v1", "main", None);
    assert!(matches!(again, Err(WriteError::LineExists(l)) if l == "v1"));

    let later = put(&mut to, "a", "b.ts", "y", &[&op]);
    to.flush().unwrap();
    let files = |view| {
        let fold = fold_view(&store, view, &Default::default()).unwrap();
        fold.reduction.tree.into_keys().collect::<Vec<_>>()
    };
    assert_eq!(files("v1"), ["a.ts"]);
    to.port(&later, "v1", human("b")).unwrap();
    assert!(to.port(&later, "v2", human("b")).is_err());
    to.flush().unwrap();
    assert_eq!(files("v1"), ["a.ts", "b.ts"]);
}

#[test]
fn a_lease_keeps_others_out_until_it_ends() {
    let repo = Repo::new();
    let start = SystemTime::now();
    let ask = |by: &str, scope: &str, mode: &str, after: u64| {
        let mut to = Writer::new(&repo.store).at(start + Duration::from_secs(after));
        let mut lease = Lease::new("i", "s", human(by), vec![scope.to_owned()]);
        lease.mode = mode.into();
        to.lease(lease, Duration::from_secs(60)).unwrap()
    };
    let held = ask("a", "file:src/*", "shared", 0).unwrap();
    let conflicts = ask("b", "file:src/x.ts", "exclusive", 1).unwrap_err();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        (&*conflicts[0].held_by, &conflicts[0].lease_oid),
        ("a", &held)
    );
    ask("b", "file:src/x.ts", "shared", 1).unwrap();
    ask("a", "file:src/y.ts", "exclusive", 1).unwrap();
    assert_eq!(active_leases(&repo.store).unwrap().len(), 3);
    ask("c", "file:src/x.ts", "exclusive", 61).unwrap();
}

#[test]
fn scopes_overlap_by_directory_and_by_file() {
    for (a, b, overlap) in [
        ("file:a", "file:a", true),
        ("file:a", "file:ab", false),
        ("file:src/*", "file:src/a/b", true),
        ("file:src/", "file:src/a", true),
        ("file:src*", "file:src/a", false),
        ("file:src/*", "file:src", false),
        ("symbol:a.ts#f", "file:a.ts", true),
        ("symbol:a.ts#f", "symbol:a.ts#g", false),
        ("symbol:a.ts#f", "file:b.ts", false),
    ] {
        assert_eq!(scopes_overlap(a, b), overlap, "{a} {b}");
        assert_eq!(scopes_overlap(b, a), overlap, "{b} {a}");
    }
}

#[test]
fn others_are_told_of_until_somebody_answers() {
    let repo = Repo::new();
    let (a, b) = (repo.member("a", "proposer"), repo.member("b", "reviewer"));
    let as_a = || Writer::new(&repo.store).signed_by(signer(&a));
    let asked = Concern {
        keys: vec!["file:a.ts".into()],
        actor: Some("b"),
        ..Default::default()
    };
    let ask = || contention(&repo.store, &asked).unwrap();
    assert!(ask().is_empty());
    let mut to = as_a();
    let theirs = put(&mut to, "a", "a.ts", "x", &[]);
    let lease = Lease::new(
        "i",
        "s",
        human("a"),
        vec!["file:*".into(), "file:a.ts".into()],
    );
    let lease = to.lease(lease, Writer::LEASE).unwrap().unwrap();
    let told = ask();
    assert_eq!(told.len(), 1);
    assert_eq!(
        (&told[0].theirs[0].op, &*told[0].theirs[0].actor),
        (&theirs, "a")
    );
    assert_eq!(told[0].lease_holders[0].lease_oid, lease);
    assert_eq!(told[0].lease_holders[0].scope, "file:a.ts");

    let reject = |key: &Keypair, by: &str| {
        let mut to = Writer::new(&repo.store).signed_by(signer(key));
        let mut decision = Decision::new("c", "r", human(by));
        decision.rejected_ops = vec![theirs.clone()];
        to.decision(decision).unwrap();
        to.flush().unwrap();
    };
    reject(&a, "a");
    reject(&a, "b");
    assert_eq!(ask()[0].theirs.len(), 1);
    reject(&b, "b");
    assert!(ask()[0].theirs.is_empty());
}

#[test]
fn whether_it_would_count_can_be_asked_before_it_is_written() {
    use RoleName::{Proposer, Reviewer};
    let repo = Repo::new();
    let (proposer, reviewer) = (repo.member("a", "proposer"), repo.member("b", "reviewer"));
    let revoked = repo.member("c", "reviewer");
    repo.revoke("c", "reviewer", &revoked);
    let by = |key: &Keypair| Writer::new(&repo.store).signed_by(signer(key));
    let decision = |by: &str| Decision::new("c", "r", human(by));
    let evidence = |by: &str| {
        let (kind, result) = (EvidenceKind::UnitTest, EvidenceResult::Pass);
        Evidence::new(vec!["o".into()], kind, result, human(by))
    };

    let before = repo.store.list_oids(None).unwrap();
    assert_eq!(by(&reviewer).missing_role(decision("b")).unwrap(), None);
    assert_eq!(by(&proposer).missing_role(evidence("a")).unwrap(), None);
    for (key, who) in [
        (&proposer, "a"),
        (&proposer, "b"),
        (&reviewer, "a"),
        (&revoked, "c"),
        (&common::keypair(), "b"),
    ] {
        let missing = by(key).missing_role(decision(who)).unwrap();
        assert_eq!(missing, Some(Reviewer), "{who}");
    }
    let unsigned = Writer::new(&repo.store);
    assert_eq!(
        unsigned.missing_role(decision("b")).unwrap(),
        Some(Reviewer)
    );
    assert_eq!(
        unsigned.missing_role(evidence("a")).unwrap(),
        Some(Proposer)
    );
    assert_eq!(
        by(&revoked).missing_role(evidence("c")).unwrap(),
        Some(Proposer)
    );
    let approval = |by: &str| Approval::new("c", by, "approve");
    assert_eq!(by(&reviewer).missing_role(approval("b")).unwrap(), None);
    assert_eq!(
        by(&proposer).missing_role(approval("a")).unwrap(),
        Some(Reviewer)
    );
    assert_eq!(repo.store.list_oids(None).unwrap(), before);

    // What was written is asked about in the same way, whatever it says of its own oid.
    let mut to = by(&proposer);
    let oid = to.decision(decision("a")).unwrap();
    to.flush().unwrap();
    let mut stored = repo.store.get(&oid).unwrap();
    assert_eq!(missing_role(&repo.store, &stored).unwrap(), Some(Reviewer));
    let mut to = by(&reviewer);
    let good = to.decision(decision("b")).unwrap();
    to.flush().unwrap();
    let Value::Obj(fields) = &mut stored else {
        panic!()
    };
    let sig = repo.store.get(&good).unwrap().get("sig").unwrap().clone();
    fields.insert(
        "decidedBy".into(),
        Value::from_serialize(&human("b")).unwrap(),
    );
    fields.insert("oid".into(), good.as_str().into());
    fields.insert("sig".into(), sig);
    fields.insert("reason".into(), "another".into());
    assert_eq!(missing_role(&repo.store, &stored).unwrap(), Some(Reviewer));

    // Others count by other rules.
    assert!(by(&reviewer).missing_role(Intent::new("t", "b")).is_err());
    // Nobody can tell without the root key.
    let unrooted = repo.unrooted();
    let asked = Writer::new(&unrooted).missing_role(decision("b"));
    assert!(matches!(asked, Err(WriteError::Repo(RepoError::NoRoot))));
}

#[test]
fn without_members_a_decision_counts_unless_the_policy_wants_signatures() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let decision = || Decision::new("c", "r", human("a"));
    assert_eq!(to.missing_role(decision()).unwrap(), None);
    assert!(
        to.missing_role(Approval::new("c", "a", "approve"))
            .unwrap()
            .is_some()
    );
    to.defaults().unwrap();
    to.flush().unwrap();
    let (policy, view) = (
        store.get_ref("policy").unwrap(),
        store.get_ref("view:main").unwrap(),
    );
    assert!(view.is_some());

    let mut strict = store.get(policy.as_deref().unwrap()).unwrap();
    let Value::Obj(fields) = &mut strict else {
        panic!()
    };
    fields.insert("requireSignedDecisions".into(), true.into());
    store
        .set_ref("policy", &store.put(&strict).unwrap())
        .unwrap();
    assert_eq!(
        to.missing_role(decision()).unwrap(),
        Some(RoleName::Reviewer)
    );
    // What is there stays.
    to.defaults().unwrap();
    to.flush().unwrap();
    assert_ne!(store.get_ref("policy").unwrap(), policy);
}
