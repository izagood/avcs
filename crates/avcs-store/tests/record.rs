//! Records that count only if they are signed by the key that they name.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::{Value, base64, compute_digest, compute_oid, encode_cbor, sha256_hex};
use avcs_objects::record::signed_text;
use avcs_store::{ObjectStore, Refusal, StoreError, Stored};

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
    assert!(put.refused == Some(Refusal::Missing(oid_of(&key))));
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

/// Whether each of `values`, stored in one call, was refused.
fn refused(store: &ObjectStore, values: &[&Value]) -> Vec<bool> {
    let values: Vec<Value> = values.iter().map(|value| (*value).clone()).collect();
    let puts = store.put_many(&values).unwrap();
    puts.iter().map(|put| put.refused.is_some()).collect()
}

fn needs_newer(value: &Value, by: u8) -> Value {
    sign(&with(value, "must", Value::Arr(vec!["x".into()])), by)
}

#[test]
fn what_only_a_newer_version_can_check_is_not_believed() {
    let dir = Scratch::new();
    let store = dir.store();
    // Signed right by the key in it.
    let key = needs_newer(&server_key(), 2);
    store.put(&key).unwrap();
    // This version does not go by that key, right or wrong.
    let next = switch(&key);
    for copy in [&next, &forged(&next)] {
        let reason = store.put_one(copy).unwrap().refused.unwrap().to_string();
        assert!(reason.contains("newer"), "{reason}");
    }
    // Nor by what is signed with it.
    let last = withdraw(&next);
    assert_eq!(refused(&store, &[&next, &last]), [true, true]);

    // One that is there is not damaged. Still nothing is believed because of it.
    let oid = dir.plant(&next, false);
    let store = dir.store();
    assert_eq!(sig(&store.get(&oid).unwrap()), sig(&next));
    let reason = store.put_one(&last).unwrap().refused.unwrap().to_string();
    assert!(reason.contains("newer"), "{reason}");
    store.pack().unwrap();
    for store in [store, dir.store()] {
        assert_eq!(sig(&store.get(&oid).unwrap()), sig(&next));
    }
}

#[test]
fn a_reader_gives_what_cannot_be_checked_as_such() {
    let key = server_key();
    let next = switch(&key);
    let last = withdraw(&next);
    let whole = |value: &Value| Some(Stored::Whole(with(value, "oid", oid_of(value).into())));
    let unchecked = |value: &Value, key: &Value| {
        let copy = with(value, "oid", oid_of(value).into());
        Some(Stored::Unchecked(copy, oid_of(key)))
    };
    let (newer, forged_key, forged_next) = (needs_newer(&key, 2), forged(&key), forged(&next));
    let after_newer = switch(&newer);
    // What is stored, and what comes of it.
    let cases = [
        (
            vec![&key, &next, &last],
            vec![whole(&key), whole(&next), whole(&last)],
        ),
        (
            vec![&next, &last],
            vec![unchecked(&next, &key), unchecked(&last, &next)],
        ),
        (
            vec![&forged_key, &next, &last],
            vec![None, unchecked(&next, &key), unchecked(&last, &next)],
        ),
        (
            vec![&key, &forged_next, &last],
            vec![whole(&key), None, unchecked(&last, &next)],
        ),
        (
            vec![&newer, &after_newer],
            vec![whole(&newer), whole(&after_newer)],
        ),
    ];
    for (stored, expected) in cases {
        let dir = Scratch::new();
        for value in &stored {
            dir.plant(value, false);
        }
        // In either order, and once more.
        let mut order: Vec<usize> = (0..stored.len()).collect();
        for _ in 0..2 {
            let store = dir.store();
            let mut reader = store.reader();
            for &at in order.iter().chain(&order) {
                let oid = oid_of(stored[at]);
                let read = reader.read(&oid);
                assert_eq!(read.as_ref().ok(), expected[at].as_ref());
                let is_whole = matches!(read, Ok(Stored::Whole(_)));
                assert_eq!(store.get(&oid).is_ok(), is_whole);
            }
            order.reverse();
        }
    }
    let dir = Scratch::new();
    let gone = dir.store().reader().read(&oid_of(&key));
    assert!(matches!(gone, Err(StoreError::NotFound(_))));
}

/// The keys of owners, by the byte that they are made of.
const OWNERS: [u8; 3] = [4, 5, 6];

fn quoted(byte: u8) -> String {
    let pem = public_key_from_private(&private(byte)).unwrap();
    format!("\"{}\"", pem.replace('\n', "\\n"))
}

