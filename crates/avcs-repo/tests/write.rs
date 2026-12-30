//! What is written, and what is not. `test/cross/write.test.ts` compares the objects with those of
//! the reference implementation.

mod common;

use std::rc::Rc;
use std::time::{Duration, SystemTime};

use avcs_core::Value;
use avcs_core::identity::Keypair;
use avcs_objects::record::{check_masked, check_salt};
use avcs_objects::{
    Actor, ActorKind, Approval, Decision, Evidence, EvidenceKind, EvidenceResult, Intent, Lease,
    Operation, OperationKind, RoleName, Session,
};
use avcs_repo::{
    Concern, FoldOptions, RepoError, Signer, Undoing, WriteError, Writer, active_leases,
    contention, fold_view, landed_workspaces, missing_role, oid_of_content, scopes_overlap,
};
use avcs_store::ObjectStore;
use common::Repo;
use serde_json::json;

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

/// A session of `by`, in the conversation `id` if there is one.
fn session_in(repo: &Repo, by: &str, id: Option<&str>) -> String {
    let mut session = Session::new("i", human(by));
    if let Some(id) = id {
        let conversation = json!({ "id": id, "tool": "t", "source": "call" }).into();
        session.extra.insert("conversation".into(), conversation);
    }
    let mut to = Writer::new(&repo.store);
    let session = to.session(session).unwrap();
    to.flush().unwrap();
    session
}

#[test]
fn another_conversation_of_the_same_name_is_somebody_else() {
    let start = SystemTime::now();
    // In which conversations the two are, and whether the second is somebody else.
    for (one, two, is_other) in [
        (Some("1"), Some("2"), true),
        (Some("1"), Some("1"), false),
        (Some("1"), None, false),
        (None, Some("2"), false),
        (None, None, false),
    ] {
        let repo = Repo::new();
        let sessions = [one, two].map(|id| session_in(&repo, "a", id));
        let ask = |session: &str| {
            let scopes = vec!["file:a.ts".to_owned()];
            let lease = Lease::new("i", session, human("a"), scopes);
            let mut to = Writer::new(&repo.store).at(start);
            to.lease(lease, Duration::from_secs(60)).unwrap()
        };
        ask(&sessions[0]).unwrap();
        match ask(&sessions[1]) {
            Ok(_) => assert!(!is_other, "{one:?} {two:?}"),
            Err(conflicts) => {
                assert!(is_other, "{one:?} {two:?}");
                assert_eq!(conflicts.len(), 1);
                assert!(conflicts[0].other_conversation);
            }
        }
        let asked = Concern {
            keys: vec!["file:a.ts".into()],
            session: Some(&sessions[1]),
            ..Default::default()
        };
        let told = contention(&repo.store, &asked).unwrap();
        assert_eq!(told.len(), usize::from(is_other), "{one:?} {two:?}");
        for holder in told.iter().flat_map(|w| &w.lease_holders) {
            assert!(holder.other_conversation);
        }
    }
}

