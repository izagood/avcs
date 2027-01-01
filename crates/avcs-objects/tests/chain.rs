//! The commits of a repository, one after the other, and what is wrong with the next one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, compute_oid, sha256_hex};
use avcs_objects::chain::{Chain, FirstHead, Known, Older, Seen, Stop};
use avcs_objects::record::{Rule, ops_digest, signed_text};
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

/// `value` signed by the computer that its `by` names.
fn signed_by_its(value: Value) -> Value {
    let by = value.str_field("by").unwrap();
    let by = (1..=9).find(|byte| public(*byte) == by).unwrap();
    signed(value, by)
}

/// The key `key` as it is in JSON.
fn quoted(key: &str) -> String {
    format!("\"{}\"", key.replace('\n', "\\n"))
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
    for byte in 1..=9 {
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

/// An operation that the computer `by` signed, as the older kinds are signed.
fn operation(by: u8, purpose: &str) -> Value {
    let text = format!(
        r#"{{"type":"operation","sessionOid":"session_$x","intentOid":"intent_$x","actor":{{"kind":"ai_agent","id":"ai:a"}},
        "target":{{"entityKind":"file","entityId":"a"}},"body":{{"kind":"delete_file","path":"a"}},"causalDeps":[],
        "declaredPurpose":"{purpose}","lamport":1,"salt":"$x",{TIME}}}"#
    );
    signed_as_older(unsigned(&text, &[]), by)
}

/// `value` with a right `sig` over its oid.
fn signed_as_older(mut value: Value, by: u8) -> Value {
    let oid = oid_of(&value);
    *at(&mut value, "sig") = Value::Obj(Map::new());
    *at(&mut value, "sig.keyId") = public(by).into();
    *at(&mut value, "sig.alg") = "ed25519".into();
    *at(&mut value, "sig.sig") = sign(by, &oid);
    value
}

/// The `ops` and the `opsDigest` of a change with these.
fn ops_of(operations: &[&Value]) -> (String, String) {
    let oids: Vec<_> = operations
        .iter()
        .map(|o| format!("\"{}\"", oid_of(o)))
        .collect();
    let digests: Vec<_> = operations.iter().map(|o| digest_of(o)).collect();
    let digest = ops_digest(digests.iter().map(String::as_str));
    (format!("[{}]", oids.join(",")), digest)
}

#[derive(Default)]
struct Store(RefCell<BTreeMap<String, Value>>);

const NEW_HERE: Known = Known {
    roots: Vec::new(),
    own_key: None,
    older: Older::None,
    rules: Vec::new(),
    first_head: None,
};

/// All was here for long enough.
const LONG_AGO: Seen = Seen {
    age: &|_| Some(DAY),
    is_cancelled: &|_| false,
};
const DAY: i64 = 86_400;
const HOUR: i64 = 3_600;

/// What was here for `age`, without what is `cancelled`.
fn now<'a>(age: &'a dyn Fn(&str) -> Option<i64>, cancelled: &'a [String]) -> Seen<'a> {
    // It is there until the tests end.
    let is_cancelled = Box::leak(Box::new(|oid: &str| cancelled.iter().any(|its| its == oid)));
    Seen { age, is_cancelled }
}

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

/// The first commit, with that key and these older roots. If there are any, it names the rule for that.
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
        "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null,"legacyHead":null}},"serverKeyOid":"{oid}","by":null,
        "repoId":"$x",{TIME}}}"##
    );
    let mut value = unsigned(&text, &[key]);
    if !roots.is_empty() {
        *at(&mut value, "must") = Value::Arr(vec![Rule::LegacyHead.name().into()]);
    }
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
        Chain::begin(commit, &|oid| self.find(oid), known, LONG_AGO)
    }

    fn next(&self, chain: &mut Chain, commit: &Value) -> Result<(), Stop> {
        self.next_seen(chain, commit, LONG_AGO)
    }

    fn next_seen(&self, chain: &mut Chain, commit: &Value, seen: Seen) -> Result<(), Stop> {
        chain.next(commit, &|oid| self.find(oid), seen)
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
        // Signed by who made the change.
        let of = also.iter().find(|(path, _)| *path == "change.by");
        let of = (1..=9).find(|byte| of.is_some_and(|(_, key)| *key == quoted(&public(*byte))));
        let operation = self.put(operation(of.unwrap_or(COMPUTER), "p"));
        let (ops, ops_digest) = ops_of(&[&operation]);
        let text = format!(
            r##"{{"type":"change","view":"main","baseCommit":"{before}","ops":{ops},"opsDigest":"{ops_digest}",
            "resultTree":"tree_$x","resultDigest":"#x","intentOid":"intent_$x","intentDigest":"#x",
            "sessionOid":"session_$x","sessionDigest":"#x","moves":[],"deletes":[],"by":"KEY1",
            "nonce":"$x","repoId":"$x",{TIME}}}"##
        );
        let mut change = unsigned(&text, &[prev]);
        put(&mut change, "change.");
        let change = signed_by_its(change);
        let text = format!(
            r##"{{"type":"verification","changeOid":"{}","verdict":"ok","note":"","testReasons":[],
            "conversation":{{"id":"x","tool":"x","source":"call"}},"salt":"$x","by":"KEY1",
            "repoId":"$x",{TIME}}}"##,
            oid_of(&change)
        );
        let mut verification = unsigned(&text, &[&change]);
        put(&mut verification, "verification.");
        let verification = signed_by_its(verification);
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

/// What of a commit is replaced with something else.
impl Store {
    /// The record that `commit` has at `path`.
    fn of(&self, commit: &Value, path: &str) -> Value {
        let oid = at(&mut commit.clone(), path).as_str().unwrap().to_owned();
        self.0.borrow()[&oid].clone()
    }

    /// `commit` with `all` in the field `name`, signed again by the server.
    fn with(&self, commit: &Value, name: &str, all: &[&Value]) -> Value {
        let mut commit = commit.clone();
        for value in all {
            self.add(value);
            map(at(&mut commit, "refs")).insert(oid_of(value), digest_of(value).into());
        }
        *at(&mut commit, name) = match name {
            "testRun" => oid_of(all[0]).into(),
            _ => Value::Arr(all.iter().map(|value| oid_of(value).into()).collect()),
        };
        signed(commit, SERVER)
    }

    /// The test run of `commit` with other fields, signed by the runner and by `by`.
    fn run(&self, commit: &Value, fields: &[(&str, Value)], by: u8) -> Value {
        let mut run = self.of(commit, "testRun");
        for (path, to) in fields {
            *at(&mut run, path) = to.clone();
        }
        let text = inner_text(&run, Inner::Runner(0)).unwrap();
        *at(&mut run, "jobs.0.runnerSig") = sign(OTHER, &text);
        signed(run, by)
    }

    /// `commit` with these changes, a verification of each and a test of all.
    fn with_changes(&self, commit: &Value, changes: &[&Value], verifications: &[&Value]) -> Value {
        let oids = Value::Arr(changes.iter().map(|value| oid_of(value).into()).collect());
        let mut refs = at(&mut self.of(commit, "testRun"), "refs").clone();
        map(&mut refs).extend(changes.iter().map(|c| (oid_of(c), digest_of(c).into())));
        let run = self.run(commit, &[("changes", oids), ("refs", refs)], SERVER);
        let commit = self.with(commit, "testRun", &[&run]);
        let mut verifications = verifications.to_vec();
        verifications.sort_by_key(|value| oid_of(value));
        let commit = self.with(&commit, "verifications", &verifications);
        self.with(&commit, "changes", changes)
    }
}

/// `value` with other fields, signed again.
fn edited(value: &Value, fields: &[(&str, Value)], by: u8) -> Value {
    let mut value = value.clone();
    for (path, to) in fields {
        *at(&mut value, path) = to.clone();
    }
    signed(value, by)
}

/// Another hash that begins with the digits of `oid`.
fn other_hash(oid: &str) -> String {
    let digits = oid.split_once('_').unwrap().1;
    format!("{digits}{}", id("other"))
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
        assert_eq!(store.next(&mut chain, &one), Err(Stop::Missing(vec![oid])));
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

impl Store {
    /// The announcement of the key `NEW` after the record `prev`, by the server with `key`.
    fn announce(&self, prev: &Value, key: &Value) -> Value {
        self.announce_for(DAY, prev, key)
    }

    /// As [`Self::announce`], to wait for `wait` seconds.
    fn announce_for(&self, wait: i64, prev: &Value, key: &Value) -> Value {
        let text = format!(
            r#"{{"type":"server_key","step":"announce","prev":"{}","publicKey":"KEY5","uses":["commit","test"],
            "wait":{wait},"serverKeyOid":"{}","by":null,"nonce":"$x","repoId":"$x",{TIME}}}"#,
            oid_of(prev),
            oid_of(key)
        );
        let mut announce = unsigned(&text, &[prev, key]);
        let text = inner_text(&announce, Inner::NewKey).unwrap();
        *at(&mut announce, "newKeySig") = sign(NEW, &text);
        self.put(signed(announce, SERVER))
    }

    /// The switch from `key` to the public key `new` after the record `prev` and the commit
    /// `through`.
    fn switch(&self, prev: &Value, key: &Value, through: &Value, new: &str) -> Value {
        let text = format!(
            r#"{{"type":"server_key","step":"switch","prev":"{}","publicKey":"{new}","uses":["commit","test"],
            "throughCommit":{{"oid":"{}","digest":"{}"}},"serverKeyOid":"{}","by":null,"nonce":"$x",
            "repoId":"$x",{TIME}}}"#,
            oid_of(prev),
            oid_of(through),
            digest_of(through),
            oid_of(key)
        );
        self.put(record(&text, &[prev, key, through], SERVER))
    }
}