fn keys(of: &[u8]) -> String {
    let mut keys: Vec<_> = of
        .iter()
        .map(|byte| {
            let pem = public_key_from_private(&private(*byte)).unwrap();
            let (id, key) = (sha256_hex(&pem), quoted(*byte));
            let text =
                format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":{key}}}"#);
            (pem, text)
        })
        .collect();
    keys.sort();
    let keys: Vec<_> = keys.into_iter().map(|(_, text)| text).collect();
    format!("[{}]", keys.join(","))
}

/// Read `text`, with the hashes of `named` in `refs`.
fn unsigned(text: &str, named: &[&Value]) -> Value {
    let text = text.replace("$32", &sha256_hex("id")[..32]);
    let value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let hash = |value: &Value| {
        let kind = value.str_field("type").unwrap();
        compute_digest(kind, value.as_obj().unwrap()).unwrap()
    };
    let refs = named
        .iter()
        .map(|named| (oid_of(named), hash(named).into()));
    match named {
        [] => value,
        _ => with(&value, "refs", Value::Obj(refs.collect())),
    }
}

const SCOPE: &str = r#"{"serverId":"$32","account":"$32"}"#;

/// What asks for a list with the keys `to` after `prev`.
fn request(prev: Option<&Value>, to: &[u8]) -> Value {
    let (kind, place) = match prev {
        Some(_) => ("owner_keys", ""),
        None => ("register", r#","place":"separate""#),
    };
    let list = prev.map_or("null".to_owned(), |prev| format!("\"{}\"", oid_of(prev)));
    let text = format!(
        r#"{{"type":"owner_request","scope":{SCOPE},"kind":"{kind}","params":{{"keys":{}{place}}},
        "listOid":{list},"nonce":"$32","createdAt":"2026-12-29T00:00:00.000Z","by":null}}"#,
        keys(to)
    );
    unsigned(&text, &prev.into_iter().collect::<Vec<_>>())
}

fn approval(request: &Value, by: u8) -> Value {
    let digest = compute_digest("owner_request", request.as_obj().unwrap()).unwrap();
    let text = format!("avcs/2:owner_approval:https://a.example:{digest}");
    let signature = sign_message(&private(by), &text).unwrap();
    let text = format!(
        r#"{{"type":"owner_approval","requestOid":"{}","requestDigest":"{digest}","keyId":"{}",
        "alg":"Ed25519","origin":"https://a.example","signature":"{signature}"}}"#,
        oid_of(request),
        sha256_hex(public_key_from_private(&private(by)).unwrap())
    );
    unsigned(&text, &[request])
}

/// The list of the keys `of` after `prev`, with these approvals.
fn list(prev: Option<&Value>, of: &[u8], approvals: &[&Value]) -> Value {
    let mut oids: Vec<_> = (approvals.iter())
        .map(|approval| format!("\"{}\"", oid_of(approval)))
        .collect();
    oids.sort();
    let (seq, before) = match prev {
        Some(prev) => {
            let seq = prev.get("seq").and_then(Value::as_int).unwrap();
            (seq + 1, format!("\"{}\"", oid_of(prev)))
        }
        None => (0, "null".to_owned()),
    };
    let text = format!(
        r#"{{"type":"owner_list","scope":{SCOPE},"seq":{seq},"prev":{before},"keys":{},"place":"separate",
        "approvals":[{}]}}"#,
        keys(of),
        oids.join(",")
    );
    let named: Vec<&Value> = approvals.iter().copied().chain(prev).collect();
    unsigned(&text, &named)
}

