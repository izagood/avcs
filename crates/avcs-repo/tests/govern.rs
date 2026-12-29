//! Promotions, the rules of a view, and redactions.

mod common;

use avcs_core::Value;
use avcs_core::identity::Keypair;
use avcs_objects::{EvidenceKind, OperationStatus, RoleName};
use avcs_repo::{
    Eviction, FoldOptions, RepoError, Signer, WriteError, Writer, count_evicted, finish_redactions,
    fold_view, pieces, rules_of, set_aside,
};
use avcs_store::ObjectStore;
use avcs_store::lock::LockOptions;
use avcs_store::redaction::apply_redactions;
use common::{Dir, Repo, keypair};
use serde_json::json;

fn signer(key: &Keypair) -> Signer {
    Signer {
        key_id: "k".into(),
        private_key: key.private_key.clone(),
    }
}

fn by<'s>(store: &'s ObjectStore, key: &Keypair) -> Writer<'s> {
    Writer::new(store).signed_by(signer(key))
}

/// An operation that writes `text` to `path`.
fn write(repo: &Repo, path: &str, text: &[u8], deps: &[&str], key: Option<&Keypair>) -> String {
    let mut to = Writer::new(&repo.store);
    let blob = to.blob(text).unwrap();
    to.flush().unwrap();
    repo.put(
        json!({ "type": "operation", "sessionOid": "s", "intentOid": repo.intent(),
            "actor": { "kind": "ai_agent", "id": "a" },
            "target": { "entityKind": "file", "entityId": path },
            "body": { "kind": "put_file", "path": path, "blobOid": blob },
            "causalDeps": deps, "preconditions": [], "effects": {}, "declaredPurpose": "p",
            "status": "proposed", "lamport": deps.len() + 1, "createdAt": "t" }),
        key,
    )
}

fn blob_of(repo: &Repo, op: &str) -> String {
    let op = repo.store.get(op).unwrap();
    let blob = op.get("body").and_then(|b| b.str_field("blobOid"));
    blob.unwrap().to_owned()
}

fn status(repo: &Repo, op: &str) -> Option<OperationStatus> {
    let fold = fold_view(&repo.store, "main", &FoldOptions::default()).unwrap();
    fold.reduction.statuses.get(op).cloned()
}

fn all(repo: &Repo) -> (Vec<String>, std::collections::BTreeMap<String, String>) {
    let mut oids = repo.store.list_oids(None).unwrap();
    oids.sort();
    (oids, repo.store.list_refs().unwrap())
}

fn needs(e: WriteError) -> RoleName {
    match e {
        WriteError::Role { needs, .. } => needs,
        e => panic!("{e}"),
    }
}

#[test]
fn an_operation_counts_once_a_reviewer_promotes_it() {
    let repo = Repo::new();
    let (proposer, reviewer) = (repo.member("a", "proposer"), repo.member("r", "reviewer"));
    let good = write(&repo, "good", b"1", &[], Some(&proposer));
    let first = write(&repo, "first", b"2", &[&good], None);
    let second = write(&repo, "second", b"3", &[&first], Some(&keypair()));
    let mut both = vec![first.clone(), second.clone()];
    both.sort();
    assert_eq!(
        set_aside(&repo.store, std::slice::from_ref(&second)).unwrap(),
        both
    );
    assert_eq!(
        set_aside(&repo.store, std::slice::from_ref(&good)).unwrap(),
        [""; 0]
    );
    assert_eq!(status(&repo, &first), Some(OperationStatus::Quarantined));

    let before = all(&repo);
    for (key, who) in [(&proposer, "a"), (&proposer, "r"), (&reviewer, "a")] {
        let mut to = by(&repo.store, key);
        let refused = to.promote(vec![first.clone()], who, None).unwrap_err();
        assert_eq!(needs(refused), RoleName::Reviewer);
        to.flush().unwrap();
    }
    let mut to = by(&repo.store, &reviewer);
    assert!(to.promote(vec![], "r", None).is_err());
    assert!(to.promote(vec![blob_of(&repo, &first)], "r", None).is_err());
    assert_eq!(all(&repo), before);

    to.promote(vec![first.clone()], "r", Some("fine")).unwrap();
    to.flush().unwrap();
    let left = set_aside(&repo.store, &both).unwrap();
    assert_eq!(left.iter().collect::<Vec<_>>(), [&second]);
    assert_ne!(status(&repo, &first), Some(OperationStatus::Quarantined));
    assert_eq!(status(&repo, &second), Some(OperationStatus::Quarantined));
}

