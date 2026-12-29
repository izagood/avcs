//! The commits of a repository, one after the other, and what is wrong with the next one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, compute_oid, sha256_hex};
use avcs_objects::chain::{Chain, Known, Older, Stop};
use avcs_objects::record::signed_text;
use avcs_objects::signature::{Inner, inner_text};

const COMPUTER: u8 = 1;
const SERVER: u8 = 2;
const OTHER: u8 = 3;
const ROOT: u8 = 4;
const NEW: u8 = 5;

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

const TIME: &str = r#""createdAt":"2026-12-29T00:00:00.000Z""#;

/// 32 digits that are the same for the same name.
fn id(name: &str) -> String {
    sha256_hex(name)[..32].to_owned()
}

/// `text` with `KEY1` and so on for the public keys, `$x` for an id and `#x` for a hash, signed by
/// `by`. All of `named` are in its `refs`.
fn record(text: &str, named: &[&Value], by: u8) -> Value {
    signed(unsigned(text, named), by)
}

fn unsigned(text: &str, named: &[&Value]) -> Value {
    let mut text = text.to_owned();
    for byte in 1..=5 {
        text = text.replace(&format!("KEY{byte}"), &public(byte).replace("\n", "\\n"));
    }
    let text = text.replace("$x", &id("x")).replace("#x", &sha256_hex("x"));
    let mut value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let holder = at(&mut value, "refs");
    if *holder == Value::Null {
        *holder = Value::Obj(Map::new());
    }
    map(holder).extend(
        named
            .iter()
            .map(|value| (oid_of(value), digest_of(value).into())),
    );
    if map(holder).is_empty() {
        map(&mut value).remove("refs");
    }
    value
}

#[derive(Default)]
struct Store(RefCell<BTreeMap<String, Value>>);

const NEW_HERE: Known = Known {
    roots: Vec::new(),
    own_key: None,
    older: Older::None,
};

/// A first key, signed by an older root if there is one.
fn first_key(root: Option<u8>) -> Value {
    let text = format!(
        r#"{{"type":"server_key","step":"first","prev":null,"publicKey":"KEY2","uses":["commit","test"],
        "serverKeyOid":null,"by":null,"nonce":"$x","repoId":"$x",{TIME}}}"#
    );
    let mut key = unsigned(&text, &[]);
    if let Some(root) = root {
        *at(&mut key, "legacyRootSig") = Value::Obj(Map::new());
        *at(&mut key, "legacyRootSig.key") = public(root).into();
        let text = inner_text(&key, Inner::LegacyRoot).unwrap();
        *at(&mut key, "legacyRootSig.sig") = sign(root, &text);
    }
    signed(key, SERVER)
}

/// The first commit, with that key and these older roots.
fn first_commit(key: &Value, roots: &[u8]) -> Value {
    let oid = oid_of(key);
    let mut roots: Vec<String> = roots.iter().map(|root| public(*root)).collect();
    roots.sort();
    let text = format!(
        r##"{{"type":"commit","view":"main","seq":0,"prev":null,"treeOid":"tree_$x","treeDigest":"#x",
        "changes":[],"verifications":[],"testRun":null,"testChanges":[],
        "auth":[{{"oid":"{oid}","kind":"server_key"}}],
        "root":{{"founder":"KEY1","founderAccount":null,"serverKeyOid":"{oid}","legacyRoots":[]}},
        "merged":[],"moves":[],"deletes":[],"mergeVersion":"change3/1",
        "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null}},"serverKeyOid":"{oid}","by":null,
        "repoId":"$x",{TIME}}}"##
    );
    let mut value = unsigned(&text, &[key]);
    *at(&mut value, "root.legacyRoots") = Value::Arr(roots.into_iter().map(Value::from).collect());
    let text = inner_text(&value, Inner::Founder).unwrap();
    *at(&mut value, "root.founderSig") = sign(COMPUTER, &text);
    signed(value, SERVER)
}

impl Store {
    fn add(&self, value: &Value) {
        self.0.borrow_mut().insert(oid_of(value), value.clone());
    }

    fn find(&self, oid: &str) -> Option<Rc<avcs_objects::verify::Record>> {
        self.0.borrow().get(oid).cloned().map(|v| Rc::new(v.into()))
    }

    fn begin(&self, commit: &Value, known: &Known) -> Result<Chain, Stop> {
        Chain::begin(commit, &|oid| self.find(oid), known)
    }