#[test]
fn a_new_key_signs_from_the_commit_that_switches_to_it() {
    let (store, key, first, chain) = begun();
    let announce = store.announce(&key, &key);
    let switch = |through: &Value, new: &str| store.switch(&announce, &key, through, new);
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
fn a_key_that_was_not_announced_is_not_switched_to() {
    let (store, key, first, mut chain) = begun();
    // Not even the one that the server has.
    let switch = store.switch(&key, &key, &first, "KEY2");
    let one = store.commit(&first, &switch, &[&switch], &[]);
    assert_wrong_as(store.next(&mut chain, &one), "is not what was announced");
}

#[test]
fn only_what_was_announced_is_withdrawn() {
    let (store, key, first, mut chain) = begun();
    let withdraw = |prev: &Value, key: &Value, by: u8| {
        let text = format!(
            r#"{{"type":"server_key","step":"withdraw","prev":"{}","serverKeyOid":"{}","by":null,
            "nonce":"$x","repoId":"$x",{TIME}}}"#,
            oid_of(prev),
            oid_of(key)
        );
        store.put(record(&text, &[prev, key], by))
    };
    let why = "withdraws nothing";
    let wrong = store.commit(&first, &key, &[&withdraw(&key, &key, SERVER)], &[]);
    assert_wrong_as(store.next(&mut chain, &wrong), why);

    let announce = store.announce(&key, &key);
    let one = store.commit(&first, &key, &[&announce], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
    let withdrawn = withdraw(&announce, &key, SERVER);
    let two = store.commit(&one, &key, &[&withdrawn], &[]);
    let mut other = chain.clone();
    assert_eq!(store.next(&mut other, &two), Ok(()));
    let again = withdraw(&withdrawn, &key, SERVER);
    let wrong = store.commit(&two, &key, &[&again], &[]);
    assert_wrong_as(store.next(&mut other, &wrong), why);

    let switch = store.switch(&announce, &key, &one, "KEY5");
    let two = store.commit(&one, &switch, &[&switch], &[]);
    assert_eq!(store.next(&mut chain, &two), Ok(()));
    let late = withdraw(&switch, &switch, NEW);
    let wrong = store.commit(&two, &switch, &[&late], &[]);
    assert_wrong_as(store.next(&mut chain, &wrong), why);
}

/// A chain that switches to a new key, up to the commit before that: the commits, the old key and
/// the new one.
fn switching() -> (Store, Chain, [Value; 2], [Value; 2]) {
    let (store, key, first, mut chain) = begun();
    let announce = store.announce(&key, &key);
    let one = store.commit(&first, &key, &[&announce], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
    let switch = store.switch(&announce, &key, &one, "KEY5");
    (store, chain, [first, one], [key, switch])
}

#[test]
fn an_owner_accepts_the_key_that_the_server_had_at_that_commit() {
    let (store, chain, [first, one], [old, new]) = switching();
    let why = "accepted with another key";
    // In the commit that switches, before and after that.
    let two = |auth: &[&Value]| store.commit(&one, &new, auth, &[]);
    let by_old = store.accept(&first, &old, &old);
    let before = two(&[&by_old, &new]);
    assert_eq!(store.next(&mut chain.clone(), &before), Ok(()));
    let after = two(&[&new, &by_old]);
    let found = store.next(&mut chain.clone(), &after);
    assert_wrong_as(found, "not signed by the key of the server");

    let mut chain = chain;
    let two = two(&[&new]);
    assert_eq!(store.next(&mut chain, &two), Ok(()));
    for (at, accepted, is_right) in [
        (&first, &old, true),
        (&one, &old, true),
        (&first, &new, false),
        (&one, &new, false),
        (&two, &new, true),
        (&two, &old, false),
    ] {
        let keys = store.accept(at, accepted, &new);
        let three = store.commit(&two, &new, &[&keys], &[]);
        let found = store.next(&mut chain.clone(), &three);
        match is_right {
            true => assert_eq!(found, Ok(())),
            false => assert_wrong_as(found, why),
        }
    }
}

#[test]
fn the_key_that_the_server_has_then_signs_what_is_in_auth() {
    let (store, chain, [_, one], [old, new]) = switching();
    let list = store.list(&[OTHER, ROOT]);
    let params = r#"{"publicKey":"KEY4","can":["read"],"endOthers":true}"#;
    let request = store.request("add_computer", r#"{"repoId":"$x"}"#, Some(&list), params);
    let approvals = store.approve(&request, &[OTHER]);
    let of_server = |kind: &str, key: &Value, by: u8| {
        let its = match kind {
            "grant" => r#""key":"KEY4","can":["read"],"parent":null"#,
            _ => r#""target":{"keys":["KEY1"]},"mode":"owner""#,
        };
        let text = format!(
            r#"{{"type":"{kind}",{its},"approvals":{},"by":null,"serverKeyOid":"{}","nonce":"$x",
            "repoId":"$x",{TIME}}}"#,
            sorted_oids(&approvals),
            oid_of(key)
        );
        let named: Vec<&Value> = approvals.iter().chain([key]).collect();
        store.put(record(&text, &named, by))
    };
    let why = "another key than that of the server signed";
    for kind in ["grant", "revoke"] {
        let by_old = of_server(kind, &old, SERVER);
        let by_new = of_server(kind, &new, NEW);
        for (auth, is_right) in [
            ([&by_old, &new], true),
            ([&new, &by_old], false),
            ([&by_new, &new], false),
            ([&new, &by_new], true),
        ] {
            let two = store.commit(&one, &new, &auth, &[]);
            let found = store.next(&mut chain.clone(), &two);
            match is_right {
                // The owner approved it, and this version does not follow that.
                true => assert_eq!(found, Err(Stop::Newer(vec!["approvals".into()])), "{kind}"),
                false => assert_wrong_as(found, why),
            }
        }
    }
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
        let known = Known {
            rules: vec![Rule::LegacyHead],
            ..known.clone()
        };
        store
            .begin(&first_commit(key, roots), &known)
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

/// Begin with a first commit whose key `root` signed, and that names `roots` and has a grant for A by
/// each of `by`. What one of them signed is the same record in each such commit.
fn begin_with_grants(root: Option<u8>, roots: &[u8], by: &[u8]) -> Result<(), Stop> {
    let store = Store::default();
    let key = first_key(root);
    store.add(&key);
    let mut commit = first_commit(&key, roots);
    for by in by {
        let text = format!(
            r#"{{"type":"grant","key":"KEY{A}","can":{MOST},"parent":null,"by":"KEY{by}","serverKeyOid":null,
            "nonce":"$x","repoId":"$x",{TIME}}}"#
        );
        let grant = store.put(record(&text, &[], *by));
        let text = format!(r#"{{"oid":"{}","kind":"grant"}}"#, oid_of(&grant));
        let Value::Arr(auth) = at(&mut commit, "auth") else {
            panic!("no auth");
        };
        auth.push(Value::from_json(&text).unwrap());
        map(at(&mut commit, "refs")).insert(oid_of(&grant), digest_of(&grant).into());
    }
    let text = inner_text(&commit, Inner::Founder).unwrap();
    *at(&mut commit, "root.founderSig") = sign(COMPUTER, &text);
    let known = Known {
        rules: vec![Rule::LegacyHead],
        ..NEW_HERE
    };
    store.begin(&signed(commit, SERVER), &known).map(drop)
}

#[test]
fn the_older_root_that_signed_the_first_key_lets_others_in() {
    for roots in [&[ROOT][..], &[ROOT, OTHER]] {
        assert_eq!(begin_with_grants(Some(ROOT), roots, &[ROOT]), Ok(()));
    }
    // A root that is not there is none.
    let why = "may not let others in";
    assert_wrong_as(begin_with_grants(Some(ROOT), &[ROOT], &[OTHER]), why);
    assert_wrong_as(begin_with_grants(None, &[], &[ROOT]), why);
    let why = "not one of legacyRoots signed the first key";
    assert_wrong_as(begin_with_grants(None, &[ROOT], &[ROOT]), why);
}

#[test]
fn another_older_root_lets_nobody_in() {
    let why = "did not sign the first key";
    let roots = [ROOT, OTHER];
    assert_wrong_as(begin_with_grants(Some(ROOT), &roots, &[OTHER]), why);
    // Also not with one that is right, nor if it is the key of the founder.
    assert_wrong_as(begin_with_grants(Some(ROOT), &roots, &[ROOT, OTHER]), why);
    let roots = [ROOT, COMPUTER];
    assert_wrong_as(begin_with_grants(Some(ROOT), &roots, &[COMPUTER]), why);
    assert_eq!(begin_with_grants(Some(ROOT), &[ROOT], &[COMPUTER]), Ok(()));
}

#[test]
fn a_grant_by_a_root_is_only_for_the_repository_whose_first_key_it_signed() {
    assert_eq!(begin_with_grants(Some(ROOT), &[ROOT], &[ROOT]), Ok(()));
    let found = begin_with_grants(Some(OTHER), &[ROOT, OTHER], &[ROOT]);
    assert_wrong_as(found, "did not sign the first key");
}

#[test]
fn who_does_not_follow_the_rule_for_an_older_head_stops_at_the_first_commit() {
    let store = Store::default();
    let key = first_key(Some(ROOT));
    store.add(&key);
    let mut first = first_commit(&key, &[ROOT]);
    let checkpoint = format!("checkpoint_{}", id("x"));
    *at(&mut first, "origin.legacyHead") = checkpoint.into();
    *at(&mut first, "origin.legacyTreeHash") = sha256_hex("x").into();
    let text = inner_text(&first, Inner::Founder).unwrap();
    *at(&mut first, "root.founderSig") = sign(COMPUTER, &text);
    let first = signed(first, SERVER);

    // One that used the repository before, and a new copy.
    let used = Known {
        roots: vec![public(ROOT)],
        older: Older::Some,
        ..NEW_HERE
    };
    for known in [used, NEW_HERE] {
        let found = store.begin(&first, &known).map(drop);
        let rule = Rule::LegacyHead.name().to_owned();
        assert_eq!(found, Err(Stop::Newer(vec![rule])));
        let follows = Known {
            rules: vec![Rule::LegacyHead],
            ..known
        };
        assert_eq!(store.begin(&first, &follows).map(drop), Ok(()));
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
            "not of this commit",
        ),
    ] {
        let wrong = store.commit(&first, &key, &[], &also);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
    }
}

#[test]
fn a_change_is_in_the_chain_once() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    let change = store.of(&one, "changes.0");
    let verified = store.of(&one, "verifications.0");
    let again = edited(&verified, &[("salt", id("again").into())], COMPUTER);
    let twice = store.with_changes(&one, &[&change, &change], &[&verified, &again]);
    assert_wrong_as(store.next(&mut chain, &twice), "was in changes before");
    // It was only in commits that are refused.
    let failed = store.run(&one, &[("purpose", "proposal".to_owned().into())], SERVER);
    let failed = store.with(&one, "testRun", &[&failed]);
    assert_wrong_as(store.next(&mut chain, &failed), "testRun");
    assert_eq!(chain.head(), oid_of(&first), "the chain is as it was");
    assert_eq!(store.next(&mut chain, &one), Ok(()));

    // Whatever the commits between did, such as to undo it.
    let two = store.commit(&one, &key, &[], &[]);
    let next = store.with_changes(&two, &[&change], &[&verified]);
    assert_wrong_as(store.next(&mut chain, &next), "was in changes before");
    assert_eq!(store.next(&mut chain, &two), Ok(()));
    let three = store.commit(&two, &key, &[], &[]);
    let next = store.with_changes(&three, &[&change], &[&verified]);
    assert_wrong_as(store.next(&mut chain, &next), "was in changes before");
    assert_eq!(chain.head(), oid_of(&two), "the chain is as it was");
    // One that does the same is another.
    let same = edited(&change, &[("nonce", id("same").into())], COMPUTER);
    let mut refs = at(&mut verified.clone(), "refs").clone();
    map(&mut refs).insert(oid_of(&same), digest_of(&same).into());
    let its = [("changeOid", oid_of(&same).into()), ("refs", refs)];
    let its = edited(&verified, &its, COMPUTER);
    let next = store.with_changes(&three, &[&same], &[&its]);
    assert_eq!(store.next(&mut chain, &next), Ok(()));
}

