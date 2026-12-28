//! Records with the signatures that they need, and what is wrong with them otherwise.

use std::cell::RefCell;
use std::collections::BTreeMap;

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, compute_oid, sha256_hex};
use avcs_objects::record::{RecordError, signed_text};
use avcs_objects::signature::{Inner, inner_text};
use avcs_objects::verify::*;

const COMPUTER: u8 = 1;
const SERVER: u8 = 2;
const RUNNER: u8 = 3;
const ROOT: u8 = 4;
const NEW: u8 = 5;
const OWNER: [u8; 2] = [6, 7];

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

fn public(byte: u8) -> String {
    public_key_from_private(&private(byte)).unwrap()
}

fn sign(by: u8, text: &str) -> Value {
    sign_message(&private(by), text).unwrap().into()
}

fn map(value: &mut Value) -> &mut Map {
    match value {
        Value::Obj(map) => map,
        _ => panic!("not an object"),
    }
}

fn at<'v>(value: &'v mut Value, path: &str) -> &'v mut Value {
    path.split('.').fold(value, |value, step| match value {
        Value::Arr(items) => &mut items[step.parse::<usize>().unwrap()],
        Value::Obj(map) => map.entry(step.to_owned()).or_insert(Value::Null),
        _ => panic!("nothing at {step}"),
    })
}

fn oid_of(value: &Value) -> String {
    compute_oid(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap()
}

fn digest_of(value: &Value) -> String {
    compute_digest(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap()
}

/// `value` with a right `sig` by the key `by`.
fn signed(mut value: Value, by: u8) -> Value {
    map(&mut value).remove("sig");
    let kind = value.str_field("type").unwrap().to_owned();
    let text = signed_text(&kind, value.as_obj().unwrap()).unwrap();
    map(&mut value).insert("sig".to_owned(), sign(by, &text));
    value
}

/// Records by oid.
#[derive(Default)]
struct Store(RefCell<BTreeMap<String, Value>>);

impl Store {
    fn add(&self, value: &Value) -> String {
        let oid = oid_of(value);
        self.0.borrow_mut().insert(oid.clone(), value.clone());
        oid
    }

    fn verify(&self, value: &Value) -> Result<(), RecordError> {
        verify_record(value, &|oid| self.0.borrow().get(oid).cloned())
    }

    #[track_caller]
    fn wrong(&self, value: &Value) {
        let found = self.verify(value);
        assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
    }

    /// Read `text`, with `KEY1` and so on for the public keys, and put in `refs` what `named` has.
    fn record(&self, text: &str, named: &[&Value]) -> Value {
        let mut text = text.to_owned();
        for byte in 1..=7 {
            text = text.replace(&format!("KEY{byte}"), &public(byte).replace('\n', "\\n"));
        }
        let id = &sha256_hex("id")[..32];
        let text = text.replace("$32", id).replace("#x", &sha256_hex("x"));
        let mut value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let refs: Map = named
            .iter()
            .map(|value| (oid_of(value), digest_of(value).into()))
            .collect();
        if !refs.is_empty() {
            map(&mut value).insert("refs".to_owned(), Value::Obj(refs));
        }
        value
    }

    fn server_key(&self) -> Value {
        let text = r#"{"type":"server_key","step":"first","prev":null,"publicKey":"KEY2",
            "uses":["commit","test"],"serverKeyOid":null,"by":null,"nonce":"$32","repoId":"$32",
            "createdAt":"2026-12-29T00:00:00.000Z"}"#;
        signed(self.record(text, &[]), SERVER)
    }

    fn list(&self) -> Value {
        // Its approvals are not looked at here.
        let approvals =
            [1, 2].map(|n| (format!("owner_approval_{}", format!("{n}").repeat(32)), n));
        let text = format!(
            r#"{{"type":"owner_list","scope":{{"serverId":"$32","account":"$32"}},"seq":0,"prev":null,
            "keys":{},"place":"separate","approvals":["{}","{}"]}}"#,
            owner_keys(),
            approvals[0].0,
            approvals[1].0
        );
        let mut list = self.record(&text, &[]);
        let refs = approvals.map(|(oid, n)| (oid, format!("{n}").repeat(64).into()));
        map(&mut list).insert("refs".to_owned(), Value::Obj(refs.into_iter().collect()));
        list
    }

    fn request(&self, kind: &str, scope: &str, params: &str, list: Option<&Value>) -> Value {
        let oid = list.map_or("null".to_owned(), |list| format!("\"{}\"", oid_of(list)));
        let text = format!(
            r#"{{"type":"owner_request","scope":{scope},"kind":"{kind}","params":{params},"listOid":{oid},
            "nonce":"$32","createdAt":"2026-12-29T00:00:00.000Z","by":null}}"#
        );
        self.record(&text, &list.into_iter().collect::<Vec<_>>())
    }

    fn approval(&self, request: &Value, by: u8) -> Value {
        let digest = digest_of(request);
        let text = format!(
            r#"{{"type":"owner_approval","requestOid":"{}","requestDigest":"{digest}","keyId":"{}",
            "alg":"Ed25519","origin":"https://a.example"}}"#,
            oid_of(request),
            sha256_hex(public(by))
        );
        let mut value = self.record(&text, &[request]);
        let text = format!("avcs/2:owner_approval:https://a.example:{digest}");
        map(&mut value).insert("signature".to_owned(), sign(by, &text));
        value
    }
}