    fn next(&self, chain: &mut Chain, commit: &Value) -> Result<(), Stop> {
        chain.next(commit, &|oid| self.find(oid))
    }

    /// A commit after `prev` with a change that began with it, signed by `key`, and what `also`
    /// makes of its test run and of itself.
    fn commit(&self, prev: &Value, key: &Value, auth: &[&Value], also: &[(&str, &str)]) -> Value {
        let (before, key_oid) = (oid_of(prev), oid_of(key));
        let seq = prev.get("seq").unwrap().as_int().unwrap() + 1;
        let put = |value: &mut Value, of: &str| {
            for (path, to) in also {
                if let Some(path) = path.strip_prefix(of) {
                    *at(value, path) = Value::from_json(to).unwrap();
                }
            }
        };
        let by = match key.str_field("publicKey") == Some(&public(NEW)) {
            true => NEW,
            false => SERVER,
        };
        let text = format!(
            r##"{{"type":"change","view":"main","baseCommit":"{before}","ops":["operation_$x"],"opsDigest":"#x",
            "resultTree":"tree_$x","resultDigest":"#x","intentOid":"intent_$x","intentDigest":"#x",
            "sessionOid":"session_$x","sessionDigest":"#x","moves":[],"deletes":[],"by":"KEY1",
            "nonce":"$x","repoId":"$x",{TIME}}}"##
        );
        let mut change = unsigned(&text, &[prev]);
        put(&mut change, "change.");
        let change = signed(change, COMPUTER);
        let text = format!(
            r##"{{"type":"verification","changeOid":"{}","verdict":"ok","note":"","testReasons":[],
            "conversation":{{"id":"x","tool":"x","source":"call"}},"salt":"$x","by":"KEY1",
            "repoId":"$x",{TIME}}}"##,
            oid_of(&change)
        );
        let verification = record(&text, &[&change], COMPUTER);
        let text = format!(
            r##"{{"type":"test_run","baseCommit":"{before}","changes":["{}"],"treeOid":"tree_$x","treeDigest":"#x",
            "purpose":"land","scope":"all","result":"pass","jobs":[{{"name":"a","runner":"KEY3","runnerOwner":"server","inputsDigest":null,"reusedFrom":null,"runsOn":null,
            "image":null,"needs":[],"configOid":"blob_$x","place":"runner","isolation":"machine","result":"pass",
            "steps":[{{"name":null,"command":1,"exitCode":0,"ms":5}}],"logOid":null,"runnerSig":null}}],"configs":[{{"oid":"blob_$x","from":"commit"}}],"place":"runner",
            "isolation":"machine","ticket":"$x","attempt":1,"serverKeyOid":"{key_oid}","by":null,
            "startedAt":"2026-12-29T00:00:00.000Z","finishedAt":"2026-12-29T00:00:00.000Z",
            "repoId":"$x"}}"##,
            oid_of(&change)
        );
        let mut run = unsigned(&text, &[prev, &change, key]);
        put(&mut run, "run.");
        let text = inner_text(&run, Inner::Runner(0)).unwrap();
        *at(&mut run, "jobs.0.runnerSig") = sign(OTHER, &text);
        let run = signed(run, by);
        let auths: Vec<String> = auth
            .iter()
            .map(|auth| {
                let kind = auth.str_field("type").unwrap();
                format!(r#"{{"oid":"{}","kind":"{kind}"}}"#, oid_of(auth))
            })
            .collect();
        let text = format!(
            r##"{{"type":"commit","view":"main","seq":{seq},"prev":"{before}","treeOid":"tree_$x","treeDigest":"#x",
            "changes":["{}"],"verifications":["{}"],"testRun":"{}","testChanges":[],"auth":[{}],
            "merged":[],"moves":[],"deletes":[],"mergeVersion":"change3/1",
            "serverKeyOid":"{key_oid}","by":null,"repoId":"$x",{TIME}}}"##,
            oid_of(&change),
            oid_of(&verification),
            oid_of(&run),
            auths.join(",")
        );
        let named = [prev, &change, &verification, &run, key];
        let mut commit = unsigned(&text, &[&named, auth].concat());
        put(&mut commit, "commit.");
        for value in [&change, &verification, &run]
            .into_iter()
            .chain(auth.iter().copied())
        {
            self.add(value);
        }
        signed(commit, by)
    }
}

