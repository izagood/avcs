//! Signatures of records, against `spec/signature-vectors.json` and rule by rule.

use avcs_core::identity::{PublicKey, sign_message, verify_message};
use avcs_core::signature::{RecordKey, SignatureBytes};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, sha256, sha256_hex};
use avcs_objects::record::signed_text;
use avcs_objects::signature::*;
use p256::ecdsa::signature::Signer as _;

fn vectors(name: &str) -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/signature-vectors.json"
    );
    let all = Value::from_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    items(&all, name).to_vec()
}

fn items<'v>(value: &'v Value, name: &str) -> &'v [Value] {
    match value.get(name) {
        Some(Value::Arr(items)) => items,
        _ => panic!("no list {name}"),
    }
}

fn text<'v>(value: &'v Value, name: &str) -> &'v str {
    value.str_field(name).unwrap_or_else(|| panic!("no {name}"))
}

/// The record of the vector called `name`, and the key that signs it.
fn record(name: &str) -> (Value, String) {
    let all = vectors("records");
    let found = all.iter().find(|v| v.str_field("name") == Some(name));
    let found = found.unwrap_or_else(|| panic!("no {name}"));
    let signer = text(found, "signer").to_owned();
    (found.get("record").unwrap().clone(), signer)
}

/// What is at `path`, such as `root.founder` or `jobs.0.runner`, to be changed.
fn at<'v>(value: &'v mut Value, path: &str) -> &'v mut Value {
    path.split('.').fold(value, |value, step| match value {
        Value::Arr(items) => &mut items[step.parse::<usize>().unwrap()],
        Value::Obj(map) => map.entry(step.to_owned()).or_insert(Value::Null),
        _ => panic!("nothing at {step}"),
    })
}

fn with(value: &Value, path: &str, to: impl Into<Value>) -> Value {
    let mut value = value.clone();
    *at(&mut value, path) = to.into();
    value
}

fn without(value: &Value, name: &str) -> Value {
    let mut value = value.clone();
    match &mut value {
        Value::Obj(map) => map.remove(name),
        _ => panic!("not an object"),
    };
    value
}

fn map(value: &Value) -> &Map {
    value.as_obj().unwrap()
}

/// The private keys that the vectors were made with have the same byte 32 times.
fn private(byte: u8) -> String {
    let head = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let body = base64::encode(&[&head[..], &[byte; 32]].concat());
    let label = "PRIVATE KEY";
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
}
const COMPUTER: u8 = 1;
const SERVER: u8 = 2;
const RUNNER: u8 = 3;
const ROOT: u8 = 4;
const NEW: u8 = 5;
const BACKUP: u8 = 6;

fn sign(by: u8, text: &str) -> String {
    sign_message(&private(by), text).unwrap()
}

/// Other ways of writing the 88 characters of `signature`.
fn other_ways(signature: &str) -> Vec<String> {
    let (start, end) = signature.split_at(85);
    // The last character before `==` has four bits that say nothing.
    let last = match &end[..1] {
        "A" => "B",
        "Q" => "R",
        "g" => "h",
        _ => "x",
    };
    vec![
        signature.trim_end_matches('=').to_owned(),
        format!("{signature}\n"),
        format!("{}\n{}", &signature[..64], &signature[64..]),
        format!("{start}{last}=="),
        format!(" {signature}"),
        String::new(),
    ]
}

#[test]
fn signatures_are_right_or_wrong_as_the_vectors_say() {
    let all = vectors("signatures");
    assert!(all.len() > 10);
    for vector in &all {
        let signature = SignatureBytes::from_text(text(vector, "signature"));
        let key = RecordKey::from_pem(text(vector, "publicKey"));
        let is_right = matches!((key, signature), (Some(key), Some(signature))
            if key.verify(text(vector, "message").as_bytes(), &signature));
        let name = text(vector, "name");
        assert_eq!(
            Some(is_right),
            vector.get("isRight").unwrap().as_bool(),
            "{name}"
        );
    }
}

#[test]
fn older_objects_keep_their_lenient_check() {
    let all = vectors("signatures");
    for name in ["Ed25519", "Ed25519, a weak R", "Ed25519, a weak key"] {
        let vector = all.iter().find(|v| text(v, "name") == name).unwrap();
        let [key, message, signature] =
            ["publicKey", "message", "signature"].map(|name| text(vector, name));
        assert!(verify_message(key, message, signature), "{name}");
    }
}

