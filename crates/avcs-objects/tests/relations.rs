//! Records that fit the ones that they refer to, and what is wrong with them otherwise.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use avcs_core::identity::{public_key_from_private, sign_message};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, compute_oid, sha256_hex};
use avcs_objects::record::{RecordError, check_unused_parts, signed_text};
use avcs_objects::relations::check_relations;

/// Keys of owners, by the byte that they are made of.
const A: u8 = 1;
const B: u8 = 2;
const C: u8 = 3;
const D: u8 = 4;
/// The key that recovers a list, and another one.
const SERVICE: u8 = 8;
const OTHER: u8 = 9;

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

/// A key as JSON has it.
fn quoted(byte: u8) -> String {
    format!("\"{}\"", public(byte).replace('\n', "\\n"))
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

fn oid_of(value: &Value) -> String {
    compute_oid(value.str_field("type").unwrap(), value.as_obj().unwrap()).unwrap()
}

fn quote_oid(value: Option<&Value>) -> String {
    value.map_or("null".to_owned(), |value| format!("\"{}\"", oid_of(value)))
}

/// `value` with the field `name` changed to the JSON `to`, or left out if that is empty.
fn with(value: &Value, name: &str, to: &str) -> Value {
    let mut value = value.clone();
    match to {
        "" => map(&mut value).remove(name),
        to => map(&mut value).insert(name.to_owned(), Value::from_json(to).unwrap()),
    };
    value
}

fn keys(of: &[u8]) -> String {
    let mut of: Vec<_> = of.iter().map(|byte| (public(*byte), *byte)).collect();
    of.sort();
    let key = |(pem, byte): &(String, u8)| {
        let (id, key) = (sha256_hex(pem), quoted(*byte));
        format!(r#"{{"id":"{id}","kind":"backup","alg":"Ed25519","publicKey":{key}}}"#)
    };
    format!("[{}]", of.iter().map(key).collect::<Vec<_>>().join(","))
}

fn service(byte: u8, enrollment: &str) -> String {
    let hash = sha256_hex(enrollment);
    let key = quoted(byte);
    format!(r#"{{"publicKey":{key},"alg":"Ed25519","enrollment":"{hash}"}}"#)
}

fn id(name: &str) -> String {
    sha256_hex(name)[..32].to_owned()
}

fn account(name: &str) -> String {
    format!(r#"{{"serverId":"{}","account":"{}"}}"#, id("s"), id(name))
}

fn repo(name: &str) -> String {
    format!(r#"{{"repoId":"{}"}}"#, id(name))
}

/// `,"recovery":…` if there is one.
fn and_recovery(recovery: &str) -> String {
    match recovery {
        "" => String::new(),
        recovery => format!(r#","recovery":{recovery}"#),
    }
}

const TIME: &str = r#""createdAt":"2026-12-29T00:00:00.000Z""#;

/// Records by oid.
#[derive(Default)]
struct Store(RefCell<BTreeMap<String, Value>>);

impl Store {
    /// The record in `text`, with the hashes of `named` in `refs`. It is here from now on.
    fn add(&self, text: &str, named: &[&Value]) -> Value {
        let value = Value::from_json(text).unwrap_or_else(|e| panic!("{e}: {text}"));
        self.put(value, named)
    }

    fn put(&self, mut value: Value, named: &[&Value]) -> Value {
        let hash = |value: &Value| {
            let kind = value.str_field("type").unwrap();
            compute_digest(kind, value.as_obj().unwrap()).unwrap()
        };
        let refs: Map = named
            .iter()
            .map(|value| (oid_of(value), hash(value).into()))
            .collect();
        if !refs.is_empty() {
            map(&mut value).insert("refs".to_owned(), Value::Obj(refs));
        }
        self.0.borrow_mut().insert(oid_of(&value), value.clone());
        value
    }

    fn check(&self, value: &Value) -> Result<(), RecordError> {
        check_relations(value, &|oid| {
            self.0.borrow().get(oid).cloned().map(|v| Rc::new(v.into()))
        })
    }

    #[track_caller]
    fn right(&self, value: &Value) {
        assert_eq!(self.check(value), Ok(()));
    }

    /// Refused for the reason that has `why` in it.
    #[track_caller]
    fn wrong(&self, value: &Value, why: &str) {
        match self.check(value) {
            Err(RecordError::Invalid(found)) if found.contains(why) => {}
            found => panic!("{found:?} is not {why:?}"),
        }
    }

    /// Not refused, but left to a newer version because of `name`.
    #[track_caller]
    fn newer(&self, value: &Value, name: &str) {
        let wanted = Err(RecordError::Newer(vec![name.to_owned()]));
        assert_eq!(self.check(value), wanted);
    }

    fn request(&self, kind: &str, scope: &str, list: Option<&Value>, params: &str) -> Value {
        let text = format!(
            r#"{{"type":"owner_request","scope":{scope},"kind":"{kind}","params":{params},"listOid":{},
            "nonce":"{}","by":null,{TIME}}}"#,
            quote_oid(list),
            id("n"),
        );
        self.add(&text, &list.into_iter().collect::<Vec<_>>())
    }

    fn approve(&self, request: &Value, by: &[u8]) -> Vec<Value> {
        let kind = "owner_request";
        let digest = compute_digest(kind, request.as_obj().unwrap()).unwrap();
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
            self.add(&text, &[request])
        };
        by.iter().map(approval).collect()
    }

    /// A list with what `request` asks for, approved by `by`.
    fn list(&self, prev: Option<&Value>, request: &Value, by: &[u8], also: &[&Value]) -> Value {
        let approvals = self.approve(request, by);
        let params = request.get("params").unwrap();
        let seq = prev.map_or(0, |prev| prev.get("seq").unwrap().as_int().unwrap() + 1);
        let text = format!(
            r#"{{"type":"owner_list","seq":{seq},"prev":{},"place":"separate","approvals":{}}}"#,
            quote_oid(prev),
            oids(&approvals)
        );
        let mut list = Value::from_json(&text).unwrap();
        let all = map(&mut list);
        all.insert("scope".to_owned(), request.get("scope").unwrap().clone());
        for name in ["keys", "recovery"] {
            if let Some(value) = params.get(name) {
                all.insert(name.to_owned(), value.clone());
            }
        }
        if let [recovery] = also {
            all.insert("recoveryOid".to_owned(), oid_of(recovery).into());
        }
        let named: Vec<&Value> = approvals
            .iter()
            .chain(prev)
            .chain(also.iter().copied())
            .collect();
        self.put(list, &named)
    }

    /// The first list, of the keys A and B.
    fn first(&self, recovery: &str) -> Value {
        let params = format!(
            r#"{{"keys":{},"place":"separate"{}}}"#,
            keys(&[A, B]),
            and_recovery(recovery)
        );
        let request = self.request("register", &account("a"), None, &params);
        self.list(None, &request, &[A, B], &[])
    }

    fn change(&self, list: &Value, to: &[u8], recovery: &str) -> Value {
        let params = format!(r#"{{"keys":{}{}}}"#, keys(to), and_recovery(recovery));
        self.request("owner_keys", &account("a"), Some(list), &params)
    }

    fn recover(&self, list: &Value, to: &[u8], recovery: &str) -> Value {
        let params = format!(
            r#"{{"keys":{},"place":"separate"{}}}"#,
            keys(to),
            and_recovery(recovery)
        );
        self.request("recover", &account("a"), Some(list), &params)
    }

    fn recovery(
        &self,
        step: &str,
        request: &Value,
        list: &Value,
        prev: Option<&Value>,
        by: u8,
    ) -> Value {
        let digest = compute_digest("owner_request", request.as_obj().unwrap()).unwrap();
        let text = format!(
            r#"{{"type":"owner_recovery","scope":{},"step":"{step}","requestOid":"{}","requestDigest":"{digest}",
            "listOid":"{}","prev":{},"factors":["totp"],"nonce":"{}",{TIME}}}"#,
            account("a"),
            oid_of(request),
            oid_of(list),
            quote_oid(prev),
            id("n"),
        );
        let named: Vec<&Value> = [request, list].into_iter().chain(prev).collect();
        self.sign(self.add(&text, &named), by)
    }

    /// `value` with a right `sig` by the key `by`.
    fn sign(&self, mut value: Value, by: u8) -> Value {
        map(&mut value).remove("sig");
        let kind = value.str_field("type").unwrap().to_owned();
        let text = signed_text(&kind, value.as_obj().unwrap()).unwrap();
        map(&mut value).insert("sig".to_owned(), sign(by, &text));
        self.0.borrow_mut().insert(oid_of(&value), value.clone());
        value
    }

    /// A request to move the repositories `repos` from `left` to the list `there`.
    fn moves(&self, left: &Value, of: &[u8], there: &Value, repos: &[&str]) -> Value {
        let params = format!(
            r#"{{"keys":{},"moveTo":{}}}"#,
            keys(of),
            move_to(there, repos)
        );
        let request = self.request("owner_keys", &account("a"), Some(left), &params);
        self.put(with(&request, "refs", ""), &[left, there])
    }

    fn accept(&self, list: &Value, of: &str) -> Value {
        let commit = format!(
            r#"{{"oid":"commit_{}","digest":"{}"}}"#,
            id("c"),
            sha256_hex("c")
        );
        let params = format!(
            r#"{{"commit":{commit},"serverKeyOid":"server_key_{}","computers":[]}}"#,
            id("k")
        );
        self.request("accept", &repo(of), Some(list), &params)
    }

    fn owner_keys(
        &self,
        prev: Option<&Value>,
        list: &Value,
        approvals: &[Value],
        confirm: Option<&Value>,
    ) -> Value {
        let seq = prev.map_or(0, |prev| prev.get("seq").unwrap().as_int().unwrap() + 1);
        let text = format!(
            r#"{{"type":"owner_keys","seq":{seq},"prev":{},"listOid":"{}","approvals":{},"place":"separate",
            "serverKeyOid":"server_key_{}","repoId":"{}",{TIME}}}"#,
            quote_oid(prev),
            oid_of(list),
            oids(approvals),
            id("k"),
            id("r"),
        );
        let mut value = Value::from_json(&text).unwrap();
        let all = map(&mut value);
        all.insert("keys".to_owned(), list.get("keys").unwrap().clone());
        if let Some(confirm) = confirm {
            all.insert("confirmOid".to_owned(), oid_of(confirm).into());
        }
        let named: Vec<&Value> = approvals
            .iter()
            .chain(prev)
            .chain(confirm)
            .chain([list])
            .collect();
        self.put(value, &named)
    }

    /// The approvals of a list.
    fn approvals(&self, list: &Value) -> Vec<Value> {
        let Some(Value::Arr(oids)) = list.get("approvals") else {
            panic!("no approvals");
        };
        let all = self.0.borrow();
        oids.iter()
            .map(|oid| all[oid.as_str().unwrap()].clone())
            .collect()
    }
}