#[test]
fn only_an_admin_changes_the_rules_of_a_view() {
    let repo = Repo::new();
    let (admin, maintainer) = (repo.member("d", "admin"), repo.member("m", "maintainer"));
    let before = all(&repo);
    for (key, who) in [(&maintainer, "m"), (&maintainer, "d"), (&admin, "m")] {
        let refused = by(&repo.store, key)
            .protect("main", who, false, |_| ())
            .unwrap_err();
        assert_eq!(needs(refused), RoleName::Admin);
    }
    let unsigned = Writer::new(&repo.store).protect("main", "d", false, |_| ());
    assert_eq!(needs(unsigned.unwrap_err()), RoleName::Admin);
    let mut to = by(&repo.store, &admin);
    assert!(to.protect("none", "d", false, |_| ()).is_err());
    assert!(
        to.protect("main", "d", false, |p| p.required_approvals = -1)
            .is_err()
    );
    for role in [RoleName::Reviewer, RoleName::Other("x".into())] {
        assert!(
            to.protect("main", "d", false, |p| p.finalize_role = role)
                .is_err()
        );
    }
    for kind in ["unit-test", "custom:"] {
        let kinds = vec![EvidenceKind::from(kind)];
        assert!(
            to.protect("main", "d", false, |p| p.required_checks = kinds)
                .is_err()
        );
    }
    assert_eq!(all(&repo), before);

    let (none, first) = to
        .protect("main", "d", false, |p| p.required_approvals = 2)
        .unwrap();
    assert_eq!(none, None);
    assert_eq!(
        (first.required_approvals, first.require_up_to_date),
        (2, true)
    );
    assert!(!first.allow_force_push);
    let kinds = vec![EvidenceKind::UnitTest, EvidenceKind::from("custom:x")];
    let (old, new) = to
        .protect("main", "d", false, |p| p.required_checks = kinds)
        .unwrap();
    assert_eq!(old.unwrap().required_approvals, 2);
    assert_eq!((new.required_approvals, new.required_checks.len()), (2, 2));
    // The same again is not written.
    let before = all(&repo);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    by(&repo.store, &admin)
        .at(later)
        .protect("main", "d", false, |_| ())
        .unwrap();
    assert_eq!(all(&repo), before);
}

#[test]
fn rules_that_nobody_could_meet_are_refused_without_members() {
    let dir = Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    let mut to = Writer::new(&store);
    assert!(to.protect("main", "", false, |_| ()).is_err());
    assert_eq!(store.get_ref("protection:main").unwrap(), None);
    let (_, rules) = to
        .protect("main", "", false, |p| p.required_approvals = 0)
        .unwrap();
    assert_eq!(rules.sig, None);
    assert!(store.get_ref("protection:main").unwrap().is_some());
}

#[test]
fn a_redaction_evicts_what_was_looked_at() {
    let repo = Repo::new();
    let (proposer, admin) = (repo.member("a", "proposer"), repo.member("d", "admin"));
    // In parts, of which the first two are the same and one is in another content as well.
    let part = |byte: u8| vec![byte; Writer::CHUNK_SIZE];
    let long = [part(1), part(1), part(2), part(3), part(4)].concat();
    let other = [part(5), part(6), part(7), part(8), part(4)].concat();
    let op = write(&repo, "secret", &long, &[], Some(&proposer));
    let same = write(&repo, "copy", &long, &[&op], Some(&proposer));
    let shares = write(&repo, "shares", &other, &[], Some(&proposer));
    let later = write(&repo, "secret", b"more", &[&op], Some(&proposer));
    let (blob, sharing) = (blob_of(&repo, &op), blob_of(&repo, &shares));

    let what = Eviction::of(&repo.store, &blob).unwrap();
    assert_eq!((what.blobs.len(), what.length), (5, long.len()));
    assert_eq!(what.blobs.last(), Some(&blob));
    let files: Vec<&String> = what.operations.keys().collect();
    assert_eq!(files, ["copy", "secret", "shares"]);
    assert!(what.operations["copy"].contains(&same));
    assert_eq!(what.broken.iter().collect::<Vec<_>>(), [&sharing]);
    assert_eq!(what.staying.len(), 1);
    assert!(what.staying["secret"].contains(&blob_of(&repo, &later)));
    assert!(matches!(
        Eviction::of(&repo.store, &op),
        Err(WriteError::Repo(RepoError::Store(_)))
    ));

    // Nothing goes if it would not count, or is not what was looked at.
    let before = all(&repo);
    for (key, who) in [(&proposer, "a"), (&proposer, "d"), (&admin, "a")] {
        let refused = by(&repo.store, key).redact(&what, who, "r").unwrap_err();
        assert_eq!(needs(refused), RoleName::Admin);
    }
    assert_eq!(all(&repo), before);
    write(&repo, "third", &long, &[], Some(&proposer));
    let now = Eviction::of(&repo.store, &blob).unwrap();
    assert_ne!(now.digest(), what.digest());
    let mut to = by(&repo.store, &admin);
    assert!(matches!(
        to.redact(&what, "d", "r"),
        Err(WriteError::Changed)
    ));
    let is_evicted = |store: &ObjectStore, oid: &str| {
        let blob = store.get(oid).unwrap();
        blob.get("redacted").and_then(Value::as_bool) == Some(true)
    };
    assert!(what.blobs.iter().all(|b| !is_evicted(&repo.store, b)));

    let made = to.redact(&now, "d", "leaked").unwrap();
    assert_eq!(made.len(), 5);
    assert!(what.blobs.iter().all(|b| is_evicted(&repo.store, b)));
    assert!(!is_evicted(&repo.store, &blob_of(&repo, &later)));
    let redactions = apply_redactions(&repo.store).unwrap();
    assert_eq!((redactions.applied, redactions.refused.len()), (0, 0));
    assert!(matches!(
        Eviction::of(&repo.store, &blob),
        Err(WriteError::Evicted(_))
    ));
}

