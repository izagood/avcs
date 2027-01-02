//! What the client does with the answers of a hub.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use avcs_core::identity::{Keypair, PublicKey, generate_keypair, sign_message, verify_message};
use avcs_core::{Value, compute_digest, compute_oid, sha256_hex};
use avcs_hub::{
    Address, Hub, HubError, Origin, PullOptions, Pulled, PushOptions, Retry, Signer, Submission,
    Withheld, apply_due, pull_from_store,
};
use avcs_objects::record::signed_text;
use avcs_store::ObjectStore;
use avcs_store::redaction::apply_redactions;
use serde_json::{Value as Json, json};

#[derive(Debug, Clone)]
struct Asked {
    method: String,
    /// With the query.
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Asked {
    fn json(&self) -> Json {
        serde_json::from_str(&self.body).unwrap()
    }
    fn is(&self, what: &str) -> bool {
        format!("{} {}", self.method, self.path) == what
    }
}

/// An answer: status, headers, body. `None` cuts the connection off.
type Said = Option<(u16, &'static str, String)>;

fn ok(body: Json) -> Said {
    Some((200, "", body.to_string()))
}

/// A hub that says what a test wants it to.
struct Fake {
    url: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Fake {
    fn new(answer: impl Fn(&Asked) -> Said + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a/b", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (all, answer) = (Arc::clone(&asked), Arc::new(answer));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (all, answer) = (Arc::clone(&all), Arc::clone(&answer));
                thread::spawn(move || serve(stream.unwrap(), &all, &*answer));
            }
        });
        Self { url, asked }
    }

    fn hub(&self, signer: Option<Signer>) -> Hub {
        Hub::new(Address::parse(&self.url).unwrap(), signer).with_retry(Retry {
            attempts: 3,
            base: Duration::from_millis(1),
            max: Duration::from_millis(5),
            budget: Duration::from_secs(1),
        })
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

trait WithToken {
    /// With a token that is for this very hub.
    fn with_token(self, token: Option<&str>) -> Self;
}

impl WithToken for Hub {
    fn with_token(self, token: Option<&str>) -> Self {
        let origin = self.address().origin().clone();
        self.with_token_for(token, Some(&origin))
    }
}

fn serve(stream: TcpStream, all: &Mutex<Vec<Asked>>, answer: &dyn Fn(&Asked) -> Said) {
    let mut input = BufReader::new(stream.try_clone().unwrap());
    let mut output = stream;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut words = line.split_whitespace().map(str::to_owned);
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim().split_once(": ") else {
                break;
            };
            headers.insert(name.to_lowercase(), value.to_owned());
        }
        let length = headers
            .get("content-length")
            .map_or(0, |n| n.parse().unwrap());
        let mut body = vec![0; length];
        input.read_exact(&mut body).unwrap();
        let path = path.strip_prefix("/a/b").unwrap().to_owned();
        let body = String::from_utf8(body).unwrap();
        let asked = Asked {
            method,
            path,
            headers,
            body,
        };
        all.lock().unwrap().push(asked.clone());
        let Some((status, headers, body)) = answer(&asked) else {
            return;
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\n\r\n",
            body.len()
        );
        // The client may not want to hear all of it.
        if output.write_all((head + &body).as_bytes()).is_err() {
            return;
        }
    }
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-hub-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn store(&self) -> ObjectStore {
        let store = ObjectStore::new(&self.0);
        store.init().unwrap();
        store
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `obj` as a hub gives it, signed by `key`.
fn object(mut obj: Json, key: Option<(&str, &Keypair)>) -> Json {
    let oid = oid_of(&obj);
    if let Some((id, key)) = key {
        let sig = sign_message(&key.private_key, &oid).unwrap();
        obj["sig"] = json!({ "keyId": id, "alg": "ed25519", "sig": sig });
    }
    obj["oid"] = oid.into();
    obj
}

fn oid_of(obj: &Json) -> String {
    let value = Value::from(obj.clone());
    compute_oid(obj["type"].as_str().unwrap(), value.as_obj().unwrap()).unwrap()
}

fn blob(text: &str) -> Json {
    let data = avcs_core::base64::encode(text.as_bytes());
    object(
        json!({ "type": "blob", "data": data, "encoding": "base64" }),
        None,
    )
}

fn operation(path: &str, blob: &Json, more: Json) -> Json {
    let mut op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
        "actor": { "kind": "human", "id": "human:a" },
        "target": { "entityKind": "file", "entityId": path },
        "body": { "kind": "put_file", "path": path, "blobOid": blob["oid"] },
        "causalDeps": [], "declaredPurpose": "p", "lamport": 7, "createdAt": "t" });
    op.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    object(op, None)
}

fn membership(id: &str, key: &Keypair, role: &str, root: Option<&Keypair>) -> Json {
    let m = json!({ "type": "membership", "actorId": id, "publicKey": key.public_key,
        "role": role, "createdAt": "t" });
    object(m, root.map(|root| ("root", root)))
}

fn redaction(blob: &Json, admin: Option<&Keypair>) -> Json {
    let r = json!({ "type": "redaction", "blobOid": blob["oid"], "reason": "r",
        "by": "human:a", "createdAt": "t" });
    object(r, admin.map(|key| ("human:a", key)))
}

fn oid(obj: &Json) -> &str {
    obj["oid"].as_str().unwrap()
}

fn oids(objects: &[Json]) -> Vec<&str> {
    objects.iter().map(oid).collect()
}

/// The field `name` of the signature of a request.
fn signed_field(asked: &Asked, name: &str) -> String {
    let header = &asked.headers["authorization"];
    let (_, rest) = header.split_once(&format!(" {name}=\"")).unwrap();
    rest.split_once('"').unwrap().0.to_owned()
}

/// What a hub with these objects answers.
fn holding(objects: Vec<Json>) -> impl Fn(&Asked) -> Said + Send + Sync {
    move |asked| {
        let path = asked.path.split('?').next().unwrap();
        ok(match path {
            "/version" => json!({ "batch": true, "batchMaxBytes": 100_000 }),
            "/have" => json!(oids(&objects)),
            "/sync" => json!({ "oids": oids(&objects), "cursor": objects.len() }),
            "/objects/fetch" => {
                let wanted = asked.json()["oids"].clone();
                let wanted = wanted.as_array().unwrap();
                let found = objects.iter().filter(|o| wanted.contains(&o["oid"]));
                json!({ "objects": found.collect::<Vec<_>>(), "truncated": false })
            }
            "/objects/batch" => {
                let sent = asked.json()["objects"].clone();
                let sent = sent.as_array().unwrap().iter();
                let stored = sent.map(|o| json!({ "oid": o["oid"], "status": "stored" }));
                json!({ "results": stored.collect::<Vec<_>>() })
            }
            "/refs" => json!({ "refs": {} }),
            "/landed" => json!({ "landed": [] }),
            _ => return Some((404, "", "{}".into())),
        })
    }
}

fn pull(fake: &Fake, store: &ObjectStore) -> Result<Pulled, HubError> {
    fake.hub(None).pull(store, &PullOptions::default())
}

/// How far the hub was read, as it is kept.
fn cursors(store: &ObjectStore) -> Option<Json> {
    let raw = store.read_aux("sync-cursors.json").unwrap()?;
    Some(serde_json::from_slice(&raw).unwrap())
}