/// A chain of one commit, and its key.
fn begun() -> (Store, Value, Value, Chain) {
    let store = Store::default();
    let key = first_key(None);
    store.add(&key);
    let first = first_commit(&key, &[]);
    let chain = store.begin(&first, &NEW_HERE).unwrap();
    (store, key, first, chain)
}

#[track_caller]
fn assert_wrong<T: std::fmt::Debug>(found: Result<T, Stop>) {
    assert!(matches!(found, Err(Stop::Wrong(_))), "{found:?}");
}

#[track_caller]
fn assert_wrong_as(found: Result<(), Stop>, part: &str) {
    assert!(
        matches!(&found, Err(Stop::Wrong(why)) if why.contains(part)),
        "{found:?}"
    );
}

#[test]
fn each_commit_follows_the_last_and_was_tested() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    let two = store.commit(&one, &key, &[], &[]);
    assert_wrong(store.next(&mut chain.clone(), &two));
    assert_wrong(store.next(&mut chain.clone(), &first));
    let other = format!("\"{}\"", id("other"));
    for also in [
        ("commit.seq", "2"),
        ("commit.repoId", &*other),
        ("commit.view", "\"other\""),
        ("change.repoId", &*other),
        ("run.repoId", &*other),
        ("run.purpose", "\"proposal\""),
        ("run.scope", "\"zone:a\""),
    ] {
        let wrong = store.commit(&first, &key, &[], &[also]);
        assert_wrong(store.next(&mut chain, &wrong));
        assert_eq!(chain.head(), oid_of(&first), "the chain is as it was");
    }
    let fail = [
        ("run.result", "\"fail\""),
        ("run.jobs.0.result", "\"fail\""),
    ];
    assert_wrong(store.next(&mut chain, &store.commit(&first, &key, &[], &fail)));
    let one = store.commit(&first, &key, &[], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
    let two = store.commit(&one, &key, &[], &[]);
    assert_eq!(store.next(&mut chain, &two), Ok(()));
    assert_eq!(chain.head(), oid_of(&two));
    assert!(
        [&first, &one, &two]
            .iter()
            .all(|commit| chain.has(&oid_of(commit)))
    );
}

#[test]
fn a_wrong_copy_says_nothing_about_the_commit() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    for name in ["changes.0", "verifications.0", "testRun"] {
        let oid = at(&mut one.clone(), name).as_str().unwrap().to_owned();
        let right = store.0.borrow()[&oid].clone();
        store
            .0
            .borrow_mut()
            .insert(oid.clone(), signed(right.clone(), OTHER));
        let found = store.next(&mut chain, &one);
        assert!(matches!(found, Err(Stop::Copy { oid: its, .. }) if its == oid));
        store.0.borrow_mut().remove(&oid);
        assert_eq!(store.next(&mut chain, &one), Err(Stop::Missing(oid)));
        store.add(&right);
    }
    let found = store.next(&mut chain, &signed(one.clone(), OTHER));
    assert!(matches!(found, Err(Stop::Copy { oid, .. }) if oid == oid_of(&one)));
    assert_eq!(store.next(&mut chain, &one), Ok(()));
}

#[test]
fn what_needs_a_newer_version_stops_only_if_it_is_signed_right() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[("change.must", "[\"x\"]")]);
    let newer = Err(Stop::Newer(vec!["x".into()]));
    assert_eq!(store.next(&mut chain, &one), newer);
    let oid = at(&mut one.clone(), "changes.0")
        .as_str()
        .unwrap()
        .to_owned();
    let copy = signed(store.0.borrow()[&oid].clone(), OTHER);
    store.add(&copy);
    let found = store.next(&mut chain, &one);
    assert!(matches!(found, Err(Stop::Copy { oid: its, .. }) if its == oid));
    assert_eq!(chain.head(), oid_of(&first));
}

