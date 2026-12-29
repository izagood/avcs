//! Several copies of a record, of which none is right.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::{Value, base64, compute_digest, compute_oid, encode_cbor, sha256_hex};
use avcs_objects::record::signed_text;
use avcs_store::{ObjectStore, StoreError};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-record-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> ObjectStore {
        let store = ObjectStore::new(&self.0);
        store.init().unwrap();
        store
    }

    /// Put `value` in a file as earlier versions did: without a look, and in the shard of what
    /// follows the first `_`, if `is_former`.
    fn plant(&self, value: &Value, is_former: bool) -> String {
        self.plant_as(&oid_of(value), value, is_former)
    }

    /// The same, in the file of `oid`.
    fn plant_as(&self, oid: &str, value: &Value, is_former: bool) -> String {
        let hex = match is_former {
            true => oid.split_once('_').unwrap().1,
            false => oid.rsplit_once('_').unwrap().1,
        };
        let dir = self.objects().join(&hex[..2]);
        fs::create_dir_all(&dir).unwrap();
        let bytes = encode_cbor(&with(value, "oid", oid.into())).unwrap();
        fs::write(dir.join(format!("{oid}.json")), bytes).unwrap();
        oid.to_owned()
    }

    fn objects(&self) -> PathBuf {
        self.store().root().join("objects")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A private key: the same byte 32 times.
fn private(byte: u8) -> String {
    let head = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let body = base64::encode(&[&head[..], &[byte; 32]].concat());
    let label = "PRIVATE KEY";
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
}

fn with(value: &Value, name: &str, to: Value) -> Value {
    let mut map = value.as_obj().unwrap().clone();
    map.insert(name.to_owned(), to);
    Value::Obj(map)
}

fn oid_of(value: &Value) -> String {
    compute_oid(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap()
}

/// Read `text`, with `KEY` for the public key, and sign it.
fn signed(text: &str) -> Value {
    let key = public_key_from_private(&private(1)).unwrap();
    let text = text.replace("KEY", &key.replace('\n', "\\n"));
    let value = Value::from_json(&text.replace("$32", &sha256_hex("id")[..32])).unwrap();
    let text = signed_text(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap();
    let sig = sign_message(&private(1), &text).unwrap();
    with(&value, "sig", sig.into())
}

fn server_key() -> Value {
    signed(
        r#"{"type":"server_key","step":"first","prev":null,"publicKey":"KEY",
        "uses":["commit","test"],"serverKeyOid":null,"by":null,"nonce":"$32","repoId":"$32",
        "createdAt":"2026-12-29T00:00:00.000Z"}"#,
    )
}

/// A record that ends the use of `key`, and that is checked with it.
fn withdraw(key: &Value) -> Value {
    let oid = oid_of(key);
    let digest = compute_digest("server_key", key.as_obj().unwrap()).unwrap();
    signed(&format!(
        r#"{{"type":"server_key","step":"withdraw","prev":"{oid}","serverKeyOid":"{oid}","by":null,
        "refs":{{"{oid}":"{digest}"}},"nonce":"$32","repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"#
    ))
}

#[test]
fn a_copy_that_waits_is_told_of_rather_than_one_that_is_wrong() {
    let key = server_key();
    let waits = withdraw(&key);
    let oid = oid_of(&waits);
    // Another record in the file of this one is wrong, with or without the key. Whichever copy is
    // looked at first, it is the same.
    for (first, second) in [(&waits, &key), (&key, &waits)] {
        let dir = Scratch::new();
        dir.plant_as(&oid, first, false);
        dir.plant_as(&oid, second, true);
        let Err(StoreError::Corrupt { reason, .. }) = dir.store().get(&oid) else {
            panic!("it was read");
        };
        assert!(reason.contains(&oid_of(&key)), "{reason}");
        // It is right with the key.
        dir.store().put(&key).unwrap();
        assert_eq!(dir.store().get(&oid).unwrap().get("sig"), waits.get("sig"));
    }
}

#[test]
fn a_record_is_told_of_as_damaged_or_as_not_right_but_not_as_both() {
    let dir = Scratch::new();
    let wrong = with(&server_key(), "sig", true.into());
    let oid = dir.plant(&wrong, true);
    let report = dir.store().fsck(false).unwrap();
    assert_eq!(report.refused.first[0].oid, oid);

    // Now the copy that is read is damaged, and the other one is still wrong.
    dir.plant(&wrong, false);
    let hex = oid.rsplit_once('_').unwrap().1;
    let file = dir.objects().join(&hex[..2]).join(format!("{oid}.json"));
    fs::write(file, b"x").unwrap();
    let report = dir.store().fsck(false).unwrap();
    assert!(report.corrupt.iter().any(|c| c.oid == oid));
    assert!(report.refused.is_empty(), "{:?}", report.refused);
}