#[test]
fn another_agent_that_shares_the_key_is_somebody_else() {
    let start = SystemTime::now();
    // The names that the two are shown under, and whether the second is somebody else.
    for (one, two, is_other) in [
        (Some("ai:a"), Some("ai:b"), true),
        (Some("ai:a"), Some("ai_agent:a"), true),
        (Some("ai:a"), Some("ai:a"), false),
        (Some("ai:a"), None, false),
        (None, Some("ai:b"), false),
        // The command line writes the names of people there.
        (Some("ai:a"), Some("Ann"), false),
        (Some("Ann"), Some("Bob"), false),
    ] {
        for id in [Some("1"), None] {
            let case = format!("{one:?} {two:?} {id:?}");
            let repo = Repo::new();
            let session = session_in(&repo, "agent:1", id);
            let by = |name: Option<&str>| {
                let mut actor = Actor::new(ActorKind::AiAgent, "agent:1");
                actor.name = name.map(str::to_owned);
                actor
            };
            let mut to = Writer::new(&repo.store);
            let content = to.blob(b"x").unwrap();
            let kind = OperationKind::PutFile;
            let mut op = Operation::on_file(&session, "i", by(one), kind, "a.ts");
            op.body.blob_oid = Some(content);
            to.operation(op).unwrap();
            to.flush().unwrap();
            let ask = |name: Option<&str>| {
                let lease = Lease::new("i", &session, by(name), vec!["file:a.ts".to_owned()]);
                let mut to = Writer::new(&repo.store).at(start);
                to.lease(lease, Duration::from_secs(60)).unwrap()
            };
            let expected = one.filter(|_| is_other);
            ask(one).unwrap();
            let asked = Concern {
                keys: vec!["file:a.ts".into()],
                actor: Some("agent:1"),
                name: two,
                conversation: id,
                ..Default::default()
            };
            let told = contention(&repo.store, &asked).unwrap();
            assert_eq!(told.len(), usize::from(is_other), "{case}");
            for warning in told {
                assert_eq!(warning.theirs.len(), 1, "{case}");
                assert_eq!(warning.theirs[0].other_name.as_deref(), expected);
                assert!(!warning.theirs[0].other_conversation);
                assert_eq!(warning.lease_holders.len(), 1, "{case}");
                assert_eq!(warning.lease_holders[0].other_name.as_deref(), expected);
            }
            match ask(two) {
                Ok(_) => assert!(!is_other, "{case}"),
                Err(conflicts) => {
                    assert!(is_other, "{case}");
                    assert_eq!(conflicts[0].other_name.as_deref(), expected);
                    assert!(!conflicts[0].other_conversation);
                }
            }
        }
    }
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
    let mut redaction = serde_json::json!({ "type": "redaction", "blobOid": "b", "sha256": "0", "length": 1,
        "reason": "r", "by": "b", "createdAt": "t" });
    let whether = |obj: &serde_json::Value| missing_role(&repo.store, &obj.clone().into()).unwrap();
    assert_eq!(whether(&redaction), Some(RoleName::Admin));
    let admin = repo.member("d", "admin");
    redaction["by"] = serde_json::json!("d");
    let signed = repo.put(redaction, Some(&admin));
    let signed = repo.store.get(&signed).unwrap();
    assert_eq!(missing_role(&repo.store, &signed).unwrap(), None);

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

#[test]
fn a_workspace_lands_once_and_only_if_something_is_in_it() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let names: Vec<String> = (0..8).map(|n| format!("w{n}")).collect();
    for name in &names {
        let blob = to.blob(name.as_bytes()).unwrap();
        let mut op = Operation::on_file("s", "i", human("a"), OperationKind::PutFile, name);
        op.body.blob_oid = Some(blob);
        op.workspace = Some(name.clone());
        to.operation(op).unwrap();
    }
    to.flush().unwrap();
    let refused = to.land("typo");
    assert!(matches!(refused, Err(WriteError::NoWorkspace(name)) if name == "typo"));
    assert!(landed_workspaces(&store).unwrap().is_empty());

    // All at once, and none is lost.
    std::thread::scope(|s| {
        for name in &names {
            s.spawn(|| assert!(Writer::new(&store).land(name).unwrap()));
        }
    });
    assert!(landed_workspaces(&store).unwrap().iter().eq(&names));
    assert!(!to.land("w0").unwrap());
    let fold = fold_view(&store, "main", &Default::default()).unwrap();
    assert!(fold.reduction.tree.keys().eq(&names));

    // An empty name is that of no workspace.
    store
        .put(&json!({ "type": "operation", "workspace": "" }).into())
        .unwrap();
    assert!(!avcs_repo::workspace_names(&store).unwrap().contains(""));

    // What cannot be read is not taken for none.
    store
        .set_ref("workspaces.landed", &to.blob(b"[").unwrap())
        .unwrap();
    to.flush().unwrap();
    assert!(to.land("w0").is_err());
}