#[test]
fn a_new_key_signs_from_the_commit_that_switches_to_it() {
    let (store, key, first, chain) = begun();
    let oid = oid_of(&key);
    let text = format!(
        r#"{{"type":"server_key","step":"announce","prev":"{oid}","publicKey":"KEY5","uses":["commit","test"],
        "wait":86400,"serverKeyOid":"{oid}","by":null,"nonce":"$x","repoId":"$x",{TIME}}}"#
    );
    let mut announce = unsigned(&text, &[&key]);
    let text = inner_text(&announce, Inner::NewKey).unwrap();
    *at(&mut announce, "newKeySig") = sign(NEW, &text);
    let announce = signed(announce, SERVER);
    let switch = |through: &Value, new: &str| {
        let text = format!(
            r#"{{"type":"server_key","step":"switch","prev":"{}","publicKey":"{new}","uses":["commit","test"],
            "throughCommit":{{"oid":"{}","digest":"{}"}},"serverKeyOid":"{oid}","by":null,"nonce":"$x",
            "repoId":"$x",{TIME}}}"#,
            oid_of(&announce),
            oid_of(through),
            digest_of(through)
        );
        let switch = record(&text, &[&announce, &key, through], SERVER);
        store.add(&switch);
        switch
    };
    store.add(&announce);
    let one = store.commit(&first, &key, &[&announce], &[]);
    let mut chain = chain;
    assert_eq!(store.next(&mut chain, &one), Ok(()));
    let right = switch(&one, "KEY5");
    let two = |key: &Value, auth: &[&Value]| store.commit(&one, key, auth, &[]);
    for wrong in [
        two(&right, &[]),
        two(&key, &[&right]),
        two(&switch(&first, "KEY5"), &[&switch(&first, "KEY5")]),
        two(&key, &[&announce]),
        two(&key, &[&key]),
    ] {
        assert_wrong(store.next(&mut chain, &wrong));
    }
    let other = switch(&one, "KEY3");
    let by_other = signed(two(&other, &[&other]), OTHER);
    assert_wrong_as(store.next(&mut chain, &by_other), "not what was announced");
    let two = two(&right, &[&right]);
    assert_eq!(store.next(&mut chain, &two), Ok(()));
    let old = store.commit(&two, &key, &[], &[]);
    assert_wrong(store.next(&mut chain, &old));
    let three = store.commit(&two, &right, &[], &[]);
    assert_eq!(store.next(&mut chain, &three), Ok(()));
}

#[test]
fn an_older_root_signs_the_first_key_if_there_was_one() {
    let store = Store::default();
    let [none, by_root, by_other] = [None, Some(ROOT), Some(OTHER)].map(first_key);
    for key in [&none, &by_root, &by_other] {
        store.add(key);
    }
    let trusts = |roots: &[u8]| Known {
        roots: roots.iter().map(|root| public(*root)).collect(),
        ..NEW_HERE
    };
    let begin = |key, roots: &[u8], known: &Known| {
        store
            .begin(&first_commit(key, roots), known)
            .map(|chain| chain.head().to_owned())
    };
    for known in [NEW_HERE, trusts(&[ROOT])] {
        assert_wrong(begin(&none, &[ROOT], &known));
        assert_wrong(begin(&by_root, &[], &known));
        assert_wrong(begin(&by_other, &[ROOT], &known));
    }
    assert!(begin(&by_root, &[ROOT], &NEW_HERE).is_ok());
    assert!(begin(&by_root, &[ROOT, OTHER], &trusts(&[ROOT])).is_ok());
    // Whatever else is known.
    let its = first_commit(&none, &[]);
    let confirmed = Older::Confirmed {
        repo_id: id("x"),
        digest: digest_of(&its),
        founder: public(COMPUTER),
    };
    for older in [Older::None, Older::Some, confirmed] {
        let known = Known {
            older,
            own_key: Some(public(COMPUTER)),
            ..trusts(&[ROOT])
        };
        assert_eq!(begin(&none, &[], &known), Err(Stop::OtherRoot));
        assert_eq!(begin(&by_other, &[OTHER], &known), Err(Stop::OtherRoot));
        // That it is among them does not say that it signed.
        assert_eq!(
            begin(&by_other, &[ROOT, OTHER], &known),
            Err(Stop::OtherRoot)
        );
        assert!(begin(&by_root, &[ROOT], &known).is_ok());
    }
}

