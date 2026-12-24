//! The store on its own; agreement with the TypeScript store is tested in `test/cross`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use avcs_core::{Value, base64, compute_oid, identity};
use avcs_store::keystore::{KeyFile, Keystore};
use avcs_store::lock::{LockOptions, acquire};
use avcs_store::redaction::apply_redactions;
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
    assert_eq!(apply_redactions(&s).unwrap(), 1);
    assert_eq!(files_under(&t.0), before, "nothing but the blob is written");
    let kept = s.get(&blob).unwrap();
    assert_eq!(kept.get("redacted").and_then(Value::as_bool), Some(true));
    assert!(s.fsck(false).unwrap().ok());
}

#[test]
fn governed_redactions_need_an_admin_signature() {
    let t = Scratch::new();
    let s = t.store();
    let admin = identity::generate_keypair().unwrap();
    let blob = s
        .put(&obj(
            r#"{"type":"blob","data":"c2VjcmV0","encoding":"base64"}"#,
        ))
        .unwrap();
    let pem = admin.public_key.replace('\n', "\\n");
    s.put(&obj(&format!(
        r#"{{"type":"membership","actorId":"human:a","publicKey":"{pem}","role":"admin","issuedBy":"r","createdAt":"t"}}"#
    )))
    .unwrap();
    let red = |reason: &str, key: Option<&str>| {
        let mut m = obj(&format!(
            r#"{{"type":"redaction","blobOid":"{blob}","reason":"{reason}","by":"human:a"}}"#
        ));
        let oid = compute_oid("redaction", m.as_obj().unwrap()).unwrap();
        if let (Some(k), Value::Obj(m)) = (key, &mut m) {
            let sig = identity::sign_message(k, &oid).unwrap();
            m.insert(
                "sig".into(),
                obj(&format!(
                    r#"{{"keyId":"human:a","alg":"ed25519","sig":"{sig}"}}"#
                )),
            );
        }
        s.put(&m).unwrap();
    };
    let mallory = identity::generate_keypair().unwrap();
    red("unsigned", None);
    red("forged", Some(&mallory.private_key));
    assert_eq!(apply_redactions(&s).unwrap(), 0);
    red("leak", Some(&admin.private_key));
    assert_eq!(apply_redactions(&s).unwrap(), 1);
    assert_eq!(apply_redactions(&s).unwrap(), 0, "idempotent");
    let data = s.get(&blob).unwrap().str_field("data").unwrap().to_owned();
    assert_eq!(base64::decode_lenient(&data), b"[REDACTED: leak]");
    assert!(s.fsck(false).unwrap().ok());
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
