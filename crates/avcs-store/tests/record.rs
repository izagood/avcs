//! Records that count only if they are signed by the key that they name.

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
        let oid = oid_of(value);
        let hex = match is_former {
            true => oid.split_once('_').unwrap().1,
            false => oid.rsplit_once('_').unwrap().1,
        };
        let dir = self.objects().join(&hex[..2]);
        fs::create_dir_all(&dir).unwrap();
        let bytes = encode_cbor(&with(value, "oid", oid.as_str().into())).unwrap();
        fs::write(dir.join(format!("{oid}.json")), bytes).unwrap();
        oid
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

/// Read `text`, with `KEY1` and so on for public keys, and sign it with the key `by`.
fn signed(text: &str, by: u8) -> Value {
    let mut text = text.to_owned();
    for byte in 1..=3 {
        let key = public_key_from_private(&private(byte)).unwrap();
        text = text.replace(&format!("KEY{byte}"), &key.replace('\n', "\\n"));
    }
    let text = text.replace("$32", &sha256_hex("id")[..32]);
    let value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    sign(&value, by)
}

fn sign(value: &Value, by: u8) -> Value {
    let text = signed_text(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap();
    with(
        value,
        "sig",
        sign_message(&private(by), &text).unwrap().into(),
    )
}

fn member(n: u32) -> Value {
    let nonce = &sha256_hex(n.to_string())[..32];
    let text = format!(
        r#"{{"type":"server_member","serverId":"$32","step":"add","key":"KEY3","parent":null,
        "nonce":"{nonce}","by":"KEY1","createdAt":"2026-12-29T00:00:00.000Z"}}"#
    );
    signed(&text, 1)
}

fn server_key() -> Value {
    let text = r#"{"type":"server_key","step":"first","prev":null,"publicKey":"KEY2",
        "uses":["commit","test"],"serverKeyOid":null,"by":null,"nonce":"$32","repoId":"$32",
        "createdAt":"2026-12-29T00:00:00.000Z"}"#;
    signed(text, 2)
}

/// A record that the server signed with `key`, and that ends the use of it.
fn withdraw(key: &Value) -> Value {
    let oid = oid_of(key);
    let digest = compute_digest("server_key", key.as_obj().unwrap()).unwrap();
    let text = format!(
        r#"{{"type":"server_key","step":"withdraw","prev":"{oid}","serverKeyOid":"{oid}","by":null,
        "refs":{{"{oid}":"{digest}"}},"nonce":"$32","repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"#
    );
    signed(&text, 2)
}

/// The key after `key`, signed by it, and with the same public key.
fn switch(key: &Value) -> Value {
    let oid = oid_of(key);
    let digest = compute_digest("server_key", key.as_obj().unwrap()).unwrap();
    let commit = "1".repeat(64);
    let text = format!(
        r#"{{"type":"server_key","step":"switch","prev":"{oid}","publicKey":"KEY2","uses":["commit"],
        "throughCommit":{{"oid":"commit_{short}","digest":"{commit}"}},"serverKeyOid":"{oid}","by":null,
        "refs":{{"{oid}":"{digest}","commit_{short}":"{commit}"}},"nonce":"$32","repoId":"$32",
        "createdAt":"2026-12-29T00:00:00.000Z"}}"#,
        short = &commit[..32]
    );
    signed(&text, 2)
}

/// The same record with the signature of another key.
fn forged(value: &Value) -> Value {
    let forged = sign(value, 3);
    assert_eq!(oid_of(&forged), oid_of(value));
    forged
}

fn sig(value: &Value) -> &str {
    value.str_field("sig").unwrap()
}