fn owner_keys() -> String {
    let mut keys = OWNER.map(|byte| {
        let pem = public(byte);
        let id = sha256_hex(&pem);
        let text =
            format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":"KEY{byte}"}}"#);
        (pem, text)
    });
    keys.sort();
    format!("[{},{}]", keys[0].1, keys[1].1)
}

const REPO: &str = r#"{"repoId":"$32"}"#;
const ACCOUNT: &str = r#"{"serverId":"$32","account":"$32"}"#;

fn member(store: &Store) -> Value {
    let text = r#"{"type":"server_member","serverId":"$32","step":"add","key":"KEY5","parent":null,
        "nonce":"$32","by":"KEY1","createdAt":"2026-12-29T00:00:00.000Z"}"#;
    signed(store.record(text, &[]), COMPUTER)
}

fn returned(store: &Store, key: &Value) -> Value {
    let (change, commit) = ("1".repeat(64), "2".repeat(64));
    let text = format!(
        r#"{{"type":"returned","changeOid":"change_{}","headCommit":"commit_{}","reason":"test_failed",
        "conflicts":[],"serverKeyOid":"{}","by":null,"repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"#,
        &change[..32],
        &commit[..32],
        oid_of(key)
    );
    let mut value = store.record(&text, &[key]);
    let refs = map(at(&mut value, "refs"));
    refs.insert(format!("change_{}", &change[..32]), change.into());
    refs.insert(format!("commit_{}", &commit[..32]), commit.into());
    signed(value, SERVER)
}

#[test]
fn a_record_by_a_computer_is_signed_by_it() {
    let store = Store::default();
    let right = member(&store);
    assert_eq!(store.verify(&right), Ok(()));
    store.wrong(&signed(right.clone(), NEW));
    let mut bare = right.clone();
    map(&mut bare).remove("sig");
    store.wrong(&bare);
    for (name, to) in [("step", "remove"), ("nonce", &sha256_hex("y")[..32])] {
        let mut other = right.clone();
        *at(&mut other, name) = to.into();
        store.wrong(&other);
    }
    // A signature of the older kind, over the oid, and one of something else.
    for text in [oid_of(&right), "GET /objects".to_owned()] {
        let mut other = right.clone();
        *at(&mut other, "sig") = sign(COMPUTER, &text);
        store.wrong(&other);
    }
    // The signature is right, and the record is not.
    let mut other = right.clone();
    *at(&mut other, "step") = "x".into();
    store.wrong(&signed(other, COMPUTER));
}

#[test]
fn the_oid_and_the_signature_come_before_what_is_newer() {
    let store = Store::default();
    let mut needs = member(&store);
    let must = Value::Arr(vec!["x".into()]);
    map(&mut needs).insert("must".to_owned(), must);
    store.wrong(&needs);
    let needs = signed(needs, COMPUTER);
    let newer = Err(RecordError::Newer(vec!["x".to_owned()]));
    assert_eq!(store.verify(&needs), newer);
    let mut other = needs.clone();
    *at(&mut other, "oid") = oid_of(&member(&store)).into();
    store.wrong(&other);
}