#[test]
fn an_undo_takes_back_what_was_made_here_and_is_nowhere_else() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let mut make = |session: &str, path: &str, line: Option<&str>, workspace: Option<&str>| {
        let mut op = Operation::on_file(session, "i", human("a"), OperationKind::PutFile, path);
        op.body.blob_oid = Some(to.blob(path.as_bytes()).unwrap());
        op.line = line.map(str::to_owned);
        op.workspace = workspace.map(str::to_owned);
        let oid = to.operation(op).unwrap();
        to.flush().unwrap();
        oid
    };
    let first = make("one", "a", None, None);
    let two = [make("two", "b", None, None), make("two", "c", None, None)];
    let tried = make("three", "d", None, Some("w"));
    let files = |workspace: Option<&str>| {
        let options = FoldOptions {
            workspace: workspace.map(str::to_owned),
            ..Default::default()
        };
        let fold = fold_view(&store, "main", &options).unwrap();
        fold.reduction.tree.into_keys().collect::<String>()
    };
    let mut to = Writer::new(&store);
    let mut undo = |what| to.undo("main", what, "human:a", Some("why"));

    // In the workspace only its own commit, however new those of the base are.
    let last = |workspace| Undoing::Last { workspace };
    assert_eq!(files(Some("w")), "abcd");
    assert_eq!(undo(last(Some("w"))).unwrap().excluded, [tried]);
    assert_eq!(files(Some("w")), "abc");
    assert!(matches!(
        undo(last(Some("w"))),
        Err(WriteError::NothingToUndo(of)) if of == "workspace w"
    ));

    // What a hub has stays, and so does all that was named with it.
    let ledger = |text: &str| store.write_aux("pushed-ops.json", text.as_bytes());
    ledger(&format!("{{\"{}\":[\"http://h\"]}}", two[1])).unwrap();
    for what in [last(None), Undoing::Operations(&two)] {
        assert!(matches!(
            undo(what),
            Err(WriteError::Pushed { count: 1, .. })
        ));
    }
    ledger("{").unwrap();
    assert!(undo(last(None)).is_err());
    assert_eq!(files(None), "abc");
    ledger("{}").unwrap();

    let done = undo(last(None)).unwrap();
    assert_eq!(done.excluded, two);
    assert_eq!(files(None), "a");
    let record = store.get(&done.undo.unwrap()).unwrap();
    assert_eq!(record.str_field("reason"), Some("why"));
    assert_eq!(
        record.str_field("viewOid"),
        store.get_ref("view:main").unwrap().as_deref()
    );

    // Again, there is nothing to do and nothing to record.
    let count = store.list_oids(None).unwrap().len();
    let again = undo(Undoing::Operations(&two)).unwrap();
    assert_eq!((again.undo, again.already), (None, two.to_vec()));
    assert_eq!(store.list_oids(None).unwrap().len(), count);
    assert!(undo(Undoing::Operations(&["operation_0".to_owned()])).is_err());

    // Two at once do not lose what the other has left out.
    let more: Vec<String> = (0..6).map(|n| make_one(&store, &n.to_string())).collect();
    std::thread::scope(|s| {
        for oid in &more {
            let store = &store;
            s.spawn(move || {
                let what = [oid.clone()];
                Writer::new(store)
                    .undo("main", Undoing::Operations(&what), "human:a", None)
                    .unwrap();
            });
        }
    });
    assert_eq!(files(None), "a");
    let mut to = Writer::new(&store);
    let done = to.undo("main", last(None), "human:a", None).unwrap();
    assert_eq!(done.excluded, [first]);
}