#[test]
fn a_signature_of_p256_is_written_with_the_low_s() {
    let all = vectors("signatures");
    let by_name = |name: &str| all.iter().find(|v| text(v, "name") == name).unwrap();
    let der = base64::decode(text(by_name("P-256, DER"), "signature")).unwrap();
    let signature = p256::ecdsa::Signature::from_der(&der).unwrap();
    let right = base64::encode(&signature.normalize_s().to_bytes());
    assert_eq!(right, text(by_name("P-256"), "signature"));
    let high = base64::decode(text(by_name("P-256, a high s"), "signature")).unwrap();
    let high = p256::ecdsa::Signature::from_slice(&high).unwrap();
    assert_eq!(right, base64::encode(&high.normalize_s().to_bytes()));
}

#[test]
fn a_signature_is_written_in_one_way() {
    let bytes = [0xfb; 64];
    let signature = base64::encode(&bytes);
    assert!(SignatureBytes::from_text(&signature).is_some());
    let url = signature.replace('+', "-").replace('/', "_");
    assert_ne!(url, signature);
    assert!(SignatureBytes::from_text(&url).is_none());
    for other in other_ways(&signature) {
        assert!(SignatureBytes::from_text(&other).is_none(), "{other:?}");
    }
    for len in [0, 63, 65] {
        let other = base64::encode(&vec![1; len]);
        assert!(SignatureBytes::from_text(&other).is_none());
    }
}

#[test]
fn a_key_is_written_in_one_way() {
    let all = vectors("signatures");
    for (name, alg) in [("Ed25519", "Ed25519"), ("P-256", "ES256")] {
        let vector = all.iter().find(|v| text(v, "name") == name).unwrap();
        let pem = text(vector, "publicKey");
        assert_eq!(RecordKey::from_pem(pem).unwrap().alg(), alg);
        for other in [
            pem.replace('\n', "\r\n"),
            pem.trim_end().to_owned(),
            format!("{pem}\n"),
            format!(" {pem}"),
        ] {
            assert_eq!(RecordKey::from_pem(&other), None, "{other:?}");
        }
    }
    assert_eq!(RecordKey::from_pem(&private(COMPUTER)), None);
    // The same point in other bytes, which the lenient check takes.
    let name = "Ed25519, a key written in a second way";
    let vector = all.iter().find(|v| text(v, "name") == name).unwrap();
    let pem = text(vector, "publicKey");
    assert!(PublicKey::from_pem(pem).is_ok());
    assert_eq!(RecordKey::from_pem(pem), None);
}

fn which(inner: &Value) -> Inner {
    match text(inner, "which") {
        "newKeySig" => Inner::NewKey,
        "legacyRootSig" => Inner::LegacyRoot,
        "founderSig" => Inner::Founder,
        "runnerSig" => Inner::Runner(inner.get("job").unwrap().as_int().unwrap() as usize),
        other => panic!("{other}"),
    }
}

#[test]
fn the_records_of_the_vectors_are_signed_right() {
    for vector in &vectors("records") {
        let name = text(vector, "name");
        let (record, signer) = (vector.get("record").unwrap(), text(vector, "signer"));
        let kind = text(record, "type");
        let signed = signed_text(kind, map(record)).unwrap();
        assert_eq!(signed, text(vector, "text"), "{name}");
        assert_eq!(check_signature(record, signer), Ok(()), "{name}");
        for inner in items(vector, "inner") {
            let signed = inner_text(record, which(inner)).unwrap();
            assert_eq!(signed, text(inner, "text"), "{name}");
            assert_eq!(check_inner(record, which(inner)), Ok(()), "{name}");
        }
    }
}