#[test]
fn what_is_not_signed_right_is_not_stored() {
    let dir = Scratch::new();
    let store = dir.store();
    let right = member(1);
    let (oid, wrong) = (oid_of(&right), forged(&right));
    assert!(matches!(store.put(&wrong), Err(StoreError::Refused { .. })));
    let put = store.put_one(&wrong).unwrap();
    assert!(put.refused.is_some() && !put.existed);
    assert!(!store.has(&oid).unwrap());
    // It does not get in the way of others, or of the right copy.
    let other = member(2);
    let bare = Value::from_json(r#"{"type":"server_member"}"#).unwrap();
    let puts = store
        .put_many(&[wrong.clone(), other.clone(), bare, right.clone()])
        .unwrap();
    let refused: Vec<bool> = puts.iter().map(|put| put.refused.is_some()).collect();
    assert_eq!(refused, [true, false, true, false]);
    assert_eq!(sig(&store.get(&oid).unwrap()), sig(&right));
    // The one that is there stays.
    let put = store.put_one(&wrong).unwrap();
    assert!(put.refused.is_some() && put.existed && !put.replaced);
    assert_eq!(sig(&store.get(&oid).unwrap()), sig(&right));
    let put = store.put_one(&right).unwrap();
    assert!(put.refused.is_none() && put.existed && !put.replaced);
}

#[test]
fn a_copy_that_was_stored_without_a_look_is_as_good_as_none() {
    for is_former in [false, true] {
        let dir = Scratch::new();
        let right = member(1);
        let oid = dir.plant(&forged(&right), is_former);
        let store = dir.store();
        let found = store.get(&oid);
        assert!(
            matches!(found, Err(StoreError::Corrupt { .. })),
            "{found:?}"
        );
        assert!(store.list(None).unwrap().all(|found| found.is_err()));
        // The right one takes its place.
        let put = store.put_one(&right).unwrap();
        assert!(put.refused.is_none() && put.replaced);
        assert_eq!(sig(&store.get(&oid).unwrap()), sig(&right));
        store.pack().unwrap();
        for store in [store, dir.store()] {
            assert_eq!(sig(&store.get(&oid).unwrap()), sig(&right));
        }
    }
}

#[test]
fn a_right_copy_is_found_wherever_it_is() {
    let right = member(1);
    let wrong = forged(&right);
    // Which of the places has the right copy: its own, a pack, or that of earlier versions.
    for place in 0..3 {
        let dir = Scratch::new();
        let copy = |at| if at == place { &right } else { &wrong };
        dir.plant(copy(1), false);
        dir.store().pack().unwrap();
        dir.plant(copy(0), false);
        let oid = dir.plant(copy(2), true);
        assert_eq!(sig(&dir.store().get(&oid).unwrap()), sig(&right), "{place}");
        dir.store().pack().unwrap();
        assert_eq!(sig(&dir.store().get(&oid).unwrap()), sig(&right), "{place}");
        let put = dir.store().put_one(&right).unwrap();
        assert!(put.existed && put.refused.is_none(), "{place}");
        assert_eq!(sig(&dir.store().get(&oid).unwrap()), sig(&right), "{place}");
    }
}

#[test]
fn a_record_by_a_server_waits_for_its_key() {
    let dir = Scratch::new();
    let store = dir.store();
    let key = server_key();
    let next = withdraw(&key);
    let put = store.put_one(&next).unwrap();
    assert!(put.refused.unwrap().contains(&oid_of(&key)));
    // In one call the order does not matter.
    let puts = store.put_many(&[next.clone(), key.clone()]).unwrap();
    assert!(puts.iter().all(|put| put.refused.is_none()));
    assert_eq!(sig(&store.get(&oid_of(&next)).unwrap()), sig(&next));
    // A copy of the key with a wrong signature is none.
    let dir = Scratch::new();
    dir.plant(&forged(&key), false);
    let store = dir.store();
    assert!(store.put_one(&next).unwrap().refused.is_some());
    let puts = store.put_many(&[forged(&key), next.clone()]).unwrap();
    assert!(puts.iter().all(|put| put.refused.is_some()));
    let puts = store.put_many(&[forged(&key), next, key]).unwrap();
    let refused: Vec<bool> = puts.iter().map(|put| put.refused.is_some()).collect();
    assert_eq!(refused, [true, false, false]);
}

#[test]
fn a_long_row_of_keys_can_be_checked() {
    let dir = Scratch::new();
    let mut keys = vec![server_key()];
    for _ in 0..200 {
        keys.push(switch(keys.last().unwrap()));
    }
    let last = withdraw(keys.last().unwrap());
    keys.reverse();
    let mut all = vec![last.clone()];
    all.extend(keys);
    let puts = dir.store().without_fsync().put_many(&all).unwrap();
    assert!(puts.iter().all(|put| put.refused.is_none()));
    // Nothing is known about them in a new store.
    let found = dir.store().get(&oid_of(&last)).unwrap();
    assert_eq!(sig(&found), sig(&last));
}

#[test]
fn what_a_newer_version_needs_is_kept() {
    let dir = Scratch::new();
    let store = dir.store();
    let newer = with(&member(1), "must", Value::Arr(vec!["x".into()]));
    assert!(store.put_one(&newer).unwrap().refused.is_some());
    let newer = sign(&newer, 1);
    let oid = store.put(&newer).unwrap();
    assert_eq!(sig(&store.get(&oid).unwrap()), sig(&newer));
}

#[test]
fn a_kind_that_is_not_known_is_stored_as_before() {
    let dir = Scratch::new();
    let store = dir.store();
    let value = Value::from_json(r#"{"type":"new_kind","sig":"x"}"#).unwrap();
    let oid = store.put(&value).unwrap();
    assert_eq!(oid, oid_of(&value));
    assert!(store.get(&oid).is_ok());
}

#[test]
fn a_batch_tells_that_a_record_was_not_stored() {
    let dir = Scratch::new();
    let store = dir.store();
    let (right, other) = (member(1), member(2));
    let mut batch = store.batch();
    batch.put(&forged(&right)).unwrap();
    batch.put(&other).unwrap();
    let done = batch.commit();
    assert!(matches!(done, Err(StoreError::Refused { oid, .. }) if oid == oid_of(&right)));
    assert!(!store.has(&oid_of(&right)).unwrap());
    assert!(store.has(&oid_of(&other)).unwrap());
}