#[test]
fn a_list_of_owners_is_stored_only_if_they_approved_it() {
    let dir = Scratch::new();
    let store = dir.store();
    let asked = request(None, &OWNERS);
    let [a, b, c] = OWNERS.map(|by| approval(&asked, by));
    let first = list(None, &OWNERS, &[&a, &b, &c]);

    // What is not here yet is named, and it can be stored after that.
    let reason = |value: &Value| store.put_one(value).unwrap().refused.unwrap().to_string();
    assert!(reason(&first).contains("owner_approval_"));
    assert!(reason(&a).contains(&oid_of(&asked)));
    assert_eq!(refused(&store, &[&asked, &a, &b]), [false; 3]);
    assert!(reason(&first).contains(&oid_of(&c)));
    assert!(!store.has(&oid_of(&first)).unwrap());
    assert_eq!(refused(&store, &[&c, &first]), [false; 2]);

    // The next one leaves a key out.
    let two = &OWNERS[..2];
    let asked = request(Some(&first), two);
    let by_one = approval(&asked, OWNERS[0]);
    let next = list(Some(&first), two, &[&by_one]);
    // Approved, but for other keys.
    let other = list(Some(&first), &OWNERS[1..], &[&by_one]);
    // By a key that the list before does not have.
    let by_another = approval(&asked, 9);
    let wrong = list(Some(&first), two, &[&by_another]);
    let all = [&other, &wrong, &next, &by_another, &by_one, &asked];
    let found = refused(&store, &all);
    assert_eq!(found, [true, true, false, true, false, false]);

    // A new store looks at all of them again.
    for store in [store, dir.store()] {
        for right in [&first, &next] {
            assert_eq!(
                store.get(&oid_of(right)).unwrap().get("keys"),
                right.get("keys")
            );
        }
        assert!(!store.has(&oid_of(&other)).unwrap());
    }

    // In one call the order does not matter, and a list that is there without is as good as none.
    let dir = Scratch::new();
    let oid = dir.plant(&first, false);
    let store = dir.store();
    assert!(matches!(store.get(&oid), Err(StoreError::Corrupt { .. })));
    let asked = request(None, &OWNERS);
    assert_eq!(refused(&store, &[&first, &c, &b, &a, &asked]), [false; 5]);
    assert!(store.get(&oid).is_ok());
}

#[test]
fn a_list_brings_new_keys_that_approved_it() {
    let dir = Scratch::new();
    let store = dir.store();
    let asked = request(None, &OWNERS);
    let of_first = OWNERS.map(|by| approval(&asked, by));
    let first = list(None, &OWNERS, &of_first.each_ref());
    // One key stays, and one is new.
    let of = [OWNERS[0], 7];
    let change = request(Some(&first), &of);
    let [old, new] = of.map(|by| approval(&change, by));
    let right = list(Some(&first), &of, &[&old, &new]);
    let by_old = list(Some(&first), &of, &[&old]);
    let by_new = list(Some(&first), &of, &[&new]);
    let [a, b, c] = &of_first;
    let all = [
        &by_new, &by_old, &right, &first, &new, &old, a, b, c, &change, &asked,
    ];
    let found = refused(&store, &all);
    assert_eq!(found[..2], [true; 2]);
    assert_eq!(found[2..], [false; 9]);
    assert!(dir.store().get(&oid_of(&right)).is_ok());

    // What approved them was written before the lists, and the first list before the next.
    let log = store.read_obj_log().unwrap();
    let place = |value: &Value| log.iter().position(|oid| *oid == oid_of(value)).unwrap();
    assert!(place(&first) < place(&right));
    for before in [&new, &old, a, b, c, &change, &asked] {
        assert!(place(before) < place(&first));
    }
}

#[test]
fn a_file_with_another_record_in_it_is_repaired() {
    let (right, other) = (member(1), member(2));
    let oid = oid_of(&right);
    for is_packed in [false, true] {
        let dir = Scratch::new();
        let path = dir.objects().join(&oid.rsplit_once('_').unwrap().1[..2]);
        fs::create_dir_all(&path).unwrap();
        // It does not say its own oid.
        fs::write(
            path.join(format!("{oid}.json")),
            encode_cbor(&other).unwrap(),
        )
        .unwrap();
        let store = dir.store();
        // That it is right itself does not matter.
        store.put(&other).unwrap();
        if is_packed {
            store.pack().unwrap();
        }
        let found = store.get(&oid);
        assert!(
            matches!(found, Err(StoreError::Corrupt { .. })),
            "{found:?}"
        );
        let put = store.put_one(&right).unwrap();
        assert!(put.refused.is_none() && put.replaced);
        for store in [store, dir.store()] {
            assert_eq!(sig(&store.get(&oid).unwrap()), sig(&right));
        }
    }
}

/// How long it takes to look at `values`, all of which are refused.
fn time_to_refuse(values: &[Value]) -> std::time::Duration {
    let dir = Scratch::new();
    let store = dir.store().without_fsync();
    let start = std::time::Instant::now();
    let puts = store.put_many(values).unwrap();
    let took = start.elapsed();
    // Nothing vouches for a request, so that one is stored.
    let is_right =
        |put: &avcs_store::Put| put.refused.is_none() == put.oid.starts_with("owner_request_");
    assert!(puts.iter().all(is_right));
    took
}