#[test]
fn who_has_older_records_and_no_root_confirms_the_founder() {
    let store = Store::default();
    let key = first_key(None);
    store.add(&key);
    let first = first_commit(&key, &[]);
    let begin = |older: Older, own_key: Option<u8>| {
        let known = Known {
            own_key: own_key.map(public),
            older,
            ..NEW_HERE
        };
        store.begin(&first, &known).map(drop)
    };
    let stop = Err(Stop::ConfirmFounder(public(COMPUTER)));
    assert_eq!(begin(Older::None, None), Ok(()));
    assert_eq!(begin(Older::Some, None), stop);
    assert_eq!(begin(Older::Some, Some(OTHER)), stop);
    assert_eq!(begin(Older::Some, Some(COMPUTER)), Ok(()));
    let right = [id("x"), digest_of(&first), public(COMPUTER)];
    let confirmed = |[repo_id, digest, founder]: [String; 3]| Older::Confirmed {
        repo_id,
        digest,
        founder,
    };
    assert_eq!(begin(confirmed(right.clone()), None), Ok(()));
    for n in 0..3 {
        let mut other = right.clone();
        other[n] = [id("other"), sha256_hex("other"), public(OTHER)][n].clone();
        assert_eq!(begin(confirmed(other), None), stop);
    }
}

#[test]
fn what_a_commit_refers_to_is_about_it() {
    let (store, key, first, mut chain) = begun();
    let hash = format!("\"{}\"", sha256_hex("other"));
    let (tree, commit) = (
        format!("\"tree_{}\"", id("other")),
        format!("commit_{}", id("other")),
    );
    let quoted = format!("\"{commit}\"");
    let in_refs = |of: &str| format!("{of}.refs.{commit}");
    // One about another change.
    let elsewhere = store.commit(&first, &key, &[], &[("change.view", "\"other\"")]);
    let its = at(&mut elsewhere.clone(), "verifications").clone();
    let oid = at(&mut elsewhere.clone(), "verifications.0").clone();
    let path = format!("commit.refs.{}", oid.as_str().unwrap());
    let digest = digest_of(&store.0.borrow()[oid.as_str().unwrap()]);
    let its = format!("[\"{}\"]", at(&mut its.clone(), "0").as_str().unwrap());
    for (also, why) in [
        (
            [
                ("change.baseCommit", &*quoted),
                (&*in_refs("change"), &*hash),
            ],
            "began with",
        ),
        (
            [("run.baseCommit", &*quoted), (&*in_refs("run"), &*hash)],
            "testRun",
        ),
        (
            [("run.treeOid", &*tree), ("run.treeDigest", &*hash)],
            "testRun",
        ),
        (
            [
                ("commit.verifications", &*its),
                (&*path, &*format!("\"{digest}\"")),
            ],
            "nobody verified",
        ),
    ] {
        let wrong = store.commit(&first, &key, &[], &also);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
    }
}

#[test]
fn a_record_is_in_auth_once() {
    let (store, key, first, mut chain) = begun();
    let text = format!(
        r#"{{"type":"grant","key":"KEY4","can":["read"],"parent":null,"by":"KEY1","serverKeyOid":null,"nonce":"$x",
        "repoId":"$x",{TIME}}}"#
    );
    let grant = record(&text, &[], COMPUTER);
    let one = store.commit(&first, &key, &[&grant], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
    let two = store.commit(&one, &key, &[&grant], &[]);
    assert_wrong_as(store.next(&mut chain, &two), "was in auth before");
}

#[test]
fn the_first_commit_names_a_first_key_that_is_signed_right() {
    let store = Store::default();
    let mut key = first_key(None);
    store.add(&key);
    let text = format!(
        r##"{{"type":"server_key","step":"switch","prev":"{oid}","publicKey":"KEY2","uses":["commit"],
        "throughCommit":{{"oid":"commit_$x","digest":"#x"}},"serverKeyOid":"{oid}","by":null,"nonce":"$x",
        "refs":{{"commit_$x":"#x"}},"repoId":"$x",{TIME}}}"##,
        oid = oid_of(&key)
    );
    let switch = record(&text, &[&key], SERVER);
    store.add(&switch);
    let found = store
        .begin(&first_commit(&switch, &[]), &NEW_HERE)
        .map(drop);
    assert_wrong_as(found, "not a first key");

    *at(&mut key, "must") = Value::Arr(vec!["x".to_owned().into()]);
    let key = signed(key, SERVER);
    let first = first_commit(&key, &[]);
    store.add(&key);
    let found = store.begin(&first, &NEW_HERE).map(drop);
    assert_eq!(found, Err(Stop::Newer(vec!["x".into()])));
    store.add(&signed(key.clone(), OTHER));
    let found = store.begin(&first, &NEW_HERE).map(drop);
    assert!(matches!(found, Err(Stop::Copy { oid, .. }) if oid == oid_of(&key)));
}