#[test]
fn only_an_ok_about_this_very_change_verifies_it() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    let right = store.of(&one, "verifications.0");
    let change = oid_of(&store.of(&one, "changes.0"));
    let in_refs = format!("refs.{change}");
    let reject = edited(&right, &[("verdict", "reject".to_owned().into())], COMPUTER);
    let other = edited(&right, &[(&in_refs, other_hash(&change).into())], COMPUTER);
    for (verification, why) in [(&reject, "nobody verified"), (&other, "not of this commit")] {
        let wrong = store.with(&one, "verifications", &[verification]);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
    }
    let mut both = [&reject, &right];
    both.sort_by_key(|value| oid_of(value));
    let both = store.with(&one, "verifications", &both);
    assert_eq!(store.next(&mut chain, &both), Ok(()));
}

#[test]
fn a_change_is_of_this_view_and_begins_with_this_very_commit() {
    let (store, key, first, mut chain) = begun();
    let hash = format!("\"{}\"", other_hash(&oid_of(&first)));
    let in_refs = format!("change.refs.{}", oid_of(&first));
    for (also, why) in [
        (("change.view", "\"other\""), "another view"),
        ((&*in_refs, &*hash), "began with"),
    ] {
        let wrong = store.commit(&first, &key, &[], &[also]);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
    }
}

#[test]
fn a_test_is_of_all_that_the_commit_has() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    let mut its = one.clone();
    for oid in ["prev", "changes.0", "treeOid"].map(|path| at(&mut its, path).clone()) {
        let oid = oid.as_str().unwrap();
        let path = match oid.starts_with("tree_") {
            true => "treeDigest".to_owned(),
            false => format!("refs.{oid}"),
        };
        let run = store.run(&one, &[(&path, other_hash(oid).into())], SERVER);
        let wrong = store.with(&one, "testRun", &[&run]);
        assert_wrong_as(store.next(&mut chain, &wrong), "testRun");
    }
    assert_eq!(store.next(&mut chain, &one), Ok(()));
}

/// Another first key, which this repository does not follow.
fn unknown_key() -> Value {
    let fields = [("publicKey", public(OTHER).into())];
    edited(&first_key(None), &fields, OTHER)
}

#[test]
fn the_key_of_the_server_signs_the_tests() {
    let (store, key, first, mut chain) = begun();
    let one = store.commit(&first, &key, &[], &[]);
    let unknown = unknown_key();
    store.add(&unknown);
    let in_refs = format!("refs.{}", oid_of(&unknown));
    let by_unknown = [
        ("serverKeyOid", oid_of(&unknown).into()),
        (&*in_refs, digest_of(&unknown).into()),
    ];
    let run = store.run(&one, &by_unknown, OTHER);
    let wrong = store.with(&one, "testRun", &[&run]);
    assert_wrong_as(store.next(&mut chain, &wrong), "another key");

    let change = store.of(&one, "changes.0");
    let text = format!(
        r#"{{"type":"test_change","changeOid":"{}","items":[],"matchedBy":[],"serverKeyOid":"{}",
        "by":null,"repoId":"$x",{TIME}}}"#,
        oid_of(&change),
        oid_of(&key)
    );
    let right = record(&text, &[&change, &key], SERVER);
    let elsewhere = store.commit(
        &first,
        &key,
        &[],
        &[("change.nonce", &format!("\"{}\"", id("y")))],
    );
    let elsewhere = store.of(&elsewhere, "changes.0");
    let of_other = [
        ("changeOid", oid_of(&elsewhere).into()),
        (
            &*format!("refs.{}", oid_of(&elsewhere)),
            digest_of(&elsewhere).into(),
        ),
    ];
    let its = format!("refs.{}", oid_of(&change));
    for (wrong, why) in [
        (edited(&right, &by_unknown, OTHER), "another key"),
        (edited(&right, &of_other, SERVER), "not of this commit"),
        (
            edited(
                &right,
                &[(&its, other_hash(&oid_of(&change)).into())],
                SERVER,
            ),
            "not of this commit",
        ),
        (
            edited(
                &right,
                &[
                    ("serverKeyOid", Value::Null),
                    ("by", public(COMPUTER).into()),
                ],
                COMPUTER,
            ),
            "another key",
        ),
    ] {
        let wrong = store.with(&one, "testChanges", &[&wrong]);
        // That the commit names the other change does not make it one of its own.
        let in_refs = format!("refs.{}", oid_of(&elsewhere));
        let wrong = edited(&wrong, &[(&in_refs, digest_of(&elsewhere).into())], SERVER);
        assert_wrong_as(store.next(&mut chain, &wrong), why);
    }
    let one = store.with(&one, "testChanges", &[&right]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
}