#[test]
fn the_hash_of_a_text_with_a_salt_does_not_stay() {
    let repo = Repo::new();
    let admin = repo.member("d", "admin");
    for (salt, is_there) in [(None, true), (Some("0".repeat(32)), false)] {
        let mut blob = json!({ "type": "blob", "data": "c2VjcmV0", "encoding": "base64" });
        if let Some(salt) = salt {
            blob["salt"] = salt.into();
        }
        let blob = repo.put(blob, None);
        let what = Eviction::of(&repo.store, &blob).unwrap();
        let made = by(&repo.store, &admin).redact(&what, "d", "r").unwrap();
        let redaction = repo.store.get(&made[0]).unwrap();
        assert_eq!(redaction.get("sha256").is_some(), is_there);
        // It counts all the same.
        let blob = repo.store.get(&blob).unwrap();
        assert_eq!(blob.get("redacted"), Some(&Value::Bool(true)));
    }
}

#[test]
fn the_hash_of_a_part_of_a_text_with_a_salt_does_not_stay() {
    let repo = Repo::new();
    let admin = repo.member("d", "admin");
    let long = [1, 2, 3, 4, 5]
        .map(|byte| vec![byte; Writer::CHUNK_SIZE])
        .concat();
    // Whether the hash stays if one part of `whole` goes, and then all that is left.
    let stays = |whole: &str| {
        let part = pieces(&repo.store, whole).unwrap().swap_remove(0);
        [part.as_str(), whole].map(|blob| {
            let what = Eviction::of(&repo.store, blob).unwrap();
            let made = by(&repo.store, &admin).redact(&what, "d", "r").unwrap();
            assert_eq!(made.len(), what.blobs.len());
            let of = |oid: &String| repo.store.get(oid).unwrap().get("sha256").is_some();
            let stays: Vec<bool> = made.iter().map(of).collect();
            assert!(stays.iter().all(|s| *s == stays[0]));
            stays[0]
        })
    };
    let mut to = Writer::new(&repo.store);
    let salted = to.blob_with_salt(&long).unwrap();
    let plain = to.blob(&long).unwrap();
    to.flush().unwrap();

    // Parts without a salt, of a text that has one.
    let bare = [6, 7].map(|byte| {
        let data = avcs_core::base64::encode(&[byte; 9]);
        repo.put(
            json!({ "type": "blob", "data": data, "encoding": "base64" }),
            None,
        )
    });
    let bare = json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
        "chunks": bare, "salt": "0".repeat(32) });
    let bare = repo.put(bare, None);

    assert_eq!(stays(&salted), [false, false]);
    assert_eq!(stays(&bare), [false, false]);
    // As before.
    assert_eq!(stays(&plain), [true, true]);
}

/// A redaction of `blob` that says it is by `by`.
fn redaction(repo: &Repo, blob: &str, by: &str, key: Option<&Keypair>) -> String {
    repo.put(
        json!({ "type": "redaction", "blobOid": blob, "sha256": "0", "length": 1, "reason": "r",
            "by": by, "createdAt": "t" }),
        key,
    )
}