/// A key of an owner as its list has it.
fn owner_key(byte: u8) -> String {
    let id = sha256_hex(public(byte));
    format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":"KEY{byte}"}}"#)
}

fn owner_keys_of(of: &[u8]) -> String {
    let mut of = of.to_vec();
    of.sort_by_key(|byte| public(*byte));
    let keys: Vec<_> = of.into_iter().map(owner_key).collect();
    format!("[{}]", keys.join(","))
}

fn sorted_oids(values: &[Value]) -> String {
    let mut oids: Vec<_> = values
        .iter()
        .map(|value| format!("\"{}\"", oid_of(value)))
        .collect();
    oids.sort();
    format!("[{}]", oids.join(","))
}

/// The records of an owner. All of them are here from now on.
impl Store {
    fn put(&self, value: Value) -> Value {
        self.add(&value);
        value
    }

    fn request(&self, kind: &str, scope: &str, list: Option<&Value>, params: &str) -> Value {
        let list_oid = list.map_or("null".to_owned(), |list| format!("\"{}\"", oid_of(list)));
        let text = format!(
            r#"{{"type":"owner_request","scope":{scope},"kind":"{kind}","params":{params},"listOid":{list_oid},
            "nonce":"$x","by":null,{TIME}}}"#
        );
        self.put(unsigned(&text, &list.into_iter().collect::<Vec<_>>()))
    }

    fn approve(&self, request: &Value, by: &[u8]) -> Vec<Value> {
        let digest = digest_of(request);
        let approval = |by: &u8| {
            let text = format!("avcs/2:owner_approval:https://a.example:{digest}");
            let signature = sign(*by, &text);
            let text = format!(
                r#"{{"type":"owner_approval","requestOid":"{}","requestDigest":"{digest}","keyId":"{}",
                "alg":"Ed25519","origin":"https://a.example","signature":"{}"}}"#,
                oid_of(request),
                sha256_hex(public(*by)),
                signature.as_str().unwrap()
            );
            self.put(unsigned(&text, &[request]))
        };
        by.iter().map(approval).collect()
    }

    /// The first list of an owner with the keys `of`.
    fn list(&self, of: &[u8]) -> Value {
        let keys = owner_keys_of(of);
        let params = format!(r#"{{"keys":{keys},"place":"separate"}}"#);
        let request = self.request("register", ACCOUNT, None, &params);
        let approvals = self.approve(&request, of);
        let text = format!(
            r#"{{"type":"owner_list","scope":{ACCOUNT},"seq":0,"prev":null,"keys":{keys},"place":"separate",
            "approvals":{}}}"#,
            sorted_oids(&approvals)
        );
        self.put(unsigned(&text, &approvals.iter().collect::<Vec<_>>()))
    }

    /// The keys of the owner of the repository, signed by the server with `key`. `also` is more of
    /// it, and `named` what that refers to.
    fn owner_keys(
        &self,
        (prev, key): (Option<&Value>, &Value),
        (list, of): (&Value, &[u8]),
        approvals: &[Value],
        also: &str,
        named: &[&Value],
    ) -> Value {
        let seq = prev.map_or(0, |prev| prev.get("seq").unwrap().as_int().unwrap() + 1);
        let before = prev.map_or("null".to_owned(), |prev| format!("\"{}\"", oid_of(prev)));
        let text = format!(
            r#"{{"type":"owner_keys","seq":{seq},"prev":{before},"listOid":"{}","approvals":{},"place":"separate",
            "keys":{},{also}"serverKeyOid":"{}","repoId":"$x",{TIME}}}"#,
            oid_of(list),
            sorted_oids(approvals),
            owner_keys_of(of),
            oid_of(key),
        );
        let all: Vec<&Value> = approvals
            .iter()
            .chain(prev)
            .chain([list, key])
            .chain(named.iter().copied())
            .collect();
        self.put(record(&text, &all, SERVER))
    }
}

const ACCOUNT: &str = r#"{"serverId":"$x","account":"$x"}"#;