fn row_of_keys(n: usize) -> Vec<Value> {
    let mut keys = vec![server_key()];
    while keys.len() <= n {
        keys.push(switch(keys.last().unwrap()));
    }
    keys
}

/// Lists of owners, one after the other, with what approved each.
fn row_of_lists(n: usize) -> Vec<Value> {
    let two = [OWNERS[0], OWNERS[1]];
    let asked = request(None, &two);
    let of_first = two.map(|by| approval(&asked, by));
    let mut last = list(None, &two, &of_first.each_ref());
    let mut all = vec![last.clone()];
    for _ in 0..n {
        let asked = request(Some(&last), &two);
        let by = approval(&asked, two[0]);
        last = list(Some(&last), &two, &[&by]);
        all.extend([asked, by, last.clone()]);
    }
    all
}

#[test]
fn what_is_wrong_is_looked_at_once() {
    // Copies of one key that differ in the signature, and what is signed with that key.
    let key = server_key();
    let copies = |n: usize| {
        let wrong = (0..n).map(|n| {
            let sig = sign_message(&private(3), &n.to_string()).unwrap();
            with(&key, "sig", sig.into())
        });
        let next = (0..n).map(|n| {
            let nonce = sha256_hex(n.to_string())[..32].to_owned();
            sign(&with(&withdraw(&key), "nonce", nonce.into()), 2)
        });
        wrong.chain(next).collect::<Vec<_>>()
    };
    // The first one of the row is not here.
    let keys = |n: usize| row_of_keys(n).split_off(1);
    let lists = |n: usize| row_of_lists(n).split_off(1);
    let few_and_many = |make: &dyn Fn(usize) -> Vec<Value>| [40, 240].map(make);
    let kinds = [
        ("copies", few_and_many(&copies)),
        ("keys", few_and_many(&keys)),
        ("lists", few_and_many(&lists)),
    ];
    for (name, both) in kinds {
        let [few, many] = both.map(|values| (0..3).map(|_| time_to_refuse(&values)).min().unwrap());
        // Six times as many. It would be 36 times as long if each looked at all the others.
        assert!(many < few * 18, "{name}: {few:?} {many:?}");
    }
}

/// How long it takes to refuse a list that one key approved `n` times, and that another one did not.
fn time_of_approvals(n: usize) -> std::time::Duration {
    let two = [OWNERS[0], OWNERS[1]];
    let asked = request(None, &two);
    let one = approval(&asked, two[0]);
    let many: Vec<Value> = (0..n)
        .map(|n| with(&one, "createdAt", n.to_string().into()))
        .collect();
    let list = list(None, &two, &many.iter().collect::<Vec<_>>());
    let dir = Scratch::new();
    let mut all = many;
    all.push(asked);
    let puts = dir.store().without_fsync().put_many(&all).unwrap();
    assert!(puts.iter().all(|put| put.refused.is_none()));
    let took = (0..3).map(|_| {
        let store = dir.store();
        let start = std::time::Instant::now();
        let reason = store.put_one(&list).unwrap().refused.unwrap().to_string();
        assert!(reason.contains("not every key"), "{reason}");
        start.elapsed()
    });
    took.min().unwrap()
}

#[test]
fn a_list_with_many_approvals_is_looked_at_once() {
    let [few, many] = [40, 240].map(time_of_approvals);
    assert!(many < few * 18, "{few:?} {many:?}");
}

/// Not a test: tells how long it takes.
#[test]
#[ignore = "only measures"]
fn time_of_long_rows() {
    for n in [400, 800, 1600] {
        let keys = row_of_keys(n);
        let lists = row_of_lists(n);
        let key = server_key();
        let copies: Vec<Value> = (0..n)
            .map(|n| {
                let sig = sign_message(&private(3), &n.to_string()).unwrap();
                with(&key, "sig", sig.into())
            })
            .chain(keys[1..].iter().cloned())
            .collect();
        println!(
            "{n}: keys {:?}, lists {:?}, copies {:?}",
            time_to_refuse(&keys[1..]),
            time_to_refuse(&lists[1..]),
            time_to_refuse(&copies)
        );
        println!("{n}: approvals of one list {:?}", time_of_approvals(n));
        for (name, all) in [("keys", keys), ("lists", lists)] {
            let dir = Scratch::new();
            let store = dir.store().without_fsync();
            let start = std::time::Instant::now();
            store.put_many(&all).unwrap();
            println!("{n}: {name}, stored: {:?}", start.elapsed());
        }
    }
}