#[test]
fn what_an_admin_signed_is_evicted_without_another_signature() {
    let repo = Repo::new();
    let (proposer, admin) = (repo.member("a", "proposer"), repo.member("d", "admin"));
    let maintainer = repo.member("m", "maintainer");
    let long = [1, 2, 3, 4, 5]
        .map(|byte| vec![byte; Writer::CHUNK_SIZE])
        .concat();
    let blob = blob_of(&repo, &write(&repo, "f", &long, &[], Some(&proposer)));
    let all_of_it = pieces(&repo.store, &blob).unwrap();
    assert_eq!((all_of_it.len(), all_of_it.last()), (6, Some(&blob)));

    // Whatever others say, it does not go, and it is told what they named.
    redaction(&repo, &all_of_it[0], "d", None);
    redaction(&repo, &all_of_it[1], "d", Some(&proposer));
    redaction(&repo, &all_of_it[2], "m", Some(&maintainer));
    redaction(&repo, &blob, "d", Some(&keypair()));
    let done = finish_redactions(&repo.store).unwrap();
    assert_eq!(done.evicted, 0);
    let named = [0, 1, 2, 5].map(|i| all_of_it[i].clone());
    assert_eq!(done.left, named.into());
    assert_eq!(count_evicted(&repo.store, &all_of_it).unwrap(), 0);

    // One part goes. What stands in for it is not counted as a part of the content.
    redaction(&repo, &all_of_it[0], "d", Some(&admin));
    let done = finish_redactions(&repo.store).unwrap();
    assert_eq!((done.evicted, done.left.len()), (1, 3));
    let what = Eviction::of(&repo.store, &blob).unwrap();
    assert_eq!((what.gone, what.blobs.len()), (1, 5));
    assert_eq!(what.length, 4 * Writer::CHUNK_SIZE);

    for blob in &all_of_it[1..] {
        redaction(&repo, blob, "d", Some(&admin));
    }
    let before = all(&repo);
    let done = finish_redactions(&repo.store).unwrap();
    assert_eq!((done.evicted, done.left.len()), (5, 0));
    assert_eq!(count_evicted(&repo.store, &all_of_it).unwrap(), 6);
    // A greater redaction for what is gone takes the place of the other, but evicts nothing.
    assert_eq!(all(&repo), before);
    let first = redaction(&repo, &blob, "d", Some(&admin));
    let greater = (0..).find(|n: &u32| {
        let oid = repo.put(
            json!({ "type": "redaction", "blobOid": blob, "sha256": "0", "length": 1, "by": "d",
                "reason": n.to_string(), "createdAt": "t" }),
            Some(&admin),
        );
        oid > first
    });
    assert!(greater.is_some());
    assert_eq!(finish_redactions(&repo.store).unwrap().evicted, 0);
}

#[test]
fn rules_that_no_admin_signed_are_not_kept() {
    let repo = Repo::new();
    let (admin, maintainer) = (repo.member("d", "admin"), repo.member("m", "maintainer"));
    // Each at a time of its own, as the first copy of an object stays.
    let count = std::cell::Cell::new(0);
    let rules = |view: &str, key: Option<&Keypair>| {
        count.set(count.get() + 1);
        let oid = repo.put(
            json!({ "type": "protection", "view": view, "requiredApprovals": 2,
                "requireOwnerApproval": true, "requiredChecks": [], "finalizeRole": "maintainer",
                "requireSignedOps": true, "requireUpToDate": true, "allowForcePush": false,
                "createdAt": count.get().to_string() }),
            key,
        );
        repo.store.set_ref("protection:main", &oid).unwrap();
        rules_of(&repo.store, "main").unwrap().unwrap().is_confirmed
    };
    let stranger = keypair();
    for (view, key) in [
        ("main", None),
        ("main", Some(&maintainer)),
        ("main", Some(&stranger)),
        ("other", Some(&admin)),
    ] {
        assert!(!rules(view, key));
        let before = all(&repo);
        let mut to = by(&repo.store, &admin);
        let refused = to.protect("main", "d", false, |p| p.required_approvals = 1);
        match refused.unwrap_err() {
            WriteError::Unconfirmed(rules) => assert!(rules.require_owner_approval),
            e => panic!("{e}"),
        }
        assert_eq!(all(&repo), before);
    }
    // Rules that say the same are signed, although nothing about them is new.
    rules("main", None);
    let same = |p: &mut avcs_objects::Protection| {
        p.required_approvals = 2;
        p.require_owner_approval = true;
    };
    let mut to = by(&repo.store, &admin);
    let (before, after) = to.protect("main", "d", true, same).unwrap();
    assert!(before.unwrap().require_owner_approval && after.require_owner_approval);
    assert!(rules_of(&repo.store, "main").unwrap().unwrap().is_confirmed);
    // Nothing of rules that are not confirmed is left if all are given.
    rules("main", None);
    let (_, after) = to.protect("main", "d", true, |_| ()).unwrap();
    assert!(!after.require_owner_approval && after.required_approvals == 1);
    // Those that an admin signed are kept.
    assert!(rules("main", Some(&admin)));
    let kept = to.protect("main", "d", false, |p| p.required_approvals = 1);
    assert!(kept.unwrap().1.require_owner_approval);
}