/// Where a repository moves to, as a request has it.
fn move_to(list: &Value, repos: &[&str]) -> String {
    let repos: Vec<_> = repos
        .iter()
        .map(|repo| format!("\"{}\"", id(repo)))
        .collect();
    format!(
        r#"{{"serverId":"{}","address":"https://b.example","publicKey":{},"listOid":"{}","repos":[{}]}}"#,
        list.get("scope").unwrap().str_field("serverId").unwrap(),
        quoted(OTHER),
        oid_of(list),
        repos.join(",")
    )
}

/// A list of the oids of `values`, in their order.
fn oids(values: &[Value]) -> String {
    let mut oids: Vec<_> = values
        .iter()
        .map(|value| format!("\"{}\"", oid_of(value)))
        .collect();
    oids.sort();
    format!("[{}]", oids.join(","))
}

#[test]
fn a_first_list_is_what_every_key_of_it_registered() {
    let store = Store::default();
    let list = store.first("");
    store.right(&list);
    // The shape of it is right as well, so that nothing here is refused for another reason.
    assert_eq!(check_unused_parts(&list), Ok(()));

    let params = format!(r#"{{"keys":{},"place":"separate"}}"#, keys(&[A, B]));
    let request = store.request("register", &account("a"), None, &params);
    store.wrong(&store.list(None, &request, &[A], &[]), "not every key");
    store.wrong(&with(&list, "keys", &keys(&[A, C])), "keys is not that");
    store.wrong(&with(&list, "scope", &account("b")), "scope is not that");
    store.wrong(&with(&list, "place", "\"unknown\""), "place is not that");
    let recovery = service(SERVICE, "e");
    store.wrong(&with(&list, "recovery", &recovery), "recovery is not that");
    let recovers = store.first(&recovery);
    store.right(&recovers);
    store.wrong(&with(&recovers, "recovery", ""), "recovery is not that");

    // One that is not here is missing, and not wrong.
    let gone = oid_of(&request);
    store.0.borrow_mut().remove(&gone);
    assert_eq!(store.check(&list), Err(RecordError::Missing(vec![gone])));
}

#[test]
fn a_list_follows_one_that_a_key_of_it_changes() {
    let store = Store::default();
    let first = store.first("");
    let request = store.change(&first, &[A, C], "");
    let next = store.list(Some(&first), &request, &[A, C], &[]);
    store.right(&next);

    for seq in ["0", "2", "5"] {
        store.wrong(&with(&next, "seq", seq), "seq is not one more");
    }
    let by_new = store.list(Some(&first), &request, &[C], &[]);
    store.wrong(&by_new, "too few keys");
    let by_old = store.list(Some(&first), &request, &[A, B], &[]);
    store.wrong(&by_old, "a new key did not approve");
    let by_one = store.list(Some(&first), &request, &[A], &[]);
    store.wrong(&by_one, "a new key did not approve");
    let by_another = store.list(Some(&first), &request, &[A, C, D], &[]);
    store.wrong(&by_another, "keyId");

    // Another list before it than the one that the request is about.
    let other = store.list(Some(&next), &request, &[A, C], &[]);
    store.wrong(&other, "another list than prev");
    // Approvals of two requests.
    let second = store.change(&first, &[A, D], "");
    let mut both = store.approve(&request, &[A, C]);
    both.extend(store.approve(&second, &[A]));
    let mixed = with(&next, "approvals", &oids(&both));
    let named: Vec<&Value> = both.iter().chain([&first]).collect();
    store.wrong(&store.put(mixed, &named), "not all for one request");
    // A request that makes no list.
    let cancel = format!(r#"{{"target":"{}"}}"#, oid_of(&request));
    let cancel = store.request("cancel", &account("a"), Some(&first), &cancel);
    let cancel = with(&cancel, "refs", "");
    let cancel = store.put(cancel, &[&first, &request]);
    store.right(&cancel);
    let list = store.list(Some(&first), &cancel, &[A], &[]);
    let list = with(&with(&list, "keys", ""), "place", "");
    store.wrong(&list, "makes no list");
}

#[test]
fn two_approvals_by_one_key_are_one() {
    let store = Store::default();
    let first = store.first("");
    // To begin with a recovery needs two of the keys.
    let request = store.change(&first, &[A, B], &service(SERVICE, "e"));
    store.right(&store.list(Some(&first), &request, &[A, B], &[]));
    let one = store.list(Some(&first), &request, &[A], &[]);
    store.wrong(&one, "too few keys");
    // A new key says that it can be used, and is none of those two.
    let more = store.change(&first, &[A, C], &service(SERVICE, "e"));
    let with_new = store.list(Some(&first), &more, &[A, C], &[]);
    store.wrong(&with_new, "too few keys");
    store.right(&store.list(Some(&first), &more, &[A, B, C], &[]));

    // The same key, in an approval with another oid.
    let mut twice = store.approve(&request, &[A]);
    let again = with(&twice[0], "createdAt", "\"later\"");
    let again = store.put(with(&again, "refs", ""), &[&request]);
    assert_ne!(oid_of(&again), oid_of(&twice[0]));
    twice.push(again);
    let list = with(&one, "approvals", &oids(&twice));
    let named: Vec<&Value> = twice.iter().chain([&first]).collect();
    store.wrong(&store.put(list, &named), "too few keys");
}

#[test]
fn a_recovery_is_confirmed_before_it_changes() {
    let store = Store::default();
    let first = store.first(&service(SERVICE, "e"));
    let same = store.change(&first, &[A, C], &service(SERVICE, "e"));
    store.right(&store.list(Some(&first), &same, &[A, C], &[]));

    for to in [
        String::new(),
        service(SERVICE, "other"),
        service(OTHER, "e"),
    ] {
        let request = store.change(&first, &[A, B], &to);
        let list = |also: &[&Value]| store.list(Some(&first), &request, &[A, B], also);
        store.wrong(&list(&[]), "recoveryOid is not the oid");
        let confirm = store.recovery("confirm", &request, &first, None, SERVICE);
        store.right(&confirm);
        store.right(&list(&[&confirm]));
        let of_another = store.recovery("confirm", &same, &first, None, SERVICE);
        store.wrong(&list(&[&of_another]), "another request");
        let by_another = store.recovery("confirm", &request, &first, None, OTHER);
        assert!(store.check(&by_another).is_err());
        assert!(store.check(&list(&[&by_another])).is_err());
        // It says nothing for the owners.
        let alone = store.approve(&request, &[]);
        assert!(alone.is_empty());
        store.wrong(
            &store.list(Some(&first), &request, &[], &[&confirm]),
            "approvals",
        );
    }
    // Nothing changes, so there is nothing to confirm.
    let confirm = store.recovery("confirm", &same, &first, None, SERVICE);
    let list = store.list(Some(&first), &same, &[A, C], &[&confirm]);
    store.wrong(&list, "nothing to confirm");
}

#[test]
fn a_list_is_recovered_to_new_keys_only() {
    let store = Store::default();
    let service_key = service(SERVICE, "e");
    let first = store.first(&service_key);
    let request = store.recover(&first, &[C, D], &service_key);
    let start = store.recovery("start", &request, &first, None, SERVICE);
    let finish = store.recovery("finish", &request, &first, Some(&start), SERVICE);
    let list = |by: &[u8], also: &[&Value]| store.list(Some(&first), &request, by, also);
    for value in [&start, &finish, &list(&[C, D], &[&finish])] {
        store.right(value);
    }
    store.wrong(&list(&[C], &[&finish]), "a new key did not approve");
    store.wrong(&list(&[C, D], &[]), "recoveryOid is not the oid");
    store.wrong(&list(&[C, D], &[&start]), "is not a finish");
    let confirm = store.recovery("confirm", &request, &first, None, SERVICE);
    store.wrong(&list(&[C, D], &[&confirm]), "is not a finish");
    let placed = with(&list(&[C, D], &[&finish]), "place", "\"unknown\"");
    store.wrong(&placed, "place is not that");

    // A key that was there, and another recovery.
    for (to, recovery, why) in [
        ([A, C], service_key.clone(), "is not a new one"),
        ([C, D], service(SERVICE, "x"), "recovery is not that"),
        ([C, D], String::new(), "recovery is not that"),
    ] {
        let request = store.recover(&first, &to, &recovery);
        store.wrong(&request, why);
        let start = store.recovery("start", &request, &first, None, SERVICE);
        let finish = store.recovery("finish", &request, &first, Some(&start), SERVICE);
        store.wrong(&store.list(Some(&first), &request, &to, &[&finish]), why);
    }
    // The same key with another id.
    let renamed = store.recover(&first, &[C, D], &service_key);
    let text = renamed.get("params").unwrap().clone();
    let mut text = with(&text, "keys", &keys(&[A, C]));
    if let Some(Value::Arr(keys)) = map(&mut text).get_mut("keys") {
        for key in keys {
            map(key).insert("id".to_owned(), "another".into());
        }
    }
    let mut renamed = renamed;
    map(&mut renamed).insert("params".to_owned(), text);
    store.wrong(&renamed, "is not a new one");
}

#[test]
fn a_recovery_is_of_the_list_and_the_request_that_it_names() {
    let store = Store::default();
    let service_key = service(SERVICE, "e");
    let first = store.first(&service_key);
    let request = store.recover(&first, &[C, D], &service_key);
    let start = store.recovery("start", &request, &first, None, SERVICE);

    let elsewhere = with(&start, "scope", &account("b"));
    store.wrong(&store.sign(elsewhere, SERVICE), "scope is not that");
    let by_another = store.recovery("start", &request, &first, None, OTHER);
    assert!(store.check(&by_another).is_err());
    // It has the same oid, so it took the place of the right one.
    let start = store.sign(start, SERVICE);
    let after = store.recovery("start", &request, &first, Some(&start), SERVICE);
    store.wrong(&after, "follows nothing");
    let without = store.recovery("finish", &request, &first, None, SERVICE);
    store.wrong(&without, "prev is not the oid");
    let other = store.recover(&first, &[C, 5], &service_key);
    let other = store.recovery("start", &other, &first, None, SERVICE);
    for step in ["cancel", "finish"] {
        store.right(&store.recovery(step, &request, &first, Some(&start), SERVICE));
        let of_other = store.recovery(step, &request, &first, Some(&other), SERVICE);
        store.wrong(&of_other, "another request");
    }
    // Each step is about a request of its own kind.
    let change = store.change(&first, &[A, B], "");
    let wrong = store.recovery("start", &change, &first, None, SERVICE);
    store.wrong(&wrong, "is about a request for recover");
    let wrong = store.recovery("confirm", &request, &first, None, SERVICE);
    store.wrong(&wrong, "is about a request for owner_keys");

    // A list that has nothing to recover it.
    let bare = store.first("");
    let request = store.recover(&bare, &[C, D], &service_key);
    let start = store.recovery("start", &request, &bare, None, SERVICE);
    store.wrong(&start, "cannot be recovered");
}

#[test]
fn a_repository_follows_the_list_of_its_owner() {
    let store = Store::default();
    let first = store.first("");
    let accepted = store.approve(&store.accept(&first, "r"), &[A]);
    let begin = store.owner_keys(None, &first, &accepted, None);
    store.right(&begin);
    let elsewhere = store.approve(&store.accept(&first, "other"), &[A]);
    let wrong = store.owner_keys(None, &first, &elsewhere, None);
    store.wrong(&wrong, "another repository");
    let other_key = with(
        &begin,
        "serverKeyOid",
        &format!("\"server_key_{}\"", id("other")),
    );
    // The server can have another key since the commit that was accepted, which the chain tells.
    store.right(&other_key);
    let registered = store.approvals(&first)[..1].to_vec();
    let wrong = store.owner_keys(None, &first, &registered, None);
    store.wrong(&wrong, "not those that accepted");
    store.wrong(&with(&begin, "keys", &keys(&[A, C])), "keys is not that");

    let second = store.change(&first, &[A, C], "");
    let second = store.list(Some(&first), &second, &[A, C], &[]);
    let third = store.change(&second, &[A, D], "");
    let third = store.list(Some(&second), &third, &[A, D], &[]);
    // It need not have followed the one between.
    for list in [&second, &third] {
        let next = store.owner_keys(Some(&begin), list, &store.approvals(list), None);
        store.right(&next);
        store.wrong(&with(&next, "seq", "2"), "seq is not one more");
        let wrong = store.owner_keys(Some(&begin), list, &accepted, None);
        store.wrong(&wrong, "not those of the list");
    }
    let after = store.owner_keys(Some(&begin), &third, &store.approvals(&third), None);
    let back = store.owner_keys(Some(&after), &second, &store.approvals(&second), None);
    store.wrong(&back, "does not follow the one before");
}

#[test]
fn who_leaves_a_list_that_can_be_recovered_confirms_it() {
    let store = Store::default();
    for recovery in [service(SERVICE, "e"), String::new()] {
        let left = store.first(&recovery);
        let accepted = store.approve(&store.accept(&left, "r"), &[A]);
        let begin = store.owner_keys(None, &left, &accepted, None);
        // The list at the other server.
        let params = format!(r#"{{"keys":{},"place":"separate"}}"#, keys(&[A, B]));
        let there = store.request("register", &account("there"), None, &params);
        let there = store.list(None, &there, &[A, B], &[]);
        let request = |repo: &str| store.moves(&left, &[A, B], &there, &[repo]);
        let moves = request("r");
        let keys = |request: &Value, confirm: Option<&Value>| {
            let approvals = store.approve(request, &[A, B]);
            store.owner_keys(Some(&begin), &there, &approvals, confirm)
        };
        store.wrong(&keys(&request("x"), None), "does not move this repository");
        if recovery.is_empty() {
            store.right(&keys(&moves, None));
            let any = store.recovery("confirm", &moves, &left, None, SERVICE);
            store.wrong(&keys(&moves, Some(&any)), "nothing to confirm");
            continue;
        }
        store.wrong(&keys(&moves, None), "confirmOid is not the oid");
        let confirm = store.recovery("confirm", &moves, &left, None, SERVICE);
        store.right(&keys(&moves, Some(&confirm)));
        let other = store.recovery("confirm", &request("x"), &left, None, SERVICE);
        store.wrong(&keys(&moves, Some(&other)), "another request");
        // Only the keys change.
        let same = store.change(&left, &[A, C], &recovery);
        let next = store.list(Some(&left), &same, &[A, C], &[]);
        let approvals = store.approvals(&next);
        store.right(&store.owner_keys(Some(&begin), &next, &approvals, None));
        let any = store.recovery("confirm", &same, &left, None, SERVICE);
        let keys = store.owner_keys(Some(&begin), &next, &approvals, Some(&any));
        store.wrong(&keys, "nothing to confirm");
    }
}

#[test]
fn a_request_does_not_cancel_a_recover() {
    let store = Store::default();
    let service_key = service(SERVICE, "e");
    let first = store.first(&service_key);
    let cancel = |target: &Value, scope: &str| {
        let params = format!(r#"{{"target":"{}"}}"#, oid_of(target));
        let request = store.request("cancel", scope, Some(&first), &params);
        store.put(with(&request, "refs", ""), &[&first, target])
    };
    let change = store.change(&first, &[A, C], &service_key);
    store.right(&cancel(&change, &account("a")));
    store.wrong(&cancel(&change, &repo("r")), "scope is not that");
    let recover = store.recover(&first, &[C, D], &service_key);
    store.wrong(&cancel(&recover, &account("a")), "is not cancelled");
    // Nor by the keys of another list than the one that it is about.
    let next = store.list(Some(&first), &change, &[A, C], &[]);
    let params = format!(r#"{{"target":"{}"}}"#, oid_of(&change));
    let other = store.request("cancel", &account("a"), Some(&next), &params);
    let other = store.put(with(&other, "refs", ""), &[&next, &change]);
    store.wrong(&other, "listOid is not that of the request");
}

#[test]
fn what_was_said_with_a_request_is_here_and_has_a_salt() {
    let store = Store::default();
    let first = store.first("");
    let said = |salt: &str| {
        let text = format!(r#"{{"type":"blob","data":"aGk=","encoding":"base64"{salt}}}"#);
        store.add(&text, &[])
    };
    let request = |blob: &Value| {
        let request = store.accept(&first, "r");
        with(&request, "saidOid", &quote_oid(Some(blob)))
    };
    let salted = said(&format!(r#","salt":"{}""#, id("salt")));
    store.right(&request(&salted));
    store.wrong(&request(&said("")), "salt");
    let gone = oid_of(&salted);
    store.0.borrow_mut().remove(&gone);
    let found = store.check(&request(&salted));
    assert_eq!(found, Err(RecordError::Missing(vec![gone])));

    // So has each part of a long one.
    let long = |part: &Value| {
        let salt = id("whole");
        let text = format!(
            r#"{{"type":"blob","data":"","encoding":"base64","salt":"{salt}","chunked":true,"chunks":["{}"]}}"#,
            oid_of(part)
        );
        store.add(&text, &[])
    };
    store.wrong(&request(&long(&said(""))), "salt");
    let part = said(&format!(r#","salt":"{}""#, id("part")));
    let whole = request(&long(&part));
    store.right(&whole);
    store.0.borrow_mut().remove(&oid_of(&part));
    let found = store.check(&whole);
    assert_eq!(found, Err(RecordError::Missing(vec![oid_of(&part)])));

    // What stands in for the text is not one without a salt.
    let mark = r#"{"type":"blob","data":"","encoding":"base64","redacted":true}"#;
    let mark = Value::from_json(mark).unwrap();
    let gone = oid_of(&salted);
    store.0.borrow_mut().insert(gone.clone(), mark);
    let found = store.check(&request(&salted));
    assert_eq!(found, Err(RecordError::Missing(vec![gone])));

    // It is not sent to everybody who gets the list, or was erased.
    let change = store.change(&first, &[A, B], "");
    let change = with(&change, "saidOid", &quote_oid(Some(&salted)));
    let change = store.put(change, &[&first]);
    store.right(&store.list(Some(&first), &change, &[A], &[]));
}

fn grant(store: &Store, of: &str, also: &str, named: &[&Value]) -> Value {
    let text = format!(
        r#"{{"type":"grant","key":{},"can":["read"],"nonce":"{}","repoId":"{}",{TIME}{also}}}"#,
        quoted(A),
        id("n"),
        id(of)
    );
    store.add(&text, named)
}

#[test]
fn a_grant_that_replaces_another_keeps_its_place() {
    let store = Store::default();
    let top = grant(&store, "r", r#","parent":null"#, &[]);
    let under = |parent: &str| format!(r#","parent":{parent}"#);
    let top_oid = quote_oid(Some(&top));
    let old = grant(&store, "r", &under(&top_oid), &[&top]);
    let next = |parent: &str| {
        let also = format!(r#"{},"replaces":{}"#, under(parent), quote_oid(Some(&old)));
        grant(&store, "r", &also, &[&top, &old])
    };
    store.right(&next(&top_oid));
    store.wrong(&next("null"), "parent is not that");
    store.wrong(&next(&quote_oid(Some(&old))), "parent is not that");
    let other = with(&next(&top_oid), "key", &quoted(B));
    store.wrong(&other, "key is not that");
}

#[test]
fn what_is_approved_for_a_repository_is_not_for_another() {
    let store = Store::default();
    let first = store.first("");
    let params = format!(r#"{{"publicKey":{},"can":["read"]}}"#, quoted(A));
    let request = store.request("add_computer", &repo("r"), Some(&first), &params);
    let approvals = store.approve(&request, &[A]);
    let also = format!(r#","parent":null,"approvals":{}"#, oids(&approvals));
    store.right(&grant(&store, "r", &also, &[&approvals[0]]));
    let other = grant(&store, "other", &also, &[&approvals[0]]);
    store.wrong(&other, "another repository");
}

#[test]
fn a_result_that_is_used_again_is_the_one_that_was_run() {
    let store = Store::default();
    let job = |from: &str, config: &str, place: &str| {
        format!(
            r#"{{"name":"j","runner":{},"runnerOwner":"server","inputsDigest":"{}","reusedFrom":{from},"image":null,
            "configOid":"blob_{}","place":"{place}","isolation":"machine","result":"pass"}}"#,
            quoted(A),
            sha256_hex("i"),
            id(config)
        )
    };
    let run = |job: String, named: &[&Value]| {
        store.add(&format!(r#"{{"type":"test_run","jobs":[{job}]}}"#), named)
    };
    let old = run(job("null", "old", "runner"), &[]);
    let from = |run: &Value, config: &str| {
        let digest = compute_digest("test_run", run.as_obj().unwrap()).unwrap();
        format!(
            r#"{{"oid":"{}","digest":"{digest}","configOid":"blob_{}"}}"#,
            oid_of(run),
            id(config)
        )
    };
    // The settings may be others now.
    let again = run(job(&from(&old, "old"), "new", "runner"), &[&old]);
    store.right(&again);
    let wrong = run(job(&from(&old, "new"), "new", "runner"), &[&old]);
    store.wrong(&wrong, "does not have the job");
    let wrong = run(job(&from(&old, "old"), "new", "unknown"), &[&old]);
    store.wrong(&wrong, "place is not that");
    let wrong = run(job(&from(&again, "new"), "new", "runner"), &[&again]);
    store.wrong(&wrong, "was not run there");
}

#[test]
fn a_repository_looks_at_every_list_on_the_way() {
    let store = Store::default();
    let first = store.first("");
    let accepted = store.approve(&store.accept(&first, "r"), &[A]);
    let begin = store.owner_keys(None, &first, &accepted, None);
    store.right(&begin);
    let follow = |list: &Value| store.owner_keys(Some(&begin), list, &store.approvals(list), None);
    let third_after = |second: &Value| {
        let third = store.change(second, &[C, D], "");
        store.list(Some(second), &third, &[C, D], &[])
    };

    let request = store.change(&first, &[C, D], "");
    let second = store.list(Some(&first), &request, &[A, C, D], &[]);
    store.right(&follow(&third_after(&second)));
    // No key of the first list approved the one between, though the last one is right by itself.
    let second = store.list(Some(&first), &request, &[C, D], &[]);
    let third = third_after(&second);
    store.right(&third);
    store.wrong(&follow(&third), "too few keys");
    // Its number is not the next one.
    let second = store.list(Some(&first), &request, &[A, C, D], &[]);
    let skipped = with(&second, "seq", "5");
    store
        .0
        .borrow_mut()
        .insert(oid_of(&skipped), skipped.clone());
    let third = third_after(&skipped);
    store.right(&third);
    store.wrong(&follow(&third), "seq is not one more");
    // Its approvals are not in order.
    let mut odd = second.clone();
    let Some(Value::Arr(approvals)) = map(&mut odd).get_mut("approvals") else {
        panic!("no approvals");
    };
    approvals.reverse();
    store.0.borrow_mut().insert(oid_of(&odd), odd.clone());
    let third = third_after(&odd);
    store.right(&third);
    store.wrong(&follow(&third), "approvals");

    // So it is with the list that a repository begins with, and those before that.
    let params = format!(r#"{{"keys":{},"place":"separate"}}"#, keys(&[A, B]));
    let register = store.request("register", &account("a"), None, &params);
    let forged = store.list(None, &register, &[A], &[]);
    let after = store.change(&forged, &[A, C], "");
    let after = store.list(Some(&forged), &after, &[A, C], &[]);
    store.right(&after);
    for list in [&forged, &after] {
        let accepted = store.approve(&store.accept(list, "r"), &[A]);
        let wrong = store.owner_keys(None, list, &accepted, None);
        store.wrong(&wrong, "not every key of the first list");
        // And with the one that it moves to.
        let moves = store.moves(&first, &[A, B], list, &["r"]);
        let approvals = store.approve(&moves, &[A]);
        let wrong = store.owner_keys(Some(&begin), list, &approvals, None);
        store.wrong(&wrong, "not every key of the first list");
    }
}

#[test]
fn a_key_that_stays_and_the_place_do_not_change() {
    let store = Store::default();
    let first = store.first("");
    let request = store.change(&first, &[A, C], "");
    let next = store.list(Some(&first), &request, &[A, C], &[]);
    store.wrong(
        &with(&next, "place", "\"unknown\""),
        "place is not that of prev",
    );

    for (name, to) in [("kind", "\"passkey\""), ("rpId", "\"a.example\"")] {
        let mut changed = request.clone();
        let params = map(&mut changed).get_mut("params").unwrap();
        let Some(Value::Arr(keys)) = map(params).get_mut("keys") else {
            panic!("no keys");
        };
        let is_a = |key: &&mut Value| key.str_field("publicKey") == Some(&public(A));
        let key = keys.iter_mut().find(is_a).unwrap();
        *key = with(key, name, to);
        let changed = store.put(changed, &[&first]);
        let next = store.list(Some(&first), &changed, &[A, C], &[]);
        store.wrong(&next, "not as it was");
    }

    let accepted = store.approve(&store.accept(&first, "r"), &[A]);
    let begin = store.owner_keys(None, &first, &accepted, None);
    let after = store.owner_keys(Some(&begin), &next, &store.approvals(&next), None);
    store.right(&after);
    for keys in [&begin, &after] {
        let wrong = with(keys, "place", "\"unknown\"");
        store.wrong(&wrong, "place is not that of the list");
    }
}

#[test]
fn a_new_key_does_not_have_the_id_of_another() {
    let store = Store::default();
    let service_key = service(SERVICE, "e");
    let first = store.first(&service_key);
    for (request, new) in [
        (store.change(&first, &[A, C], &service_key), C),
        (store.recover(&first, &[C, D], &service_key), D),
    ] {
        store.right(&request);
        // That of a key that is not in the new list any more.
        let mut wrong = request.clone();
        let params = map(&mut wrong).get_mut("params").unwrap();
        let Some(Value::Arr(keys)) = map(params).get_mut("keys") else {
            panic!("no keys");
        };
        let is_new = |key: &&mut Value| key.str_field("publicKey") == Some(&public(new));
        let key = keys.iter_mut().find(is_new).unwrap();
        map(key).insert("id".to_owned(), sha256_hex(public(B)).into());
        store.wrong(&wrong, "has the id of another");
    }
}

#[test]
fn a_repository_moves_with_the_keys_of_the_list_that_it_leaves() {
    let store = Store::default();
    let first = store.first("");
    let change = store.change(&first, &[A, C], "");
    let second = store.list(Some(&first), &change, &[A, C], &[]);
    let accepted = store.approve(&store.accept(&first, "r"), &[A]);
    let begin = store.owner_keys(None, &first, &accepted, None);
    let there = store.first("");
    let request = |left: &Value, of: &[u8]| store.moves(left, of, &there, &["r"]);
    let moved = |request: &Value, by: &[u8]| {
        store.owner_keys(Some(&begin), &there, &store.approve(request, by), None)
    };
    store.right(&request(&first, &[A, B]));
    store.right(&moved(&request(&first, &[A, B]), &[A]));
    let other = request(&first, &[A, C]);
    store.wrong(&other, "keys is not that of the list that is left");
    store.wrong(&moved(&other, &[A]), "keys is not that");
    // A key that it does not have says nothing.
    store.wrong(&moved(&other, &[C]), "keyId");
    // It follows the first list.
    let elsewhere = request(&second, &[A, C]);
    store.wrong(
        &moved(&elsewhere, &[A]),
        "another list than the one that is left",
    );
    // It makes no list where it leaves.
    let list = store.list(Some(&first), &request(&first, &[A, B]), &[A], &[]);
    store.wrong(&list, "a request to move makes no list");
    // The server is the one of the list there.
    let mut other = request(&first, &[A, B]);
    let params = map(&mut other).get_mut("params").unwrap();
    let to = map(params).get_mut("moveTo").unwrap();
    map(to).insert("serverId".to_owned(), id("x").into());
    let other = store.put(other, &[&first, &there]);
    store.wrong(&other, "is of another server");
    store.wrong(&moved(&other, &[A]), "is of another server");
}

#[test]
fn what_the_chain_has_to_tell_is_left_to_a_newer_version() {
    let store = Store::default();
    let first = store.first("");
    let accepted = store.approve(&store.accept(&first, "r"), &[A]);
    let begin = store.owner_keys(None, &first, &accepted, None);
    let release = store.owner_keys(Some(&begin), &first, &[], None);
    let release = with(&release, "releaseOid", &format!("\"moved_{}\"", id("m")));
    store.newer(&release, "releaseOid");
    let confirm = format!("\"owner_recovery_{}\"", id("c"));
    let both = with(&release, "confirmOid", &confirm);
    store.wrong(&both, "nothing to confirm");

    let receive = format!(r#"{{"repos":["{}"],"computers":[{}]}}"#, id("r"), quoted(A));
    let receive = store.request("receive", &account("a"), Some(&first), &receive);
    let gives = format!(
        r#"{{"repos":["{}"],"receiveOid":"{}","receiveApprovals":[]}}"#,
        id("r"),
        oid_of(&receive)
    );
    let gives = store.request("transfer", &account("a"), Some(&first), &gives);
    let mut both = store.approve(&gives, &[A]);
    both.extend(store.approve(&receive, &[A, B]));
    let keys = store.owner_keys(Some(&begin), &first, &both, None);
    store.newer(&keys, "kind=transfer");
    let also = format!(r#","parent":null,"approvals":{}"#, oids(&both));
    let named: Vec<&Value> = both.iter().collect();
    store.newer(&grant(&store, "r", &also, &named), "kind=transfer");
    // With another request it is neither.
    both.extend(store.approve(&store.accept(&first, "r"), &[A]));
    let keys = store.owner_keys(Some(&begin), &first, &both, None);
    store.wrong(&keys, "not all for one request");
}

/// Records that the server signs with what an owner approved.
struct Made<'s> {
    store: &'s Store,
    first: Value,
}

impl Made<'_> {
    fn request(&self, kind: &str, params: &str) -> Value {
        let scope = match kind {
            "alerts" | "owner_keys" => account("a"),
            _ => repo("r"),
        };
        self.store.request(kind, &scope, Some(&self.first), params)
    }

    /// A record of the kind `kind` with `also` in it that `request` was approved for.
    fn record(&self, kind: &str, also: &str, request: &Value, named: &[&Value]) -> Value {
        let approvals = self.store.approve(request, &[A]);
        let text = format!(
            r#"{{"type":"{kind}","approvals":{},"repoId":"{}",{also}}}"#,
            oids(&approvals),
            id("r")
        );
        let named: Vec<&Value> = approvals.iter().chain(named.iter().copied()).collect();
        self.store.add(&text, &named)
    }
}

fn commit(name: &str) -> String {
    let (oid, hash) = (id(name), sha256_hex(name));
    format!(r#"{{"oid":"commit_{oid}","digest":"{hash}"}}"#)
}

#[test]
fn a_record_is_made_only_of_the_request_for_it() {
    let store = Store::default();
    let made = Made {
        first: store.first(""),
        store: &store,
    };
    let (a, c) = (quoted(A), quoted(C));
    let cut = format!(
        r#""prev":"server_key_{}","publicKey":{a},"throughCommit":{}"#,
        id("k"),
        commit("c")
    );
    let hide = format!(
        r#"{{"type":"hide","step":"hide","prev":null,"targets":["blob_{}"]}}"#,
        id("b")
    );
    let hide = store.add(&hide, &[]);
    let there = store.first("");
    let requests = [
        made.request("delete", &format!(r#"{{"commit":{}}}"#, commit("c"))),
        made.request("alerts", r#"{"destinations":[]}"#),
        made.request(
            "add_computer",
            &format!(r#"{{"publicKey":{a},"can":["read"]}}"#),
        ),
        made.request("server_key", &format!("{{{cut}}}")),
        made.request("unhide", &format!(r#"{{"hideOid":"{}"}}"#, oid_of(&hide))),
        store.moves(&made.first, &[A, B], &there, &["r"]),
    ];
    let blob = id("b");
    let to = format!(
        r#"{{"serverId":"{}","address":"https://b.example"}}"#,
        id("s")
    );
    let switch = |step: &str, key: u8, name: &str| {
        let text = format!(
            r#"{{"type":"server_key","step":"{step}","publicKey":{},"throughCommit":{}}}"#,
            quoted(key),
            commit(name)
        );
        store.add(&text, &[])
    };
    let switched = switch("switch", OTHER, "c");
    let named = [&hide, &switched];
    let records = [
        (
            "grant",
            format!(r#""key":{a},"can":["read"],"parent":null"#),
            Some("add_computer"),
        ),
        ("revoke", r#""mode":"owner""#.to_owned(), None),
        (
            "server_key",
            format!(r#""step":"cut",{cut}"#),
            Some("server_key"),
        ),
        (
            "hide",
            format!(
                r#""step":"unhide","prev":"{}","targets":["blob_{blob}"]"#,
                oid_of(&hide)
            ),
            Some("unhide"),
        ),
        (
            "moved",
            format!(
                r#""step":"move","toServer":{to},"lastCommit":{},"switchOid":"{}""#,
                commit("c"),
                oid_of(&switched)
            ),
            Some("owner_keys"),
        ),
    ];
    for (kind, also, wanted) in &records {
        for request in &requests {
            let record = made.record(kind, also, request, &named);
            let asked = request.str_field("kind");
            match store.check(&record) {
                Ok(()) => assert_eq!(asked, *wanted, "{kind}"),
                Err(RecordError::Invalid(why)) => {
                    assert_ne!(asked, *wanted, "{kind}: {why}");
                    let of_computer = asked == Some("add_computer");
                    let why_not = if of_computer && *kind == "revoke" {
                        "end the others"
                    } else {
                        "makes no such"
                    };
                    assert!(why.contains(why_not), "{why}");
                }
                found => panic!("{kind}: {found:?}"),
            }
        }
    }

    // None of them has another step.
    for (at, step) in [(2, "switch"), (3, "ask_unhide"), (4, "release")] {
        let (kind, also, _) = &records[at];
        let record = made.record(kind, also, &requests[at + 1], &named);
        let record = with(&record, "step", &format!("\"{step}\""));
        store.wrong(&record, "makes no such");
    }

    // And each has what was approved.
    let record = |at: usize| {
        let (kind, also, _) = &records[at];
        let request = [2, 2, 3, 4, 5][at];
        made.record(kind, also, &requests[request], &named)
    };
    let grant = record(0);
    store.wrong(&with(&grant, "key", &c), "key is not what");
    store.wrong(
        &with(&grant, "can", r#"["invite","read"]"#),
        "can is not what",
    );
    let parent = format!("\"grant_{}\"", id("g"));
    store.wrong(&with(&grant, "parent", &parent), "under nobody");
    store.newer(&with(&grant, "limit", r#"["read"]"#), "limit");
    let key = record(2);
    let other = format!("\"server_key_{}\"", id("other"));
    let moved = format!("\"moved_{}\"", id("m"));
    for (name, to) in [
        ("prev", &other),
        ("publicKey", &c),
        ("throughCommit", &commit("other")),
        ("moveOid", &moved),
    ] {
        store.wrong(&with(&key, name, to), &format!("{name} is not what"));
    }
    store.right(&with(&key, "moveOid", "null"));
    let moves = record(4);
    for to in [
        format!(
            r#"{{"serverId":"{}","address":"https://b.example"}}"#,
            id("x")
        ),
        format!(
            r#"{{"serverId":"{}","address":"https://x.example"}}"#,
            id("s")
        ),
    ] {
        store.wrong(&with(&moves, "toServer", &to), "is not that of the request");
    }
    for (other, why) in [
        (switch("cut", OTHER, "c"), "is not a switch"),
        (switch("switch", C, "c"), "publicKey is not that"),
        (switch("switch", OTHER, "other"), "lastCommit is not"),
    ] {
        let also = records[4].1.replace(&oid_of(&switched), &oid_of(&other));
        let moves = made.record("moved", &also, &requests[5], &[&other]);
        store.wrong(&moves, why);
    }
    let elsewhere = format!("\"{}\"", id("x"));
    store.wrong(&with(&moves, "repoId", &elsewhere), "does not move this");
    let still = made.request("owner_keys", &format!(r#"{{"keys":{}}}"#, keys(&[A, B])));
    let still = made.record("moved", &records[4].1, &still, &[]);
    store.wrong(&still, "does not move anything");

    // The request itself has to be right.
    let (kind, also, _) = &records[0];
    let mut wrong = requests[2].clone();
    map(&mut wrong).insert("scope".to_owned(), Value::from_json(&account("b")).unwrap());
    let wrong = store.put(wrong, &[&made.first]);
    store.wrong(&made.record(kind, also, &wrong, &[]), "scope is not that");
}

#[test]
fn the_others_end_only_if_that_was_approved() {
    let store = Store::default();
    let made = Made {
        first: store.first(""),
        store: &store,
    };
    let params = |more: &str| format!(r#"{{"publicKey":{},"can":["read"]{more}}}"#, quoted(A));
    let revoke = |request: &Value| made.record("revoke", r#""mode":"owner""#, request, &[]);
    let request = made.request("add_computer", &params(r#","endOthers":true"#));
    store.right(&revoke(&request));
    let request = made.request("add_computer", &params(""));
    store.wrong(&revoke(&request), "end the others");
}

#[test]
fn a_limit_is_the_one_that_was_approved() {
    let store = Store::default();
    let made = Made {
        first: store.first(""),
        store: &store,
    };
    for (limit, other) in [(r#"["read"]"#, "null"), ("null", r#"["read"]"#)] {
        let params = format!(r#"{{"publicKey":{},"limit":{limit}}}"#, quoted(A));
        let request = made.request("limit", &params);
        let also = |key: u8, limit: &str| {
            format!(
                r#""key":{},"can":["read"],"parent":null,"limit":{limit}"#,
                quoted(key)
            )
        };
        let grant = |also: &str| made.record("grant", also, &request, &[]);
        store.newer(&grant(&also(A, limit)), "kind=limit");
        store.wrong(&grant(&also(A, other)), "limit is not what");
        store.wrong(&grant(&also(C, limit)), "key is not what");
    }
}

#[test]
fn only_what_was_approved_is_shown_again() {
    let store = Store::default();
    let made = Made {
        first: store.first(""),
        store: &store,
    };
    let hide = |step: &str, prev: Option<&Value>, targets: &[&str]| {
        let targets: Vec<_> = targets
            .iter()
            .map(|name| format!("\"blob_{}\"", id(name)))
            .collect();
        format!(
            r#""step":"{step}","prev":{},"targets":[{}]"#,
            quote_oid(prev),
            targets.join(",")
        )
    };
    let put = |text: &str, prev: Option<&Value>| {
        let text = format!(r#"{{"type":"hide",{text}}}"#);
        store.add(&text, &prev.into_iter().collect::<Vec<_>>())
    };
    let first = put(&hide("hide", None, &["a", "b"]), None);
    let asks = put(&hide("ask_erase", Some(&first), &["a"]), Some(&first));
    let other = put(&hide("hide", None, &["c"]), None);
    let unhide = |of: &Value, prev: &Value, targets: &[&str]| {
        let request = made.request("unhide", &format!(r#"{{"hideOid":"{}"}}"#, oid_of(of)));
        let also = hide("unhide", Some(prev), targets);
        made.record("hide", &also, &request, &[prev])
    };
    for prev in [&first, &asks] {
        store.right(&unhide(&first, prev, &["a", "b"]));
        store.wrong(&unhide(&first, prev, &["a", "c"]), "more is shown");
        store.wrong(&unhide(&other, prev, &["c"]), "does not lead to");
    }
    store.wrong(&unhide(&asks, &asks, &["b"]), "more is shown");
}

#[test]
fn a_request_is_about_the_account_and_the_request_that_it_names() {
    let store = Store::default();
    let first = store.first("");
    let elsewhere = store.request("alerts", &account("b"), Some(&first), "{}");
    store.wrong(&elsewhere, "scope is not that of the list");
    let deletes = format!(r#"{{"commit":{}}}"#, commit("c"));
    let deletes = store.request("delete", &repo("r"), Some(&first), &deletes);
    let restore = |of: &Value| {
        let params = format!(r#"{{"deleteRequest":"{}"}}"#, oid_of(of));
        let request = store.request("restore", &repo("r"), Some(&first), &params);
        store.put(with(&request, "refs", ""), &[&first, of])
    };
    store.right(&restore(&deletes));
    store.wrong(
        &restore(&store.accept(&first, "r")),
        "was not deleted by that",
    );
}

#[test]
fn a_result_of_another_repository_is_not_used_again() {
    let store = Store::default();
    let run = |of: &str, from: &str, named: &[&Value]| {
        let job = format!(
            r#"{{"name":"j","configOid":"blob_{}","reusedFrom":{from}}}"#,
            id("s")
        );
        let text = format!(
            r#"{{"type":"test_run","repoId":"{}","jobs":[{job}]}}"#,
            id(of)
        );
        store.add(&text, named)
    };
    let old = run("r", "null", &[]);
    let from = format!(
        r#"{{"oid":"{}","configOid":"blob_{}"}}"#,
        oid_of(&old),
        id("s")
    );
    store.right(&run("r", &from, &[&old]));
    store.wrong(&run("other", &from, &[&old]), "repoId is not that");
}