/// A pair of keys, by a number: there are more of these than of [`private`].
fn numbered(n: usize) -> (String, String) {
    let head = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let seed = avcs_core::sha256(n.to_string().as_bytes());
    let body = avcs_core::base64::encode(&[&head[..], &seed].concat());
    let label = "PRIVATE KEY";
    let private = format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n");
    let public = public_key_from_private(&private).unwrap();
    (private, public)
}

/// The first list of `n` keys, all of which approved it, what they approved and the approvals. If
/// `is_next`, then also a request about that list, which all of them approved.
fn approved_by_all(n: usize, is_next: bool) -> Vec<Value> {
    let mut pairs: Vec<_> = (0..n).map(numbered).collect();
    pairs.sort_by(|a, b| a.1.cmp(&b.1));
    let of_all: Vec<_> = (pairs.iter())
        .map(|(_, public)| {
            let (id, key) = (sha256_hex(public), public.replace('\n', "\\n"));
            format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":"{key}"}}"#)
        })
        .collect();
    let keys = Value::from_json(&format!("[{}]", of_all.join(","))).unwrap();
    let approvals = |request: &Value| -> Vec<Value> {
        let digest = compute_digest("owner_request", request.as_obj().unwrap()).unwrap();
        let text = format!("avcs/2:owner_approval:https://a.example:{digest}");
        let by = |(private, public): &(String, String)| {
            let approval = approval(request, OWNERS[0]);
            let approval = with(&approval, "keyId", sha256_hex(public).into());
            with(
                &approval,
                "signature",
                sign_message(private, &text).unwrap().into(),
            )
        };
        pairs.iter().map(by).collect()
    };
    let with_keys = |request: Value| {
        let mut params = request.get("params").unwrap().clone();
        if let Value::Obj(params) = &mut params {
            params.insert("keys".to_owned(), keys.clone());
        }
        with(&request, "params", params)
    };
    let asked = with_keys(request(None, &OWNERS));
    let mut all = approvals(&asked);
    let first = list(None, &OWNERS, &all.iter().collect::<Vec<_>>());
    let first = with(&first, "keys", keys.clone());
    all.push(asked);
    if is_next {
        let next = with_keys(request(Some(&first), &OWNERS));
        all.extend(approvals(&next));
        all.push(next);
    }
    all.push(first);
    all
}

/// How long it takes to store all of `values`.
fn time_to_store(values: &[Value]) -> std::time::Duration {
    let took = (0..3).map(|_| {
        let dir = Scratch::new();
        let store = dir.store().without_fsync();
        let start = std::time::Instant::now();
        let puts = store.put_many(values).unwrap();
        let took = start.elapsed();
        let refusal = puts.iter().find_map(|put| put.refused.as_ref());
        assert!(refusal.is_none(), "{refusal:?}");
        took
    });
    took.min().unwrap()
}

#[test]
fn a_request_with_many_keys_and_approvals_is_looked_at_once() {
    for is_next in [false, true] {
        let make = |n| approved_by_all(n, is_next);
        let [few, many] = [50, 400].map(|n| time_to_store(&make(n)));
        // Eight times as many keys and approvals. It would be 64 times as long if each approval
        // looked at all the keys.
        assert!(many < few * 24, "{is_next}: {few:?} {many:?}");
    }
}

/// Not a test: tells how long it takes.
#[test]
#[ignore = "only measures"]
fn time_of_many_keys_and_approvals() {
    for n in [200, 400, 800] {
        let [first, next] =
            [false, true].map(|is_next| time_to_store(&approved_by_all(n, is_next)));
        println!("{n}: the first list {first:?}, and a request about it {next:?}");
        let dir = Scratch::new();
        (dir.store()
            .without_fsync()
            .put_many(&approved_by_all(n, true)))
        .unwrap();
        let store = dir.store().without_fsync();
        let start = std::time::Instant::now();
        store.pack().unwrap();
        println!("{n}: packed in {:?}", start.elapsed());
    }
}

#[test]
fn the_first_list_needs_every_key_of_it() {
    let dir = Scratch::new();
    let store = dir.store();
    let asked = request(None, &OWNERS);
    let [a, b, _] = OWNERS.map(|by| approval(&asked, by));
    // The two keys in it approved, but a list with three.
    let fewer = list(None, &OWNERS[..2], &[&a, &b]);
    let found = refused(&store, &[&asked, &a, &b, &fewer]);
    assert_eq!(found, [false, false, false, true]);
}