#[test]
fn a_record_by_a_server_needs_the_one_with_its_key() {
    let store = Store::default();
    let key = store.server_key();
    assert_eq!(store.verify(&key), Ok(()));
    store.wrong(&signed(key.clone(), COMPUTER));
    let right = returned(&store, &key);
    assert_eq!(
        store.verify(&right),
        Err(RecordError::Missing(oid_of(&key)))
    );
    store.add(&key);
    assert_eq!(store.verify(&right), Ok(()));
    store.wrong(&signed(right.clone(), COMPUTER));

    // One with the same oid and another hash.
    let mut other = right.clone();
    let refs = map(at(&mut other, "refs"));
    let hash = format!("{}{}", &digest_of(&key)[..32], "0".repeat(32));
    refs.insert(oid_of(&key), hash.into());
    store.wrong(&signed(other, SERVER));

    // What the key needs, what it signed needs.
    let mut key = key;
    map(&mut key).insert("must".to_owned(), Value::Arr(vec!["x".into()]));
    let key = signed(key, SERVER);
    store.add(&key);
    let newer = Err(RecordError::Newer(vec!["x".to_owned()]));
    assert_eq!(store.verify(&returned(&store, &key)), newer);
}

#[test]
fn the_signatures_inside_are_looked_at() {
    let store = Store::default();
    let first = store.server_key();
    store.add(&first);
    let inner = |mut value: Value, path: &str, which: Inner, inside: u8, outside: u8| {
        let text = inner_text(&value, which).unwrap();
        *at(&mut value, path) = sign(inside, &text);
        signed(value, outside)
    };

    let text = format!(
        r#"{{"type":"server_key","step":"announce","prev":"{oid}","publicKey":"KEY5","uses":["commit"],
        "wait":86400,"serverKeyOid":"{oid}","by":null,"nonce":"$32","repoId":"$32",
        "createdAt":"2026-12-29T00:00:00.000Z"}}"#,
        oid = oid_of(&first)
    );
    let announce = store.record(&text, &[&first]);
    let by = |inside| inner(announce.clone(), "newKeySig", Inner::NewKey, inside, SERVER);
    assert_eq!(store.verify(&by(NEW)), Ok(()));
    store.wrong(&by(SERVER));
}