#[test]
fn a_purge_evicts_only_what_nothing_else_has() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let large = |n: u8| {
        (0..700_000u32)
            .map(|i| (i / 7 % 251) as u8 ^ n)
            .collect::<Vec<_>>()
    };
    let mut make = |path: &str, content: &[u8], base: Option<&str>| {
        let mut op = Operation::on_file("s", "i", human("a"), OperationKind::PutFile, path);
        let blob = to.blob(content).unwrap();
        op.body.blob_oid = Some(blob.clone());
        op.body.base_blob_oid = base.map(str::to_owned);
        let oid = to.operation(op).unwrap();
        to.flush().unwrap();
        (oid, blob)
    };
    let one = make("a", b"secret", None);
    let same = [make("b", b"both", None), make("c", b"both", None)];
    let edit = make("d", b"after", Some(&one.1));
    let whole = make("e", &large(0), None);
    let is_stub = |blob: &str| store.get(blob).unwrap().get("undoOid").is_some();
    let mut told = Vec::new();
    let mut purge = |view: &str, oids: &[&str]| {
        let oids: Vec<String> = oids.iter().map(|o| o.to_string()).collect();
        let what = Undoing::Operations(&oids);
        Writer::new(&store).purge(view, what, "human:a", None, &mut |oid, content| {
            told.push((oid.to_owned(), content.to_vec()));
        })
    };

    // Another file and a later edit still need these.
    for (oid, blob) in [&same[0], &one] {
        let done = purge("main", &[oid]).unwrap();
        assert_eq!((done.purged, done.retained), (vec![], vec![blob.clone()]));
        assert!(!is_stub(blob));
    }
    // Once those are undone as well, nothing does.
    let done = purge("main", &[&one.0, &edit.0]).unwrap();
    assert_eq!(done.already, std::slice::from_ref(&one.0));
    assert_eq!(done.excluded, std::slice::from_ref(&edit.0));
    assert_eq!(done.purged.len(), 2);
    assert!(is_stub(&one.1) && is_stub(&edit.1));
    let record = store.get(&done.undo.unwrap()).unwrap();
    assert!(record.get("purged").is_some());
    let count = store.list_oids(None).unwrap().len();
    let again = purge("main", &[&one.0, &edit.0]).unwrap();
    assert_eq!((again.undo, again.purged), (None, vec![]));
    assert_eq!(store.list_oids(None).unwrap().len(), count);

    // All parts of a large content go, before what lists them.
    let parts: Vec<String> = match store.get(&whole.1).unwrap().get("chunks") {
        Some(avcs_core::Value::Arr(all)) => {
            all.iter().map(|p| p.as_str().unwrap().to_owned()).collect()
        }
        _ => panic!("in one piece"),
    };
    assert!(parts.len() > 1);
    purge("main", &[&whole.0]).unwrap();
    assert!(parts.iter().chain([&whole.1]).all(|blob| is_stub(blob)));
    assert_eq!(told[0], (one.0.clone(), b"secret".to_vec()));
    assert_eq!(told.last().unwrap().1, large(0));

    // Where another view has the operation, its content has to stay.
    let last = make_one(&store, "f");
    let mut to = Writer::new(&store);
    let head = to.checkpoint("main", "x", None).unwrap();
    to.line("rel/1", "main", Some(&head)).unwrap();
    to.flush().unwrap();
    let purge = |view: &str| {
        let what = [last.clone()];
        let mut to = Writer::new(&store);
        to.purge(
            view,
            Undoing::Operations(&what),
            "human:a",
            None,
            &mut |_, _| {},
        )
    };
    assert!(matches!(
        purge("main"),
        Err(WriteError::InOtherView { view, .. }) if view == "rel/1"
    ));
    let what = [last.clone()];
    let mut to = Writer::new(&store);
    to.undo("rel/1", Undoing::Operations(&what), "human:a", None)
        .unwrap();
    assert_eq!(purge("main").unwrap().purged.len(), 1);
}

#[test]
fn a_purge_leaves_no_copy_and_can_be_done_again() {
    let (_dir, store) = alone();
    let oid = make_one(&store, "a");
    let Some(blob) = store
        .get(&oid)
        .unwrap()
        .get("body")
        .and_then(|b| b.str_field("blobOid").map(str::to_owned))
    else {
        panic!("no content");
    };
    let what = [oid];
    let purge = || {
        let mut to = Writer::new(&store);
        to.purge(
            "main",
            Undoing::Operations(&what),
            "human:a",
            Some("r"),
            &mut |_, _| {},
        )
    };
    let original = store.get(&blob).unwrap();
    let kept = store.root().join("snapshot");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("main.cbor"), "a").unwrap();
    purge().unwrap();
    assert!(!kept.exists());
    // As if it had ended between the record and the eviction.
    store.overwrite_at(&blob, &original).unwrap();
    let again = purge().unwrap();
    assert_eq!(
        (again.purged, again.already),
        (vec![blob.clone()], what.to_vec())
    );
    let stub = store.get(&blob).unwrap();
    assert_eq!(stub.str_field("undoOid").map(str::to_owned), again.undo);
}