#[test]
fn an_owner_goes_back_only_to_the_list_that_was_left() {
    let (store, key, first, mut chain) = begun();
    let key_oid = oid_of(&key);
    let of = [OTHER, ROOT];
    let list = store.list(&of);
    let through = format!(
        r#"{{"oid":"{}","digest":"{}"}}"#,
        oid_of(&first),
        digest_of(&first)
    );
    let accept = |server_key: &str| {
        let params =
            format!(r#"{{"commit":{through},"serverKeyOid":"{server_key}","computers":[]}}"#);
        let request = store.request("accept", r#"{"repoId":"$x"}"#, Some(&list), &params);
        let approvals = store.approve(&request, &[OTHER]);
        store.owner_keys((None, &key), (&list, &of), &approvals, "", &[])
    };
    // Those that were accepted with another key of a server.
    let elsewhere = accept(&format!("server_key_{}", id("other")));
    let wrong = store.commit(&first, &key, &[&elsewhere], &[]);
    assert_wrong_as(store.next(&mut chain, &wrong), "serverKeyOid is not that");
    let begin = accept(&key_oid);
    let one = store.commit(&first, &key, &[&begin], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));

    // It moves to a list of others.
    let others = [COMPUTER, NEW];
    let there = store.list(&others);
    let params = format!(
        r#"{{"keys":{},"moveTo":{{"serverId":"$x","address":"https://b.example","publicKey":"KEY5",
        "listOid":"{}","repos":["$x"]}}}}"#,
        owner_keys_of(&of),
        oid_of(&there)
    );
    let request = store.request("owner_keys", ACCOUNT, Some(&list), &params);
    let mut request = request;
    map(at(&mut request, "refs")).insert(oid_of(&there), digest_of(&there).into());
    let request = store.put(request);
    let approvals = store.approve(&request, &[OTHER]);
    let left = store.owner_keys((Some(&begin), &key), (&there, &others), &approvals, "", &[]);
    let two = store.commit(&one, &key, &[&left], &[]);
    assert_eq!(store.next(&mut chain, &two), Ok(()));

    let server_record = |text: &str, named: &[&Value]| {
        let text =
            format!(r#"{{{text},"serverKeyOid":"{key_oid}","nonce":"$x","repoId":"$x",{TIME}}}"#);
        store.put(record(&text, &[named, &[&key]].concat(), SERVER))
    };
    let switch = server_record(
        &format!(
            r#""type":"server_key","step":"switch","by":null,"prev":"{key_oid}","publicKey":"KEY5",
            "uses":["commit","test"],"throughCommit":{through}"#
        ),
        &[&first],
    );
    let moved = |approvals: &[Value]| {
        let named: Vec<&Value> = approvals.iter().chain([&switch, &first]).collect();
        let text = format!(
            r#""type":"moved","step":"move","lastCommit":{through},"switchOid":"{}",
            "toServer":{{"serverId":"$x","address":"https://b.example"}},"approvals":{}"#,
            oid_of(&switch),
            sorted_oids(approvals)
        );
        server_record(&text, &named)
    };
    let release = |of: &Value, back: &Value| {
        let text = format!(
            r#""type":"moved","step":"release","lastCommit":{through},"releases":"{}","returnOid":"{}""#,
            oid_of(of),
            oid_of(back)
        );
        server_record(&text, &[of, back, &first])
    };
    let back = |to: (&Value, &[u8]), approvals: &[Value], release: &Value| {
        let also = format!(r#""releaseOid":"{}","#, oid_of(release));
        store.owner_keys((Some(&left), &key), to, approvals, &also, &[release])
    };
    let mut stops = |keys: &Value, why: &str| {
        let wrong = store.commit(&two, &key, &[keys], &[]);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
        assert_eq!(chain.head(), oid_of(&two), "the chain is as it was");
    };
    let its = moved(&approvals);
    let home: (&Value, &[u8]) = (&list, &of);
    let right = release(&its, &switch);
    // All of it fits, but the key of the server did not go back.
    stops(&back(home, &[], &right), "did not go back");
    stops(&back(home, &approvals, &right), "not both");
    stops(&back((&there, &others), &[], &right), "does not follow");
    stops(&back(home, &[], &its), "is not a release");
    // Another of those keys approved another move.
    let other = moved(&store.approve(&request, &[ROOT]));
    stops(
        &back(home, &[], &release(&other, &switch)),
        "approvals is not that",
    );
    // It is not here.
    let keys = back(home, &[], &right);
    store.0.borrow_mut().remove(&oid_of(&right));
    let three = store.commit(&two, &key, &[&keys], &[]);
    assert_eq!(
        store.next(&mut chain, &three),
        Err(Stop::Missing(oid_of(&right)))
    );
}
