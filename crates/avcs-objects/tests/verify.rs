//! Records with the signatures that they need, and what is wrong with them otherwise.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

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
        let find = |oid: &str| self.0.borrow().get(oid).cloned().map(|v| Rc::new(v.into()));
        verify_record(value, &find, &[])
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
        Err(RecordError::Missing(vec![oid_of(&key)]))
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
            "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null,"legacyHead":null}},"serverKeyOid":"{oid}","by":null,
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
        Err(RecordError::Missing(vec![oid_of(&request)]))
    );
    store.add(&request);
    assert_eq!(
        store.verify(&approval),
        Err(RecordError::Missing(vec![oid_of(&list)]))
    );
    store.add(&list);
    assert_eq!(store.verify(&approval), Ok(()));
    let found = approved(&approval, &|oid| {
        store
            .0
            .borrow()
            .get(oid)
            .cloned()
            .map(|v| Rc::new(v.into()))
    })
    .unwrap();
    assert_eq!(found.approved.public_key, public(OWNER[0]));
    assert!(!found.is_new);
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

/// `value`, as a newer version makes it. The signature is not right any more.
fn needs_newer(mut value: Value) -> Value {
    map(&mut value).insert("must".to_owned(), Value::Arr(vec!["x".into()]));
    value
}

fn is_newer(found: &Result<(), RecordError>) -> bool {
    matches!(found, Err(RecordError::Newer(_)))
}

impl Store {
    fn signed_right(&self, value: &Value) -> Result<bool, RecordError> {
        check_signed(value, &|oid| {
            self.0.borrow().get(oid).cloned().map(|v| Rc::new(v.into()))
        })
    }
}

