//! The store on its own; agreement with the TypeScript store is tested in `test/cross`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use avcs_core::identity::{Keypair, PublicKey};
use avcs_core::{Value, base64, compute_oid, identity};
use avcs_store::keystore::{KeyFile, Keystore};
use avcs_store::lock::{LockOptions, acquire};
use avcs_store::membership::Governance;
use avcs_store::redaction::{Redactions, apply_redactions};
use avcs_store::{ObjectStore, StoreError, find_repo_root, resolve_store_dir};

/// A scratch directory removed at the end of the test.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-rs-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn store(&self) -> ObjectStore {
        let s = ObjectStore::new(&self.0);
        s.init().unwrap();
        s
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn obj(json: &str) -> Value {
    Value::from_json(json).unwrap()
}

fn op(n: u32) -> Value {
    obj(&format!(r#"{{"type":"operation","lamport":{n}}}"#))
}

fn files_under(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| if p.is_dir() { files_under(&p) } else { 1 })
        .sum()
}

#[test]
fn put_is_idempotent_and_ignores_a_forged_oid() {
    let t = Scratch::new();
    let s = t.store();
    let oid = s.put(&op(1)).unwrap();
    let forged = obj(r#"{"type":"operation","lamport":1,"oid":"operation_forged"}"#);
    assert_eq!(s.put(&forged).unwrap(), oid);
    assert_eq!(s.read_obj_log().unwrap(), std::slice::from_ref(&oid));
    assert_eq!(s.get(&oid).unwrap().str_field("oid"), Some(oid.as_str()));
    assert!(matches!(
        s.get("operation_00"),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn the_gate_leaves_nothing_behind() {
    let t = Scratch::new();
    let s = t.store();
    let bad = obj(r#"{"type":"note","n":1.5}"#);
    assert!(s.put(&bad).is_err());
    assert!(s.put_many(&[op(1), bad]).is_err());
    assert!(s.put(&obj(r#"{"no":"type"}"#)).is_err());
    assert_eq!(files_under(&s.root().join("objects")), 0);
}

#[test]
fn oids_and_types_cannot_escape_the_store() {
    let t = Scratch::new();
    let s = t.store();
    for bad in [
        "../x",
        "blob_../../x",
        "a/b",
        "a\\b",
        "",
        ".",
        "blob_..",
        "x_a\0b",
    ] {
        let stub = obj(r#"{"type":"blob"}"#);
        assert!(
            matches!(s.overwrite_at(bad, &stub), Err(StoreError::InvalidOid(_))),
            "{bad:?}"
        );
        assert!(s.get(bad).is_err(), "{bad:?}");
        assert!(s.delete_object(bad).is_err(), "{bad:?}");
    }
    assert!(s.put(&obj(r#"{"type":"../../../x"}"#)).is_err());
    assert!(s.write_aux("../x", b"").is_err());
    assert!(s.write_aux("/x", b"").is_err());
    s.write_aux("cache/snap", b"1").unwrap();
    assert_eq!(s.read_aux("cache/snap").unwrap().unwrap(), b"1");
}

#[test]
fn a_redaction_whose_target_is_not_a_blob_oid_is_skipped_and_the_rest_apply() {
    let t = Scratch::new();
    let s = t.store();
    let victim = s.put(&op(1)).unwrap();
    let blob = r#"{"type":"blob","data":"c2VjcmV0","encoding":"base64"}"#;
    let blob = s.put(&obj(blob)).unwrap();
    let hex = "0123456789abcdef0123456789abcdef";
    let targets = [
        "blob_../../../escaped".to_owned(),
        victim,
        "a".repeat(300),
        format!("blob_{}", "a".repeat(300)),
        format!("blob_{}", &hex[1..]),
        format!("blob_{hex}0"),
        format!("blob_{}", hex.to_uppercase()),
        format!("blob_{}g", &hex[1..]),
        format!("blob_{hex}\\n"),
        format!(" blob_{hex}"),
        "blob_".to_owned(),
        String::new(),
        blob.clone(),
    ];
    for target in &targets {
        s.put(&obj(&format!(
            r#"{{"type":"redaction","blobOid":"{target}","reason":"r","by":"x"}}"#
        )))
        .unwrap();
    }
    let before = files_under(&t.0);
    let r = apply_redactions(&s, &[]).unwrap();
    assert_eq!((r.applied, r.refused.len()), (1, 0));
    assert_eq!(r.admins.governance, Governance::Ungoverned);
    assert_eq!(files_under(&t.0), before, "nothing but the blob is written");
    let kept = s.get(&blob).unwrap();
    assert_eq!(kept.get("redacted").and_then(Value::as_bool), Some(true));
    assert!(s.fsck(false).unwrap().ok());
}

/// A store with one blob, and the means to sign memberships and redactions of that blob.
struct Governed {
    store: ObjectStore,
    blob: String,
    root: Keypair,
    _dir: Scratch,
}

impl Governed {
    fn new() -> Self {
        let dir = Scratch::new();
        let store = dir.store();
        let blob = store
            .put(&obj(
                r#"{"type":"blob","data":"c2VjcmV0","encoding":"base64"}"#,
            ))
            .unwrap();
        Self {
            store,
            blob,
            root: keypair(),
            _dir: dir,
        }
    }

    /// Store `body`, signed by `signer` if there is one; returns its oid.
    fn put(&self, body: &str, signer: Option<&Keypair>) -> String {
        let mut v = obj(body);
        if let (Some(k), Value::Obj(m)) = (signer, &mut v) {
            let kind = m["type"].as_str().unwrap().to_owned();
            let sig = identity::sign_message(&k.private_key, &compute_oid(&kind, m).unwrap());
            let sig = format!(
                r#"{{"keyId":"k","alg":"ed25519","sig":"{}"}}"#,
                sig.unwrap()
            );
            m.insert("sig".into(), obj(&sig));
        }
        self.store.put(&v).unwrap()
    }

    /// Store a membership of `actor`; `rest` holds its role and any further fields.
    fn member(&self, actor: &str, key: &Keypair, rest: &str, signer: Option<&Keypair>) -> String {
        let pem = key.public_key.replace('\n', "\\n");
        self.put(
            &format!(
                r#"{{"type":"membership","actorId":"{actor}","publicKey":"{pem}","issuedBy":"r",{rest}}}"#
            ),
            signer,
        )
    }

    fn redaction(&self, reason: &str, by: &str, signer: Option<&Keypair>) -> String {
        let blob = &self.blob;
        self.put(
            &format!(
                r#"{{"type":"redaction","blobOid":"{blob}","reason":"{reason}","by":"{by}"}}"#
            ),
            signer,
        )
    }

    fn apply(&self) -> Redactions {
        let root = PublicKey::from_pem(&self.root.public_key).unwrap();
        apply_redactions(&self.store, &[root]).unwrap()
    }

    fn content(&self) -> Vec<u8> {
        let blob = self.store.get(&self.blob).unwrap();
        base64::decode_lenient(blob.str_field("data").unwrap())
    }
}

fn keypair() -> Keypair {
    identity::generate_keypair().unwrap()
}

const ADMIN: &str = r#""role":"admin","createdAt":"2026-01-02""#;
const REVOKED: &str = r#""role":"admin","createdAt":"2026-01-02","revokedAt":"2026-01-03""#;

#[test]
fn an_admin_vouched_for_by_the_root_can_redact() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let refused = [
        g.redaction("unsigned", "human:a", None),
        g.redaction("wrong key", "human:a", Some(&other)),
        g.redaction("wrong name", "human:b", Some(&admin)),
        g.redaction("root is no admin", "r", Some(&g.root)),
    ];
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, refused.len()));
    assert!(refused.iter().all(|o| r.refused.contains(o)));
    assert_eq!(g.content(), b"secret");

    g.redaction("leak", "human:a", Some(&admin));
    let r = g.apply();
    assert_eq!(r.applied, 1);
    assert_eq!(r.admins.governance, Governance::Rooted);
    assert!(!r.admins.is_empty() && r.admins.unverified.is_empty());
    assert_eq!(g.apply().applied, 0, "idempotent");
    assert_eq!(g.content(), b"[REDACTED: leak]");
    assert!(g.store.fsck(false).unwrap().ok());
}

#[test]
fn a_membership_the_root_did_not_sign_makes_no_admin() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let mut unverified = vec![
        g.member("human:b", &other, ADMIN, None),
        g.member("human:c", &other, ADMIN, Some(&other)),
        g.member("human:d", &other, ADMIN, Some(&admin)),
        // Claims the name of a real admin.
        g.member("human:a", &other, ADMIN, Some(&other)),
    ];
    // Signed by the root, but not as an admin.
    g.member("human:e", &other, r#""role":"maintainer""#, Some(&g.root));
    for by in ["human:a", "human:b", "human:c", "human:d", "human:e"] {
        g.redaction("forged", by, Some(&other));
    }
    let mut r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, 5));
    unverified.sort();
    r.admins.unverified.sort();
    assert_eq!(r.admins.unverified, unverified);

    g.redaction("leak", "human:a", Some(&admin));
    assert_eq!(g.apply().applied, 1, "the real admin still counts");
}

#[test]
fn a_membership_changed_after_signing_makes_no_admin() {
    let g = Governed::new();
    let member = keypair();
    let oid = g.member("human:a", &member, r#""role":"reader""#, Some(&g.root));
    let Value::Obj(mut m) = g.store.get(&oid).unwrap() else {
        panic!("an object");
    };
    m.insert("role".into(), "admin".into());
    g.store.overwrite_at(&oid, &Value::Obj(m)).unwrap();
    g.redaction("leak", "human:a", Some(&member));
    let r = g.apply();
    assert_eq!((r.applied, r.admins.unverified), (0, vec![oid]));
}

#[test]
fn a_revoked_key_stays_revoked() {
    let g = Governed::new();
    let (old, new) = (keypair(), keypair());
    g.member("human:a", &old, ADMIN, Some(&g.root));
    g.member("human:a", &old, REVOKED, Some(&g.root));
    // Neither a later date nor another name brings the key back.
    let later = r#""role":"admin","createdAt":"2099-01-01""#;
    g.member("human:a", &old, later, Some(&g.root));
    g.member("human:b", &old, ADMIN, Some(&g.root));
    g.redaction("a", "human:a", Some(&old));
    g.redaction("b", "human:b", Some(&old));
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, 2));
    assert!(r.admins.is_empty());
    assert_eq!(r.admins.governance, Governance::Rooted);

    g.member("human:a", &new, ADMIN, Some(&g.root));
    g.redaction("leak", "human:a", Some(&new));
    assert_eq!(g.apply().applied, 1, "a new key can be appointed");
    assert_eq!(g.content(), b"[REDACTED: leak]");
}

#[test]
fn a_revocation_needs_the_root_signature_too() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.member("human:b", &other, ADMIN, Some(&g.root));
    let unsigned = g.member("human:a", &admin, REVOKED, None);
    let by_admin = r#""role":"admin","revokedAt":"2026-01-04""#;
    let by_admin = g.member("human:a", &admin, by_admin, Some(&other));
    let no_key = r#"{"type":"membership","actorId":"human:a","publicKey":"?","revokedAt":"t"}"#;
    let no_key = g.put(no_key, Some(&g.root));
    g.redaction("leak", "human:a", Some(&admin));
    let r = g.apply();
    assert_eq!(r.applied, 1);
    assert_eq!(r.admins.unverified.len(), 3);
    assert!(
        [unsigned, by_admin, no_key]
            .iter()
            .all(|o| r.admins.unverified.contains(o))
    );
}

#[test]
fn without_a_root_key_nobody_is_an_admin_and_the_result_says_so() {
    let g = Governed::new();
    let admin = keypair();
    let member = g.member("human:a", &admin, ADMIN, Some(&g.root));
    let red = g.redaction("leak", "human:a", Some(&admin));
    let r = apply_redactions(&g.store, &[]).unwrap();
    assert_eq!((r.applied, r.refused), (0, vec![red]));
    assert_eq!(r.admins.governance, Governance::NoRoot);
    assert!(r.admins.is_empty());
    assert_eq!(r.admins.unverified, [member]);
    assert_eq!(g.content(), b"secret");

    assert_eq!(g.apply().applied, 1, "registering the root is enough");
}

#[test]
fn every_verified_key_of_an_actor_counts() {
    let g = Governed::new();
    let keys = [keypair(), keypair(), keypair()];
    for k in &keys {
        g.member("human:a", k, ADMIN, Some(&g.root));
    }
    g.member("human:a", &keypair(), ADMIN, None);
    g.member("human:a", &keys[1], REVOKED, Some(&g.root));
    let reds = keys
        .each_ref()
        .map(|k| g.redaction(&k.public_key[40..60], "human:a", Some(k)));
    let r = g.apply();
    assert_eq!(r.refused, [reds[1].clone()], "only the revoked key is out");
}

#[test]
fn a_dropped_batch_writes_nothing_and_a_live_one_reads_its_own_writes() {
    let t = Scratch::new();
    let s = t.store();
    let mut b = s.batch();
    let oid = b.put(&op(1)).unwrap();
    b.append_entity_index("file:a", &oid);
    assert!(b.has(&oid).unwrap() && !s.has(&oid).unwrap());
    assert_eq!(
        b.read_op_log().unwrap()[0].meta.as_ref().unwrap().lamport,
        1
    );
    assert_eq!(
        b.read_entity_index("file:a").unwrap(),
        std::slice::from_ref(&oid)
    );
    drop(b);
    assert!(s.read_op_log().unwrap().is_empty());

    let mut b = s.batch();
    b.put(&op(1)).unwrap();
    b.append_entity_index("file:a", &oid);
    b.commit().unwrap();
    assert!(s.has(&oid).unwrap());
    assert_eq!(s.read_entity_index("file:a").unwrap(), [oid]);
}

#[test]
fn another_store_can_pack_while_this_one_is_open() {
    let t = Scratch::new();
    let (a, b) = (t.store(), t.store());
    let oids: Vec<_> = (0..300).map(op).collect();
    let oids: Vec<_> = a
        .put_many(&oids)
        .unwrap()
        .into_iter()
        .map(|p| p.oid)
        .collect();
    let blob = a
        .put(&obj(r#"{"type":"blob","data":"","encoding":"base64"}"#))
        .unwrap();
    assert!(
        !a.has("operation_00").unwrap(),
        "caches the empty pack index"
    );
    assert_eq!(b.pack().unwrap(), 300);
    assert_eq!(
        files_under(&a.root().join("objects")),
        1,
        "the blob stays loose"
    );
    for o in &oids {
        a.get(o).unwrap();
    }
    assert_eq!(a.list_oids(None).unwrap().len(), 301);
    assert!(a.has(&blob).unwrap());
    assert!(a.fsck(false).unwrap().ok());
}

#[test]
fn fsck_finds_damage_and_rebuilds_the_log() {
    let t = Scratch::new();
    let s = t.store();
    let (a, b) = (s.put(&op(1)).unwrap(), s.put(&op(2)).unwrap());
    let path = |o: &str| {
        s.root()
            .join("objects")
            .join(&o[10..12])
            .join(format!("{o}.json"))
    };
    fs::remove_file(s.root().join("oplog")).unwrap();
    let r = s.fsck(true).unwrap();
    assert!(!r.ok() && r.rebuilt == Some(2));
    assert!(s.fsck(false).unwrap().ok());

    fs::copy(path(&a), path(&b)).unwrap();
    fs::write(path(&a), [0xa1]).unwrap();
    assert_eq!(s.fsck(false).unwrap().corrupt.len(), 2);
    assert!(matches!(s.get(&a), Err(StoreError::Corrupt { .. })));
}

#[test]
fn a_pointer_file_shares_one_store() {
    let t = Scratch::new();
    let main = t.0.join("main");
    fs::create_dir_all(&main).unwrap();
    ObjectStore::new(&main).init().unwrap();
    let linked = t.0.join("linked/deep");
    fs::create_dir_all(&linked).unwrap();
    fs::write(t.0.join("linked/.avcs"), "avcsdir:  ../main/.avcs \n").unwrap();
    assert_eq!(resolve_store_dir(&t.0.join("linked")), main.join(".avcs"));
    assert_eq!(find_repo_root(&linked), Some(t.0.join("linked")));
}

#[test]
fn locks_exclude_time_out_and_are_reclaimed() {
    let t = Scratch::new();
    let short = LockOptions {
        max_wait: Duration::from_millis(60),
        ..Default::default()
    };
    let held = acquire(&t.0, "line:feature/x", &short).unwrap();
    assert!(matches!(
        acquire(&t.0, "line:feature/x", &short),
        Err(StoreError::LockTimeout(_))
    ));
    drop(held);
    drop(acquire(&t.0, "line:feature/x", &short).unwrap());

    // A crashed holder: an old stamp is reclaimed, a missing one is not.
    fs::create_dir(t.0.join("dead.lock")).unwrap();
    assert!(acquire(&t.0, "dead", &short).is_err());
    fs::write(t.0.join("dead.lock/owner"), "1:1000").unwrap();
    drop(acquire(&t.0, "dead", &short).unwrap());
    assert!(!t.0.join("dead.lock").exists());
}

#[test]
fn a_heartbeat_keeps_a_long_held_lock_alive() {
    let t = Scratch::new();
    let opts = LockOptions {
        max_wait: Duration::from_millis(900),
        stale: Duration::from_millis(400),
        heartbeat: Some(Duration::from_millis(50)),
    };
    let held = acquire(&t.0, "watch", &opts).unwrap();
    assert!(acquire(&t.0, "watch", &opts).is_err());
    drop(held);
    assert!(!t.0.join("watch.lock").exists());
}

#[test]
fn key_files_are_private_even_when_replacing_a_loose_one() {
    let t = Scratch::new();
    let ks = Keystore::new(&t.0);
    let key = KeyFile {
        actor_id: "human:h".into(),
        private_key: "k".into(),
        actor_kind: None,
    };
    fs::create_dir_all(t.0.join("private")).unwrap();
    fs::write(t.0.join("private/human:h.json"), "x".repeat(500)).unwrap();
    assert_eq!(
        ks.load("human:h").unwrap(),
        None,
        "unparseable counts as absent"
    );
    let path = ks.save(&key).unwrap();
    assert_eq!(ks.load("human:h").unwrap(), Some(key.clone()));
    assert_eq!(ks.list().unwrap(), ["human:h"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
    }
    assert!(!format!("{key:?}").contains("private"));
    assert!(ks.load("../x").is_err());
}