#[test]
fn a_key_signs_only_what_it_is_for() {
    let with_uses = |uses: &str| {
        let store = Store::default();
        let uses = Value::Arr(vec![uses.to_owned().into()]);
        let key = edited(&first_key(None), &[("uses", uses)], SERVER);
        store.add(&key);
        let first = first_commit(&key, &[]);
        (store.begin(&first, &NEW_HERE), store, key, first)
    };
    let (found, ..) = with_uses("test");
    assert_wrong_as(found.map(drop), "not for a commit");
    let (found, store, key, first) = with_uses("commit");
    let one = store.commit(&first, &key, &[], &[]);
    assert_wrong_as(store.next(&mut found.unwrap(), &one), "not for a test");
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
        self.list_of(ACCOUNT, of)
    }

    /// As [`Self::list`], for the account in `scope`.
    fn list_of(&self, scope: &str, of: &[u8]) -> Value {
        let keys = owner_keys_of(of);
        let params = format!(r#"{{"keys":{keys},"place":"separate"}}"#);
        let request = self.request("register", scope, None, &params);
        let approvals = self.approve(&request, of);
        let text = format!(
            r#"{{"type":"owner_list","scope":{scope},"seq":0,"prev":null,"keys":{keys},"place":"separate",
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
        let by = match key.str_field("publicKey") == Some(&public(NEW)) {
            true => NEW,
            false => SERVER,
        };
        self.put(record(&text, &all, by))
    }

    /// The first keys of the owner, who accepted the repository at the commit `at` with the key
    /// `accepted`. The server signed them with `key`.
    fn accept(&self, at: &Value, accepted: &Value, key: &Value) -> Value {
        self.accept_with(at, accepted, key, "\"KEY1\"")
    }

    /// As [`Self::accept`], with the `computers` in it.
    fn accept_with(&self, at: &Value, accepted: &Value, key: &Value, computers: &str) -> Value {
        let list = self.list(&[OTHER, ROOT]);
        let params = format!(
            r#"{{"commit":{{"oid":"{}","digest":"{}"}},"serverKeyOid":"{}","computers":[{computers}]}}"#,
            oid_of(at),
            digest_of(at),
            oid_of(accepted)
        );
        let mut request = self.request("accept", r#"{"repoId":"$x"}"#, Some(&list), &params);
        map(self::at(&mut request, "refs")).insert(oid_of(at), digest_of(at).into());
        let approvals = self.approve(&self.put(request), &[OTHER]);
        self.owner_keys((None, key), (&list, &[OTHER, ROOT]), &approvals, "", &[])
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
    let accept_at = |server_key: &str, (oid, digest): (String, String)| {
        let params = format!(
            r#"{{"commit":{{"oid":"{oid}","digest":"{digest}"}},"serverKeyOid":"{server_key}","computers":["KEY1"]}}"#
        );
        let mut request = store.request("accept", r#"{"repoId":"$x"}"#, Some(&list), &params);
        map(at(&mut request, "refs")).insert(oid, digest.into());
        let request = store.put(request);
        let approvals = store.approve(&request, &[OTHER]);
        store.owner_keys((None, &key), (&list, &of), &approvals, "", &[])
    };
    let this = || (oid_of(&first), digest_of(&first));
    let accept = |server_key: &str| accept_at(server_key, this());
    // Those that were accepted at a commit that is not one of these.
    for oid in [format!("commit_{}", id("other")), oid_of(&first)] {
        let hash = other_hash(&oid);
        let elsewhere = accept_at(&key_oid, (oid, hash));
        let wrong = store.commit(&first, &key, &[&elsewhere], &[]);
        assert_wrong_as(store.next(&mut chain, &wrong), "accepted at a commit");
    }
    // Those that were accepted with another key of a server.
    let elsewhere = accept(&format!("server_key_{}", id("other")));
    let wrong = store.commit(&first, &key, &[&elsewhere], &[]);
    assert_wrong_as(store.next(&mut chain, &wrong), "accepted with another key");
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
    let at_one = chain.clone();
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
    // It goes back at once, also if it did not follow the move yet, or never will.
    let returned = back(home, &[], &release(&its, &key));
    let three = store.commit(&two, &key, &[&returned], &[]);
    assert_eq!(chain.owner_list(), Some(&*oid_of(&there)));
    let mut back_here = chain.clone();
    let found = store.next_seen(&mut back_here, &three, now(&|_| None, &[]));
    assert_eq!(found, Ok(()));
    assert_eq!(back_here.owner_list(), Some(&*oid_of(&list)));
    let is_cancelled = [oid_of(&left)];
    for seen in [now(&|_| None, &[]), now(&|_| Some(DAY), &is_cancelled)] {
        let mut chain = at_one.clone();
        assert_eq!(store.next_seen(&mut chain, &two, seen), Ok(()));
        assert_eq!(chain.owner_list(), Some(&*oid_of(&list)));
        assert_eq!(chain.waits_for(seen), [oid_of(&left)]);
        assert_eq!(store.next_seen(&mut chain, &three, seen), Ok(()));
        assert_eq!(chain.owner_list(), Some(&*oid_of(&list)));
        assert_eq!(chain.waits_for(seen), [""; 0]);
    }
    // To a newer list than the one that was left: that one at once, and the newer one after a day.
    let (newer, _) = store.list_after(&list, &of, &[OTHER, A]);
    let returned = back((&newer, &[OTHER, A]), &[], &release(&its, &key));
    let three = store.commit(&two, &key, &[&returned], &[]);
    let mut back_here = chain.clone();
    let seen = now(&|_| None, &[]);
    assert_eq!(store.next_seen(&mut back_here, &three, seen), Ok(()));
    assert_eq!(back_here.owner_list(), Some(&*oid_of(&list)));
    assert_eq!(back_here.waits_for(seen), [oid_of(&newer)]);
    back_here.follow_lists(LONG_AGO);
    assert_eq!(back_here.owner_list(), Some(&*oid_of(&newer)));
    // It is not here.
    let keys = back(home, &[], &right);
    store.0.borrow_mut().remove(&oid_of(&right));
    let three = store.commit(&two, &key, &[&keys], &[]);
    assert_eq!(
        store.next(&mut chain, &three),
        Err(Stop::Missing(vec![oid_of(&right)]))
    );
}

const A: u8 = 6;
const B: u8 = 7;
const C: u8 = 8;
const D: u8 = 9;

/// A chain to which computers are let in. Each step is a commit of its own.
struct Computers {
    store: Store,
    key: Value,
    last: Value,
    chain: Chain,
    made: u32,
}

impl Computers {
    fn new() -> Self {
        let (store, key, last, chain) = begun();
        Self {
            store,
            key,
            last,
            chain,
            made: 0,
        }
    }

    /// A grant by the computer `by` for the key `of`, with `can` and more fields in `also`.
    fn grant(&mut self, by: u8, of: u8, can: &str, parent: Option<&Value>, also: &str) -> Value {
        let parent_oid = parent.map_or("null".to_owned(), |its| format!("\"{}\"", oid_of(its)));
        let text = format!(
            r#"{{"type":"grant","key":"KEY{of}","can":{can},"parent":{parent_oid},{also}"by":"KEY{by}","serverKeyOid":null"#
        );
        self.make(&text, &parent.into_iter().collect::<Vec<_>>(), by)
    }

    /// As [`Self::grant`], in the place of `before`.
    fn change(&mut self, by: u8, before: &Value, can: &str, also: &str) -> Value {
        let key = before.str_field("key").unwrap();
        let of = (1..=9).find(|byte| public(*byte) == key).unwrap();
        let parent = before.str_field("parent");
        let parent_oid = parent.map_or("null".to_owned(), |oid| format!("\"{oid}\""));
        let text = format!(
            r#"{{"type":"grant","key":"KEY{of}","can":{can},"parent":{parent_oid},"replaces":"{}",{also}"by":"KEY{by}","serverKeyOid":null"#,
            oid_of(before)
        );
        let parent = parent.map(|oid| self.store.0.borrow()[oid].clone());
        let named: Vec<&Value> = parent.iter().chain([before]).collect();
        self.make(&text, &named, by)
    }

    fn revoke(&mut self, by: u8, mode: &str, target: &str, also: &str) -> Value {
        let text = format!(
            r#"{{"type":"revoke","target":{target},"mode":"{mode}",{also}"by":"KEY{by}","serverKeyOid":null"#
        );
        self.make(&text, &[], by)
    }

    fn end(&mut self, by: u8, mode: &str, of: u8) -> Value {
        self.revoke(by, mode, &format!(r#"{{"keys":["KEY{of}"]}}"#), "")
    }

    fn make(&mut self, text: &str, named: &[&Value], by: u8) -> Value {
        self.made += 1;
        let nonce = id(&self.made.to_string());
        let text = format!(r#"{text},"nonce":"{nonce}","repoId":"$x",{TIME}}}"#);
        self.store.put(record(&text, named, by))
    }

    /// Go on with a commit that has `auth`, and what `also` makes of it.
    fn try_with(&mut self, auth: &[&Value], also: &[(&str, &str)]) -> Result<(), Stop> {
        let commit = self.store.commit(&self.last, &self.key, auth, also);
        self.store.next(&mut self.chain, &commit)?;
        self.last = commit;
        Ok(())
    }

    #[track_caller]
    fn ok(&mut self, auth: &[&Value]) {
        assert_eq!(self.try_with(auth, &[]), Ok(()));
    }

    #[track_caller]
    fn wrong(&mut self, auth: &[&Value], why: &str) {
        let found = self.try_with(auth, &[]);
        assert_wrong_as(found, why);
        assert_eq!(self.chain.head(), oid_of(&self.last), "it is as it was");
    }

    /// Let in A under the founder, B under A and C under B. All may do the same.
    fn row(&mut self) -> [Value; 3] {
        let a = self.grant(COMPUTER, A, MOST, None, "");
        let b = self.grant(A, B, MOST, Some(&a), "");
        let c = self.grant(B, C, MOST, Some(&b), "");
        self.ok(&[&a, &b, &c]);
        [a, b, c]
    }

    /// Whether the computer `of` may write in the next commit.
    fn writes(&self, of: u8) -> bool {
        let by = quoted(&public(of));
        let also = [("change.by", &*by), ("verification.by", &*by)];
        let commit = self.store.commit(&self.last, &self.key, &[], &also);
        self.store.next(&mut self.chain.clone(), &commit).is_ok()
    }

    fn writers(&self) -> Vec<u8> {
        [COMPUTER, A, B, C, D]
            .into_iter()
            .filter(|of| self.writes(*of))
            .collect()
    }
}

const MOST: &str = r#"["invite","read","write"]"#;

#[test]
fn only_who_may_write_then_signs_changes_and_verifications() {
    let mut on = Computers::new();
    let reads = on.grant(COMPUTER, A, r#"["read"]"#, None, "");
    let by = quoted(&public(A));
    for path in ["change.by", "verification.by"] {
        // One that is not in, one that may only read, and one that may write from this commit on.
        let found = on.try_with(&[], &[(path, &by)]);
        assert_wrong_as(found, "may not write");
        let found = on.try_with(&[&reads], &[(path, &by)]);
        assert_wrong_as(found, "may not write");
        let mut on = Computers::new();
        let writes = on.grant(COMPUTER, A, MOST, None, "");
        assert_eq!(on.try_with(&[&writes], &[(path, &by)]), Ok(()));
        // And not any more in the commit that ends it.
        let end = on.end(COMPUTER, "below", A);
        assert_wrong_as(on.try_with(&[&end], &[(path, &by)]), "may not write");
    }
}

#[test]
fn nobody_gives_more_than_they_have() {
    let mut on = Computers::new();
    let a = on.grant(COMPUTER, A, r#"["invite","read"]"#, None, "");
    let b = on.grant(COMPUTER, B, r#"["read","write"]"#, None, "");
    let more = on.grant(A, C, r#"["read","write"]"#, Some(&a), "");
    on.wrong(&[&more], "may not let others in");
    on.ok(&[&a, &b]);
    on.wrong(&[&more], "gives more");
    let no_invite = on.grant(B, C, r#"["read"]"#, Some(&b), "");
    on.wrong(&[&no_invite], "may not let others in");
    for (parent, by) in [(None, A), (Some(&b), A), (Some(&a), COMPUTER)] {
        let elsewhere = on.grant(by, C, r#"["read"]"#, parent, "");
        on.wrong(&[&elsewhere], "the parent of");
    }
    let right = on.grant(A, C, r#"["read"]"#, Some(&a), "");
    on.ok(&[&right]);
}

#[test]
fn a_computer_that_is_in_is_not_let_in_again() {
    let mut on = Computers::new();
    let [a, b, _] = on.row();
    for (by, of, parent) in [(B, A, Some(&b)), (A, A, Some(&a)), (A, COMPUTER, Some(&a))] {
        let again = on.grant(by, of, MOST, parent, "");
        on.wrong(&[&again], "is in already");
    }
    // Ended and let in anew in one commit, in this order only.
    let end = on.end(COMPUTER, "single", A);
    on.wrong(&[&end], "is under who made it");
    let end = on.end(COMPUTER, "below", A);
    let anew = on.grant(COMPUTER, A, r#"["read"]"#, None, "");
    on.wrong(&[&anew, &end], "is in already");
    on.ok(&[&end, &anew]);
    assert_eq!(on.writers(), [COMPUTER]);
    // The grants from before do not count any more.
    let old = on.grant(A, D, r#"["read"]"#, Some(&a), "");
    on.wrong(&[&old], "may not let others in");
}

#[test]
fn a_computer_changes_itself_only_to_do_less() {
    let mut on = Computers::new();
    let until = |day: u8| format!(r#""expiresAt":"2026-12-{day}T00:00:00.000Z","#);
    let a = on.grant(COMPUTER, A, r#"["read","write"]"#, None, &until(30));
    on.ok(&[&a]);
    for (can, also, why) in [
        (MOST, until(30), "gives more"),
        (r#"["read"]"#, until(31), "more time"),
        (r#"["read"]"#, String::new(), "more time"),
    ] {
        let wrong = on.change(A, &a, can, &also);
        on.wrong(&[&wrong], why);
    }
    let less = on.change(A, &a, r#"["read"]"#, &until(30));
    on.ok(&[&less]);
    assert_eq!(on.writers(), [COMPUTER]);
    let not_last = on.change(COMPUTER, &a, MOST, "");
    on.wrong(&[&not_last], "does not replace the last grant");
    // Who is above it can let it do more.
    let more = on.change(COMPUTER, &less, MOST, "");
    on.ok(&[&more]);
    assert_eq!(on.writers(), [COMPUTER, A]);
}

#[test]
fn nobody_gives_more_time_than_they_have() {
    let mut on = Computers::new();
    let until = |day: u8| format!(r#""expiresAt":"2026-12-{day}T00:00:00.000Z","#);
    let a = on.grant(COMPUTER, A, MOST, None, &until(30));
    on.ok(&[&a]);
    for also in [String::new(), until(31)] {
        let wrong = on.grant(A, B, MOST, Some(&a), &also);
        on.wrong(&[&wrong], "more time");
    }
    let b = on.grant(A, B, MOST, Some(&a), &until(30));
    on.ok(&[&b]);
    // Also not to one that is under it.
    for also in [String::new(), until(31)] {
        let wrong = on.change(A, &b, MOST, &also);
        on.wrong(&[&wrong], "more time");
    }
    let shorter = on.change(A, &b, MOST, &until(29));
    on.ok(&[&shorter]);

    // Whoever has no end gives one or none, and what is let in stays when that changes.
    let c = on.grant(COMPUTER, C, MOST, None, "");
    let d = on.grant(C, D, MOST, Some(&c), "");
    let ends = on.change(COMPUTER, &c, MOST, &until(30));
    on.ok(&[&c, &d, &ends]);
    let late = ("commit.createdAt", r#""2026-12-31T00:00:00.000Z""#);
    for (of, may) in [(C, false), (D, true)] {
        let by = quoted(&public(of));
        let also = [("change.by", &*by), ("verification.by", &*by), late];
        let commit = on.store.commit(&on.last, &on.key, &[], &also);
        let found = on.store.next(&mut on.chain.clone(), &commit);
        assert_eq!(found.is_ok(), may, "{found:?}");
    }
}

#[test]
fn an_older_grant_as_the_parent_gives_what_its_computer_has_now() {
    let mut on = Computers::new();
    let a = on.grant(COMPUTER, A, MOST, None, "");
    let less = on.change(COMPUTER, &a, r#"["invite","read"]"#, "");
    on.ok(&[&a, &less]);
    let more = on.grant(A, B, MOST, Some(&a), "");
    on.wrong(&[&more], "gives more");
    let right = on.grant(A, B, r#"["read"]"#, Some(&a), "");
    on.ok(&[&right]);
}

#[test]
fn who_is_under_one_that_is_kept_is_kept_only_by_name() {
    for (keep, stay) in [
        (vec![C], vec![COMPUTER, A, C]),
        (vec![C, D], vec![COMPUTER, A, C, D]),
    ] {
        let mut on = Computers::new();
        let [_, _, c] = on.row();
        let d = on.grant(C, D, MOST, Some(&c), "");
        on.ok(&[&d]);
        let mut keep: Vec<_> = keep.into_iter().map(|of| quoted(&public(of))).collect();
        keep.sort();
        let keep = format!(r#""keep":[{}],"#, keep.join(","));
        let end = on.revoke(A, "below", r#"{"keys":["KEY7"]}"#, &keep);
        on.ok(&[&end]);
        assert_eq!(on.writers(), stay);
        if stay.contains(&D) {
            // Both are right under who ended the other.
            let wrong = on.end(C, "below", D);
            on.wrong(&[&wrong], "not under who made it");
            let right = on.end(A, "below", D);
            on.ok(&[&right]);
        }
    }
}

/// `commit` with a change that has these operations instead.
fn with_ops(store: &Store, commit: &Value, operations: &[&Value], also: &[(&str, Value)]) -> Value {
    let (change, verified) = change_with_ops(store, commit, operations, also);
    store.with_changes(commit, &[&change], &[&verified])
}

/// The change of `commit` with these operations instead, and with `also`, and what verifies that.
fn change_with_ops(
    store: &Store,
    commit: &Value,
    operations: &[&Value],
    also: &[(&str, Value)],
) -> (Value, Value) {
    let (ops, digest) = ops_of(operations);
    let ops = Value::from_json(&ops).unwrap();
    let fields = [("ops", ops), ("opsDigest", digest.into())];
    let change = store.of(commit, "changes.0");
    let change = edited(&change, &[&fields, also].concat(), COMPUTER);
    let verified = store.of(commit, "verifications.0");
    let mut refs = at(&mut verified.clone(), "refs").clone();
    map(&mut refs).insert(oid_of(&change), digest_of(&change).into());
    let its = [("changeOid", oid_of(&change).into()), ("refs", refs)];
    let verified = edited(&verified, &its, COMPUTER);
    (change, verified)
}

#[track_caller]
fn assert_copy(found: Result<(), Stop>, of: &Value, part: &str) {
    assert!(
        matches!(&found, Err(Stop::Copy { oid, why }) if *oid == oid_of(of) && why.contains(part)),
        "{found:?}"
    );
}

#[test]
fn only_who_may_write_then_signs_operations() {
    let mut on = Computers::new();
    let a = on.grant(COMPUTER, A, MOST, None, "");
    let b = on.grant(COMPUTER, B, r#"["read"]"#, None, "");
    let empty = on.store.commit(&on.last, &on.key, &[&a, &b], &[]);
    let [one, two] = ["one", "two"].map(|purpose| on.store.put(operation(COMPUTER, purpose)));
    let commit = with_ops(&on.store, &empty, &[&one, &two], &[]);
    // One that is not in, and one that may only read. Another copy can be by one that may write.
    for by in [C, B] {
        on.store.add(&signed_as_older(two.clone(), by));
        let found = on.store.next(&mut on.chain, &commit);
        assert_copy(found, &two, "may not write");
    }
    // From this commit on.
    on.store.add(&signed_as_older(two.clone(), A));
    assert_eq!(on.store.next(&mut on.chain.clone(), &commit), Ok(()));
    on.store.add(&two);
    assert_eq!(on.store.next(&mut on.chain, &commit), Ok(()));
    on.last = commit;

    // And not any more in the one that ends it.
    let end = on.end(COMPUTER, "below", A);
    let its = on.store.put(operation(A, "three"));
    for (auth, may) in [(vec![&end], false), (vec![], true)] {
        let commit = on.store.commit(&on.last, &on.key, &auth, &[]);
        let commit = with_ops(&on.store, &commit, &[&its], &[]);
        let found = on.store.next(&mut on.chain.clone(), &commit);
        match may {
            true => assert_eq!(found, Ok(())),
            false => assert_copy(found, &its, "may not write"),
        }
    }
}

#[test]
fn a_copy_of_an_operation_is_signed_with_the_key_that_it_has() {
    let (store, key, first, mut chain) = begun();
    let its = store.put(operation(COMPUTER, "one"));
    let commit = store.commit(&first, &key, &[], &[]);
    let commit = with_ops(&store, &commit, &[&its], &[]);
    let edit = |path: &str, to: Value| {
        let mut copy = its.clone();
        *at(&mut copy, path) = to;
        copy
    };
    let oid = oid_of(&its);
    let mut unsigned = its.clone();
    map(&mut unsigned).remove("sig");
    for (copy, why) in [
        (unsigned, "sig is not an object"),
        (edit("sig.keyId", "ai:a".into()), "not a public key"),
        (
            edit("sig.keyId", private(COMPUTER).into()),
            "not a public key",
        ),
        (edit("sig.keyId", public(OTHER).into()), "not the signature"),
        (edit("sig.alg", "ES256".into()), "alg is not"),
        (edit("sig.sig", sign(COMPUTER, "x")), "not the signature"),
        (edit("oid", other_hash(&oid).into()), "another object"),
        (operation(COMPUTER, "two"), "another object"),
    ] {
        store.0.borrow_mut().insert(oid.clone(), copy);
        assert_copy(store.next(&mut chain, &commit), &its, why);
    }
    store.0.borrow_mut().remove(&oid);
    let missing = Err(Stop::Missing(vec![oid]));
    assert_eq!(store.next(&mut chain, &commit), missing);
    store.add(&its);
    assert_eq!(store.next(&mut chain, &commit), Ok(()));
}

#[test]
fn an_operation_of_more_changes_is_looked_at_for_all_of_them() {
    let (store, key, first, chain) = begun();
    let [one, two, three] =
        ["one", "two", "three"].map(|purpose| store.put(operation(COMPUTER, purpose)));
    let base = store.commit(&first, &key, &[], &[]);
    let nonce = |name: &str| ("nonce", Value::from(id(name)));
    let (left, of_left) = change_with_ops(&store, &base, &[&one, &two], &[nonce("left")]);
    // `next` for a commit with both changes, and how often it asked for `one`.
    let both = |operations: &[&Value], also: &[(&str, Value)]| {
        let also = [&[nonce("right")], also].concat();
        let (right, of_right) = change_with_ops(&store, &base, operations, &also);
        let commit = store.with_changes(&base, &[&left, &right], &[&of_left, &of_right]);
        let asked = std::cell::Cell::new(0);
        let find = |oid: &str| {
            asked.set(asked.get() + u32::from(oid == oid_of(&one)));
            store.find(oid)
        };
        (chain.clone().next(&commit, &find, LONG_AGO), asked.get())
    };
    assert_eq!(both(&[&three, &one], &[]), (Ok(()), 1));
    assert_eq!(both(&[&one], &[]), (Ok(()), 1));
    // Each change says itself which they are, and in which order.
    let (_, digest) = ops_of(&[&one, &two]);
    let (found, _) = both(&[&two, &one], &[("opsDigest", digest.into())]);
    assert_wrong_as(found, "opsDigest of");
    // And what is only in the second one is looked at as well.
    store.add(&signed_as_older(three.clone(), OTHER));
    let (found, _) = both(&[&one, &three], &[]);
    assert_copy(found, &three, "may not write");
    store.0.borrow_mut().remove(&oid_of(&three));
    let (found, _) = both(&[&one, &three], &[]);
    assert_eq!(found, Err(Stop::Missing(vec![oid_of(&three)])));
}

#[test]
fn a_change_has_the_operations_that_it_says() {
    let (store, key, first, mut chain) = begun();
    let [one, two] = ["one", "two"].map(|purpose| store.put(operation(COMPUTER, purpose)));
    let base = store.commit(&first, &key, &[], &[]);
    let (_, digest) = ops_of(&[&two, &one]);
    let wrong = with_ops(
        &store,
        &base,
        &[&one, &two],
        &[("opsDigest", digest.into())],
    );
    assert_wrong_as(store.next(&mut chain, &wrong), "opsDigest of");

    let edit = |path: &str, to: Value| {
        let mut other = one.clone();
        *at(&mut other, path) = to;
        store.put(signed_as_older(other, COMPUTER))
    };
    let private = edit("private", Value::Bool(true));
    let wrong = with_ops(&store, &base, &[&private], &[]);
    assert_wrong_as(store.next(&mut chain, &wrong), "private");
    // Only if it is signed right it says that a newer version is needed.
    let newer = edit("must", Value::Arr(vec!["x".into()]));
    let commit = with_ops(&store, &base, &[&newer], &[]);
    let found = store.next(&mut chain, &commit);
    assert_eq!(found, Err(Stop::Newer(vec!["x".into()])));
    store.add(&signed_as_older(newer.clone(), OTHER));
    assert_copy(store.next(&mut chain, &commit), &newer, "may not write");

    // Those of a proposal can be by who made that. This version does not look at proposals.
    let proposal = format!("proposal_{}", id("x"));
    let refs = store.of(&base, "changes.0").get("refs").unwrap().clone();
    let mut refs = refs;
    map(&mut refs).insert(proposal.clone(), sha256_hex("x").into());
    let of_other = store.put(operation(OTHER, "one"));
    let also = [("proposalOid", proposal.into()), ("refs", refs)];
    let commit = with_ops(&store, &base, &[&of_other], &also);
    let found = store.next(&mut chain, &commit);
    assert_eq!(found, Err(Stop::Newer(vec!["proposalOid".into()])));
    // Also if all of them may write.
    let commit = with_ops(&store, &base, &[&one], &also);
    let found = store.next(&mut chain, &commit);
    assert_eq!(found, Err(Stop::Newer(vec!["proposalOid".into()])));
    assert_eq!(chain.head(), oid_of(&first), "the chain is as it was");
}

#[test]
fn what_an_owner_ends_is_looked_at_before_a_newer_version_is_needed() {
    let mut on = Computers::new();
    on.row();
    let list = on.store.list(&[OTHER, ROOT]);
    let request = |more: &str| {
        let params = format!(r#"{{"publicKey":"KEY9","can":["read"]{more}}}"#);
        on.store
            .request("add_computer", r#"{"repoId":"$x"}"#, Some(&list), &params)
    };
    let (ends, only_adds) = (request(r#","endOthers":true"#), request(""));
    let approved = on.store.approve(&ends, &[OTHER]);
    let of_another = on.store.approve(&only_adds, &[OTHER]);
    let mut forged = approved[0].clone();
    *at(&mut forged, "signature") = sign(ROOT, "x");
    let forged = [on.store.put(forged)];
    let revoke = |approvals: &[Value]| {
        let text = format!(
            r#"{{"type":"revoke","target":{{"keys":["KEY6"]}},"mode":"owner","approvals":{},"by":null,
            "serverKeyOid":"{}","nonce":"$x","repoId":"$x",{TIME}}}"#,
            sorted_oids(approvals),
            oid_of(&on.key)
        );
        let named: Vec<&Value> = approvals.iter().chain([&on.key]).collect();
        on.store.put(record(&text, &named, SERVER))
    };
    let (right, of_another, forged) = (revoke(&approved), revoke(&of_another), revoke(&forged));
    on.wrong(&[&of_another], "end the others");
    on.wrong(&[&forged], "signature");
    let newer = Err(Stop::Newer(vec!["approvals".into()]));
    assert_eq!(on.try_with(&[&right], &[]), newer);

    // The signature of the `revoke` itself: another copy can have a right one.
    let end = on.end(COMPUTER, "below", A);
    for its in [&right, &end] {
        let commit = on.store.commit(&on.last, &on.key, &[its], &[]);
        on.store.add(&signed(its.clone(), OTHER));
        assert_copy(on.store.next(&mut on.chain, &commit), its, "sig is not");
    }
    assert_eq!(on.writers(), [COMPUTER, A, B, C], "they are as before");
    assert_eq!(on.chain.head(), oid_of(&on.last));
    on.store.add(&end);
    on.ok(&[&end]);
    assert_eq!(on.writers(), [COMPUTER]);
}

#[test]
fn only_who_is_above_changes_another() {
    let mut on = Computers::new();
    let [a, b, _] = on.row();
    let d = on.grant(COMPUTER, D, MOST, None, "");
    on.ok(&[&d]);
    for (by, of) in [(B, &a), (D, &b)] {
        let wrong = on.change(by, of, r#"["read"]"#, "");
        on.wrong(&[&wrong], "not under who made it");
    }
    // It stays where it was, and those under it too.
    let changed = on.change(COMPUTER, &b, r#"["read"]"#, "");
    on.ok(&[&changed]);
    assert_eq!(on.writers(), [COMPUTER, A, C, D]);
    let end = on.end(A, "below", B);
    on.ok(&[&end]);
    assert_eq!(on.writers(), [COMPUTER, A, D]);
}

#[test]
fn a_commit_that_is_refused_changes_no_computer() {
    let mut on = Computers::new();
    let [a, b, _] = on.row();
    let all = vec![COMPUTER, A, B, C];
    assert_eq!(on.writers(), all);
    let more = on.grant(A, D, MOST, Some(&a), "");
    let less = on.change(A, &b, r#"["read"]"#, "");
    let below = on.end(A, "below", B);
    let single = on.end(B, "single", B);
    for (auth, then) in [
        (&more, vec![COMPUTER, A, B, C, D]),
        (&less, vec![COMPUTER, A, C]),
        (&below, vec![COMPUTER, A]),
        (&single, vec![COMPUTER, A, C]),
    ] {
        // What is wrong comes after `auth`, and in it.
        let of_nobody = quoted(&public(OTHER));
        let found = on.try_with(&[auth], &[("verification.by", &of_nobody)]);
        assert_wrong_as(found, "may not write");
        assert_eq!(on.writers(), all);
        let again = on.end(COMPUTER, "single", D);
        on.wrong(&[auth, &again], "ends");
        assert_eq!(on.writers(), all);

        // So the same is right afterwards.
        let (chain, last) = (on.chain.clone(), on.last.clone());
        on.ok(&[auth]);
        assert_eq!(on.writers(), then);
        (on.chain, on.last) = (chain, last);
    }
}

#[test]
fn an_account_is_not_changed_to_another() {
    let mut on = Computers::new();
    let account = |of: &str| format!(r#""account":"{}","#, id(of));
    let a = on.grant(COMPUTER, A, MOST, None, "");
    on.ok(&[&a]);
    let filled = on.change(COMPUTER, &a, MOST, &account("a"));
    on.ok(&[&filled]);
    for also in [account("b"), String::new()] {
        let wrong = on.change(COMPUTER, &filled, MOST, &also);
        on.wrong(&[&wrong], "another account");
    }
}

#[test]
fn after_its_time_a_computer_is_in_but_may_do_nothing() {
    let mut on = Computers::new();
    let over = r#""expiresAt":"2026-12-29T00:00:00.000Z","#;
    let soon = r#""expiresAt":"2026-12-29T00:00:00.001Z","#;
    let a = on.grant(COMPUTER, A, MOST, None, over);
    let b = on.grant(COMPUTER, B, MOST, None, soon);
    on.ok(&[&a, &b]);
    assert_eq!(on.writers(), [COMPUTER, B]);
    let less = on.change(A, &a, r#"["read"]"#, over);
    on.wrong(&[&less], "may not let others in");
    let end = on.end(A, "single", A);
    on.wrong(&[&end], "may not end others");
    let again = on.grant(COMPUTER, A, MOST, None, "");
    on.wrong(&[&again], "is in already");
    // The time is that of the commit, so an older one stays right and a later one is not.
    let by = quoted(&public(B));
    let late = ("commit.createdAt", r#""2026-12-29T00:00:01.000Z""#);
    let found = on.try_with(&[], &[("change.by", &by), late]);
    assert_wrong_as(found, "may not write");
}

#[test]
fn who_is_above_ends_a_computer_and_those_under_it() {
    let mut on = Computers::new();
    let [_, b, _] = on.row();
    let d = on.grant(B, D, MOST, Some(&b), "");
    on.ok(&[&d]);
    for (by, mode, of) in [(COMPUTER, "single", B), (C, "below", B), (B, "below", B)] {
        let wrong = on.end(by, mode, of);
        on.wrong(&[&wrong], "under who made it");
    }
    let keep = |of: u8| format!(r#""keep":["KEY{of}"],"#);
    for of in [A, B] {
        let wrong = on.revoke(COMPUTER, "below", r#"{"keys":["KEY7"]}"#, &keep(of));
        on.wrong(&[&wrong], "keeps one that it would not end");
    }
    let end = on.revoke(COMPUTER, "below", r#"{"keys":["KEY7"]}"#, &keep(D));
    on.ok(&[&end]);
    assert_eq!(on.writers(), [COMPUTER, A, D]);
    // What was kept is right under who ended the others.
    let wrong = on.end(A, "below", D);
    on.wrong(&[&wrong], "not under who made it");
    let gone = on.end(COMPUTER, "below", B);
    on.wrong(&[&gone], "is not in");
    let all = on.end(COMPUTER, "below", D);
    on.ok(&[&all]);
}

#[test]
fn a_computer_that_is_not_above_ends_only_that_one() {
    let mut on = Computers::new();
    let [_, b, _] = on.row();
    let d = on.grant(COMPUTER, D, r#"["read","write"]"#, None, "");
    on.ok(&[&d]);
    let wrong = on.end(D, "single", A);
    on.wrong(&[&wrong], "may not end others");
    let end = on.end(C, "single", A);
    on.ok(&[&end]);
    assert_eq!(on.writers(), [COMPUTER, B, C, D]);
    // B came under the founder.
    let changed = on.change(COMPUTER, &b, r#"["read"]"#, "");
    on.ok(&[&changed]);
    // Each may end itself, and the founder can be ended.
    let itself = on.end(D, "single", D);
    let founder = on.end(C, "single", COMPUTER);
    let c_writes = quoted(&public(C));
    let also = [("change.by", &*c_writes), ("verification.by", &*c_writes)];
    assert_eq!(on.try_with(&[&itself, &founder], &also), Ok(()));
    assert_eq!(on.writers(), [C]);
}

#[test]
fn a_whole_account_is_ended_only_if_all_accounts_are_known() {
    let mut on = Computers::new();
    let account = |of: &str| format!(r#""account":"{}","#, id(of));
    let target = |keys: &str, of: &str| format!(r#"{{"keys":[{keys}],"account":"{}"}}"#, id(of));
    let a = on.grant(COMPUTER, A, MOST, None, &account("a"));
    let b = on.grant(COMPUTER, B, MOST, None, &account("b"));
    let c = on.grant(B, C, MOST, Some(&b), &account("b"));
    let of_owner = on.grant(C, D, MOST, Some(&c), &account("x"));
    on.ok(&[&a, &b, &c, &of_owner]);
    let mut both = [public(B), public(C)];
    both.sort();
    let both = both.map(|key| quoted(&key)).join(",");
    let end = on.revoke(A, "account", &target(&both, "b"), "");
    // Nobody owns it yet.
    on.wrong(&[&end], "not known");
    let mut are_in = [COMPUTER, A, B, C, D].map(public);
    are_in.sort();
    let are_in = are_in.map(|key| quoted(&key)).join(",");
    let owner = on.store.accept_with(&on.last, &on.key, &on.key, &are_in);
    on.ok(&[&owner]);
    for (by, keys, of, why) in [
        (COMPUTER, "\"KEY7\"", "b", "not known"),
        (A, "\"KEY6\"", "a", "its own account"),
        (A, "\"KEY9\"", "x", "that of the owner"),
        (A, "\"KEY9\"", "b", "of another account"),
        (A, "\"KEY1\"", "b", "of another account"),
    ] {
        let wrong = on.revoke(by, "account", &target(keys, of), "");
        on.wrong(&[&wrong], why);
    }
    on.ok(&[&end]);
    assert_eq!(on.writers(), [COMPUTER, A, D]);
    // Both that were above it are gone, so it is under the founder.
    let last = on.end(COMPUTER, "below", D);
    on.ok(&[&last]);
}

#[test]
fn an_owner_accepts_the_computers_that_were_in_at_that_commit() {
    let mut on = Computers::new();
    let over = r#""expiresAt":"2026-12-29T00:00:00.000Z","#;
    let a = on.grant(COMPUTER, A, MOST, None, over);
    on.ok(&[&a]);
    let then = on.last.clone();
    let b = on.grant(COMPUTER, B, MOST, None, "");
    let end = on.end(COMPUTER, "below", A);
    on.ok(&[&b, &end]);
    let later = on.last.clone();
    on.ok(&[]);
    for (at, of, is_right) in [
        (&then, &[COMPUTER, A][..], true),
        (&then, &[COMPUTER], false),
        (&then, &[COMPUTER, A, B], false),
        (&then, &[COMPUTER, B], false),
        (&later, &[COMPUTER, B], true),
        (&later, &[COMPUTER, A], false),
    ] {
        let mut keys: Vec<String> = of.iter().map(|of| public(*of)).collect();
        keys.sort();
        let keys: Vec<String> = keys.into_iter().map(|key| quoted(&key)).collect();
        let owner = on.store.accept_with(at, &on.key, &on.key, &keys.join(","));
        let commit = on.store.commit(&on.last, &on.key, &[&owner], &[]);
        let found = on.store.next(&mut on.chain.clone(), &commit);
        match is_right {
            true => assert_eq!(found, Ok(())),
            false => assert_wrong_as(found, "accepted with other computers"),
        }
    }
}

#[test]
fn only_the_first_commit_has_grants_from_before() {
    let store = Store::default();
    let key = first_key(Some(ROOT));
    store.add(&key);
    let key_oid = oid_of(&key);
    let grant = |of: u8, by: Option<u8>| {
        let (by_key, server) = match by {
            Some(by) => (format!("\"KEY{by}\""), "null".to_owned()),
            None => ("null".to_owned(), format!("\"{key_oid}\"")),
        };
        let text = format!(
            r#"{{"type":"grant","key":"KEY{of}","can":{MOST},"parent":null,"by":{by_key},"serverKeyOid":{server},
            "nonce":"$x","repoId":"$x",{TIME}}}"#
        );
        let named = match by {
            Some(_) => vec![],
            None => vec![&key],
        };
        store.put(record(&text, &named, by.unwrap_or(SERVER)))
    };
    let first = |grants: &[&Value]| {
        let mut commit = first_commit(&key, &[ROOT]);
        for grant in grants {
            let text = format!(r#"{{"oid":"{}","kind":"grant"}}"#, oid_of(grant));
            let Value::Arr(auth) = at(&mut commit, "auth") else {
                panic!("no auth");
            };
            auth.push(Value::from_json(&text).unwrap());
            map(at(&mut commit, "refs")).insert(oid_of(grant), digest_of(grant).into());
        }
        let text = inner_text(&commit, Inner::Founder).unwrap();
        *at(&mut commit, "root.founderSig") = sign(COMPUTER, &text);
        signed(commit, SERVER)
    };
    let known = Known {
        rules: vec![Rule::LegacyHead],
        ..NEW_HERE
    };
    let (by_server, by_root) = (grant(A, None), grant(B, Some(ROOT)));
    for (wrong, why) in [
        (grant(COMPUTER, None), "is in already"),
        (grant(C, Some(OTHER)), "may not let others in"),
    ] {
        let found = store.begin(&first(&[&wrong]), &known).map(drop);
        assert_wrong_as(found, why);
    }
    let begin = first(&[&by_server, &by_root]);
    let mut chain = store.begin(&begin, &known).unwrap();
    // They are beside each other, so one does not end the other as one under it.
    for (late, why) in [
        (grant(C, None), "no owner approved it"),
        (grant(C, Some(ROOT)), "may not let others in"),
    ] {
        let one = store.commit(&begin, &key, &[&late], &[]);
        assert_wrong_as(store.next(&mut chain, &one), why);
    }
    let end = |mode: &str| {
        let text = format!(
            r#"{{"type":"revoke","target":{{"keys":["KEY{B}"]}},"mode":"{mode}","by":"KEY{A}","serverKeyOid":null,
            "nonce":"$x","repoId":"$x",{TIME}}}"#
        );
        record(&text, &[], A)
    };
    let one = store.commit(&begin, &key, &[&end("below")], &[]);
    assert_wrong_as(store.next(&mut chain, &one), "not under who made it");
    let one = store.commit(&begin, &key, &[&end("single")], &[]);
    assert_eq!(store.next(&mut chain, &one), Ok(()));
}

#[test]
fn a_computer_withdraws_a_key_only_if_it_may_invite() {
    let (store, key, first, chain) = begun();
    let announce = store.announce(&key, &key);
    for (can, is_right) in [(MOST, true), (r#"["read","write"]"#, false)] {
        let text = format!(
            r#"{{"type":"grant","key":"KEY{A}","can":{can},"parent":null,"by":"KEY1","serverKeyOid":null,
            "nonce":"$x","repoId":"$x",{TIME}}}"#
        );
        let grant = record(&text, &[], COMPUTER);
        let text = format!(
            r#"{{"type":"server_key","step":"withdraw","prev":"{}","serverKeyOid":null,"by":"KEY{A}",
            "nonce":"$x","repoId":"$x",{TIME}}}"#,
            oid_of(&announce)
        );
        let withdraw = record(&text, &[&announce], A);
        let one = store.commit(&first, &key, &[&announce, &grant, &withdraw], &[]);
        let found = store.next(&mut chain.clone(), &one);
        match is_right {
            true => assert_eq!(found, Ok(())),
            false => assert_wrong_as(found, "may not invite"),
        }
    }
}

#[test]
fn a_new_key_of_the_server_is_followed_when_it_was_here_for_long_enough() {
    let (store, key, first, chain) = begun();
    let announce = store.announce_for(2 * DAY, &key, &key);
    let its = oid_of(&announce);
    let one = store.commit(&first, &key, &[&announce], &[]);
    let mut chain = chain;
    let not_yet = now(&|_| None, &[]);
    // To announce it changes nothing yet.
    assert_eq!(store.next_seen(&mut chain, &one, not_yet), Ok(()));
    let switch = store.switch(&announce, &key, &one, "KEY5");
    let two = store.commit(&one, &switch, &[&switch], &[]);
    let young = |oid: &str| Some(if oid == its { 2 * DAY - 1 } else { 9 * DAY });
    for seen in [not_yet, now(&young, &[]), now(&|_| Some(-DAY), &[])] {
        let found = store.next_seen(&mut chain, &two, seen);
        assert_eq!(found, Err(Stop::Waiting(vec![its.clone()])));
        assert_eq!(chain.head(), oid_of(&one), "the chain is as it was");
    }
    // One that is wrong is that, and not only early.
    let wrong = store.commit(&one, &switch, &[&switch], &[("run.scope", "\"zone:a\"")]);
    assert_wrong(store.next_seen(&mut chain, &wrong, not_yet));
    // It was withdrawn in no commit.
    let cancelled = [its.clone()];
    let found = store.next_seen(&mut chain, &two, now(&|_| Some(9 * DAY), &cancelled));
    assert_eq!(found, Err(Stop::Cancelled(vec![its.clone()])));

    let old = |oid: &str| (oid == its).then_some(2 * DAY);
    assert_eq!(store.next_seen(&mut chain, &two, now(&old, &[])), Ok(()));
    // From now on it is the key, whatever is known about it then.
    let three = store.commit(&two, &switch, &[], &[]);
    assert_eq!(store.next_seen(&mut chain, &three, not_yet), Ok(()));
}

impl Store {
    /// The list after `prev`, which had the keys `old`, with the keys `of`. Approved by all of them.
    fn list_after(&self, prev: &Value, old: &[u8], of: &[u8]) -> (Value, Vec<Value>) {
        let keys = owner_keys_of(of);
        let request = self.request(
            "owner_keys",
            ACCOUNT,
            Some(prev),
            &format!(r#"{{"keys":{keys}}}"#),
        );
        let mut by = [old, of].concat();
        by.sort_unstable();
        by.dedup();
        let approvals = self.approve(&request, &by);
        let seq = prev.get("seq").unwrap().as_int().unwrap() + 1;
        let text = format!(
            r#"{{"type":"owner_list","scope":{ACCOUNT},"seq":{seq},"prev":"{}","keys":{keys},"place":"separate",
            "approvals":{}}}"#,
            oid_of(prev),
            sorted_oids(&approvals)
        );
        let named: Vec<&Value> = approvals.iter().chain([prev]).collect();
        (self.put(unsigned(&text, &named)), approvals)
    }
}

/// A chain with the first keys of an owner, three lists after each other, and the keys for the
/// second and the third one, and right for the third one.
struct Owned {
    store: Store,
    key: Value,
    last: Value,
    chain: Chain,
    lists: [String; 3],
    second: Value,
    third: Value,
    skips: Value,
}

fn owned() -> Owned {
    let (store, key, first, mut chain) = begun();
    let of: [&[u8]; 3] = [&[OTHER, ROOT], &[OTHER, NEW], &[OTHER, A]];
    let list = store.list(of[0]);
    let (next, by) = store.list_after(&list, of[0], of[1]);
    let (after, also_by) = store.list_after(&next, of[1], of[2]);
    let begin = store.accept(&first, &key, &key);
    let last = store.commit(&first, &key, &[&begin], &[]);
    // The first ones are followed at once, as there is nothing else to follow.
    let found = store.next_seen(&mut chain, &last, now(&|_| None, &[]));
    assert_eq!(found, Ok(()));
    let second = store.owner_keys((Some(&begin), &key), (&next, of[1]), &by, "", &[]);
    let third = store.owner_keys((Some(&second), &key), (&after, of[2]), &also_by, "", &[]);
    let skips = store.owner_keys((Some(&begin), &key), (&after, of[2]), &also_by, "", &[]);
    let lists = [&list, &next, &after].map(oid_of);
    assert_eq!(chain.owner_list(), Some(&*lists[0]));
    Owned {
        store,
        key,
        last,
        chain,
        lists,
        second,
        third,
        skips,
    }
}

#[test]
fn a_new_list_of_the_owner_is_followed_after_a_day_and_its_commit_at_once() {
    let on = owned();
    let mut chain = on.chain.clone();
    let commit = on.store.commit(&on.last, &on.key, &[&on.second], &[]);
    let young = |oid: &str| Some(if oid == on.lists[1] { 23 * HOUR } else { DAY });
    let young = now(&young, &[]);
    assert_eq!(on.store.next_seen(&mut chain, &commit, young), Ok(()));
    assert_eq!(chain.head(), oid_of(&commit));
    assert_eq!(chain.owner_list(), Some(&*on.lists[0]));
    assert_eq!(chain.waits_for(young), [on.lists[1].clone()]);
    // What comes next follows the last one in the commits, not the one that is followed here.
    let next = on.store.commit(&commit, &on.key, &[&on.third], &[]);
    let mut other = chain.clone();
    assert_eq!(on.store.next_seen(&mut other, &next, young), Ok(()));
    assert_eq!(other.owner_list(), Some(&*on.lists[0]), "each in its turn");
    assert_wrong_as(
        on.store.next_seen(
            &mut chain,
            &on.store.commit(&commit, &on.key, &[&on.skips], &[]),
            young,
        ),
        "does not follow the last keys",
    );
    // A day later, with and without another commit.
    other.follow_lists(LONG_AGO);
    assert_eq!(other.owner_list(), Some(&*on.lists[2]));
    assert_eq!(
        on.store
            .next(&mut chain, &on.store.commit(&commit, &on.key, &[], &[])),
        Ok(())
    );
    assert_eq!(chain.owner_list(), Some(&*on.lists[1]));
    assert_eq!(chain.waits_for(LONG_AGO), [""; 0]);
    // It does not go back if nothing is known about it any more.
    chain.follow_lists(now(&|_| None, &[]));
    assert_eq!(chain.owner_list(), Some(&*on.lists[1]));
    let mut chain = on.chain;
    assert_eq!(on.store.next(&mut chain, &commit), Ok(()));
    assert_eq!(chain.owner_list(), Some(&*on.lists[1]));
}

#[test]
fn a_list_that_was_skipped_is_waited_for_too() {
    let on = owned();
    let commit = on.store.commit(&on.last, &on.key, &[&on.skips], &[]);
    for of in 1..=2 {
        let its = on.lists[of].clone();
        let young = |oid: &str| Some(if oid == its { DAY - 1 } else { DAY });
        let cancelled = [its.clone()];
        for seen in [now(&young, &[]), now(&|_| Some(DAY), &cancelled)] {
            let mut chain = on.chain.clone();
            assert_eq!(on.store.next_seen(&mut chain, &commit, seen), Ok(()));
            assert_eq!(chain.owner_list(), Some(&*on.lists[0]));
            assert_eq!(chain.waits_for(seen), cancelled);
        }
    }
    let mut chain = on.chain;
    assert_eq!(on.store.next(&mut chain, &commit), Ok(()));
    assert_eq!(chain.owner_list(), Some(&*on.lists[2]));
}

#[test]
fn what_comes_after_a_list_that_was_taken_back_is_not_followed() {
    let on = owned();
    let commit = on
        .store
        .commit(&on.last, &on.key, &[&on.second, &on.third], &[]);
    let cancelled = [on.lists[1].clone()];
    let seen = now(&|_| Some(DAY), &cancelled);
    let mut chain = on.chain;
    assert_eq!(on.store.next_seen(&mut chain, &commit, seen), Ok(()));
    assert_eq!(chain.owner_list(), Some(&*on.lists[0]));
    let next = on.store.commit(&commit, &on.key, &[], &[]);
    assert_eq!(on.store.next_seen(&mut chain, &next, seen), Ok(()));
    assert_eq!(chain.owner_list(), Some(&*on.lists[0]));
}

#[test]
fn what_needs_a_list_that_is_waited_for_waits_with_it() {
    let mut on = Computers::new();
    let account = |of: &str| format!(r#""account":"{}","#, id(of));
    let a = on.grant(COMPUTER, A, MOST, None, &account("a"));
    let b = on.grant(COMPUTER, B, MOST, None, &account("x"));
    let c = on.grant(COMPUTER, C, MOST, None, &account("y"));
    on.ok(&[&a, &b, &c]);
    let mut are_in = [COMPUTER, A, B, C].map(public);
    are_in.sort();
    let are_in = are_in.map(|key| quoted(&key)).join(",");
    let begin = on.store.accept_with(&on.last, &on.key, &on.key, &are_in);
    on.ok(&[&begin]);

    // The repository goes to an account that is not that of B any more, but that of C.
    let (of, others) = ([OTHER, ROOT], [OTHER, NEW]);
    let list = on.store.list(&of);
    let scope = format!(r#"{{"serverId":"$x","account":"{}"}}"#, id("y"));
    let there = on.store.list_of(&scope, &others);
    let params = format!(
        r#"{{"keys":{},"moveTo":{{"serverId":"$x","address":"https://b.example","publicKey":"KEY5",
        "listOid":"{}","repos":["$x"]}}}}"#,
        owner_keys_of(&of),
        oid_of(&there)
    );
    let mut request = on
        .store
        .request("owner_keys", ACCOUNT, Some(&list), &params);
    map(at(&mut request, "refs")).insert(oid_of(&there), digest_of(&there).into());
    let request = on.store.put(request);
    let approvals = on.store.approve(&request, &[OTHER]);
    let keys = (Some(&begin), &on.key);
    let moved = on
        .store
        .owner_keys(keys, (&there, &others), &approvals, "", &[]);

    // The keys themselves are waited for, and not the list.
    let its = oid_of(&moved);
    let young = |oid: &str| Some(if oid == its { DAY - 1 } else { DAY });
    let young = now(&young, &[]);
    let commit = on.store.commit(&on.last, &on.key, &[&moved], &[]);
    assert_eq!(on.store.next_seen(&mut on.chain, &commit, young), Ok(()));
    on.last = commit;
    assert_eq!(on.chain.owner_list(), Some(&*oid_of(&list)));
    assert_eq!(on.chain.waits_for(young), std::slice::from_ref(&its));

    let mut end = |of: u8, account: &str| {
        let target = format!(r#"{{"keys":["KEY{of}"],"account":"{}"}}"#, id(account));
        let revoke = on.revoke(A, "account", &target, "");
        on.store.commit(&on.last, &on.key, &[&revoke], &[])
    };
    let (of_b, of_c) = (end(B, "x"), end(C, "y"));
    let found = on.store.next_seen(&mut on.chain, &of_b, young);
    assert_eq!(found, Err(Stop::Waiting(vec![its.clone()])));
    let cancelled = [its.clone()];
    let seen = now(&|_| Some(DAY), &cancelled);
    let found = on.store.next_seen(&mut on.chain, &of_b, seen);
    assert_eq!(found, Err(Stop::Cancelled(cancelled.to_vec())));
    // This is wrong for everybody, also for who still follows the list before.
    for seen in [young, LONG_AGO] {
        let found = on.store.next_seen(&mut on.chain, &of_c, seen);
        assert_wrong_as(found, "that of the owner");
    }
    assert_eq!(on.chain.head(), oid_of(&on.last), "the chain is as it was");
    assert_eq!(on.store.next(&mut on.chain, &of_b), Ok(()));
    assert_eq!(on.chain.owner_list(), Some(&*oid_of(&there)));
}

#[test]
fn what_was_there_when_the_repository_came_is_not_waited_for() {
    let (store, key, first, _) = begun();
    let announce = store.announce(&key, &key);
    let one = store.commit(&first, &key, &[&announce], &[]);
    let switch = store.switch(&announce, &key, &one, "KEY5");
    let two = store.commit(&one, &switch, &[&switch], &[]);
    let known = |head: &Value| Known {
        first_head: Some(FirstHead {
            oid: oid_of(head),
            digest: digest_of(head),
            seq: head.get("seq").unwrap().as_int().unwrap(),
        }),
        ..NEW_HERE
    };
    let not_yet = now(&|_| None, &[]);
    let mut chain = store.begin(&first, &known(&two)).unwrap();
    assert_eq!(store.next_seen(&mut chain, &one, not_yet), Ok(()));
    assert_eq!(store.next_seen(&mut chain.clone(), &two, not_yet), Ok(()));
    // Not even then if it was taken back.
    let cancelled = [oid_of(&announce)];
    let found = store.next_seen(&mut chain, &two, now(&|_| None, &cancelled));
    assert_eq!(found, Err(Stop::Cancelled(cancelled.to_vec())));
    // Another one in its place.
    let other = store.commit(&one, &key, &[], &[]);
    let found = store.next(&mut chain, &other);
    assert_eq!(found, Err(Stop::OtherHead(oid_of(&two))));
    assert_eq!(chain.head(), oid_of(&one), "the chain is as it was");
    // The oid and the whole hash have to be the same, each of them.
    let its = known(&two).first_head.unwrap();
    let (oid, digest) = (oid_of(&other), digest_of(&other));
    for not_it in [
        FirstHead {
            digest,
            ..its.clone()
        },
        FirstHead { oid, ..its },
    ] {
        let stop = Err(Stop::OtherHead(not_it.oid.clone()));
        let known = Known {
            first_head: Some(not_it),
            ..NEW_HERE
        };
        let mut chain = store.begin(&first, &known).unwrap();
        assert_eq!(store.next_seen(&mut chain, &one, not_yet), Ok(()));
        assert_eq!(store.next_seen(&mut chain, &two, not_yet), stop);
        assert_eq!(chain.head(), oid_of(&one), "the chain is as it was");
    }

    // The one after it is waited for.
    let mut chain = store.begin(&first, &known(&one)).unwrap();
    assert_eq!(store.next_seen(&mut chain, &one, not_yet), Ok(()));
    let found = store.next_seen(&mut chain, &two, not_yet);
    assert_eq!(found, Err(Stop::Waiting(vec![oid_of(&announce)])));

    let elsewhere = Known {
        first_head: Some(FirstHead {
            oid: oid_of(&one),
            digest: digest_of(&one),
            seq: 0,
        }),
        ..NEW_HERE
    };
    let found = store.begin(&first, &elsewhere).map(drop);
    assert_eq!(found, Err(Stop::OtherHead(oid_of(&one))));
}