#[test]
fn an_approval_of_one_request_is_none_of_another() {
    let store = Store::default();
    let list = store.list();
    store.add(&list);
    let limit = r#"{"publicKey":"KEY1","limit":null}"#;
    let add = r#"{"publicKey":"KEY1","can":["read"]}"#;
    let [limit, add] = [("limit", limit), ("add_computer", add)]
        .map(|(kind, params)| store.request(kind, REPO, params, Some(&list)));
    store.add(&limit);
    store.add(&add);
    let find = |oid: &str| {
        store
            .0
            .borrow()
            .get(oid)
            .cloned()
            .map(|v| Rc::new(v.into()))
    };
    let right = store.approval(&limit, OWNER[0]);
    assert!(approved(&right, &find).is_ok());
    // One that the list does not have cannot cancel it either.
    let cancel = format!(r#"{{"target":"{}"}}"#, oid_of(&limit));
    let mut cancel = store.request("cancel", REPO, &cancel, Some(&list));
    map(at(&mut cancel, "refs")).insert(oid_of(&limit), digest_of(&limit).into());
    store.add(&cancel);
    assert!(approved(&store.approval(&cancel, OWNER[0]), &find).is_ok());
    assert!(approved(&store.approval(&cancel, NEW), &find).is_err());

    // The signature and what it is over stay as they are.
    let mut other = right.clone();
    *at(&mut other, "requestOid") = oid_of(&add).into();
    let refs = [(oid_of(&add), digest_of(&add).into())];
    map(&mut other).insert("refs".to_owned(), Value::Obj(refs.into_iter().collect()));
    let found = approved(&other, &find);
    assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
    store.wrong(&other);
}

/// The step after `first`, which has the key `NEW` in it.
fn step(store: &Store, first: &Value, step: &str) -> Value {
    let commit = "2".repeat(64);
    let through = format!(
        r#""throughCommit":{{"oid":"commit_{}","digest":"{commit}"}},"#,
        &commit[..32]
    );
    let more = match step {
        "announce" => r#""wait":86400,"#,
        _ => &through,
    };
    let text = format!(
        r#"{{"type":"server_key","step":"{step}","prev":"{oid}","publicKey":"KEY5","uses":["commit"],{more}
        "serverKeyOid":"{oid}","by":null,"nonce":"$32","repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"#,
        oid = oid_of(first)
    );
    let mut value = store.record(&text, &[first]);
    if step == "announce" {
        let text = inner_text(&value, Inner::NewKey).unwrap();
        *at(&mut value, "newKeySig") = sign(NEW, &text);
    } else {
        let oid = format!("commit_{}", &commit[..32]);
        map(at(&mut value, "refs")).insert(oid, commit.into());
    }
    signed(value, SERVER)
}

#[test]
fn a_new_key_signs_nothing_before_the_switch() {
    let store = Store::default();
    let first = store.server_key();
    store.add(&first);
    for (name, is_right) in [("announce", false), ("switch", true)] {
        let key = step(&store, &first, name);
        assert_eq!(store.verify(&key), Ok(()), "{name}");
        store.add(&key);
        let by_new = signed(returned(&store, &key), NEW);
        match is_right {
            true => assert_eq!(store.verify(&by_new), Ok(())),
            false => store.wrong(&by_new),
        }
        // Nor if the key needs a newer version.
        let key = signed(needs_newer(key), SERVER);
        store.add(&key);
        let by_new = signed(returned(&store, &key), NEW);
        match is_right {
            true => assert!(is_newer(&store.verify(&by_new))),
            false => store.wrong(&by_new),
        }
    }
}

#[test]
fn a_computer_does_not_pass_for_the_server() {
    let store = Store::default();
    let key = store.server_key();
    store.add(&key);
    let mut both = needs_newer(returned(&store, &key));
    assert!(is_newer(&store.verify(&signed(both.clone(), SERVER))));
    *at(&mut both, "by") = public(COMPUTER).into();
    let both = signed(both, COMPUTER);
    store.wrong(&both);
    assert!(store.signed_right(&both).is_err());

    // A kind that no computer signs.
    let text = format!(
        r#"{{"type":"erase","serverKeyOid":"{}","repoId":"$32"}}"#,
        oid_of(&key)
    );
    let mut erase = needs_newer(store.record(&text, &[&key]));
    assert!(is_newer(&store.verify(&signed(erase.clone(), SERVER))));
    *at(&mut erase, "by") = public(COMPUTER).into();
    let erase = signed(erase, COMPUTER);
    store.wrong(&erase);
    assert!(store.signed_right(&erase).is_err());

    // A key that signs its own record does not name that of the server.
    let mut own = needs_newer(store.server_key());
    assert!(is_newer(&store.verify(&signed(own.clone(), SERVER))));
    *at(&mut own, "serverKeyOid") = oid_of(&key).into();
    let refs = [(oid_of(&key), digest_of(&key).into())];
    map(&mut own).insert("refs".to_owned(), Value::Obj(refs.into_iter().collect()));
    store.wrong(&signed(own, SERVER));
}

#[test]
fn a_cut_is_signed_by_its_own_key() {
    let store = Store::default();
    let first = store.server_key();
    let mut cut = step(&store, &first, "cut");
    let approval = "3".repeat(64);
    let oid = format!("owner_approval_{}", &approval[..32]);
    let all = map(&mut cut);
    all.insert("serverKeyOid".to_owned(), Value::Null);
    all.insert("moveOid".to_owned(), Value::Null);
    all.insert("wait".to_owned(), Value::from_json("86400").unwrap());
    all.insert(
        "approvals".to_owned(),
        Value::Arr(vec![oid.as_str().into()]),
    );
    map(at(&mut cut, "refs")).insert(oid, approval.into());
    let right = signed(cut.clone(), NEW);
    let newer = Err(RecordError::Newer(vec!["step=cut".to_owned()]));
    assert_eq!(store.verify(&right), newer);
    assert_eq!(store.signed_right(&right), Ok(true));
    store.wrong(&signed(cut, SERVER));
}

#[test]
fn newer_does_not_say_that_the_signature_is_right() {
    let store = Store::default();
    // A request to recover, and what approves it.
    let recovery = format!(
        r#"{{"publicKey":"KEY4","alg":"Ed25519","enrollment":"{}"}}"#,
        sha256_hex("e")
    );
    let list = store.list();
    let params = format!(
        r#"{{"keys":{},"place":"separate","recovery":{recovery}}}"#,
        owner_keys()
    );
    let request = store.request("recover", ACCOUNT, &params, Some(&list));
    let newer = || Err(RecordError::Newer(vec!["kind=recover".to_owned()]));
    assert_eq!(store.verify(&request), newer());
    assert_eq!(store.signed_right(&request), Ok(false));
    store.add(&request);
    for by in [OWNER[0], NEW] {
        let approval = store.approval(&request, by);
        assert_eq!(store.verify(&approval), newer());
        assert_eq!(store.signed_right(&approval), Ok(false));
    }

    // What the service that recovers signs, for a list that has one and for one that has not.
    let mut has_one = store.list();
    let to = Value::from_json(&recovery.replace("KEY4", &public(ROOT).replace('\n', "\\n")));
    map(&mut has_one).insert("recovery".to_owned(), to.unwrap());
    for (list, is_there) in [(&list, false), (&has_one, true)] {
        store.add(list);
        let text = format!(
            r#"{{"type":"owner_recovery","scope":{ACCOUNT},"step":"start","requestOid":"{}","requestDigest":"{}",
            "listOid":"{}","prev":null,"factors":["a"],"nonce":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"#,
            oid_of(&request),
            digest_of(&request),
            oid_of(list)
        );
        let start = signed(store.record(&text, &[&request, list]), ROOT);
        match is_there {
            true => assert!(is_newer(&store.verify(&start))),
            false => store.wrong(&start),
        }
    }

    // The key needs a newer version, so nobody looked at what it signed.
    let key = signed(needs_newer(store.server_key()), SERVER);
    assert_eq!(store.signed_right(&key), Ok(true));
    store.add(&key);
    let by_another = signed(returned(&store, &key), COMPUTER);
    assert!(is_newer(&store.verify(&by_another)));
    assert!(store.signed_right(&by_another).is_err());
}

#[test]
fn a_key_that_the_request_brings_approves_as_a_new_one() {
    let store = Store::default();
    let list = store.list();
    store.add(&list);
    let find = |oid: &str| {
        store
            .0
            .borrow()
            .get(oid)
            .cloned()
            .map(|v| Rc::new(v.into()))
    };
    let key = |by: u8| {
        let (id, key) = (sha256_hex(public(by)), public(by).replace('\n', "\\n"));
        format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":"{key}"}}"#)
    };
    let mut keys = [(public(OWNER[0]), key(OWNER[0])), (public(NEW), key(NEW))];
    keys.sort();
    let [(_, one), (_, two)] = keys;
    let change = |more: &str| {
        let params = format!(r#"{{"keys":[{one},{two}]{more}}}"#);
        let request = store.request("owner_keys", ACCOUNT, &params, Some(&list));
        store.add(&request);
        request
    };
    let request = change("");
    for (by, is_new) in [(OWNER[0], false), (OWNER[1], false), (NEW, true)] {
        let approval = store.approval(&request, by);
        assert_eq!(store.verify(&approval), Ok(()));
        assert_eq!(approved(&approval, &find).unwrap().is_new, is_new);
    }
    store.wrong(&store.approval(&request, RUNNER));

    // At the other server they are registered there.
    let there = &oid_of(&list);
    let request = change(&format!(
        r#","moveTo":{{"serverId":"$32","address":"https://b.example","publicKey":"KEY1","listOid":"{there}","repos":["$32"]}}"#
    ));
    assert!(approved(&store.approval(&request, OWNER[0]), &find).is_ok());
    let found = approved(&store.approval(&request, NEW), &find);
    assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
}