#[test]
fn a_request_to_recover_is_left_to_a_newer_version() {
    let dir = Scratch::new();
    let asked = request(None, &OWNERS);
    let recover = with(&asked, "kind", "recover".into());
    let reason = dir
        .store()
        .put_one(&recover)
        .unwrap()
        .refused
        .unwrap()
        .to_string();
    assert!(reason.contains("newer"), "{reason}");
    let by_owner = approval(&recover, OWNERS[0]);
    assert_eq!(refused(&dir.store(), &[&recover, &by_owner]), [true, true]);
    let oid = dir.plant(&recover, false);
    assert!(dir.store().get(&oid).is_ok());
}

#[test]
fn it_is_told_why_a_record_is_not_stored() {
    let store = Scratch::new();
    let store = store.store();
    let key = server_key();
    let next = switch(&key);
    let last = withdraw(&next);
    let refusal = |value: &Value| store.put_one(value).unwrap().refused.unwrap();
    assert_eq!(refusal(&next), Refusal::Missing(oid_of(&key)));
    // It is the same if the one that it needs is there, but waits itself, or is not right.
    let puts = store.put_many(&[last.clone(), next.clone()]).unwrap();
    assert_eq!(
        puts[0].refused,
        Some(Refusal::Missing(oid_of(&next))),
        "{puts:?}"
    );
    let puts = store.put_many(&[next.clone(), forged(&key)]).unwrap();
    assert_eq!(puts[0].refused, Some(Refusal::Missing(oid_of(&key))));
    assert!(matches!(puts[1].refused, Some(Refusal::Wrong(_))));
    store.put(&key).unwrap();
    assert!(matches!(refusal(&forged(&next)), Refusal::Wrong(_)));
    let newer = needs_newer(&next, 3);
    assert!(matches!(refusal(&newer), Refusal::Wrong(_)));
    let after_newer = switch(&needs_newer(&server_key(), 2));
    store.put(&needs_newer(&server_key(), 2)).unwrap();
    assert!(matches!(refusal(&after_newer), Refusal::Newer(_)));
    let puts = store.put_many(&[last, next]).unwrap();
    assert!(puts.iter().all(|put| put.refused.is_none()));
}

#[test]
fn records_that_are_not_right_are_told_of_and_are_no_damage() {
    let dir = Scratch::new();
    let (key, one, two) = (server_key(), member(1), member(2));
    // With a right copy somewhere, a wrong one does not matter.
    dir.plant(&two, false);
    dir.store().pack().unwrap();
    dir.plant(&forged(&two), false);
    let newer = needs_newer(&server_key(), 2);
    let after_newer = dir.plant(&switch(&newer), false);
    dir.plant(&newer, false);
    let wrong = dir.plant(&forged(&one), false);
    let waits = dir.plant(&withdraw(&key), true);
    let damaged = dir.plant(&member(3), false);
    let hex = damaged.rsplit_once('_').unwrap().1;
    let file = dir
        .objects()
        .join(&hex[..2])
        .join(format!("{damaged}.json"));
    fs::write(file, b"x").unwrap();

    let store = dir.store();
    store.fsck(true).unwrap();
    let report = store.fsck(false).unwrap();
    let mut told: Vec<&str> = report.refused.first.iter().map(|r| &*r.oid).collect();
    told.sort_unstable();
    let mut meant = [wrong.as_str(), &waits];
    meant.sort_unstable();
    assert_eq!(told, meant);
    // Only a newer version can check that one, and it is read.
    assert!(store.get(&after_newer).is_ok());
    for oid in &meant {
        assert!(store.get(oid).is_err());
    }
    let of_waiting = report.refused.first.iter().find(|r| r.oid == waits);
    assert!(of_waiting.unwrap().reason.contains(&oid_of(&key)));
    let corrupt: Vec<&str> = report.corrupt.iter().map(|c| &*c.oid).collect();
    assert_eq!(corrupt, [damaged.as_str()]);

    // Without the damage it is as sound as any.
    store.put(&member(3)).unwrap();
    let report = store.fsck(false).unwrap();
    assert_eq!(report.refused.count, 2);
    assert!(!report.is_damaged() && report.ok());
    // The right copies take it off the list.
    store.put_many(&[one, key]).unwrap();
    assert!(store.fsck(false).unwrap().refused.is_empty());
}