#[test]
fn the_older_root_the_founder_and_the_runner_sign_too() {
    let store = Store::default();
    let first = store.server_key();
    store.add(&first);

    let root = |inside| {
        let mut value = store.server_key();
        let holder = Value::Obj(
            [("key".to_owned(), public(ROOT).into())]
                .into_iter()
                .collect(),
        );
        map(&mut value).insert("legacyRootSig".to_owned(), holder);
        let text = inner_text(&value, Inner::LegacyRoot).unwrap();
        *at(&mut value, "legacyRootSig.sig") = sign(inside, &text);
        signed(value, SERVER)
    };
    assert_eq!(store.verify(&root(ROOT)), Ok(()));
    store.wrong(&root(SERVER));

    let commit = |inside| {
        let text = format!(
            r##"{{"type":"commit","view":"main","seq":0,"prev":null,"treeOid":"tree_$32","treeDigest":"#x",
            "changes":[],"verifications":[],"testRun":null,"testChanges":[],
            "auth":[{{"oid":"{oid}","kind":"server_key"}}],
            "root":{{"founder":"KEY1","founderAccount":null,"serverKeyOid":"{oid}","legacyRoots":[]}},
            "merged":[],"moves":[],"deletes":[],"mergeVersion":"change3/1",
            "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null}},"serverKeyOid":"{oid}","by":null,
            "repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"##,
            oid = oid_of(&first)
        );
        let mut value = store.record(&text, &[&first]);
        let text = inner_text(&value, Inner::Founder).unwrap();
        *at(&mut value, "root.founderSig") = sign(inside, &text);
        signed(value, SERVER)
    };
    assert_eq!(store.verify(&commit(COMPUTER)), Ok(()));
    store.wrong(&commit(SERVER));

    let run = |inside| {
        let commit = "2".repeat(64);
        let job = |name: &str| {
            format!(
                r#"{{"name":"{name}","runner":"KEY3","runnerOwner":"server","inputsDigest":null,"reusedFrom":null,
                "runsOn":null,"image":null,"needs":[],"configOid":"blob_$32","place":"runner","isolation":"machine",
                "result":"pass","steps":[{{"name":null,"command":1,"exitCode":0,"ms":5}}],"logOid":null}}"#
            )
        };
        let text = format!(
            r##"{{"type":"test_run","baseCommit":"commit_{}","changes":["change_{}"],"treeOid":"tree_$32","treeDigest":"#x",
            "purpose":"land","scope":"all","result":"pass","jobs":[{},{}],"configs":[{{"oid":"blob_$32","from":"commit"}}],
            "place":"runner","isolation":"machine","ticket":"$32","attempt":1,"startedAt":"2026-12-29T00:00:00.000Z",
            "finishedAt":"2026-12-29T00:00:01.000Z","repoId":"$32","serverKeyOid":"{}","by":null}}"##,
            &commit[..32],
            &commit[..32],
            job("a"),
            job("b"),
            oid_of(&first)
        );
        let mut value = store.record(&text, &[&first]);
        for kind in ["commit", "change"] {
            let oid = format!("{kind}_{}", &commit[..32]);
            map(at(&mut value, "refs")).insert(oid, commit.as_str().into());
        }
        for (n, by) in [RUNNER, inside].into_iter().enumerate() {
            let text = inner_text(&value, Inner::Runner(n)).unwrap();
            *at(&mut value, &format!("jobs.{n}.runnerSig")) = sign(by, &text);
        }
        signed(value, SERVER)
    };
    assert_eq!(store.verify(&run(RUNNER)), Ok(()));
    store.wrong(&run(SERVER));
}

#[test]
fn an_approval_is_by_a_key_of_the_list_that_the_request_names() {
    let store = Store::default();
    let list = store.list();
    assert_eq!(store.verify(&list), Ok(()));
    let request = store.request(
        "limit",
        REPO,
        r#"{"publicKey":"KEY1","limit":null}"#,
        Some(&list),
    );
    let approval = store.approval(&request, OWNER[0]);
    assert_eq!(
        store.verify(&approval),
        Err(RecordError::Missing(oid_of(&request)))
    );
    store.add(&request);
    assert_eq!(
        store.verify(&approval),
        Err(RecordError::Missing(oid_of(&list)))
    );
    store.add(&list);
    assert_eq!(store.verify(&approval), Ok(()));
    let found = approved(&approval, &|oid| store.0.borrow().get(oid).cloned()).unwrap();
    assert_eq!(found.public_key, public(OWNER[0]));
    store.wrong(&store.approval(&request, NEW));
    let mut other = approval.clone();
    *at(&mut other, "origin") = "https://b.example".into();
    store.wrong(&other);

    // The request brings the keys if there is no list yet.
    let params = format!(r#"{{"keys":{},"place":"separate"}}"#, owner_keys());
    let register = store.request("register", ACCOUNT, &params, None);
    store.add(&register);
    assert_eq!(store.verify(&store.approval(&register, OWNER[1])), Ok(()));
    store.wrong(&store.approval(&register, NEW));
}

#[test]
fn a_request_without_a_key_needs_no_signature() {
    let store = Store::default();
    let list = store.list();
    let params = r#"{"publicKey":"KEY1","limit":null}"#;
    let unsigned = store.request("limit", REPO, params, Some(&list));
    assert_eq!(store.verify(&unsigned), Ok(()));
    let mut by = unsigned.clone();
    *at(&mut by, "by") = public(COMPUTER).into();
    store.wrong(&by);
    assert_eq!(store.verify(&signed(by.clone(), COMPUTER)), Ok(()));
    store.wrong(&signed(by, SERVER));
    store.wrong(&signed(unsigned, COMPUTER));
}