fn make_one(store: &ObjectStore, path: &str) -> String {
    let mut to = Writer::new(store);
    let oid = put(&mut to, "a", path, path, &[]);
    to.flush().unwrap();
    oid
}

fn operation_with(store: &ObjectStore, path: &str, blob: &str) -> String {
    let mut to = Writer::new(store);
    let mut op = Operation::on_file("s", "i", human("a"), OperationKind::PutFile, path);
    op.body.blob_oid = Some(blob.to_owned());
    let oid = to.operation(op).unwrap();
    to.flush().unwrap();
    oid
}

fn parts_of(store: &ObjectStore, blob: &str) -> Vec<String> {
    match store.get(blob).unwrap().get("chunks") {
        Some(avcs_core::Value::Arr(all)) => {
            let all = all.iter().map(|p| p.as_str().unwrap().to_owned());
            all.collect()
        }
        _ => panic!("in one piece"),
    }
}

fn purge(store: &ObjectStore, oids: &[&str]) -> Result<avcs_repo::Undone, WriteError> {
    let oids: Vec<String> = oids.iter().map(|o| o.to_string()).collect();
    let what = Undoing::Operations(&oids);
    Writer::new(store).purge("main", what, "human:a", None, &mut |_, _| {})
}

#[test]
fn a_purge_keeps_what_a_ref_or_another_large_content_needs() {
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let by_ref = to.blob(b"by a ref").unwrap();
    // Two that begin alike, and one that two operations have.
    let large = |last: u8| {
        let mut content: Vec<u8> = (0..700_000u32).map(|i| (i / 7 % 251) as u8).collect();
        *content.last_mut().unwrap() = last;
        content
    };
    let (one, other) = (to.blob(&large(1)).unwrap(), to.blob(&large(2)).unwrap());
    to.flush().unwrap();
    store.set_ref("mine", &by_ref).unwrap();
    let of_ref = operation_with(&store, "r", &by_ref);
    let of_one = operation_with(&store, "a", &one);
    let twice = ["b", "c"].map(|path| operation_with(&store, path, &other));
    let nothing = operation_with(&store, "n", "");
    let is_stub = |blob: &String| store.get(blob).unwrap().get("undoOid").is_some();

    let done = purge(&store, &[&of_ref, &nothing]).unwrap();
    assert_eq!((done.purged, done.retained), (vec![], vec![by_ref]));
    let (parts, others) = (parts_of(&store, &one), parts_of(&store, &other));
    let done = purge(&store, &[&of_one, &of_one]).unwrap();
    assert_eq!(done.excluded, [of_one]);
    assert!(is_stub(&one));
    assert!(parts.iter().any(|part| others.contains(part)));
    for part in parts {
        assert_eq!(is_stub(&part), !others.contains(&part));
    }
    // Nor do the parts go while another operation has the whole.
    purge(&store, &[&twice[0]]).unwrap();
    assert!(others.iter().chain([&other]).all(|blob| !is_stub(blob)));
}

#[test]
fn a_purge_takes_away_what_writers_left_and_the_folded_views_each_time() {
    let (_dir, store) = alone();
    let oid = make_one(&store, "a");
    let kept = store.root().join("snapshot");
    let left = store.root().join("objects/00/blob_00.json.tmp-1-0");
    // Also if nothing is left to evict.
    for _ in 0..2 {
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(left.parent().unwrap()).unwrap();
        std::fs::write(&left, "secret").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        let file = std::fs::File::options().write(true).open(&left).unwrap();
        file.set_modified(old).unwrap();
        purge(&store, &[&oid]).unwrap();
        assert!(!kept.exists() && !left.exists());
    }
}