#[test]
fn sig_is_one_text_by_the_one_key() {
    let (member, signer) = record("signed by a computer");
    let sig = text(&member, "sig");
    for other in other_ways(sig) {
        assert!(check_signature(&with(&member, "sig", other), &signer).is_err());
    }
    let older = Value::from_json(&format!(r#"{{"keyId":"k","alg":"ed25519","sig":"{sig}"}}"#));
    assert!(check_signature(&with(&member, "sig", older.unwrap()), &signer).is_err());
    assert!(check_signature(&with(&member, "sig", Value::Null), &signer).is_err());
    assert!(check_signature(&without(&member, "sig"), &signer).is_err());
    // Another key, with and without a `by` that is the first one.
    let other = record("a new key of a server").1;
    assert!(check_signature(&member, &other).is_err());
    let theirs = with(&member, "by", other.as_str());
    assert!(check_signature(&theirs, &other).is_err());
    // `by` says one key, and another signed.
    let message = signed_text("server_member", map(&member)).unwrap();
    let theirs = with(&member, "sig", sign(NEW, &message));
    assert!(check_signature(&theirs, text(&member, "key")).is_err());
    let unnamed = without(&member, "by");
    let message = signed_text("server_member", map(&unnamed)).unwrap();
    let unnamed = with(&unnamed, "sig", sign(NEW, &message));
    assert_eq!(check_signature(&unnamed, text(&member, "key")), Ok(()));
    // Every field counts, also one that is not known.
    for name in ["step", "nonce", "createdAt", "x", "newKeySig"] {
        assert!(check_signature(&with(&member, name, "x"), &signer).is_err());
    }
}

#[test]
fn a_signature_of_something_else_is_not_that_of_the_record() {
    let (member, signer) = record("signed by a computer");
    let digest = compute_digest("server_member", map(&member)).unwrap();
    let oid = format!("server_member_{}", &digest[..32]);
    // As older objects are signed, as a request over HTTP is, and as other kinds are.
    for text in [
        oid,
        format!("POST\n/objects\n2026-12-29T00:00:00.000Z\nn\n{digest}"),
        digest.clone(),
        format!("avcs/2:grant:{digest}"),
        format!("avcs/2:server_member:{digest}\n"),
    ] {
        let other = with(&member, "sig", sign(COMPUTER, &text));
        assert!(check_signature(&other, &signer).is_err(), "{text:?}");
    }
    let right = sign(COMPUTER, &format!("avcs/2:server_member:{digest}"));
    assert_eq!(
        check_signature(&with(&member, "sig", right), &signer),
        Ok(())
    );
}

/// A P-256 key and its PEM.
fn p256_key() -> (p256::ecdsa::SigningKey, String) {
    let key = p256::ecdsa::SigningKey::from_slice(&[9; 32]).unwrap();
    let passkey = vectors("keys")
        .into_iter()
        .find(|k| text(k, "alg") == "ES256");
    (key, text(&passkey.unwrap(), "publicKey").to_owned())
}

fn p256_sign(message: &[u8]) -> String {
    let signature: p256::ecdsa::Signature = p256_key().0.sign(message);
    base64::encode(&signature.normalize_s().to_bytes())
}

#[test]
fn only_owners_have_keys_of_p256() {
    let (_, pem) = p256_key();
    let signed = |record: &Value| {
        let text = signed_text(text(record, "type"), map(record)).unwrap();
        with(record, "sig", p256_sign(text.as_bytes()))
    };
    let member = with(&record("signed by a computer").0, "by", pem.as_str());
    assert!(check_signature(&signed(&member), &pem).is_err());
    let recovery = without(&with(&member, "type", "owner_recovery"), "by");
    assert_eq!(check_signature(&signed(&recovery), &pem), Ok(()));

    let new = with(
        &record("a new key of a server").0,
        "publicKey",
        pem.as_str(),
    );
    let text = inner_text(&new, Inner::NewKey).unwrap();
    let new = with(&new, "newKeySig", p256_sign(text.as_bytes()));
    assert!(check_inner(&new, Inner::NewKey).is_err());
    let run = with(&record("a test run").0, "jobs.0.runner", pem.as_str());
    let text = inner_text(&run, Inner::Runner(0)).unwrap();
    let run = with(&run, "jobs.0.runnerSig", p256_sign(text.as_bytes()));
    assert!(check_inner(&run, Inner::Runner(0)).is_err());
}

#[test]
fn kinds_without_such_a_signature_have_none() {
    let (member, signer) = record("signed by a computer");
    for kind in ["operation", "tree", "owner_list", "owner_approval", "x"] {
        let other = with(&member, "type", kind);
        let text = signed_text(kind, map(&other)).unwrap();
        let other = with(&other, "sig", sign(COMPUTER, &text));
        assert!(check_signature(&other, &signer).is_err(), "{kind}");
    }
}

const INNER: &[(&str, Inner, &str, u8)] = &[
    ("a new key of a server", Inner::NewKey, "newKeySig", NEW),
    (
        "the first key of a server, with an older root",
        Inner::LegacyRoot,
        "legacyRootSig.sig",
        ROOT,
    ),
    (
        "the first commit",
        Inner::Founder,
        "root.founderSig",
        COMPUTER,
    ),
    ("a test run", Inner::Runner(0), "jobs.0.runnerSig", RUNNER),
];

#[test]
fn an_inner_signature_is_one_text_of_the_one_message() {
    for (name, which, path, signer) in INNER {
        let mut right = record(name).0;
        let signature = at(&mut right, path).as_str().unwrap().to_owned();
        for other in other_ways(&signature) {
            assert!(check_inner(&with(&right, path, other), *which).is_err());
        }
        assert!(check_inner(&with(&right, path, Value::Null), *which).is_err());

        let message = inner_text(&right, *which).unwrap();
        assert_eq!(sign(*signer, &message), signature);
        assert!(check_inner(&with(&right, path, sign(SERVER, &message)), *which).is_err());
        // Neither the hash alone, nor under the name of another signature.
        let (head, digest) = message.rsplit_once(':').unwrap();
        for other in [
            "avcs/2:server_key.newKey",
            "avcs/2:server_key.legacyRoot",
            "avcs/2:commit.founder",
            "avcs/2:runner_result",
            "avcs/2:commit",
        ] {
            let theirs = with(&right, path, sign(*signer, &format!("{other}:{digest}")));
            assert_eq!(check_inner(&theirs, *which).is_ok(), other == head);
        }
        assert!(check_inner(&with(&right, path, sign(*signer, digest)), *which).is_err());
        // Only in its own kind.
        assert!(inner_text(&with(&right, "type", "change"), *which).is_err());
    }
}

#[test]
fn the_hash_that_is_signed_inside_begins_with_a_kind() {
    let (run, _) = record("a test run");
    let run_map = map(&run);
    let Some(Value::Arr(jobs)) = run_map.get("jobs") else {
        panic!("no jobs");
    };
    let mut result = Map::new();
    for name in
        "repoId ticket attempt scope purpose baseCommit changes treeOid treeDigest".split(' ')
    {
        result.insert(name.to_owned(), run_map[name].clone());
    }
    for (name, value) in map(&jobs[0]) {
        if !["reusedFrom", "runnerSig"].contains(&name.as_str()) {
            result.insert(name.clone(), value.clone());
        }
    }
    let result = avcs_core::canonicalize(&Value::Obj(result)).unwrap();
    let text = |hashed: &str| format!("avcs/2:runner_result:{}", sha256_hex(hashed));
    let right = inner_text(&run, Inner::Runner(0)).unwrap();
    assert_eq!(right, text(&format!("runner_result {result}")));
    let bare = with(&run, "jobs.0.runnerSig", sign(RUNNER, &text(&result)));
    assert!(check_inner(&bare, Inner::Runner(0)).is_err());

    for (name, which, path, signer) in &INNER[..3] {
        let mut rest = record(name).0;
        let right = inner_text(&rest, *which).unwrap();
        for name in ["oid", "sig", "newKeySig", "legacyRootSig"] {
            rest = without(&rest, name);
        }
        if *which == Inner::Founder {
            *at(&mut rest, "root") = without(rest.get("root").unwrap(), "founderSig");
        }
        let rest = avcs_core::canonicalize(&rest).unwrap();
        let (head, digest) = right.rsplit_once(':').unwrap();
        let kind = if *which == Inner::Founder {
            "commit"
        } else {
            "server_key"
        };
        assert_eq!(digest, sha256_hex(format!("{kind} {rest}")));
        let bare = sign(*signer, &format!("{head}:{}", sha256_hex(rest)));
        assert!(check_inner(&with(&record(name).0, path, bare), *which).is_err());
    }
}

#[test]
fn the_founder_signs_everything_but_the_signatures() {
    let (first, server) = record("the first commit");
    let is_right = |record: &Value| check_inner(record, Inner::Founder).is_ok();
    assert!(is_right(&first));
    for (path, to) in [
        ("auth.0.oid", Value::from("x")),
        ("auth.1.kind", "x".into()),
        ("auth", Value::Arr(Vec::new())),
        ("refs.x", "x".into()),
        ("refs", Value::Null),
        ("must", Value::Null),
        ("must.0", "x".into()),
        ("treeDigest", "x".into()),
        ("treeOid", "x".into()),
        ("repoId", "x".into()),
        ("root.serverKeyOid", "x".into()),
        // Names of signatures that are not at their place.
        ("newKeySig", "x".into()),
        ("legacyRootSig", Value::Null),
        ("founderSig", "x".into()),
        ("root.sig", "x".into()),
        ("root.oid", "x".into()),
        ("auth.0.founderSig", "x".into()),
    ] {
        assert!(!is_right(&with(&first, path, to)), "{path}");
    }
    for name in ["refs", "must"] {
        assert!(!is_right(&without(&first, name)), "{name}");
    }
    let theirs = with(&first, "root.founder", server.as_str());
    assert!(!is_right(&theirs));
    // The outer signature and the oid are made later.
    assert!(is_right(&with(&without(&first, "oid"), "sig", "x")));
    // The outer signature covers the inner one.
    let other = with(&first, "root.founderSig", sign(SERVER, "x"));
    assert!(check_signature(&first, &server).is_ok());
    assert!(check_signature(&other, &server).is_err());
}

#[test]
fn the_keys_of_a_server_sign_everything_but_the_signatures() {
    for (name, which, _, _) in &INNER[..2] {
        let (right, _) = record(name);
        for path in [
            "publicKey",
            "step",
            "repoId",
            "prev",
            "refs",
            "must",
            "founderSig",
        ] {
            let other = with(&right, path, "x");
            assert!(check_inner(&other, *which).is_err(), "{path}");
        }
        // Neither of the two inner signatures covers the other.
        let text = inner_text(&right, *which).unwrap();
        for name in ["newKeySig", "legacyRootSig"] {
            assert_eq!(inner_text(&with(&right, name, "x"), *which).unwrap(), text);
        }
    }
}

#[test]
fn a_runner_signs_what_it_ran() {
    let (run, _) = record("a test run");
    let is_right = |record: &Value| check_inner(record, Inner::Runner(0)).is_ok();
    for path in "repoId ticket attempt scope purpose baseCommit changes treeOid treeDigest \
         jobs.0.name jobs.0.runnerOwner jobs.0.inputsDigest jobs.0.runsOn jobs.0.image \
         jobs.0.needs jobs.0.configOid jobs.0.place jobs.0.isolation jobs.0.result \
         jobs.0.steps jobs.0.logOid"
        .split_whitespace()
    {
        assert!(!is_right(&with(&run, path, "x")), "{path}");
    }
    for path in ["startedAt", "result", "sig", "jobs.0.reusedFrom"] {
        assert!(is_right(&with(&run, path, "x")), "{path}");
    }
    // What is not there is signed as null.
    let mut bare = run.clone();
    let job = without(at(&mut bare, "jobs.0"), "logOid");
    assert!(is_right(&with(&run, "jobs.0", job)));
    assert!(check_inner(&run, Inner::Runner(1)).is_err());
}

fn approval(name: &str) -> (Value, String) {
    let all = vectors("approvals");
    let found = all.iter().find(|v| text(v, "name") == name).unwrap();
    let origin = text(found, "origin").to_owned();
    (found.get("approval").unwrap().clone(), origin)
}

#[test]
fn the_approvals_of_the_vectors_are_right() {
    let keys = vectors("keys");
    for (name, kind) in [
        ("with a passkey", "passkey"),
        ("with a backup key", "backup"),
    ] {
        let (approval, origin) = approval(name);
        let approved = check_approval(&approval, &keys).unwrap();
        let key = keys.iter().find(|key| text(key, "kind") == kind).unwrap();
        assert_eq!(approved.public_key, text(key, "publicKey"));
        assert_eq!(approved.origin, origin);
        for other in other_ways(text(&approval, "signature")) {
            assert!(check_approval(&with(&approval, "signature", other), &keys).is_err());
        }
        assert!(check_approval(&with(&approval, "type", "grant"), &keys).is_err());
        assert!(check_approval(&approval, &[]).is_err());
    }
}

const HOST: &str = "approve.example.com";
const UP: u8 = 1;
const UV: u8 = 4;

fn challenge() -> String {
    let digest = sha256("owner_request");
    let text = base64::encode(&digest).replace('+', "-").replace('/', "_");
    text.trim_end_matches('=').to_owned()
}

fn client(kind: &str, challenge: &str, origin: &str, rest: &str) -> String {
    format!(r#"{{"type":"{kind}","challenge":"{challenge}","origin":"{origin}"{rest}}}"#)
}

/// What a passkey signs for `rp_id`, whatever it is.
fn passkey_approval(rp_id: &str, flags: u8, client: &str) -> Value {
    let mut data = sha256(rp_id).to_vec();
    data.extend([flags, 0, 0, 0, 0]);
    let mut approval = approval("with a passkey").0;
    let signed = [&data[..], &sha256(client)].concat();
    for (name, bytes) in [
        ("authenticatorData", &data[..]),
        ("clientDataJSON", client.as_bytes()),
    ] {
        *at(&mut approval, name) = base64::encode(bytes).into();
    }
    with(&approval, "signature", p256_sign(&signed))
}

/// The keys of the vectors, with the passkey for `rp_id`.
fn keys_for(rp_id: &str) -> Vec<Value> {
    let set = |key: Value| match text(&key, "kind") {
        "passkey" => with(&key, "rpId", rp_id),
        _ => key,
    };
    vectors("keys").into_iter().map(set).collect()
}

#[test]
fn a_passkey_approves_one_request_at_its_own_page() {
    let page = format!("https://{HOST}");
    let get = |origin: &str, rest: &str| client("webauthn.get", &challenge(), origin, rest);
    let is_right = |rp_id: &str, flags, client: &str| {
        check_approval(&passkey_approval(rp_id, flags, client), &keys_for(rp_id)).is_ok()
    };
    let both = UP | UV;
    assert!(is_right(HOST, both, &get(&page, "")));
    assert!(is_right(HOST, both, &get(&page, r#","crossOrigin":false"#)));
    assert!(is_right(HOST, both, &get(&page, r#","new":{"a":1}"#)));
    assert!(is_right(HOST, both, &get(&format!("{page}:8443"), "")));

    for flags in [0, UP, UV] {
        assert!(!is_right(HOST, flags, &get(&page, "")), "{flags}");
    }
    assert!(!is_right(HOST, both, &get(&page, r#","crossOrigin":true"#)));
    for origin in [
        "https://code.example.com",
        "https://example.com",
        "https://x.approve.example.com",
        "https://approve.example.com.example.org",
        "https://approve.example.comx",
        "http://approve.example.com",
        "https://approve.example.com/",
        "https://approve.example.com:443",
        "https://approve.example.com:",
        "https://approve.example.com:0",
        "https://approve.example.com:08443",
        "https://approve.example.com:x",
        "https://APPROVE.example.com",
        "",
    ] {
        assert!(!is_right(HOST, both, &get(origin, "")), "{origin}");
    }
    // The domain above that of the page.
    assert!(!is_right("example.com", both, &get(&page, "")));
    assert!(!is_right("", both, &get("https://", "")));

    let digest = sha256_hex("owner_request");
    let padded = format!("{}=", challenge());
    let other = challenge().replace(['A', 'a'], "b");
    for challenge in [&digest, &padded, &other, ""] {
        let client = client("webauthn.get", challenge, &page, "");
        assert!(!is_right(HOST, both, &client), "{challenge}");
    }
    let made = client("webauthn.create", &challenge(), &page, "");
    assert!(!is_right(HOST, both, &made));
    for client in ["", "x", "[]", "{}"] {
        assert!(!is_right(HOST, both, client), "{client}");
    }
}

#[test]
fn the_parts_of_a_passkey_belong_together() {
    let keys = vectors("keys");
    let is_right = |approval: &Value| check_approval(approval, &keys).is_ok();
    let (right, _) = approval("with a passkey");
    assert!(is_right(&right));
    let get = client("webauthn.get", &challenge(), &format!("https://{HOST}"), "");
    let of_other = passkey_approval("other.example.com", UP | UV, &get);
    assert!(!is_right(&of_other));
    for name in ["authenticatorData", "clientDataJSON"] {
        assert!(!is_right(&with(&right, name, text(&of_other, name))));
        assert!(!is_right(&with(
            &right,
            name,
            format!("{}\n", text(&right, name))
        )));
        assert!(!is_right(&without(&right, name)));
        assert!(!is_right(&with(&right, name, Value::Null)));
    }
    let short = base64::encode(&sha256(HOST));
    assert!(!is_right(&with(&right, "authenticatorData", short)));
    // The counter has four bytes, and more can follow it.
    for (rest, fits) in [(&[0, 0, 0][..], false), (&[0, 0, 0, 0, 0xa0], true)] {
        let data = [&sha256(HOST)[..], &[UP | UV | 0x80], rest].concat();
        let signed = [&data[..], &sha256(&get)].concat();
        let other = with(&right, "authenticatorData", base64::encode(&data));
        let other = with(&other, "clientDataJSON", base64::encode(get.as_bytes()));
        let other = with(&other, "signature", p256_sign(&signed));
        assert_eq!(is_right(&other), fits);
    }

    // `origin` is for a backup key, also if it is null.
    for origin in [Value::Null, "https://approve.example.com".into()] {
        assert!(!is_right(&with(&right, "origin", origin)));
    }
    assert!(!is_right(&with(&right, "requestDigest", sha256_hex("x"))));
    assert!(!is_right(&with(&right, "requestDigest", "x")));
    assert!(!is_right(&with(&right, "alg", "Ed25519")));
}

#[test]
fn a_backup_key_signs_the_address_and_the_request() {
    let keys = vectors("keys");
    let is_right = |approval: &Value| check_approval(approval, &keys).is_ok();
    let (right, origin) = approval("with a backup key");
    let digest = text(&right, "requestDigest");
    let signed = |text: &str| with(&right, "signature", sign(BACKUP, text));
    let message = format!("avcs/2:owner_approval:{origin}:{digest}");
    assert!(is_right(&signed(&message)));
    assert!(!is_right(&signed(&format!(
        "avcs/2:owner_approval:{digest}"
    ))));
    assert!(!is_right(&signed(digest)));
    assert!(!is_right(&with(
        &right,
        "origin",
        "https://other.example.com"
    )));
    assert!(!is_right(&with(&right, "requestDigest", sha256_hex("x"))));
    assert!(!is_right(&without(&right, "origin")));
    for name in ["authenticatorData", "clientDataJSON"] {
        assert!(!is_right(&with(&right, name, "AAAA")));
        assert!(!is_right(&with(&right, name, Value::Null)));
    }
}

#[test]
fn the_list_says_how_a_key_approves() {
    let keys = vectors("keys");
    let place = |kind: &str| keys.iter().position(|k| text(k, "kind") == kind).unwrap();
    let change = |kind: &str, name: &str, to: &str| {
        let mut keys = keys.clone();
        *at(&mut keys[place(kind)], name) = to.into();
        keys
    };
    let (passkey, _) = approval("with a passkey");
    let (backup, _) = approval("with a backup key");
    for (approval, kind, other) in [
        (&passkey, "passkey", "backup"),
        (&backup, "backup", "passkey"),
    ] {
        assert!(check_approval(approval, &keys).is_ok());
        assert!(check_approval(approval, &change(kind, "kind", other)).is_err());
        assert!(check_approval(approval, &change(kind, "kind", "x")).is_err());
        assert!(check_approval(approval, &change(kind, "alg", "x")).is_err());
        assert!(check_approval(approval, &change(kind, "id", "x")).is_err());
        // Two keys with one id.
        let id = text(approval, "keyId");
        assert!(check_approval(approval, &change(other, "id", id)).is_err());
        let theirs = text(&keys[place(other)], "publicKey");
        assert!(check_approval(approval, &change(kind, "publicKey", theirs)).is_err());
    }
    // The id of a backup key is the hash of the key, also if the approval has the same wrong one.
    let other = with(&backup, "keyId", "x");
    assert!(check_approval(&other, &change("backup", "id", "x")).is_err());
}