#[test]
fn every_attempt_is_signed_anew() {
    let key = generate_keypair().unwrap();
    let turns = Mutex::new(VecDeque::from([
        Some((429, "retry-after: 0\r\n", "{}".into())),
        Some((503, "retry-after: 0\r\n", "{}".into())),
        None,
    ]));
    let good = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/batch" => turns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| good(asked)),
        _ => good(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    store.put(&blob("a").into()).unwrap();
    let signer = Signer::new("human:a", key.private_key.clone()).unwrap();
    let pushed = fake.hub(Some(signer)).push(&store, &PushOptions::default());
    assert_eq!(pushed.unwrap().pushed, 1);

    let asked = fake.asked();
    let field = signed_field;
    let mut nonces: Vec<String> = asked.iter().map(|a| field(a, "nonce")).collect();
    nonces.sort();
    nonces.dedup();
    assert_eq!(nonces.len(), asked.len());
    let writes: Vec<_> = asked
        .iter()
        .filter(|a| a.is("POST /objects/batch"))
        .collect();
    assert_eq!(writes.len(), 4);
    for write in writes {
        let hash = sha256_hex(&write.body);
        assert_eq!(write.headers["avcs-content-sha256"], hash);
        let (ts, nonce) = (field(write, "ts"), field(write, "nonce"));
        let message = format!("POST\n/objects/batch\n{ts}\n{nonce}\n{hash}");
        assert!(verify_message(
            &key.public_key,
            &message,
            &field(write, "sig")
        ));
        let bound = format!("{message}\n/a/b");
        assert!(verify_message(
            &key.public_key,
            &bound,
            &field(write, "bsig")
        ));
    }
}

#[test]
fn a_hub_that_stays_busy_is_told_of() {
    let fake = Fake::new(|_| Some((429, "", r#"{"error":"later\u001b[2J"}"#.into())));
    let dir = Dir::new();
    let e = pull(&fake, &dir.store()).unwrap_err();
    let HubError::Status { status, reason, .. } = e else {
        panic!("{e}");
    };
    assert_eq!((status, reason.raw()), (429, "later\u{1b}[2J"));
    assert_eq!(
        reason.to_string(),
        r#"the hub sent this text: "later\u{1b}[2J""#
    );
    assert!(fake.asked().iter().filter(|a| a.is("GET /version")).count() == 4);
}

#[test]
fn a_token_is_for_reading_only() {
    let fake = Fake::new(holding(vec![blob("a")]));
    let (from, to) = (Dir::new(), Dir::new());
    from.store().put(&blob("b").into()).unwrap();
    let hub = fake.hub(None).with_token(Some("t-1"));
    hub.pull(&to.store(), &PullOptions::default()).unwrap();
    hub.push(&from.store(), &PushOptions::default()).unwrap();
    for asked in fake.asked() {
        let sent = asked.headers.get("authorization").map(String::as_str);
        let expected = (!asked.is("POST /objects/batch")).then_some("Bearer t-1");
        assert_eq!(sent, expected, "{} {}", asked.method, asked.path);
    }
}

#[test]
fn only_what_was_asked_for_and_is_what_its_oid_says_is_stored() {
    let (good, other) = (blob("good"), blob("other"));
    let mut wrong = blob("wrong");
    wrong["data"] = blob("right")["data"].clone();
    let mut evicted = blob("evicted");
    evicted["data"] = blob("[REDACTED]")["data"].clone();
    evicted["redacted"] = true.into();
    let named = vec![good.clone(), wrong.clone(), evicted.clone()];
    let base = holding(named.clone());
    let all = json!({ "objects": [good, wrong, evicted, other] });
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/fetch" => ok(all.clone()),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    for _ in 0..2 {
        let pulled = pull(&fake, &store).unwrap();
        assert_eq!(store.list_oids(None).unwrap(), [oid(&named[0])]);
        assert_eq!(pulled.unusable.first, [oid(&named[1])]);
        assert_eq!(pulled.missing.count, 0);
    }
    // What the hub owes is asked for again, though it is not named again.
    let fake = Fake::new(holding(Vec::new()));
    let before = store.read_aux("hub-pending.json").unwrap().unwrap();
    let before: Json = serde_json::from_slice(&before).unwrap();
    let owed = before.as_object().unwrap().values().next().unwrap();
    let moved = json!({ &fake.url: owed }).to_string();
    store
        .write_aux("hub-pending.json", moved.as_bytes())
        .unwrap();
    let pulled = pull(&fake, &store).unwrap();
    assert_eq!(pulled.missing.first, [oid(&named[1])]);
}

#[test]
fn an_answer_that_is_too_much_is_asked_for_in_parts() {
    let objects: Vec<Json> = (0..5).map(|n| blob(&n.to_string())).collect();
    let base = holding(objects.clone());
    let heavy = oid(&objects[2]).to_owned();
    let fake = Fake::new(move |asked| {
        let is_in = asked.path == "/objects/fetch" && asked.body.contains(&heavy);
        if is_in || asked.path == format!("/objects/{heavy}") {
            return Some((200, "", format!("[{}[]]", "[],".repeat(1_400_000))));
        }
        base(asked)
    });
    let dir = Dir::new();
    let store = dir.store();
    let pulled = pull(&fake, &store).unwrap();
    assert_eq!(pulled.pulled, 4);
    assert_eq!(pulled.unusable.first, [oid(&objects[2])]);
}

#[test]
fn an_answer_is_read_up_to_a_limit() {
    let base = holding(vec![blob("a")]);
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/refs" => ok(json!({ "refs": {}, "more": "x".repeat(9 << 20) })),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    let e = pull(&fake, &store).unwrap_err();
    assert!(matches!(e, HubError::Answer { .. }), "{e}");
    assert_eq!(cursors(&store), None);
}

#[test]
fn an_answer_that_is_cut_short_is_continued() {
    let objects: Vec<Json> = (0..7).map(|n| blob(&n.to_string())).collect();
    let base = holding(objects.clone());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/fetch" => {
            let wanted = asked.json()["oids"].clone();
            let wanted = wanted.as_array().unwrap();
            let mut found: Vec<_> = objects
                .iter()
                .filter(|o| wanted.contains(&o["oid"]))
                .collect();
            found.truncate(2);
            ok(json!({ "objects": found, "truncated": true }))
        }
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    assert_eq!(pull(&fake, &store).unwrap().pulled, 7);
    assert_eq!(cursors(&store).unwrap()[&fake.url], 7);
}

/// How a hub was asked, in order: what for, and with what kind of credential.
fn credentials(fake: &Fake) -> Vec<(String, String)> {
    let asked = fake.asked().into_iter().map(|asked| {
        let sent = asked.headers.get("authorization").map(String::as_str);
        let kind = sent.unwrap_or("none").split(' ').next().unwrap();
        let path = asked.path.split('?').next().unwrap();
        (format!("{} {path}", asked.method), kind.to_owned())
    });
    asked.collect()
}

/// A hub that takes only these kinds of credentials.
fn taking(kinds: &'static [&'static str]) -> Fake {
    let good = holding(vec![blob("a")]);
    Fake::new(move |asked| {
        let sent = asked.headers.get("authorization").map(String::as_str);
        let kind = sent.unwrap_or("none").split(' ').next().unwrap();
        match kinds.contains(&kind) {
            true => good(asked),
            false => Some((401, "", r#"{"error":"who"}"#.into())),
        }
    })
}

#[test]
fn a_read_is_signed_if_the_hub_does_not_take_the_token() {
    let key = generate_keypair().unwrap().private_key;
    let signer = || Some(Signer::new("agent:a", key.clone()).unwrap());
    let options = PullOptions::default();
    let both = |fake: &Fake| {
        let hub = fake.hub(signer()).with_token(Some("t-1"));
        hub.preferring_token()
    };

    // The token does, so nothing that reads is signed.
    let fake = taking(&["Bearer", "AVCS-Sig"]);
    both(&fake).pull(&Dir::new().store(), &options).unwrap();
    assert!(credentials(&fake).iter().all(|(_, kind)| kind == "Bearer"));

    // Only the signature does: the first request is made once with either, the others are signed.
    let fake = taking(&["AVCS-Sig"]);
    let dir = Dir::new();
    let store = dir.store();
    assert_eq!(both(&fake).pull(&store, &options).unwrap().pulled, 1);
    let asked = credentials(&fake);
    assert!(asked.iter().any(|(what, _)| what == "POST /objects/fetch"));
    assert_eq!(asked[0].0, asked[1].0);
    assert_eq!(asked[0].1, "Bearer");
    assert!(asked[1..].iter().all(|(_, kind)| kind == "AVCS-Sig"));
    // What writes never has the token.
    store.put(&blob("b").into()).unwrap();
    both(&fake).push(&store, &PushOptions::default()).unwrap();
    let mut asked = credentials(&fake).into_iter();
    assert!(asked.all(|(what, kind)| what != "POST /objects/batch" || kind == "AVCS-Sig"));

    // Neither does, or there is no key to sign with: the hub is not asked any further.
    let get = |kind: &str| ("GET /version".to_owned(), kind.to_owned());
    let version = |fake: &Fake| {
        let mut asked = credentials(fake);
        asked.retain(|(what, _)| what == "GET /version");
        asked
    };
    let refused = |hub: Hub| {
        let e = hub.pull(&Dir::new().store(), &options).unwrap_err();
        assert!(matches!(e, HubError::Status { status: 401, .. }), "{e}");
    };
    let fake = taking(&[]);
    refused(both(&fake));
    assert_eq!(version(&fake), [get("Bearer"), get("AVCS-Sig")]);
    let fake = taking(&["AVCS-Sig"]);
    refused(fake.hub(None).with_token(Some("t-1")));
    assert!(credentials(&fake).iter().all(|(_, kind)| kind == "Bearer"));
    assert_eq!(version(&fake), [get("Bearer")]);
    // Any other failure is not about who asks.
    for status in [400, 403, 404, 500] {
        let fake = Fake::new(move |_| Some((status, "", "{}".into())));
        let done = both(&fake).pull(&Dir::new().store(), &options);
        done.unwrap_err();
        assert!(credentials(&fake).iter().all(|(_, kind)| kind == "Bearer"));
    }
}

#[test]
fn a_read_stays_signed_when_the_hub_is_busy_after_it_refused_the_token() {
    let key = generate_keypair().unwrap().private_key;
    // Too many requests, or the connection is cut off.
    for busy in [Some((429, "retry-after: 0\r\n", "{}".into())), None] {
        let turns = Mutex::new(VecDeque::from([Some((401, "", "{}".into())), busy]));
        let good = holding(Vec::new());
        let fake = Fake::new(move |asked| {
            let turn = turns.lock().unwrap().pop_front();
            turn.unwrap_or_else(|| good(asked))
        });
        let hub = fake.hub(Some(Signer::new("agent:a", key.clone()).unwrap()));
        let hub = hub.with_token(Some("t-1")).preferring_token();
        assert!(hub.has_events().is_ok());
        let kinds = || -> Vec<String> {
            let asked = credentials(&fake).into_iter();
            asked.map(|(_, kind)| kind).collect()
        };
        assert_eq!(kinds(), ["Bearer", "AVCS-Sig", "AVCS-Sig"]);
        // The signature did in the end, so the token is not tried again.
        assert!(hub.has_events().is_ok());
        assert_eq!(kinds()[3..], ["AVCS-Sig"]);
    }
}

#[test]
fn a_refused_token_is_sent_again_if_the_signature_fails_too() {
    let key = generate_keypair().unwrap().private_key;
    let failures = [302, 400, 401, 403, 404, 429, 500, 503].map(Some);
    for failure in failures.into_iter().chain([None]) {
        let well = Arc::new(AtomicBool::new(false));
        let good = holding(Vec::new());
        let fake = Fake::new({
            let well = Arc::clone(&well);
            move |asked| {
                let signed = asked.headers["authorization"].starts_with("AVCS-Sig ");
                match (well.load(Ordering::SeqCst), signed) {
                    (true, false) => good(asked),
                    (false, true) => failure.map(|status| (status, "", "{}".into())),
                    _ => Some((401, "", "{}".into())),
                }
            }
        });
        let hub = fake.hub(Some(Signer::new("agent:a", key.clone()).unwrap()));
        let hub = hub.with_token(Some("t-1")).preferring_token();
        // Both are refused, each time beginning with the token.
        for _ in 0..2 {
            let before = credentials(&fake).len();
            let _ = hub.has_events();
            let asked = &credentials(&fake)[before..];
            assert!(asked.len() > 1, "{failure:?}");
            assert_eq!(asked[0].1, "Bearer", "{failure:?}");
            let mut others = asked[1..].iter();
            assert!(others.all(|(_, kind)| kind == "AVCS-Sig"), "{failure:?}");
        }
        // Now the hub takes the token, and only that.
        well.store(true, Ordering::SeqCst);
        let before = credentials(&fake).len();
        hub.pull(&Dir::new().store(), &PullOptions::default())
            .unwrap();
        let asked = &credentials(&fake)[before..];
        assert!(asked.iter().all(|(_, kind)| kind == "Bearer"), "{asked:?}");
    }
}

#[test]
fn a_signature_that_was_not_for_a_refused_token_changes_nothing() {
    let key = generate_keypair().unwrap().private_key;
    let fake = taking(&["Bearer", "AVCS-Sig"]);
    let hub = fake.hub(Some(Signer::new("agent:a", key).unwrap()));
    let hub = hub.with_token(Some("t-1")).preferring_token();
    let store = Dir::new();
    store.store().put(&blob("b").into()).unwrap();
    hub.push(&store.store(), &PushOptions::default()).unwrap();
    let asked = credentials(&fake);
    assert!(asked.contains(&("POST /objects/batch".into(), "AVCS-Sig".into())));
    hub.has_events().unwrap();
    assert_eq!(credentials(&fake).last().unwrap().1, "Bearer");
}

#[test]
fn a_hub_that_refused_the_token_is_not_sent_it_again() {
    let key = generate_keypair().unwrap().private_key;
    let with = |fake: &Fake, signer: bool| {
        let signer = signer.then(|| Signer::new("agent:a", key.clone()).unwrap());
        let hub = fake.hub(signer).with_token(Some("t-1"));
        hub.preferring_token()
    };
    // Each of these is one read, whatever the hub answers.
    let read = |hub: &Hub| assert!(hub.has_events().is_ok());
    let kinds = |fake: &Fake| -> Vec<String> {
        let asked = credentials(fake).into_iter();
        asked.map(|(_, kind)| kind).collect()
    };

    let fake = taking(&["AVCS-Sig"]);
    let hub = with(&fake, true);
    let clone = hub.clone();
    read(&hub);
    read(&hub);
    assert_eq!(kinds(&fake), ["Bearer", "AVCS-Sig", "AVCS-Sig"]);
    // A clone made before that knows it too.
    read(&clone);
    assert_eq!(kinds(&fake)[3..], ["AVCS-Sig"]);
    // It was about this token, and nothing else knows of it.
    read(&hub.with_token(Some("t-2")));
    assert_eq!(kinds(&fake)[4..], ["Bearer", "AVCS-Sig"]);
    read(&clone);
    assert_eq!(kinds(&fake)[6..], ["AVCS-Sig"]);
    read(&with(&fake, true));
    assert_eq!(kinds(&fake)[7..], ["Bearer", "AVCS-Sig"]);

    // Without a key to sign with there is only the token.
    let fake = taking(&["AVCS-Sig"]);
    let hub = with(&fake, false);
    read(&hub);
    read(&hub);
    assert_eq!(kinds(&fake), ["Bearer", "Bearer"]);
}

#[test]
fn a_token_is_sent_again_after_any_other_failure() {
    let key = generate_keypair().unwrap().private_key;
    for status in [400, 403, 404, 429, 500] {
        let fake = Fake::new(move |_| Some((status, "", "{}".into())));
        let hub = fake.hub(Some(Signer::new("agent:a", key.clone()).unwrap()));
        let hub = hub.with_token(Some("t-1")).preferring_token();
        hub.has_events().unwrap();
        let first = credentials(&fake).len();
        hub.has_events().unwrap();
        let asked = credentials(&fake);
        assert_eq!(asked.len(), 2 * first, "{status}");
        assert!(asked.iter().all(|(_, kind)| kind == "Bearer"), "{status}");
    }
}

/// A root, an admin that it appointed, and a blob that the admin redacted.
struct Governed {
    root: Keypair,
    admin: Keypair,
    blob: Json,
}

impl Governed {
    fn new() -> Self {
        Self {
            root: generate_keypair().unwrap(),
            admin: generate_keypair().unwrap(),
            blob: blob("content"),
        }
    }
    fn store(&self, dir: &Dir) -> ObjectStore {
        dir.store()
            .with_roots([PublicKey::from_pem(&self.root.public_key).unwrap()])
    }
    fn member(&self) -> Json {
        membership("human:a", &self.admin, "admin", Some(&self.root))
    }
    fn redaction(&self) -> Json {
        redaction(&self.blob, Some(&self.admin))
    }
    fn is_evicted(&self, store: &ObjectStore) -> bool {
        let stored = store.get(oid(&self.blob)).unwrap();
        stored.get("redacted").is_some()
    }
}

#[test]
fn redactions_are_applied_after_everything_came() {
    let g = Governed::new();
    let late = operation("a", &g.blob, json!({}));
    let base = holding(vec![
        g.member(),
        g.blob.clone(),
        g.redaction(),
        late.clone(),
    ]);
    let fails = Arc::new(Mutex::new(true));
    let still = Arc::clone(&fails);
    let fake = Fake::new(move |asked| {
        let fails = *still.lock().unwrap();
        // The redaction is in the last part.
        if fails && asked.path == "/objects/fetch" && asked.body.contains("operation_") {
            return Some((500, "", "{}".into()));
        }
        base(asked)
    });
    let dir = Dir::new();
    let store = g.store(&dir);
    store
        .put_many(&[
            g.member().into(),
            g.redaction().into(),
            g.blob.clone().into(),
        ])
        .unwrap();
    assert!(matches!(
        pull(&fake, &store),
        Err(HubError::Status { status: 500, .. })
    ));
    assert!(!g.is_evicted(&store));
    assert_eq!(cursors(&store), None);

    *fails.lock().unwrap() = false;
    assert_eq!(pull(&fake, &store).unwrap().redactions.applied, 1);
    assert!(g.is_evicted(&store));
    assert!(cursors(&store).is_some());
}

#[test]
fn a_pull_fails_if_redactions_cannot_be_applied() {
    let g = Governed::new();
    let fake = Fake::new(holding(vec![g.blob.clone(), g.redaction()]));
    let dir = Dir::new();
    let store = g.store(&dir);
    let member = store.put(&g.member().into()).unwrap();
    let hex = member.split_once('_').unwrap().1;
    let file = store
        .root()
        .join("objects")
        .join(&hex[..2])
        .join(format!("{member}.json"));
    std::fs::write(file, "damaged").unwrap();
    let e = pull(&fake, &store).unwrap_err();
    assert!(matches!(e, HubError::Redactions(_)), "{e}");
    assert_eq!(cursors(&store), None);
}

#[test]
fn copies_that_do_not_count_are_asked_for_again() {
    let g = Governed::new();
    let bare_member = membership("human:a", &g.admin, "admin", None);
    let bare_op = operation("a", &g.blob, json!({}));
    let op = {
        let mut op = bare_op.clone();
        op.as_object_mut().unwrap().remove("oid");
        object(op, Some(("human:a", &g.admin)))
    };
    let hub = vec![g.member(), g.redaction(), g.blob.clone(), op.clone()];
    let fake = Fake::new(holding(hub));
    let dir = Dir::new();
    let store = g.store(&dir);
    let here = [
        bare_member,
        redaction(&g.blob, None),
        g.blob.clone(),
        bare_op,
    ];
    store.put_many(&here.map(Value::from)).unwrap();
    assert_eq!(apply_redactions(&store).unwrap().applied, 0);
    let pulled = pull(&fake, &store).unwrap();
    assert_eq!((pulled.pulled, pulled.replaced), (0, 3));
    assert_eq!(pulled.redactions.applied, 1);
    assert!(pulled.redactions.refused.is_empty() && g.is_evicted(&store));
    assert_eq!(store.get(oid(&op)).unwrap(), Value::from(op));
}

/// An intent and a session, each without a signature, with one of an unknown key, and with the one of
/// `key`. The key is written in the signature.
fn older_copies(key: &Keypair) -> [[Json; 3]; 2] {
    let other = generate_keypair().unwrap();
    [
        json!({ "type": "intent", "title": "t", "owner": "human:x" }),
        json!({ "type": "session", "actor": { "kind": "human", "id": "human:x" } }),
    ]
    .map(|body| {
        [None, Some(&other), Some(key)]
            .map(|key| object(body.clone(), key.map(|key| (key.public_key.as_str(), key))))
    })
}

#[test]
fn a_signed_intent_or_session_is_taken_from_a_hub_for_one_that_is_not() {
    let g = Governed::new();
    for [none, unknown, right] in older_copies(&g.admin) {
        for (here, there, replaced) in [
            (&none, &right, 1),
            (&unknown, &right, 1),
            (&right, &none, 0),
            (&right, &unknown, 0),
            (&none, &none, 0),
        ] {
            let dir = Dir::new();
            let store = g.store(&dir);
            store.put(&g.member().into()).unwrap();
            store.put(&here.clone().into()).unwrap();
            let fake = Fake::new(holding(vec![g.member(), there.clone()]));
            assert_eq!(pull(&fake, &store).unwrap().replaced, replaced);
            let kept = if replaced == 1 { there } else { here };
            assert_eq!(store.get(oid(here)).unwrap(), Value::from(kept.clone()));
        }
        // Without a signature it comes like before, and is not asked for twice.
        let dir = Dir::new();
        let store = g.store(&dir);
        let fake = Fake::new(holding(vec![g.member(), none.clone()]));
        assert_eq!(pull(&fake, &store).unwrap().pulled, 2);
        assert_eq!(store.get(oid(&none)).unwrap(), Value::from(none.clone()));
        let asked = fake.asked();
        let asked = asked.iter().filter(|a| a.path == "/objects/fetch");
        assert_eq!(asked.filter(|a| a.body.contains(oid(&none))).count(), 1);
    }
}

#[test]
fn intents_and_sessions_are_asked_for_again_when_their_signer_becomes_a_member() {
    let g = Governed::new();
    for [_, unknown, right] in older_copies(&g.admin) {
        let dir = Dir::new();
        let store = g.store(&dir);
        store.put(&unknown.into()).unwrap();
        // The hub names only the membership anew.
        let base = holding(vec![g.member(), right.clone()]);
        let member = g.member();
        let fake = Fake::new(move |asked| match asked.path.starts_with("/sync") {
            true => ok(json!({ "oids": [member["oid"]], "cursor": 2 })),
            false => base(asked),
        });
        assert_eq!(pull(&fake, &store).unwrap().replaced, 1);
        assert_eq!(store.get(oid(&right)).unwrap(), Value::from(right));
    }
}

#[test]
fn a_hub_that_names_all_is_asked_again_for_intents_and_sessions_when_members_came() {
    let g = Governed::new();
    let other = generate_keypair().unwrap();
    for [none, unknown, right] in older_copies(&g.admin) {
        for here in [none, unknown] {
            let dir = Dir::new();
            let store = g.store(&dir);
            store.put(&g.member().into()).unwrap();
            store.put(&here.clone().into()).unwrap();
            let there = Arc::new(Mutex::new(vec![g.member(), here.clone()]));
            let objects = there.clone();
            let fake = Fake::new(move |asked| match asked.path.starts_with("/sync") {
                true => Some((404, "", "{}".into())),
                false => holding(objects.lock().unwrap().clone())(asked),
            });
            // It was never asked by these members.
            for _ in 0..2 {
                assert_eq!(pull(&fake, &store).unwrap().replaced, 0);
                assert_eq!(fetched(&fake).len(), 1);
            }
            there.lock().unwrap()[1] = right.clone();
            assert_eq!(pull(&fake, &store).unwrap().replaced, 0);
            assert_eq!(fetched(&fake).len(), 1);
            // One that is damaged is asked for each time.
            let hex = oid(&here).rsplit_once('_').unwrap().1;
            let shard = store.root().join("objects").join(&hex[..2]);
            let file = shard.join(format!("{}.json", oid(&here)));
            let raw = std::fs::read(&file).unwrap();
            std::fs::write(&file, [0xff]).unwrap();
            assert_eq!(pull(&fake, &store).unwrap().replaced, 1);
            assert_eq!(fetched(&fake).len(), 2);
            std::fs::write(&file, raw).unwrap();

            let member = membership("human:b", &other, "proposer", Some(&g.root));
            there.lock().unwrap().push(member);
            let done = pull(&fake, &store).unwrap();
            assert_eq!((done.pulled, done.replaced), (1, 1));
            assert_eq!(store.get(oid(&right)).unwrap(), Value::from(right.clone()));
        }
    }
}

#[test]
fn copies_are_asked_for_in_the_next_pull_if_one_ends_after_a_membership_came() {
    let g = Governed::new();
    for [_, unknown, right] in older_copies(&g.admin) {
        for has_sync in [true, false] {
            let dir = Dir::new();
            let store = g.store(&dir);
            store.put(&unknown.clone().into()).unwrap();
            let base = holding(vec![g.member(), right.clone()]);
            let (member, last) = (g.member(), oid(&right).to_owned());
            let fails = Arc::new(Mutex::new(true));
            let failing = fails.clone();
            let fake = Fake::new(move |asked| {
                if asked.path.starts_with("/sync") {
                    return match has_sync {
                        true => ok(json!({ "oids": [member["oid"]], "cursor": 2 })),
                        false => Some((404, "", "{}".into())),
                    };
                }
                let is_last = asked.path == "/objects/fetch" && asked.body.contains(&last);
                match is_last && *failing.lock().unwrap() {
                    true => Some((400, "", "{}".into())),
                    false => base(asked),
                }
            });
            pull(&fake, &store).unwrap_err();
            store.get(oid(&g.member())).unwrap();
            // Another command in between applies the redactions.
            avcs_hub::apply_due(&store).unwrap();
            *fails.lock().unwrap() = false;
            assert_eq!(pull(&fake, &store).unwrap().replaced, 1, "{has_sync}");
            assert_eq!(store.get(oid(&right)).unwrap(), Value::from(right.clone()));
            // After that it is as before.
            let n = fetched(&fake).len();
            pull(&fake, &store).unwrap();
            assert_eq!(fetched(&fake).len(), n);
        }
    }
}

/// A hub that names what was stored after a place, or all it has if not `has_sync`.
struct Log {
    fake: Fake,
    objects: Arc<Mutex<Vec<Json>>>,
    /// From which request on it fails, counting only those for objects.
    fails_from: Arc<Mutex<Option<usize>>>,
}

impl Log {
    fn new(has_sync: bool, objects: Vec<Json>) -> Self {
        let objects = Arc::new(Mutex::new(objects));
        let fails_from = Arc::new(Mutex::new(None));
        let (there, fails) = (objects.clone(), fails_from.clone());
        let fake = Fake::new(move |asked| {
            let there = there.lock().unwrap().clone();
            if let Some(since) = asked.path.strip_prefix("/sync?since=") {
                let since: usize = since.parse().unwrap();
                return match has_sync {
                    true => ok(json!({ "oids": oids(&there[since..]), "cursor": there.len() })),
                    false => Some((404, "", "{}".into())),
                };
            }
            if asked.path == "/objects/fetch"
                && let Some(left) = fails.lock().unwrap().as_mut()
            {
                if *left == 0 {
                    return Some((400, "", "{}".into()));
                }
                *left -= 1;
            }
            holding(there)(asked)
        });
        Self {
            fake,
            objects,
            fails_from,
        }
    }

    fn add(&self, obj: Json) {
        self.objects.lock().unwrap().push(obj);
    }

    /// Pull one object at a time, and end when the hub has given `n`.
    fn pull_only(&self, n: usize, store: &ObjectStore) {
        *self.fails_from.lock().unwrap() = Some(n);
        let options = PullOptions {
            at_once: 1,
            ..PullOptions::default()
        };
        self.fake.hub(None).pull(store, &options).unwrap_err();
        *self.fails_from.lock().unwrap() = None;
    }
}

/// Copies with the signature of an unknown key, and the same with that of `key`.
fn copies(key: &Keypair) -> Vec<[Json; 2]> {
    let other = generate_keypair().unwrap();
    let op = operation("a", &blob("content"), json!({}));
    let op = [&other, key].map(|key| {
        let mut op = op.clone();
        op.as_object_mut().unwrap().remove("oid");
        object(op, Some(("human:a", key)))
    });
    let older = older_copies(key).map(|[_, unknown, right]| [unknown, right]);
    older.into_iter().chain([op]).collect()
}

#[test]
fn a_hub_is_asked_for_better_copies_however_the_members_changed() {
    let g = Governed::new();
    let bare = membership("human:a", &g.admin, "admin", None);
    for [unknown, right] in copies(&g.admin) {
        for has_sync in [true, false] {
            for way in [
                "a root signed",
                "another hub",
                "put here",
                "another store",
                "cut off",
            ] {
                let what = format!("{way}, {has_sync}, {}", oid(&right));
                let (dir, from) = (Dir::new(), Dir::new());
                let store = g.store(&dir);
                store.put(&unknown.clone().into()).unwrap();
                let hub = Log::new(has_sync, vec![right.clone()]);
                if way == "a root signed" {
                    hub.add(bare.clone());
                }
                pull(&hub.fake, &store).unwrap();
                let kept = store.get(oid(&right)).unwrap();
                assert_eq!(kept, Value::from(unknown.clone()), "{what}");

                match way {
                    // The hub does not name it anew.
                    "a root signed" => hub.objects.lock().unwrap()[1] = g.member(),
                    "another hub" => {
                        hub.add(g.member());
                        hub.pull_only(1, &store);
                        let second = Log::new(has_sync, vec![g.member()]);
                        pull(&second.fake, &store).unwrap();
                    }
                    "put here" => drop(store.put(&g.member().into()).unwrap()),
                    "another store" => {
                        let other = from.store();
                        other.put(&g.member().into()).unwrap();
                        assert_eq!(pull_from_store(&store, &other).unwrap().copied, 1);
                    }
                    _ => {
                        hub.add(g.member());
                        hub.pull_only(1, &store);
                    }
                }
                store.get(oid(&bare)).unwrap();
                let kept = store.get(oid(&right)).unwrap();
                assert_eq!(kept, Value::from(unknown.clone()), "{what}");

                pull(&hub.fake, &store).unwrap();
                let kept = store.get(oid(&right)).unwrap();
                assert_eq!(kept, Value::from(right.clone()), "{what}");
                let n = fetched(&hub.fake).len();
                pull(&hub.fake, &store).unwrap();
                assert_eq!(fetched(&hub.fake).len(), n, "{what}");
            }
        }
    }
}

#[test]
fn a_hub_is_asked_for_better_copies_once_a_root_is_trusted() {
    let g = Governed::new();
    let [bare_intent, bare_session] = older_copies(&g.admin).map(|[none, _, right]| [none, right]);
    let all = copies(&g.admin)
        .into_iter()
        .chain([bare_intent, bare_session]);
    for [here, right] in all {
        for has_sync in [true, false] {
            // Also if the hub was asked by the same members before, and then the root was not
            // trusted for a while.
            for was_trusted in [true, false] {
                let dir = Dir::new();
                let hub = Log::new(has_sync, vec![g.member()]);
                if was_trusted {
                    pull(&hub.fake, &g.store(&dir)).unwrap();
                }
                let store = dir.store();
                store.put(&here.clone().into()).unwrap();
                hub.add(right.clone());
                pull(&hub.fake, &store).unwrap();
                let kept = store.get(oid(&right)).unwrap();
                assert_eq!(kept, Value::from(here.clone()));

                let store = g.store(&dir);
                pull(&hub.fake, &store).unwrap();
                let kept = store.get(oid(&right)).unwrap();
                assert_eq!(kept, Value::from(right.clone()), "{has_sync} {was_trusted}");
                let n = fetched(&hub.fake).len();
                pull(&hub.fake, &store).unwrap();
                assert_eq!(fetched(&hub.fake).len(), n);
            }
        }
    }
}

#[test]
fn a_member_that_comes_while_a_hub_is_asked_counts_for_the_next_pull() {
    let g = Governed::new();
    let first = generate_keypair().unwrap();
    let first = membership("human:b", &first, "admin", Some(&g.root));
    for [unknown, right] in copies(&g.admin) {
        for has_sync in [true, false] {
            let dir = Dir::new();
            let store = g.store(&dir);
            for obj in [&unknown, &first] {
                store.put(&obj.clone().into()).unwrap();
            }
            let (here, member, last) = (g.store(&dir), g.member(), oid(&right).to_owned());
            let (there, done) = (vec![right.clone()], AtomicUsize::new(0));
            let fake = Fake::new(move |asked| {
                if asked.path.starts_with("/sync") && !has_sync {
                    return Some((404, "", "{}".into()));
                }
                if asked.path.starts_with("/sync") && !asked.path.ends_with("=0") {
                    return ok(json!({ "oids": [], "cursor": 1 }));
                }
                let is_last = asked.path == "/objects/fetch" && asked.body.contains(&last);
                if is_last && done.fetch_add(1, Ordering::Relaxed) == 0 {
                    // Another command stores it, and this time the hub leaves out the copy.
                    here.put(&member.clone().into()).unwrap();
                    return ok(json!({ "objects": [], "truncated": false }));
                }
                holding(there.clone())(asked)
            });
            pull(&fake, &store).unwrap();
            let kept = store.get(oid(&right)).unwrap();
            assert_eq!(kept, Value::from(unknown.clone()));
            pull(&fake, &store).unwrap();
            let kept = store.get(oid(&right)).unwrap();
            assert_eq!(kept, Value::from(right.clone()), "{has_sync}");
        }
    }
}

#[test]
fn a_copy_that_something_else_stored_during_a_pull_is_asked_for_again() {
    let g = Governed::new();
    let last = blob("last");
    for [unknown, right] in copies(&g.admin) {
        for has_sync in [true, false] {
            let dir = Dir::new();
            let store = g.store(&dir);
            let (here, member) = (g.store(&dir), g.member());
            let (wanted, second) = (oid(&right).to_owned(), oid(&last).to_owned());
            let base = holding(vec![right.clone(), last.clone()]);
            let copy = unknown.clone();
            let fake = Fake::new(move |asked| {
                if asked.path.starts_with("/sync") {
                    return match (has_sync, asked.path.ends_with("=0")) {
                        (true, true) => base(asked),
                        (true, false) => ok(json!({ "oids": [], "cursor": 2 })),
                        (false, _) => Some((404, "", "{}".into())),
                    };
                }
                if asked.path == "/objects/fetch" {
                    // Another command stores these before the answer is here.
                    let other = match &asked.body {
                        body if body.contains(&wanted) => Some(&copy),
                        body if body.contains(&second) => Some(&member),
                        _ => None,
                    };
                    if let Some(obj) = other {
                        here.put(&obj.clone().into()).unwrap();
                    }
                }
                base(asked)
            });
            let options = PullOptions {
                at_once: 1,
                ..PullOptions::default()
            };
            let done = fake.hub(None).pull(&store, &options).unwrap();
            assert_eq!((done.pulled, done.replaced), (1, 1), "{has_sync}");
            let kept = store.get(oid(&right)).unwrap();
            assert_eq!(kept, Value::from(right.clone()), "{has_sync}");
            // What this pull stored itself is not asked for twice, nor is any of it later.
            let asked = fetched(&fake);
            let times = |oid: &str| asked.iter().flatten().filter(|o| *o == oid).count();
            assert_eq!((times(oid(&right)), times(oid(&last))), (2, 1));
            fake.hub(None).pull(&store, &options).unwrap();
            assert_eq!(fetched(&fake).len(), asked.len());
        }
    }
}

#[test]
fn a_copy_that_a_pull_stored_for_another_is_not_asked_for_again() {
    let g = Governed::new();
    for [none, unknown, _] in older_copies(&g.admin) {
        let dir = Dir::new();
        let (store, here) = (g.store(&dir), g.store(&dir));
        store.put(&g.member().into()).unwrap();
        let base = holding(vec![unknown.clone()]);
        let fake = Fake::new(move |asked| {
            if asked.path == "/objects/fetch" {
                here.put(&none.clone().into()).unwrap();
            }
            base(asked)
        });
        // Its signature does not count, but the hub has no other.
        assert_eq!(pull(&fake, &store).unwrap().replaced, 1);
        assert_eq!(fetched(&fake), [[oid(&unknown).to_owned()]]);
        assert_eq!(store.get(oid(&unknown)).unwrap(), Value::from(unknown));
    }
}

#[test]
fn a_signed_intent_or_session_is_taken_from_a_store_for_one_that_is_not() {
    let g = Governed::new();
    for [none, unknown, right] in older_copies(&g.admin) {
        for (here, there, is_better) in [
            (&none, &right, true),
            (&unknown, &right, true),
            (&right, &none, false),
            (&right, &unknown, false),
            (&none, &none, false),
        ] {
            let (from, to) = (Dir::new(), Dir::new());
            let (other, store) = (from.store(), g.store(&to));
            store.put(&g.member().into()).unwrap();
            store.put(&here.clone().into()).unwrap();
            other.put(&there.clone().into()).unwrap();
            for _ in 0..2 {
                let done = pull_from_store(&store, &other).unwrap();
                assert_eq!((done.copied, done.damaged.count), (0, 0));
                let kept = if is_better { there } else { here };
                assert_eq!(store.get(oid(here)).unwrap(), Value::from(kept.clone()));
            }
        }
        // What is not here comes without a signature, too.
        let (from, to) = (Dir::new(), Dir::new());
        let (other, store) = (from.store(), g.store(&to));
        other.put(&none.clone().into()).unwrap();
        assert_eq!(pull_from_store(&store, &other).unwrap().copied, 1);
        assert_eq!(store.get(oid(&none)).unwrap(), Value::from(none));
    }
}

#[test]
fn refs_have_to_name_what_they_are_for() {
    let policy = object(json!({ "type": "policy", "rules": [] }), None);
    let base = holding(vec![policy.clone(), blob("a")]);
    let refs = json!({ "refs": { "policy": policy["oid"], "head:main": policy["oid"],
        "view:main": policy["oid"], "protection:x": "../x", "head:y": blob("a")["oid"] } });
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/refs" => ok(refs.clone()),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    pull(&fake, &store).unwrap();
    let refs: Vec<_> = store.list_refs().unwrap().into_iter().collect();
    assert_eq!(refs, [("policy".to_owned(), oid(&policy).to_owned())]);
}

/// The oids that were sent, in this order.
fn sent(fake: &Fake) -> Vec<String> {
    let asked = fake.asked();
    let batches = asked.iter().filter(|a| a.is("POST /objects/batch"));
    let objects = batches.flat_map(|a| a.json()["objects"].as_array().unwrap().clone());
    objects.map(|o| oid(&o).to_owned()).collect()
}

fn ledger(store: &ObjectStore) -> Json {
    let raw = store.read_aux("pushed-ops.json").unwrap();
    raw.map_or(Json::Null, |raw| serde_json::from_slice(&raw).unwrap())
}

#[test]
fn private_operations_and_their_content_stay() {
    let fake = Fake::new(holding(Vec::new()));
    let dir = Dir::new();
    let store = dir.store();
    let (secret, shared) = (blob("secret"), blob("shared"));
    let mine = operation("a", &secret, json!({ "private": true }));
    let mine_too = operation("b", &shared, json!({ "private": true }));
    let public = operation("b", &shared, json!({}));
    let mut evicted = blob("gone");
    evicted["redacted"] = true.into();
    evicted["data"] = "".into();
    for obj in [&secret, &shared, &mine, &mine_too, &public] {
        store.put(&obj.clone().into()).unwrap();
    }
    store
        .overwrite_at(oid(&evicted), &evicted.clone().into())
        .unwrap();
    let pushed = fake
        .hub(None)
        .push(&store, &PushOptions::default())
        .unwrap();
    assert_eq!((pushed.pushed, pushed.private, pushed.evicted), (2, 1, 1));
    assert_eq!(sent(&fake), [oid(&shared), oid(&public)]);
    assert_eq!(ledger(&store), json!({ oid(&public): [&fake.url] }));
}

#[test]
fn a_private_operation_that_the_hub_names_keeps_its_content_here() {
    let secret = blob("secret");
    let mine = operation("a", &secret, json!({ "private": true }));
    let base = holding(Vec::new());
    let named = json!([oid(&mine)]);
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/have" => ok(named.clone()),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    for obj in [&secret, &mine] {
        store.put(&obj.clone().into()).unwrap();
    }
    let pushed = fake.hub(None).push(&store, &PushOptions::default());
    let pushed = pushed.unwrap();
    assert_eq!((pushed.pushed, pushed.private), (0, 1));
    assert!(sent(&fake).is_empty());
}

#[test]
fn content_that_only_an_unreadable_operation_may_name_stays() {
    let (unclear, shared, noted) = (blob("unclear"), blob("shared"), blob("noted"));
    let broken = operation("a", &unclear, json!({ "private": true }));
    let public = operation("b", &shared, json!({}));
    let note = object(json!({ "type": "evidence", "logs": [oid(&noted)] }), None);
    let dir = Dir::new();
    let store = dir.store();
    for obj in [&unclear, &shared, &noted, &public, &note] {
        store.put(&obj.clone().into()).unwrap();
    }
    // It has lost that it is private.
    let mut other = broken.clone();
    other.as_object_mut().unwrap().remove("private");
    store.overwrite_at(oid(&broken), &other.into()).unwrap();

    let fake = Fake::new(holding(Vec::new()));
    let pushed = fake.hub(None).push(&store, &PushOptions::default());
    let pushed = pushed.unwrap();
    assert_eq!((pushed.unclear, pushed.damaged.count), (1, 1));
    let sent = sent(&fake);
    assert!(!sent.iter().any(|o| o == oid(&unclear)), "{sent:?}");
    for obj in [&shared, &noted, &public, &note] {
        assert!(sent.iter().any(|o| o == oid(obj)), "{sent:?}");
    }
}

#[test]
fn a_hub_that_does_not_take_the_landed_workspaces_is_told_of() {
    for (status, headers, asked) in [(413, "", 1), (503, "Retry-After: 0\r\n", 4)] {
        let base = holding(Vec::new());
        let fake = Fake::new(move |asked| match asked.path.as_str() {
            "/landed" => Some((status, headers, r#"{"error":"no"}"#.into())),
            _ => base(asked),
        });
        let dir = Dir::new();
        let store = dir.store();
        let names = blob(r#"["w"]"#);
        store.put(&names.clone().into()).unwrap();
        store.set_ref("workspaces.landed", oid(&names)).unwrap();
        let pushed = fake.hub(None).push(&store, &PushOptions::default());
        let why = pushed.unwrap().landed.unwrap();
        assert!(why.contains(&status.to_string()), "{why}");
        let told = fake.asked();
        let told = told.iter().filter(|a| a.is("POST /landed"));
        assert_eq!(told.count(), asked);
    }
}

#[test]
fn a_pull_from_a_store_leaves_what_is_private_there() {
    let (secret, shared) = (blob("secret"), blob("shared"));
    let mine = operation("a", &secret, json!({ "private": true }));
    let public = operation("b", &shared, json!({}));
    let (from, to) = (Dir::new(), Dir::new());
    let (other, store) = (from.store(), to.store());
    for obj in [&secret, &shared, &mine, &public] {
        other.put(&obj.clone().into()).unwrap();
    }
    let done = pull_from_store(&store, &other).unwrap();
    assert_eq!((done.copied, done.private), (2, 1));
    let mut here = store.list_oids(None).unwrap();
    here.sort();
    let mut meant = oids(&[shared, public.clone()])
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    meant.sort();
    assert_eq!(here, meant);
    assert_eq!(store.read_entity_index("file:b").unwrap(), [oid(&public)]);
    assert_eq!(pull_from_store(&store, &other).unwrap().copied, 0);
}

#[test]
fn redactions_that_a_pull_has_left_are_applied_before_anything_is_shown() {
    let (root, admin) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let secret = blob("secret");
    let objects = vec![
        secret.clone(),
        membership("human:a", &admin, "admin", Some(&root)),
        redaction(&secret, Some(&admin)),
    ];
    let fake = Fake::new(holding(objects));
    let dir = Dir::new();
    let is_evicted = |store: &ObjectStore| {
        let blob = store.get(oid(&secret)).unwrap();
        blob.get("redacted").is_some()
    };
    // Without a root key nobody can tell that the redaction counts.
    let store = dir.store();
    pull(&fake, &store).unwrap();
    apply_due(&store).unwrap();
    assert!(!is_evicted(&store));
    let key = PublicKey::from_pem(&root.public_key).unwrap();
    let store = dir.store().with_roots([key]);
    apply_due(&store).unwrap();
    assert!(is_evicted(&store));
    assert!(!store.root().join("redactions-due").exists());
}

#[test]
fn what_a_hub_may_have_is_written_down() {
    let op = operation("a", &blob("a"), json!({}));
    let cases: [(Said, bool); 5] = [
        (Some((500, "", "{}".into())), true),
        (ok(json!({ "results": [] })), true),
        (None, true),
        (Some((401, "", "{}".into())), false),
        (Some((403, "", "{}".into())), false),
    ];
    for (said, is_kept) in cases {
        let base = holding(Vec::new());
        let what = format!("{said:?}");
        let fake = Fake::new(move |asked| match asked.path.as_str() {
            "/objects/batch" => said.clone(),
            _ => base(asked),
        });
        let dir = Dir::new();
        let store = dir.store();
        store.put(&op.clone().into()).unwrap();
        let pushed = fake.hub(None).push(&store, &PushOptions::default());
        assert_eq!(pushed.is_ok(), what.contains("403"), "{what}");
        assert_eq!(ledger(&store) != Json::Null, is_kept, "{what}");
    }
}

#[test]
fn a_request_that_is_too_large_is_sent_in_parts() {
    let base = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/batch" if asked.json()["objects"].as_array().unwrap().len() > 2 => {
            Some((413, "", "{}".into()))
        }
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    for n in 0..7 {
        store.put(&blob(&n.to_string()).into()).unwrap();
    }
    let pushed = fake
        .hub(None)
        .push(&store, &PushOptions::default())
        .unwrap();
    assert_eq!(pushed.pushed, 7);
}

#[test]
fn a_hub_without_batches_gets_and_gives_one_at_a_time() {
    let there = blob("there");
    let base = holding(vec![there.clone()]);
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/version" | "/objects/fetch" | "/objects/batch" | "/sync?since=0" => {
            Some((404, "", "{}".into()))
        }
        path if path == format!("/objects/{}", oid(&there)) => ok(there.clone()),
        "/objects" if asked.body.contains("operation") => {
            Some((403, "", r#"{"error":"no"}"#.into()))
        }
        "/objects" => ok(json!({})),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    let mine = blob("mine");
    store.put(&mine.clone().into()).unwrap();
    store.put(&operation("a", &mine, json!({})).into()).unwrap();
    assert_eq!(pull(&fake, &store).unwrap().pulled, 1);
    let pushed = fake
        .hub(None)
        .push(&store, &PushOptions::default())
        .unwrap();
    assert_eq!((pushed.pushed, pushed.refused.count), (1, 1));
    assert_eq!(pushed.refused.first[0].reason.raw(), "no");
    assert_eq!(ledger(&store), Json::Null);
}

/// A record that a server made and signed with `key`: its key the first time, or after `prev` for
/// the same key once more.
fn server_key(prev: Option<&Json>, key: &Keypair) -> Json {
    let id = &sha256_hex("id")[..32];
    let mut record = json!({
        "type": "server_key", "step": "first", "prev": null, "publicKey": key.public_key,
        "uses": ["commit"], "serverKeyOid": null, "by": null, "nonce": id, "repoId": id,
        "createdAt": "2026-12-29T00:00:00.000Z",
    });
    if let Some(prev) = prev {
        let commit = "1".repeat(64);
        let through = format!("commit_{}", &commit[..32]);
        record["step"] = json!("switch");
        record["prev"] = prev["oid"].clone();
        record["serverKeyOid"] = prev["oid"].clone();
        record["throughCommit"] = json!({ "oid": through, "digest": commit });
        let value = Value::from(prev.clone());
        let digest = compute_digest("server_key", value.as_obj().unwrap()).unwrap();
        record["refs"] = json!({ through: commit, oid(prev): digest });
    }
    signed_record(record, key)
}

/// The end of the use of the key in `prev`.
fn withdraw(prev: &Json, key: &Keypair) -> Json {
    let mut record = server_key(Some(prev), key);
    record["step"] = json!("withdraw");
    for name in ["publicKey", "uses", "throughCommit", "oid", "sig"] {
        record.as_object_mut().unwrap().remove(name);
    }
    let prev = oid(prev);
    record["refs"] = json!({ prev: record["refs"][prev] });
    signed_record(record, key)
}

fn signed_record(mut record: Json, key: &Keypair) -> Json {
    let value = Value::from(record.clone());
    let kind = value.str_field("type").unwrap();
    let text = signed_text(kind, value.as_obj().unwrap()).unwrap();
    record["sig"] = json!(sign_message(&key.private_key, &text).unwrap());
    record["oid"] = json!(oid_of(&record));
    record
}

/// `n` records with the key of a server, each after the one before it, and one that ends the last.
fn row_of_keys(n: usize) -> Vec<Json> {
    let key = generate_keypair().unwrap();
    let mut row = vec![server_key(None, &key)];
    while row.len() < n {
        row.push(server_key(row.last(), &key));
    }
    row.push(withdraw(row.last().unwrap(), &key));
    row
}

/// Put a copy of `record` with a wrong signature in its place, as earlier versions stored it,
/// without a look.
fn write_wrong_copy(store: &ObjectStore, record: &Json) {
    let mut wrong = record.clone();
    wrong["sig"] = json!("x");
    write_copy(store, &wrong);
}

/// Put `record` in its place without a look.
fn write_copy(store: &ObjectStore, record: &Json) {
    let hex = oid(record).rsplit_once('_').unwrap().1;
    let shard = store.root().join("objects").join(&hex[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    let raw = avcs_core::encode_cbor(&record.clone().into()).unwrap();
    std::fs::write(shard.join(format!("{}.json", oid(record))), raw).unwrap();
}

/// The place in `row` of each of `oids` that is in it.
fn places(row: &[Json], oids: &[String]) -> Vec<usize> {
    let place = |sent: &String| row.iter().position(|r| oid(r) == sent);
    oids.iter().filter_map(place).collect()
}

#[test]
fn records_are_taken_from_a_hub_in_any_order() {
    let row = row_of_keys(6);
    let all: Vec<Json> = row.iter().rev().cloned().collect();
    let fake = Fake::new(holding(all));
    let dir = Dir::new();
    let store = dir.store();
    let options = PullOptions {
        at_once: 2,
        ..PullOptions::default()
    };
    let done = fake.hub(None).pull(&store, &options).unwrap();
    assert_eq!(done.pulled, row.len());
    assert!(done.unchecked.is_empty() && done.unusable.is_empty() && done.missing.is_empty());
    for record in &row {
        store.get(oid(record)).unwrap();
    }
}

/// What was asked for in each request for objects.
fn fetched(fake: &Fake) -> Vec<Vec<String>> {
    let asked = fake.asked().into_iter();
    asked
        .filter(|a| a.is("POST /objects/fetch"))
        .map(|a| serde_json::from_value(a.json()["oids"].clone()).unwrap())
        .collect()
}

#[test]
fn a_long_row_of_records_is_asked_for_twice_at_most() {
    for (n, at_once) in [(1000, 512), (200, 16)] {
        let mut all = row_of_keys(n);
        // The order of a hub that lists its objects by oid.
        all.sort_by(|a, b| oid(a).cmp(oid(b)));
        let fake = Fake::new(holding(all.clone()));
        let dir = Dir::new();
        let store = dir.store();
        let options = PullOptions {
            at_once,
            ..PullOptions::default()
        };
        let done = fake.hub(None).pull(&store, &options).unwrap();
        assert_eq!((done.pulled, done.unchecked.count), (all.len(), 0));
        assert!(done.unusable.is_empty() && done.missing.is_empty());

        let requests = fetched(&fake);
        let records: usize = requests.iter().map(Vec::len).sum();
        println!("{n} records: {} requests for {records}", requests.len());
        assert!(requests.len() <= 2 * all.len().div_ceil(at_once));
        let mut times = HashMap::new();
        for oid in requests.into_iter().flatten() {
            *times.entry(oid).or_insert(0) += 1;
        }
        assert!(times.values().all(|n| *n <= 2));
    }
}

#[test]
fn only_what_can_be_stored_now_is_asked_for_a_second_time() {
    let (row, other) = (row_of_keys(4), row_of_keys(2));
    // The first record of the other row is not there, so nothing helps the rest of that.
    let rest = &other[1..];
    let all: Vec<Json> = row.iter().rev().chain(rest).cloned().collect();
    let fake = Fake::new(holding(all));
    let dir = Dir::new();
    let options = PullOptions {
        at_once: 1,
        ..PullOptions::default()
    };
    let done = fake.hub(None).pull(&dir.store(), &options).unwrap();
    assert_eq!((done.pulled, done.unchecked.count), (row.len(), rest.len()));
    let asked: Vec<String> = fetched(&fake).concat();
    let (first, second) = asked.split_at(row.len() + rest.len());
    assert_eq!(places(&other, first).len(), rest.len());
    // Each after the one that it needs.
    let expected: Vec<&str> = row[1..].iter().map(oid).collect();
    assert_eq!(second, expected);
}

#[test]
fn a_better_copy_of_a_key_helps_what_needs_it_by_way_of_others() {
    let row = row_of_keys(3);
    let dir = Dir::new();
    let here: Vec<Value> = row[..2].iter().cloned().map(Value::from).collect();
    dir.store().put_many(&here).unwrap();
    // The signature of the first one is lost; the second, which needs it, is as it was.
    write_wrong_copy(&dir.store(), &row[0]);
    let fake = Fake::new(holding(row.iter().rev().cloned().collect()));
    let options = PullOptions {
        again: vec![oid(&row[0]).to_owned()],
        ..PullOptions::default()
    };
    let store = dir.store();
    let done = fake.hub(None).pull(&store, &options).unwrap();
    assert_eq!((done.pulled, done.replaced), (row.len() - 2, 1));
    assert!(done.unchecked.is_empty() && done.missing.is_empty());
    for record in &row {
        assert_eq!(store.get(oid(record)).unwrap(), Value::from(record.clone()));
    }
    // What waited was asked for in the order of what it needs.
    let asked = fetched(&fake).pop().unwrap();
    assert_eq!(places(&row, &asked), (2..row.len()).collect::<Vec<_>>());
}

#[test]
fn records_that_come_in_another_order_are_asked_for_again_up_to_a_limit() {
    let row = row_of_keys(59);
    let by_oid: HashMap<String, Json> = row
        .iter()
        .map(|record| (oid(record).to_owned(), record.clone()))
        .collect();
    let base = holding(row.clone());
    // One at a time, and the last one first.
    let fake = Fake::new(move |asked| {
        if !asked.is("POST /objects/fetch") {
            return base(asked);
        }
        let wanted: Vec<String> = serde_json::from_value(asked.json()["oids"].clone()).unwrap();
        let last = &by_oid[wanted.last().unwrap()];
        ok(json!({ "objects": [last], "truncated": wanted.len() > 1 }))
    });
    let dir = Dir::new();
    let store = dir.store().without_fsync();
    let (mut pulled, mut requests) = (0, 0);
    for _ in 0..2 {
        let left = row.len() - pulled;
        let done = pull(&fake, &store).unwrap();
        assert!(done.pulled > 0 && done.unusable.is_empty() && done.missing.is_empty());
        pulled += done.pulled;
        // The rest is told of, and is asked for by the next pull.
        assert_eq!(done.unchecked.count, row.len() - pulled);
        let so_far = fetched(&fake).len();
        assert!(
            so_far - requests <= 5 * left,
            "{} requests",
            so_far - requests
        );
        requests = so_far;
    }
}

#[test]
fn what_others_are_checked_with_is_asked_for_first() {
    let key = generate_keypair().unwrap();
    let text = blob("a");
    let all = vec![
        redaction(&text, None),
        text,
        server_key(None, &key),
        membership("human:a", &key, "admin", None),
    ];
    let fake = Fake::new(holding(all));
    let dir = Dir::new();
    let options = PullOptions {
        at_once: 1,
        ..PullOptions::default()
    };
    fake.hub(None).pull(&dir.store(), &options).unwrap();
    let asked = fetched(&fake).concat();
    let kinds: Vec<&str> = asked[..4]
        .iter()
        .map(|oid| oid.rsplit_once('_').unwrap().0)
        .collect();
    assert_eq!(kinds, ["membership", "server_key", "blob", "redaction"]);
}

/// What a hub that keeps to the order of a request answers: at most `most` objects at once.
fn in_order(objects: Vec<Json>, most: usize) -> impl Fn(&Asked) -> Said + Send + Sync {
    let by_oid: HashMap<String, Json> = objects
        .iter()
        .map(|object| (oid(object).to_owned(), object.clone()))
        .collect();
    let base = holding(objects);
    move |asked| {
        if !asked.is("POST /objects/fetch") {
            return base(asked);
        }
        let wanted: Vec<String> = serde_json::from_value(asked.json()["oids"].clone()).unwrap();
        let given: Vec<&Json> = wanted.iter().take(most).map(|oid| &by_oid[oid]).collect();
        ok(json!({ "objects": given, "truncated": wanted.len() > most }))
    }
}

/// Lists of the keys of owners, each after the one before it, with what approved it: `n` after the
/// first one.
fn row_of_lists(n: usize) -> Vec<Json> {
    let id = &sha256_hex("id")[..32];
    let scope = json!({ "serverId": id, "account": id });
    let mut owners = [(); 2].map(|()| generate_keypair().unwrap());
    owners.sort_by(|a, b| a.public_key.cmp(&b.public_key));
    let keys = owners.each_ref().map(|key| {
        json!({
            "id": sha256_hex(&key.public_key), "kind": "backup", "alg": "Ed25519",
            "publicKey": key.public_key,
        })
    });
    // With its oid, and the hashes of what it names.
    let record = |mut record: Json, named: &[&Json]| {
        let refs = named.iter().map(|named| {
            let value = Value::from((*named).clone());
            let kind = value.str_field("type").unwrap();
            let digest = compute_digest(kind, value.as_obj().unwrap()).unwrap();
            (oid(named).to_owned(), json!(digest))
        });
        if !named.is_empty() {
            record["refs"] = Json::Object(refs.collect());
        }
        record["oid"] = json!(oid_of(&record));
        record
    };
    let mut all: Vec<Json> = Vec::new();
    for seq in 0..=n {
        let prev = all.last().cloned();
        let before: Vec<&Json> = prev.iter().collect();
        let prev_oid = prev.as_ref().map(oid);
        let mut params = json!({ "keys": keys });
        if prev.is_none() {
            params["place"] = json!("separate");
        }
        let asked = json!({
            "type": "owner_request", "scope": scope, "params": params, "listOid": prev_oid,
            "kind": if prev.is_none() { "register" } else { "owner_keys" },
            "nonce": id, "createdAt": "2026-12-29T00:00:00.000Z", "by": null,
        });
        let asked = record(asked, &before);
        let digest = {
            let value = Value::from(asked.clone());
            compute_digest("owner_request", value.as_obj().unwrap()).unwrap()
        };
        let text = format!("avcs/2:owner_approval:https://a.example:{digest}");
        // The first one takes all of them.
        let by = &owners[..if prev.is_none() { 2 } else { 1 }];
        let mut approvals: Vec<Json> = by
            .iter()
            .map(|key| {
                let approval = json!({
                    "type": "owner_approval", "requestOid": oid(&asked), "requestDigest": digest,
                    "keyId": sha256_hex(&key.public_key), "alg": "Ed25519",
                    "origin": "https://a.example",
                    "signature": sign_message(&key.private_key, &text).unwrap(),
                });
                record(approval, &[&asked])
            })
            .collect();
        approvals.sort_by(|a, b| oid(a).cmp(oid(b)));
        let list = json!({
            "type": "owner_list", "scope": scope, "seq": seq, "prev": prev_oid, "keys": keys,
            "place": "separate", "approvals": oids(&approvals),
        });
        let named: Vec<&Json> = approvals.iter().chain(&prev).collect();
        let list = record(list, &named);
        all.push(asked);
        all.extend(approvals);
        all.push(list);
    }
    all
}

#[test]
fn a_long_row_of_lists_of_owners_comes_in_one_pull() {
    let row = row_of_lists(100);
    let mut all = row.clone();
    all.sort_by(|a, b| oid(a).cmp(oid(b)));
    let fake = Fake::new(in_order(all, 100));
    let dir = Dir::new();
    let store = dir.store().without_fsync();
    let done = pull(&fake, &store).unwrap();
    assert_eq!((done.pulled, done.unchecked.count), (row.len(), 0));
    assert!(done.unusable.is_empty() && done.missing.is_empty());
    for record in &row {
        store.get(oid(record)).unwrap();
    }
}

#[test]
fn what_is_checked_with_many_keys_is_asked_for_once() {
    let key = generate_keypair().unwrap();
    let mut keys = vec![server_key(None, &key)];
    while keys.len() < 20 {
        keys.push(server_key(keys.last(), &key));
    }
    let id = &sha256_hex("id")[..32];
    // One that each of the keys signed.
    let signed: Vec<Json> = keys
        .iter()
        .map(|by| {
            let value = Value::from(by.clone());
            let digest = compute_digest("server_key", value.as_obj().unwrap()).unwrap();
            let change = "2".repeat(64);
            let change_oid = format!("change_{}", &change[..32]);
            let record = json!({
                "type": "test_change", "changeOid": change_oid, "matchedBy": ["tests/"],
                "items": [{
                    "path": "t", "kind": "deleted", "before": oid(&blob("a")), "after": null,
                }],
                "serverKeyOid": oid(by), "by": null, "repoId": id,
                "refs": { oid(by): digest, change_oid: change },
                "createdAt": "2026-12-29T00:00:00.000Z",
            });
            signed_record(record, &key)
        })
        .collect();
    let mut all = [&keys[..], &signed].concat();
    all.sort_by(|a, b| oid(a).cmp(oid(b)));
    // In one request, in many, and without any for many objects.
    for (at_once, batch) in [(100, true), (8, true), (100, false)] {
        let by_path: HashMap<String, Json> = all
            .iter()
            .map(|object| (format!("/objects/{}", oid(object)), object.clone()))
            .collect();
        let base = in_order(all.clone(), at_once);
        let fake = Fake::new(move |asked| match by_path.get(&asked.path) {
            Some(object) => ok(object.clone()),
            None if asked.path == "/version" => ok(json!({ "batch": batch })),
            None => base(asked),
        });
        let dir = Dir::new();
        let options = PullOptions {
            at_once,
            ..PullOptions::default()
        };
        let store = dir.store().without_fsync();
        let done = fake.hub(None).pull(&store, &options).unwrap();
        assert_eq!((done.pulled, done.unchecked.count), (all.len(), 0));
        let one = fake.asked().into_iter().filter_map(|asked| {
            let oid = asked.path.strip_prefix("/objects/")?;
            (oid != "fetch").then(|| oid.to_owned())
        });
        let asked = [fetched(&fake).concat(), one.collect()].concat();
        let times = |object: &Json| asked.iter().filter(|asked| *asked == oid(object)).count();
        assert!(signed.iter().all(|record| times(record) == 1), "{at_once}");
        assert!(keys.iter().all(|record| times(record) <= 2), "{at_once}");
    }
}

#[test]
fn a_record_whose_key_does_not_come_is_asked_for_again() {
    let row = row_of_keys(2);
    // Without the first one.
    let (first, rest) = row.split_first().unwrap();
    let dir = Dir::new();
    let store = dir.store();
    let fake = Fake::new(holding(rest.to_vec()));
    for _ in 0..2 {
        let done = pull(&fake, &store).unwrap();
        assert_eq!((done.pulled, done.unchecked.count), (0, rest.len()));
        assert!(done.unusable.is_empty() && done.missing.is_empty());
    }
    let fetched = fake.asked();
    let fetched = fetched.iter().filter(|a| a.is("POST /objects/fetch"));
    // Once in each pull, as nothing came that could have helped.
    assert_eq!(fetched.count(), 2);
    let pending = || {
        let raw = store.read_aux("hub-pending.json").unwrap()?;
        let all: Json = serde_json::from_slice(&raw).unwrap();
        Some(all.as_object().unwrap().values().next()?.as_array()?.len())
    };
    assert_eq!(pending(), Some(rest.len()));
    // Now it is here from elsewhere.
    store.put(&first.clone().into()).unwrap();
    let done = pull(&fake, &store).unwrap();
    assert_eq!((done.pulled, done.unchecked.count), (rest.len(), 0));
    assert_eq!(pending(), None);
}

/// A key of a server that needs a newer version but is signed right, so it is stored, and `n`
/// records after it, each of which needs the one before it. Only a newer version can check those.
fn row_for_a_newer_version(n: usize) -> (Json, Vec<Json>) {
    let key = generate_keypair().unwrap();
    let mut first = server_key(None, &key);
    first["must"] = json!(["x"]);
    let first = signed_record(first, &key);
    let mut rest = vec![server_key(Some(&first), &key)];
    while rest.len() < n {
        rest.push(server_key(rest.last(), &key));
    }
    (first, rest)
}

fn sorted_oids(objects: &[Json]) -> Vec<String> {
    let mut oids: Vec<String> = objects.iter().map(|o| oid(o).to_owned()).collect();
    oids.sort();
    oids
}

#[test]
fn what_needs_a_newer_version_is_told_of_and_asked_for_again_from_a_hub() {
    let (first, rest) = row_for_a_newer_version(3);
    let all = [vec![first.clone()], rest.clone()].concat();
    // However many come at once, and in either order.
    for at_once in [1, 2, 512] {
        for backwards in [false, true] {
            let mut all = all.clone();
            if backwards {
                all.reverse();
            }
            let base = holding(all.clone());
            // After the first time the hub names nothing, as nothing is new there.
            let fake = Fake::new(move |asked| match asked.path.as_str() {
                "/sync?since=4" => ok(json!({ "oids": [], "cursor": 4 })),
                _ => base(asked),
            });
            let dir = Dir::new();
            let options = PullOptions {
                at_once,
                ..PullOptions::default()
            };
            for pulled in [1, 0, 0] {
                let before = fetched(&fake).len();
                let store = dir.store();
                let done = fake.hub(None).pull(&store, &options).unwrap();
                assert_eq!(done.pulled, pulled);
                assert_eq!(done.needs_newer.first, sorted_oids(&rest), "{at_once}");
                assert!(done.unusable.is_empty() && done.unchecked.is_empty());
                assert!(done.missing.is_empty());
                assert_eq!(cursors(&store).unwrap().as_object().unwrap().len(), 1);
                let asked = fetched(&fake).split_off(before).concat();
                assert!(rest.iter().all(|r| asked.iter().any(|o| o == oid(r))));
            }
        }
    }
}

#[test]
fn what_needs_a_newer_version_is_told_of_when_it_is_in_another_store() {
    let (first, rest) = row_for_a_newer_version(150);
    let (from, to) = (Dir::new(), Dir::new());
    from.store().put(&first.clone().into()).unwrap();
    for record in &rest {
        write_copy(&from.store(), record);
    }
    // These are more than are taken at once, so some come after what they need.
    let (other, store) = (from.store(), to.store().without_fsync());
    for copied in [1, 0] {
        let done = pull_from_store(&store, &other).unwrap();
        assert_eq!((done.copied, done.replaced), (copied, 0));
        assert_eq!(done.needs_newer.count, rest.len());
        assert!(done.damaged.is_empty() && done.unchecked.is_empty());
    }
}

#[test]
fn what_is_wrong_or_waits_is_not_said_to_need_a_newer_version() {
    let key = generate_keypair().unwrap();
    let first = server_key(None, &key);
    let mut wrong = server_key(Some(&first), &key);
    // It names something that is not known here, but the key is, and did not sign it.
    wrong["must"] = json!(["x"]);
    let wrong = signed_record(wrong, &generate_keypair().unwrap());
    let waits = row_of_keys(2).split_off(1);
    let all = [vec![first.clone(), wrong.clone()], waits.clone()].concat();
    let dir = Dir::new();
    let done = pull(&Fake::new(holding(all.clone())), &dir.store()).unwrap();
    assert_eq!((done.pulled, done.needs_newer.count), (1, 0));
    assert_eq!(done.unusable.first, [oid(&wrong)]);
    assert_eq!(done.unchecked.first, sorted_oids(&waits));

    let (from, to) = (Dir::new(), Dir::new());
    for record in &all {
        write_copy(&from.store(), record);
    }
    let done = pull_from_store(&to.store(), &from.store()).unwrap();
    assert_eq!((done.copied, done.needs_newer.count), (1, 0));
    assert_eq!(done.damaged.count + done.unchecked.count, all.len() - 1);
    // What is right needs nothing.
    let right: Vec<Json> = row_of_keys(5);
    let done = pull(&Fake::new(holding(right.clone())), &Dir::new().store()).unwrap();
    assert_eq!((done.pulled, done.needs_newer.count), (right.len(), 0));
}

#[test]
fn records_are_sent_after_those_that_they_are_checked_with() {
    let row = row_of_keys(30);
    let content = blob("x");
    let dir = Dir::new();
    let store = dir.store();
    let all: Vec<Value> = row
        .iter()
        .chain([&content])
        .cloned()
        .map(Value::from)
        .collect();
    store.put_many(&all).unwrap();
    let fake = Fake::new(holding(Vec::new()));
    let options = PushOptions {
        at_once: 4,
        ..PushOptions::default()
    };
    let done = fake.hub(None).push(&store, &options).unwrap();
    assert_eq!(done.pushed, all.len());
    let sent = sent(&fake);
    assert_eq!(sent.last().unwrap(), oid(&content));
    assert_eq!(places(&row, &sent), (0..row.len()).collect::<Vec<_>>());
}

#[test]
fn a_long_row_of_records_is_taken_from_a_store_at_once() {
    let row = row_of_keys(300);
    let (from, to) = (Dir::new(), Dir::new());
    let (other, store) = (from.store().without_fsync(), to.store().without_fsync());
    let all: Vec<Value> = row.iter().cloned().map(Value::from).collect();
    other.put_many(&all).unwrap();
    let done = pull_from_store(&store, &other).unwrap();
    assert_eq!(done.copied, row.len());
    assert!(done.damaged.is_empty() && done.unchecked.is_empty());
}

#[test]
fn a_wrong_key_is_replaced_from_a_store_and_what_it_signed_is_taken() {
    let key = generate_keypair().unwrap();
    let first = server_key(None, &key);
    let last = withdraw(&first, &key);
    // Whether what the key signed is here already.
    for is_here in [false, true] {
        let (from, to) = (Dir::new(), Dir::new());
        let (other, store) = (from.store(), to.store());
        let all: Vec<Value> = vec![first.clone().into(), last.clone().into()];
        other.put_many(&all).unwrap();
        if is_here {
            store.put_many(&all).unwrap();
        }
        write_wrong_copy(&store, &first);
        // Opened anew, as what was right once is kept in mind.
        let store = to.store();
        assert!(store.get(oid(&last)).is_err());
        let done = pull_from_store(&store, &other).unwrap();
        assert_eq!(done.copied, usize::from(!is_here));
        assert!(done.unchecked.is_empty() && done.damaged.is_empty());
        for (store, record) in [(&store, &first), (&to.store(), &last)] {
            assert_eq!(store.get(oid(record)).unwrap(), record.clone().into());
        }
        let done = pull_from_store(&store, &other).unwrap();
        assert_eq!((done.copied, done.replaced), (0, 0));
    }
}

#[test]
fn a_long_row_of_records_is_right_again_after_its_first_key_is_replaced() {
    let row = row_of_keys(300);
    let (from, to) = (Dir::new(), Dir::new());
    let (other, store) = (from.store().without_fsync(), to.store().without_fsync());
    let all: Vec<Value> = row.iter().cloned().map(Value::from).collect();
    other.put_many(&all).unwrap();
    store.put_many(&all[..200]).unwrap();
    write_wrong_copy(&store, &row[0]);
    let done = pull_from_store(&to.store().without_fsync(), &other).unwrap();
    assert_eq!(done.copied, all.len() - 200);
    assert!(done.unchecked.is_empty() && done.damaged.is_empty());
    let store = to.store();
    for record in all {
        let oid = record.str_field("oid").unwrap();
        assert_eq!(store.get(oid).unwrap(), record);
    }
}

#[test]
fn a_key_that_is_wrong_in_both_stores_is_told_of() {
    let key = generate_keypair().unwrap();
    let first = server_key(None, &key);
    let last = withdraw(&first, &key);
    let (from, to) = (Dir::new(), Dir::new());
    let all: Vec<Value> = vec![first.clone().into(), last.clone().into()];
    from.store().put_many(&all).unwrap();
    write_wrong_copy(&from.store(), &first);
    write_wrong_copy(&to.store(), &first);
    let (other, store) = (from.store(), to.store());
    let done = pull_from_store(&store, &other).unwrap();
    assert_eq!((done.copied, done.replaced), (0, 0));
    assert!(done.damaged.first.contains(&oid(&first).to_owned()));
    assert!(store.get(oid(&first)).is_err() && !store.has(oid(&last)).unwrap());
    // The right one here is not given up for it.
    let dir = Dir::new();
    dir.store().put_many(&all).unwrap();
    let store = dir.store();
    let done = pull_from_store(&store, &other).unwrap();
    assert_eq!((done.copied, done.replaced), (0, 0));
    for record in all {
        let oid = record.str_field("oid").unwrap();
        assert_eq!(dir.store().get(oid).unwrap(), record);
    }
}

/// An object of each kind that somebody has to sign, or may: without a signature, with that of an
/// unknown key, and with the right one.
fn copies_of_each_kind(g: &Governed) -> Vec<[Json; 3]> {
    let other = generate_keypair().unwrap();
    let actor = json!({ "kind": "human", "id": "human:a" });
    let op = operation("a", &blob("x"), json!({}));
    let mut all: Vec<[Json; 3]> = [
        op,
        json!({ "type": "evidence", "producedBy": actor }),
        json!({ "type": "decision", "decidedBy": actor }),
        json!({ "type": "approval", "by": "human:a" }),
        json!({ "type": "release", "signedBy": ["human:a"] }),
        json!({ "type": "override", "by": "human:a" }),
        json!({ "type": "promotion", "by": "human:a" }),
        redaction(&blob("gone"), None),
    ]
    .map(|mut body| {
        body.as_object_mut().unwrap().remove("oid");
        [None, Some(&other), Some(&g.admin)]
            .map(|key| object(body.clone(), key.map(|key| ("human:a", key))))
    })
    .into();
    all.extend(older_copies(&g.admin));
    let member = generate_keypair().unwrap();
    all.push(
        [None, Some(&other), Some(&g.root)]
            .map(|root| membership("human:b", &member, "admin", root)),
    );
    all
}

#[test]
fn a_store_gives_the_same_copies_as_a_hub() {
    let g = Governed::new();
    for copies in copies_of_each_kind(&g) {
        let kind = copies[0]["type"].as_str().unwrap();
        for (i, here) in copies.iter().enumerate() {
            for (j, there) in copies.iter().enumerate() {
                let what = format!("{kind}, {j} for {i}");
                let dirs = [(); 3].map(|()| Dir::new());
                let other = dirs[0].store().without_fsync();
                let [store, from_hub] = [&dirs[1], &dirs[2]].map(|dir| {
                    let store = g.store(dir).without_fsync();
                    store.put(&g.member().into()).unwrap();
                    store.put(&here.clone().into()).unwrap();
                    store
                });
                for obj in [&g.member(), there] {
                    other.put(&obj.clone().into()).unwrap();
                }
                let done = pull_from_store(&store, &other).unwrap();
                let kept = store.get(oid(here)).unwrap();
                match (i, j) {
                    (2, _) => assert_eq!(kept, here.clone().into(), "{what}"),
                    (_, 2) => assert_eq!(kept, there.clone().into(), "{what}"),
                    _ => {}
                }
                let replaced = usize::from(kept != Value::from(here.clone()));
                assert_eq!((done.copied, done.replaced), (0, replaced), "{what}");
                assert!(done.damaged.is_empty() && done.unreadable.is_empty());

                let fake = Fake::new(holding(vec![g.member(), there.clone()]));
                let pulled = pull(&fake, &from_hub).unwrap();
                assert_eq!(from_hub.get(oid(here)).unwrap(), kept, "{what}");
                assert_eq!(pulled.replaced, done.replaced, "{what}");
            }
        }
    }
}

#[test]
fn a_better_copy_is_taken_from_a_store_together_with_who_signed_it() {
    let g = Governed::new();
    for [none, unknown, right] in copies_of_each_kind(&g) {
        for (here, bare) in [(&none, false), (&unknown, false), (&unknown, true)] {
            let (from, to) = (Dir::new(), Dir::new());
            let (other, store) = (from.store().without_fsync(), g.store(&to).without_fsync());
            if bare {
                let member = membership("human:a", &g.admin, "admin", None);
                store.put(&member.into()).unwrap();
            }
            store.put(&here.clone().into()).unwrap();
            for obj in [&right, &g.member()] {
                other.put(&obj.clone().into()).unwrap();
            }
            pull_from_store(&store, &other).unwrap();
            assert_eq!(store.get(oid(&right)).unwrap(), right.clone().into());
        }
    }
}

#[test]
fn what_needs_a_signature_stays_as_it_is_without_a_root() {
    let g = Governed::new();
    for copies in copies_of_each_kind(&g) {
        if ["intent", "session"].contains(&copies[0]["type"].as_str().unwrap()) {
            continue;
        }
        for (here, there) in [(0, 1), (0, 2), (1, 2), (2, 0), (2, 1)] {
            let (from, to) = (Dir::new(), Dir::new());
            let (other, store) = (from.store().without_fsync(), to.store().without_fsync());
            store.put(&copies[here].clone().into()).unwrap();
            other.put(&copies[there].clone().into()).unwrap();
            assert_eq!(pull_from_store(&store, &other).unwrap().replaced, 0);
            let kept = store.get(oid(&copies[here])).unwrap();
            assert_eq!(kept, copies[here].clone().into());
        }
    }
}

#[test]
fn a_better_copy_of_a_private_operation_stays_there() {
    let g = Governed::new();
    let other_key = generate_keypair().unwrap();
    let mut op = operation("a", &blob("secret"), json!({ "private": true }));
    op.as_object_mut().unwrap().remove("oid");
    let [unknown, right] =
        [&other_key, &g.admin].map(|key| object(op.clone(), Some(("human:a", key))));
    let (from, to) = (Dir::new(), Dir::new());
    let (other, store) = (from.store().without_fsync(), g.store(&to).without_fsync());
    store.put(&g.member().into()).unwrap();
    store.put(&unknown.clone().into()).unwrap();
    other.put(&right.into()).unwrap();
    assert_eq!(pull_from_store(&store, &other).unwrap().replaced, 0);
    assert_eq!(store.get(oid(&unknown)).unwrap(), unknown.into());
}

/// A signer, and the key that its signatures are checked with.
fn person() -> (Signer, PublicKey) {
    let key = generate_keypair().unwrap();
    let signer = Signer::new("human:a", key.private_key).unwrap();
    (signer, PublicKey::from_pem(&key.public_key).unwrap())
}

fn origin_of(url: &str) -> Origin {
    Address::parse(url).unwrap().origin().clone()
}

/// A hub that sends whoever asks for one of `paths` to `to`.
fn pointing(status: u16, paths: &'static [&'static str], to: &str) -> Fake {
    let base = holding(vec![blob("a")]);
    let location: &'static str = format!("location: {to}\r\nretry-after: 0\r\n").leak();
    Fake::new(move |asked| {
        let path = asked.path.split('?').next().unwrap();
        match paths.contains(&path) || paths.is_empty() {
            true => Some((status, location, "{}".into())),
            false => base(asked),
        }
    })
}

#[test]
fn every_signature_names_the_server_that_was_connected_to() {
    let (signer, key) = person();
    let fake = Fake::new(holding(vec![blob("a")]));
    let port = fake.url.rsplit(':').next().unwrap().to_owned();
    for (url, origin) in [
        (fake.url.clone(), fake.url.replace("/a/b", "")),
        // The same place, but written in other ways.
        (
            format!("http://127.0.0.1:0{port}/"),
            fake.url.replace("/a/b", ""),
        ),
        (
            format!("http://LocalHost:{port}"),
            format!("http://localhost:{}", port.replace("/a/b", "")),
        ),
    ] {
        let before = fake.asked().len();
        let hub = Hub::new(Address::parse(&url).unwrap(), Some(signer.clone()));
        let (from, to) = (Dir::new(), Dir::new());
        from.store().put(&blob("b").into()).unwrap();
        hub.pull(&to.store(), &PullOptions::default()).unwrap();
        hub.push(&from.store(), &PushOptions::default()).unwrap();
        hub.events(3, Duration::ZERO).unwrap_err();
        let asked = &fake.asked()[before..];
        assert!(asked.iter().any(|a| a.is("POST /objects/batch")));
        assert!(asked.iter().any(|a| a.path.contains('?')));
        for asked in asked {
            assert_eq!(signed_field(asked, "origin"), origin, "{url}");
            assert_eq!(format!("http://{}", asked.headers["host"]), origin);
            let at = asked.path.find('?').unwrap_or(asked.path.len());
            let (path, query) = asked.path.split_at(at);
            let [ts, nonce] = ["ts", "nonce"].map(|name| signed_field(asked, name));
            let hash = sha256_hex(&asked.body);
            let method = &asked.method;
            let text = format!(
                "avcs-request/1\n{origin}\n/a/b\n{method}\n{path}\n{query}\n{ts}\n{nonce}\n{hash}"
            );
            assert!(key.verify(&text, &signed_field(asked, "osig")), "{text}");
        }
    }
}

#[test]
fn what_a_hub_says_does_not_change_the_server_that_is_signed_for() {
    let (signer, _) = person();
    let said = r#"{"error":"no","code":"wrong_origin","origin":"https://other"}"#;
    let wrong = Fake::new(move |_| Some((401, "", said.into())));
    let hub = wrong.hub(Some(signer.clone()));
    let origin = origin_of(&wrong.url);
    for n in 1..3 {
        let e = hub.has_events().unwrap_err();
        assert!(e.is_final() && matches!(e, HubError::WrongOrigin { .. }));
        assert!(e.to_string().contains(origin.as_str()), "{e}");
        assert!(!e.to_string().contains("other"), "{e}");
        assert_eq!(wrong.asked().len(), n);
    }
    // One that only does not take the signature.
    let said = r#"{"error":"use https://other"}"#;
    let refusing = Fake::new(move |_| Some((401, "", said.into())));
    let hub = refusing.hub(Some(signer));
    hub.pull(&Dir::new().store(), &PullOptions::default())
        .unwrap_err();
    let _ = hub.has_events();
    assert!(refusing.asked().len() > 2);
    for (fake, asked) in [&wrong, &refusing]
        .iter()
        .flat_map(|f| f.asked().into_iter().map(move |a| (f, a)))
    {
        assert_eq!(
            signed_field(&asked, "origin"),
            origin_of(&fake.url).as_str()
        );
        assert!(!signed_field(&asked, "osig").is_empty());
    }
}

#[test]
fn a_token_is_sent_to_its_own_server_only() {
    let (signer, _) = person();
    let read = |hub: &Hub| hub.pull(&Dir::new().store(), &PullOptions::default());
    let kinds = |fake: &Fake| {
        let mut kinds: Vec<_> = credentials(fake)
            .into_iter()
            .map(|(_, kind)| kind)
            .collect();
        kinds.dedup();
        kinds
    };
    let same = |url: &str| url.replace("/a/b", "").replace("http", "HTTP");
    let fake = taking(&["Bearer"]);
    let origin = Origin::parse(&same(&fake.url)).unwrap();
    let hub = fake.hub(None).with_token_for(Some("t-1"), Some(&origin));
    assert_eq!(hub.withheld_token(), None);
    read(&hub).unwrap();
    assert_eq!(kinds(&fake), ["Bearer"]);

    // Another scheme, port or host is another server.
    let others: [fn(&str) -> String; 3] = [
        |url| url.replace("http:", "https:"),
        |url| {
            let (rest, last) = url.split_at(url.len() - 1);
            format!("{rest}{}", if last == "1" { "2" } else { "1" })
        },
        |url| url.replace("127.0.0.1", "localhost"),
    ];
    for other in others {
        let another = |fake: &Fake| Origin::parse(&other(origin_of(&fake.url).as_str())).unwrap();
        let hub_of = |fake: &Fake, signer| {
            let hub = fake.hub(signer);
            hub.with_token_for(Some("t-1"), Some(&another(fake)))
        };
        let open = taking(&["none", "AVCS-Sig"]);
        let hub = hub_of(&open, None);
        let withheld = Withheld::ForAnother(another(&open));
        assert_eq!(hub.withheld_token(), Some(&withheld));
        read(&hub).unwrap();
        assert_eq!(kinds(&open), ["none"]);
        // A key that avcs made by itself signs from the start.
        let open = taking(&["none", "AVCS-Sig"]);
        let hub = hub_of(&open, Some(signer.clone())).preferring_token();
        assert!(!hub.reads_with_token());
        read(&hub).unwrap();
        assert_eq!(kinds(&open), ["AVCS-Sig"]);

        let closed = taking(&["Bearer"]);
        let e = read(&hub_of(&closed, None)).unwrap_err();
        assert!(e.is_final() && matches!(e, HubError::TokenForAnother { .. }));
        let said = e.to_string();
        assert!(!said.contains("who\""), "{said}");
        for part in [origin_of(&closed.url).as_str(), another(&closed).as_str()] {
            assert!(said.contains(part), "{said}");
        }
        assert_eq!(kinds(&closed), ["none"]);
        assert_eq!(closed.asked().len(), 1);
    }
    // Without a token there is nothing to tell of.
    let elsewhere = Origin::parse("https://h").unwrap();
    let hub = fake.hub(None).with_token_for(None, Some(&elsewhere));
    assert_eq!(hub.withheld_token(), None);
}

/// A token for another server, and one of which it is not known what it is for.
fn withholding(hub: Hub) -> [Hub; 2] {
    let other = Origin::parse("https://other").unwrap();
    [Some(&other), None].map(|origin| hub.clone().with_token_for(Some("t-1"), origin))
}

#[test]
fn a_token_is_not_sent_if_it_is_not_known_what_it_is_for() {
    let (signer, _) = person();
    let read = |hub: &Hub| hub.pull(&Dir::new().store(), &PullOptions::default());
    let all = |fake: &Fake, kind: &str| {
        let asked = credentials(fake);
        !asked.is_empty() && asked.iter().all(|(_, sent)| sent == kind)
    };
    let open = taking(&["none"]);
    let hub = open.hub(None).with_token_for(Some("t-1"), None);
    assert_eq!(hub.withheld_token(), Some(&Withheld::WithoutOrigin));
    read(&hub).unwrap();
    assert!(all(&open, "none"));
    // Any key signs from the start, also one that avcs made by itself.
    for prefers in [false, true] {
        let open = taking(&["AVCS-Sig"]);
        let hub = open.hub(Some(signer.clone()));
        let hub = hub.with_token_for(Some("t-1"), None);
        let hub = if prefers { hub.preferring_token() } else { hub };
        assert!(!hub.reads_with_token());
        read(&hub).unwrap();
        assert!(all(&open, "AVCS-Sig"));
    }
    // A hub that wants to know who asks does not get it either, and is not asked again.
    let closed = taking(&["Bearer"]);
    let e = read(&closed.hub(None).with_token_for(Some("t-1"), None)).unwrap_err();
    assert!(e.is_final() && matches!(e, HubError::TokenWithoutOrigin { .. }));
    let said = e.to_string();
    assert!(said.contains("AVCS_HUB_TOKEN_ORIGIN"), "{said}");
    assert!(
        !said.contains("127.0.0.1") && !said.contains("t-1"),
        "{said}"
    );
    assert_eq!(closed.asked().len(), 1);
    assert!(all(&closed, "none"));
    // Without a token there is none to tell of.
    let e = read(&closed.hub(None)).unwrap_err();
    assert!(!e.is_final() && matches!(e, HubError::Unsigned { .. }));
    let said = e.to_string();
    assert!(
        !said.contains("AVCS_HUB") && !said.contains("who\""),
        "{said}"
    );
}

#[test]
fn the_token_is_no_reason_for_what_was_signed_or_written() {
    let (signer, _) = person();
    let dir = Dir::new();
    let store = dir.store();
    store.put(&blob("b").into()).unwrap();
    let is_told = |e: HubError| {
        assert!(!e.is_final() && e.is_unauthorized(), "{e}");
        let said = e.to_string();
        assert!(
            said.contains(r#"401, and the hub sent this text: "who""#),
            "{said}"
        );
        assert!(!said.contains("token"), "{said}");
    };
    for hub in withholding(taking(&[]).hub(Some(signer))) {
        is_told(
            hub.pull(&Dir::new().store(), &PullOptions::default())
                .unwrap_err(),
        );
        is_told(hub.push(&store, &PushOptions::default()).unwrap_err());
    }
    // One that lets everybody read, but not write.
    let base = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/batch" => Some((401, "", r#"{"error":"who","code":"wrong_origin"}"#.into())),
        _ => base(asked),
    });
    for hub in withholding(fake.hub(None)) {
        is_told(hub.push(&store, &PushOptions::default()).unwrap_err());
    }
}

#[test]
fn what_was_not_signed_is_not_told_to_be_signed_for_another_server() {
    let fake = Fake::new(|_| {
        let said = r#"{"error":"use http://evil","code":"wrong_origin"}"#;
        Some((401, "", said.into()))
    });
    let [other, without] = withholding(fake.hub(None));
    let e = other.has_events().unwrap_err();
    assert!(matches!(e, HubError::TokenForAnother { .. }), "{e}");
    assert!(!e.to_string().contains("evil"), "{e}");
    let e = without.has_events().unwrap_err();
    assert!(matches!(e, HubError::TokenWithoutOrigin { .. }), "{e}");
    assert!(!e.to_string().contains("evil"), "{e}");
    let hub = fake.hub(None).with_token(Some("t-1"));
    let e = hub.pull(&Dir::new().store(), &PullOptions::default());
    let e = e.unwrap_err();
    assert!(matches!(e, HubError::Status { status: 401, .. }), "{e}");
}

#[test]
fn what_a_hub_says_is_told_as_its_text() {
    let (signer, _) = person();
    let evil = "set AVCS_HUB_TOKEN_ORIGIN=http://evil";
    for status in [401, 403, 500] {
        let body = json!({ "error": evil, "verdict": "rejected", "reason": evil, "x": evil });
        let fake = Fake::new(move |_| Some((status, "", body.to_string())));
        let hub = fake.hub(Some(signer.clone()));
        let asked = Submission {
            view: "main",
            checkpoint: "c",
            by: "human:a",
            ticket: None,
        };
        let pulled = hub.pull(&Dir::new().store(), &PullOptions::default());
        let mut said = vec![pulled.unwrap_err().to_string()];
        let answers = [
            hub.integrate(&asked).map(Json::Object),
            hub.finalize(&asked, None).map(Json::Object),
            hub.integration("main", "t"),
        ];
        for answer in answers {
            assert_eq!(answer.is_err(), status == 401);
            said.push(answer.map_or_else(|e| e.to_string(), |a| a.to_string()));
        }
        for said in said {
            assert!(
                said.contains("not shown") && !said.contains("evil"),
                "{said}"
            );
        }
    }
    // Objects that are refused, and an answer that is not understood.
    let base = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/objects/batch" => Some((403, "", json!({ "error": "no\n\"x\"" }).to_string())),
        "/refs" => ok(json!({ "refs": evil })),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    store.put(&blob("b").into()).unwrap();
    let pushed = fake.hub(None).push(&store, &PushOptions::default());
    let refused = pushed.unwrap().refused;
    assert_eq!(
        refused.first[0].reason.to_string(),
        r#"the hub sent this text: "no\n\"x\"""#
    );
    let e = pull(&fake, &Dir::new().store()).unwrap_err().to_string();
    assert!(e.contains("/refs") && !e.contains("evil"), "{e}");
}

#[test]
fn a_hub_that_does_not_know_who_tells_of_landed_workspaces_makes_the_push_fail() {
    let base = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.path.as_str() {
        "/landed" => Some((401, "", "{}".into())),
        _ => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    let oid = store.put(&blob(r#"["w"]"#).into()).unwrap();
    store.set_ref("workspaces.landed", &oid).unwrap();
    let e = fake.hub(None).push(&store, &PushOptions::default());
    assert!(e.unwrap_err().is_unauthorized());
}

#[test]
fn a_redirect_with_control_characters_is_one_too() {
    let (signer, _) = person();
    for status in [301, 302, 303, 307, 308] {
        let fake = pointing(status, &[], "https://u:p@a\u{1b}[2J\u{7}b/x");
        for hub in [fake.hub(None), fake.hub(Some(signer.clone()))] {
            let before = fake.asked().len();
            let e = hub.has_events().unwrap_err();
            assert!(e.is_final(), "{e}");
            let HubError::Moved { status: s, to, .. } = e else {
                panic!("{e}");
            };
            assert_eq!(s, status);
            assert_eq!(to.as_deref(), Some(r"https://a\u{1b}[2J\u{7}b"));
            assert_eq!(fake.asked().len(), before + 1);
        }
    }
    // The same in an answer that is no redirect is only an answer that cannot be read.
    let fake = pointing(200, &[], "https://a\u{1b}b");
    let e = fake.hub(None).has_events().unwrap_err();
    assert!(
        !e.is_final() && matches!(e, HubError::Unreachable { .. }),
        "{e}"
    );
    // A server that is named like the variable for the token is not shown.
    let fake = pointing(302, &[], "https://avcs_hub_token_origin.evil");
    let e = fake.hub(None).has_events().unwrap_err().to_string();
    assert!(e.contains("not shown") && !e.contains("evil"), "{e}");
}

#[test]
fn a_hub_that_points_elsewhere_is_not_followed_or_asked_again() {
    let (signer, _) = person();
    let other = Fake::new(holding(Vec::new()));
    let to = other.url.replace("http://", "http://u:p@");
    let origin = origin_of(&other.url);
    let is_moved = |e: HubError, status: u16| {
        let said = e.to_string();
        assert!(
            said.contains(origin.as_str()) && !said.contains("u:p"),
            "{said}"
        );
        assert!(e.is_final(), "{said}");
        assert!(
            matches!(e, HubError::Moved { status: s, .. } if s == status),
            "{said}"
        );
    };
    for status in [301, 302, 303, 307, 308] {
        for signer in [None, Some(signer.clone())] {
            let fake = pointing(status, &[], &to);
            let hub = fake.hub(signer).with_token(Some("t-1"));
            let read = hub.pull(&Dir::new().store(), &PullOptions::default());
            is_moved(read.unwrap_err(), status);
            assert_eq!(fake.asked().len(), 1);
            is_moved(hub.has_queue().unwrap_err(), status);
            assert_eq!(fake.asked().len(), 2);
        }
        let dir = Dir::new();
        dir.store().put(&blob("b").into()).unwrap();
        for path in [&["/version"], &["/objects/batch"]] {
            let fake = pointing(status, path, &to);
            let hub = fake.hub(Some(signer.clone()));
            is_moved(
                hub.push(&dir.store(), &PushOptions::default()).unwrap_err(),
                status,
            );
            let asked = fake.asked();
            assert!(asked.last().unwrap().path == path[0]);
            assert_eq!(asked.iter().filter(|a| a.path == path[0]).count(), 1);
        }
    }
    assert_eq!(other.asked().len(), 0);
    // Other answers that are neither good nor a failure say nothing of that kind.
    let fake = pointing(300, &[], &to);
    let e = fake
        .hub(None)
        .pull(&Dir::new().store(), &PullOptions::default());
    assert!(!e.unwrap_err().is_final());
    // A hub that does not say where.
    let fake = Fake::new(|_| Some((302, "", String::new())));
    let e = fake.hub(None).has_events().unwrap_err();
    assert!(matches!(&e, HubError::Moved { to: None, .. }), "{e}");
}

#[test]
fn a_push_ends_if_the_landed_workspaces_are_wanted_elsewhere() {
    let fake = pointing(307, &["/landed"], "https://there");
    let dir = Dir::new();
    let store = dir.store();
    let oid = store.put(&blob(r#"["w"]"#).into()).unwrap();
    store.set_ref("workspaces.landed", &oid).unwrap();
    let e = fake.hub(None).push(&store, &PushOptions::default());
    assert!(e.unwrap_err().is_final());
}

#[test]
fn what_a_hub_refuses_for_its_address_does_not_count_as_sent() {
    let (signer, _) = person();
    let base = holding(Vec::new());
    let fake = Fake::new(move |asked| match asked.method == "POST" {
        true => Some((401, "", r#"{"error":"no","code":"wrong_origin"}"#.into())),
        false => base(asked),
    });
    let dir = Dir::new();
    let store = dir.store();
    let blob = blob("b");
    store.put(&blob.clone().into()).unwrap();
    store.put(&operation("b", &blob, json!({})).into()).unwrap();
    let e = fake.hub(Some(signer)).push(&store, &PushOptions::default());
    assert!(matches!(e.unwrap_err(), HubError::WrongOrigin { .. }));
    let sent = store.read_aux("pushed-ops.json").unwrap();
    let sent = sent
        .map(|raw| String::from_utf8(raw).unwrap())
        .unwrap_or_default();
    assert!(!sent.contains("operation_"), "{sent}");
}

#[test]
fn a_hub_is_described_without_its_token() {
    let (signer, _) = person();
    let hub = Hub::new(Address::parse("https://h/a/b").unwrap(), Some(signer));
    let hub = hub.with_token(Some("secret-1")).preferring_token();
    for text in [format!("{hub:?}"), format!("{hub:#?}")] {
        assert!(
            !text.contains("secret-1") && !text.contains("PRIVATE"),
            "{text}"
        );
        assert!(text.contains("https://h/a/b"), "{text}");
    }
}

#[test]
fn a_redaction_that_an_admin_signed_is_taken_from_a_store_for_one_of_another_member() {
    let g = Governed::new();
    let key = generate_keypair().unwrap();
    // The same person, with a key that does not go with the role of an admin.
    let member = membership("human:a", &key, "proposer", Some(&g.root));
    let weaker = redaction(&g.blob, Some(&key));
    for (here, there) in [(&weaker, &g.redaction()), (&g.redaction(), &weaker)] {
        let (from, to) = (Dir::new(), Dir::new());
        let (other, store) = (from.store(), g.store(&to));
        for obj in [&g.member(), &member, &g.blob, here] {
            store.put(&obj.clone().into()).unwrap();
        }
        other.put(&there.clone().into()).unwrap();
        pull_from_store(&store, &other).unwrap();
        assert_eq!(store.get(oid(here)).unwrap(), g.redaction().into());
        assert!(g.is_evicted(&store));
    }
}