#[cfg(unix)]
#[test]
fn a_purge_that_was_cut_off_can_still_evict_every_part() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, store) = alone();
    let mut to = Writer::new(&store);
    let large: Vec<u8> = (0..1_400_000u32).map(|i| (i / 7 % 251) as u8).collect();
    let whole = to.blob(&large).unwrap();
    to.flush().unwrap();
    let oid = operation_with(&store, "a", &whole);
    let parts = parts_of(&store, &whole);
    let dir_of = |blob: &str| store.root().join("objects").join(&blob[5..7]);
    let stuck = parts.iter().find(|p| dir_of(p) != dir_of(&whole)).unwrap();
    let set = |mode| std::fs::set_permissions(dir_of(stuck), PermissionsExt::from_mode(mode));
    set(0o555).unwrap();
    if std::fs::write(dir_of(stuck).join("x"), "").is_ok() {
        return; // Nothing keeps this user from writing.
    }
    let first = purge(&store, &[&oid]);
    set(0o755).unwrap();
    assert!(first.is_err());
    // What lists the parts is still there, and one of them may be gone.
    let other = parts.iter().find(|p| *p != stuck).unwrap();
    let stub = json!({ "type": "blob", "oid": other, "data": "", "encoding": "base64",
        "redacted": true, "undoOid": "undo_1" });
    store.overwrite_at(other, &stub.into()).unwrap();
    // What is left of it is not told as the content.
    let what = [oid];
    let what = Undoing::Operations(&what);
    let mut to = Writer::new(&store);
    to.purge("main", what, "human:a", None, &mut |_, _| panic!("told"))
        .unwrap();
    for blob in parts.iter().chain([&whole]) {
        assert!(store.get(blob).unwrap().get("undoOid").is_some());
    }
}

#[test]
fn an_undo_on_a_line_takes_back_only_what_was_made_there() {
    let (_dir, store) = alone();
    make_one(&store, "a");
    let mut to = Writer::new(&store);
    let head = to.checkpoint("main", "x", None).unwrap();
    to.line("rel/1", "main", Some(&head)).unwrap();
    to.flush().unwrap();
    let last = Undoing::Last { workspace: None };
    let refused = to.undo("rel/1", last, "human:a", None);
    assert!(matches!(refused, Err(WriteError::NothingToUndo(of)) if of == "line rel/1"));
}

#[test]
fn a_text_with_a_salt_has_another_in_each_part() {
    let (_dir, store) = alone();
    let find = |oid: &str| store.get(oid).ok().map(|v| Rc::new(v.into()));
    let salt = |oid: &str| store.get(oid).unwrap().str_field("salt").map(str::to_owned);
    let mut to = Writer::new(&store);
    // The parts are all alike.
    let long = vec![7; Writer::CHUNK_THRESHOLD + 1];
    let texts = [&long[..], &long, &long[1..], b"short", b"short", b""];
    let oids = texts.map(|text| to.blob_with_salt(text).unwrap());
    let plain = to.blob(&long).unwrap();
    to.flush().unwrap();

    let mut salts = Vec::new();
    for (oid, text) in oids.iter().zip(texts) {
        let blob = store.get(oid).unwrap();
        check_salt(&blob, &find).unwrap();
        salts.push(salt(oid).unwrap());
        let content = match blob.get("chunks") {
            Some(_) => {
                let parts = parts_of(&store, oid);
                assert_eq!(parts.len(), 5);
                salts.extend(parts.iter().map(|part| salt(part).unwrap()));
                let parts = parts.iter().map(|part| store.get(part).unwrap());
                parts.flat_map(|part| data_of(&part)).collect()
            }
            None => data_of(&blob),
        };
        assert_eq!(content, text);
    }
    assert!(store.get(&oids[2]).unwrap().get("chunks").is_none());
    let count = salts.len();
    assert_eq!(count, 6 + 2 * 5);
    salts.sort();
    salts.dedup();
    assert_eq!(salts.len(), count);
    let [one, other] = [0, 1].map(|at| store.get(&oids[at]).unwrap());
    check_masked(&one, &other, &find).unwrap();

    // The content of a file has none, and its oid follows from it.
    assert_eq!(plain, oid_of_content(&long).unwrap());
    let parts = parts_of(&store, &plain);
    assert!(parts.iter().chain([&plain]).all(|oid| salt(oid).is_none()));
}

fn data_of(blob: &avcs_core::Value) -> Vec<u8> {
    avcs_core::base64::decode_lenient(blob.str_field("data").unwrap())
}