#[test]
fn what_is_told_of_a_content_is_all_there_is() {
    let repo = Repo::new();
    let (proposer, admin) = (repo.member("a", "proposer"), repo.member("d", "admin"));
    let op = write(&repo, "f", b"secret", &[], Some(&proposer));
    let gone = blob_of(&repo, &write(&repo, "f", b"gone", &[&op], Some(&proposer)));
    redaction(&repo, &gone, "d", Some(&admin));
    finish_redactions(&repo.store).unwrap();
    let missing = blob_of(
        &repo,
        &write(&repo, "f", b"missing", &[&op], Some(&proposer)),
    );
    repo.store.delete_object(&missing).unwrap();
    let blob = blob_of(&repo, &op);
    // What names it but does not count is no reason to look again.
    redaction(&repo, &blob, "d", None);
    let before = Eviction::of(&repo.store, &blob).unwrap();
    assert_eq!((before.others, before.staying.len()), (0, 0));
    repo.put(
        json!({ "type": "evidence", "targetOid": op, "logOid": blob, "kind": "lint",
            "result": "pass", "producedBy": { "kind": "ci", "id": "c" }, "createdAt": "t" }),
        None,
    );
    let after = Eviction::of(&repo.store, &blob).unwrap();
    assert_eq!(after.others, 1);
    assert_ne!(after.digest(), before.digest());

    // A content that is not here is not evicted, and a redaction that names none names nothing.
    assert_eq!(
        count_evicted(&repo.store, &[missing.clone(), gone]).unwrap(),
        1
    );
    redaction(&repo, &missing, "d", None);
    redaction(&repo, "../x", "d", None);
    redaction(&repo, &op, "d", None);
    let kept = repo.store.root().join("snapshot");
    std::fs::create_dir_all(&kept).unwrap();
    let done = finish_redactions(&repo.store).unwrap();
    assert_eq!((done.evicted, done.left), (0, [blob.clone()].into()));
    assert!(!kept.exists());

    // Only operations are set aside, also if the head of another view cannot be read.
    let stranger = write(&repo, "g", b"g", &[], None);
    let lost = format!("operation_{}", "0".repeat(32));
    let head = repo.checkpoint(&[&lost], "t");
    let view = json!({ "type": "view", "name": "x", "baseViewOid": null, "createdAt": "t",
        "query": { "includeStatuses": ["accepted"] } });
    let view = repo.put(view, None);
    repo.store.set_ref("view:x", &view).unwrap();
    repo.store.set_ref("head:x", &head).unwrap();
    let asked = [stranger.clone(), blob, lost];
    assert_eq!(set_aside(&repo.store, &asked).unwrap(), [stranger]);
}

#[test]
fn rules_are_for_the_view_they_are_set_for() {
    let dir = Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    let mut to = Writer::new(&store);
    let owner = to.protect("main", "", false, |p| {
        p.required_approvals = 0;
        p.require_owner_approval = true;
    });
    assert!(owner.is_err());
    let (_, rules) = to
        .protect("main", "", false, |p| {
            p.required_approvals = 0;
            p.view = "other".into();
        })
        .unwrap();
    assert_eq!(rules.view, "main");
    // Without members nobody has to sign them.
    assert!(rules_of(&store, "main").unwrap().unwrap().is_confirmed);
    let of_main = store.get_ref("protection:main").unwrap().unwrap();
    store.set_ref("protection:other", &of_main).unwrap();
    assert!(rules_of(&store, "other").unwrap().unwrap().is_confirmed);
}

#[test]
fn rules_wait_while_others_are_changing_them() {
    let repo = Repo::new();
    let admin = repo.member("d", "admin");
    let lock = repo
        .store
        .lock("protection:main", &LockOptions::default())
        .unwrap();
    std::thread::scope(|scope| {
        let (repo, admin) = (&repo, &admin);
        let change = scope.spawn(move || {
            by(&repo.store, admin)
                .protect("main", "d", false, |_| ())
                .unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(repo.store.get_ref("protection:main").unwrap(), None);
        drop(lock);
        change.join().unwrap();
    });
    assert!(repo.store.get_ref("protection:main").unwrap().is_some());
}
