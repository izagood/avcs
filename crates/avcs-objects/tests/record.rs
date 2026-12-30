//! Records, rule by rule. Each case changes one thing in a record that is right.

use avcs_core::value::Map;
use avcs_core::{Value, sha256_hex};
use avcs_objects::record::*;
use avcs_objects::signature::{Inner, inner_text};

const KEY: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\n-----END PUBLIC KEY-----\n";

fn other_key() -> String {
    let point = "PUAXw+hDiVqStwqnTRt+vJyYLM8uxJaMwM1V8Sr0Zgw=";
    KEY.replace("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=", point)
}

/// The base point of P-256.
const P256: &str = "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEaxfR8uEsQkf4vOblY6RA8ncDfYEt\n6zOg9KE5RdiYwpZP40Li/hp/m47n60p8D54WK84zV2sxXs7LtkBoN79R9Q==\n-----END PUBLIC KEY-----\n";

fn digest(name: &str) -> String {
    sha256_hex(name)
}

fn oid(kind: &str) -> String {
    format!("{kind}_{}", &digest(kind)[..32])
}

/// Read `text` with `<kind>` for an oid, `#x` for a hash and `KEY` for a key, and name in `refs`
/// what has to be there.
fn record(text: &str) -> Value {
    let mut text = text.replace("KEY", &KEY.replace('\n', "\\n"));
    text = text.replace("OTHER", &other_key().replace('\n', "\\n"));
    text = text.replace("SIG", &format!("{}==", "A".repeat(86)));
    text = text.replace("P256", &P256.replace('\n', "\\n"));
    let mut refs = Vec::new();
    for kind in [
        "blob",
        "tree",
        "operation",
        "intent",
        "session",
        "change",
        "commit",
        "proposal",
        "test_run",
        "test_change",
        "verification",
        "returned",
        "server_key",
        "grant",
        "git_import",
        "owner_approval",
        "server_member",
        "owner_keys",
        "owner_list",
        "owner_request",
        "owner_recovery",
        "moved",
        "hide",
        "erase",
    ] {
        let short = format!("<{kind}>");
        if text.contains(&short)
            && !["blob", "tree", "operation", "intent", "session"].contains(&kind)
        {
            refs.push((oid(kind), digest(kind).into()));
        }
        text = text.replace(&short, &oid(kind));
    }
    text = text
        .replace("#key", &sha256_hex(KEY))
        .replace("#other", &sha256_hex(other_key()))
        .replace("#request", &digest("owner_request"))
        .replace("#run", &digest("test_run"))
        .replace("#commit", &digest("commit"))
        .replace("#operation", &digest("operation"))
        .replace("#x", &digest("x"))
        .replace("$32", &digest("x")[..32]);
    let mut value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let zeros = format!("owner_approval_{}", "0".repeat(32));
    if text.contains(&zeros) {
        refs.push((zeros, "0".repeat(64).into()));
    }
    if !refs.is_empty() {
        set(&mut value, "refs", Value::Obj(refs.into_iter().collect()));
    }
    value
}

fn map(value: &mut Value) -> &mut Map {
    match value {
        Value::Obj(map) => map,
        _ => panic!("not an object"),
    }
}

fn set(value: &mut Value, name: &str, to: Value) {
    map(value).insert(name.to_owned(), to);
}

const END: &str = r#""repoId":"$32","createdAt":"2026-12-29T00:00:00.000Z","sig":"SIG""#;

fn change() -> String {
    format!(
        r##"{{"type":"change","view":"main","baseCommit":"<commit>","ops":["<operation>"],"opsDigest":"#x",
        "resultTree":"<tree>","resultDigest":"#x","intentOid":"<intent>","intentDigest":"#x",
        "sessionOid":"<session>","sessionDigest":"#x","moves":[{{"from":"a","to":"b/c"}}],
        "deletes":["a","b"],"by":"KEY",{END}}}"##
    )
}

fn verification() -> String {
    format!(
        r#"{{"type":"verification","changeOid":"<change>","verdict":"ok","note":"n","salt":"$32",
        "conversation":{{"id":"c","tool":"t","source":"call"}},"testReasons":[{{"path":"tests/a.rs","reason":"why"}}],"by":"KEY",{END}}}"#
    )
}

const RUN_JOB: &str = r#"{"name":"j","runner":"KEY","runnerOwner":"server","inputsDigest":null,"reusedFrom":null,
    "runsOn":"linux","image":null,"needs":[],"configOid":"<blob>","place":"runner","isolation":"machine",
    "result":"pass","steps":[{"name":null,"command":1,"exitCode":0,"ms":5}],"logOid":"<blob>","runnerSig":"SIG"}"#;

fn test_run(jobs: &str) -> String {
    format!(
        r##"{{"type":"test_run","baseCommit":"<commit>","changes":["<change>"],"treeOid":"<tree>","treeDigest":"#x",
        "purpose":"land","scope":"all","result":"pass","jobs":[{jobs}],"configs":[{{"oid":"<blob>","from":"commit"}}],
        "place":"runner","isolation":"machine","ticket":"$32","attempt":1,"startedAt":"2026-12-29T00:00:00.000Z",
        "finishedAt":"2026-12-29T00:00:01.000Z","repoId":"$32","sig":"SIG","serverKeyOid":"<server_key>","by":null}}"##
    )
}

fn test_change() -> String {
    format!(
        r#"{{"type":"test_change","changeOid":"<change>","items":[{{"path":"t","kind":"deleted","before":"<blob>","after":null}}],
        "matchedBy":["tests/"],"serverKeyOid":"<server_key>","by":null,{END}}}"#
    )
}

fn first_commit() -> String {
    format!(
        r##"{{"type":"commit","view":"main","seq":0,"prev":null,"treeOid":"<tree>","treeDigest":"#x","changes":[],
        "verifications":[],"testRun":null,"testChanges":[],"auth":[{{"oid":"<grant>","kind":"grant"}}],
        "root":{{"founder":"KEY","founderAccount":null,"founderSig":"SIG","serverKeyOid":"<server_key>","legacyRoots":[]}},
        "merged":[],"moves":[],"deletes":[],"mergeVersion":"change3/1",
        "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null,"legacyHead":null}},"serverKeyOid":"<server_key>","by":null,{END}}}"##
    )
}

fn local_commit() -> String {
    first_commit()
        .replace(r#""<server_key>""#, "null")
        .replace(r#""founderSig":"SIG""#, r#""founderSig":null"#)
        .replace(r#"{"oid":"<grant>","kind":"grant"}"#, "")
        .replace(r#""by":null"#, r#""by":"KEY""#)
}

fn commit() -> String {
    format!(
        r##"{{"type":"commit","view":"main","seq":1,"prev":"<commit>","treeOid":"<tree>","treeDigest":"#x",
        "changes":["<change>"],"verifications":["<verification>"],"testRun":"<test_run>","testChanges":["<test_change>"],
        "auth":[],"merged":[],"moves":[],"deletes":["a"],"mergeVersion":"change3/1","serverKeyOid":"<server_key>","by":null,{END}}}"##
    )
}

fn returned(reason: &str, conflicts: &str) -> String {
    format!(
        r#"{{"type":"returned","changeOid":"<change>","headCommit":"<commit>","reason":"{reason}",
        "conflicts":[{conflicts}],"serverKeyOid":"<server_key>","by":null,{END}}}"#
    )
}

fn lines(regions: &str) -> String {
    let conflict = format!(r#"{{"path":"a","kind":"lines","regions":[{regions}]}}"#);
    returned("conflict", &conflict)
}

fn region(base: &str, head: &str, change: &str) -> String {
    format!(r#"{{"base":{base},"head":{head},"change":{change}}}"#)
}

fn proposal() -> String {
    format!(
        r##"{{"type":"proposal","view":"main","baseCommit":"<commit>","ops":["<operation>"],"opsDigest":"#x",
        "resultTree":"<tree>","resultDigest":"#x","moves":[],"deletes":[],"title":"t","words":"w",
        "salt":"$32","by":"KEY",{END}}}"##
    )
}

fn git_import() -> String {
    format!(
        r#"{{"type":"git_import","headCommit":"0123456789012345678901234567890123456789","listOids":["<blob>"],
        "counts":{{"commits":1,"prCommits":0,"tags":0,"masked":0,"missing":0}},"nonce":"$32","by":"KEY",{END}}}"#
    )
}

fn grant() -> String {
    format!(
        r#"{{"type":"grant","key":"KEY","can":["read","write"],"parent":"<grant>","nonce":"$32",
        "serverKeyOid":null,"by":"KEY",{END}}}"#
    )
}

fn revoke() -> String {
    format!(
        r#"{{"type":"revoke","target":{{"keys":["KEY"]}},"mode":"single","nonce":"$32","serverKeyOid":null,"by":"KEY",{END}}}"#
    )
}

fn server_member() -> String {
    r#"{"type":"server_member","serverId":"$32","step":"add","key":"KEY","parent":null,"nonce":"$32","by":"KEY",
        "sig":"SIG",
        "createdAt":"2026-12-29T00:00:00.000Z"}"#
        .to_owned()
}

/// None of these is the number of an account.
const NO_ACCOUNTS: &[&str] = &[
    "",
    "a",
    "a@example.com",
    "0123456789abcdef0123456789abcde",
    "0123456789ABCDEF0123456789ABCDEF",
];

const BACKUP: &str = r##"{"id":"#key","kind":"backup","alg":"Ed25519","publicKey":"KEY"}"##;
const OTHER_BACKUP: &str =
    r##"{"id":"#other","kind":"backup","alg":"Ed25519","publicKey":"OTHER"}"##;
const PASSKEY: &str =
    r#"{"id":"AQID","kind":"passkey","alg":"ES256","publicKey":"P256","rpId":"r","synced":true}"#;

fn owner_keys() -> String {
    format!(
        r#"{{"type":"owner_keys","seq":0,"prev":null,"keys":[{BACKUP},{PASSKEY}],"listOid":"<owner_list>",
        "approvals":["<owner_approval>"],"place":"unknown","serverKeyOid":"<server_key>",{END}}}"#
    )
}

/// A list after the first one, so that one approval is enough.
fn owner_list() -> String {
    format!(
        r#"{{"type":"owner_list","scope":{{"serverId":"$32","account":"$32"}},"seq":1,"prev":"<owner_list>",
        "keys":[{BACKUP},{PASSKEY}],"place":"separate","approvals":["<owner_approval>"]}}"#
    )
}

const RECOVERY: &str = r##""recovery":{"publicKey":"KEY","alg":"Ed25519","enrollment":"#x"}"##;

fn owner_approval() -> String {
    r##"{"type":"owner_approval","requestOid":"<owner_request>","requestDigest":"#request","keyId":"1","alg":"ES256",
        "signature":"SIG","authenticatorData":"AQID","clientDataJSON":"e30="}"##
        .to_owned()
}

fn owner_recovery(step: &str, prev: &str) -> String {
    format!(
        r##"{{"type":"owner_recovery","scope":{{"serverId":"$32","account":"$32"}},"step":"{step}",
        "requestOid":"<owner_request>","requestDigest":"#request","listOid":"<owner_list>","prev":{prev},
        "factors":["google","something new"],"nonce":"$32","sig":"SIG","createdAt":"2026-12-29T00:00:00.000Z"}}"##
    )
}

const PAIR: &str = r##"{"oid":"<commit>","digest":"#commit"}"##;

fn server_key(step: &str) -> String {
    let (fields, signer) = match step {
        "first" => (
            r#""prev":null,"publicKey":"KEY","uses":["commit","test"]"#.to_owned(),
            r#""serverKeyOid":null,"by":null"#,
        ),
        "announce" => (
            r#""prev":"<server_key>","publicKey":"OTHER","uses":["commit"],"wait":86400,"newKeySig":"SIG""#
                .to_owned(),
            r#""serverKeyOid":"<server_key>","by":null"#,
        ),
        "withdraw" => (
            r#""prev":"<server_key>""#.to_owned(),
            r#""serverKeyOid":"<server_key>","by":null"#,
        ),
        "switch" => (
            format!(r#""prev":"<server_key>","publicKey":"KEY","uses":["test"],"throughCommit":{PAIR}"#),
            r#""serverKeyOid":"<server_key>","by":null"#,
        ),
        "cut" => (
            format!(
                r#""prev":"<server_key>","publicKey":"KEY","uses":["commit"],"wait":86400,"throughCommit":{PAIR},
                "moveOid":null,"approvals":["<owner_approval>"]"#
            ),
            r#""serverKeyOid":null,"by":null"#,
        ),
        _ => (
            format!(
                r#""prev":"<server_key>","publicKey":"KEY","uses":["commit"],"throughCommit":{PAIR},"moveOid":"<moved>""#
            ),
            r#""serverKeyOid":"<server_key>","by":null"#,
        ),
    };
    format!(r#"{{"type":"server_key","step":"{step}",{fields},"nonce":"$32",{signer},{END}}}"#)
}

fn moved(step: &str) -> String {
    let fields = match step {
        "move" => {
            r#""switchOid":"<server_key>","approvals":["<owner_approval>"],
            "toServer":{"serverId":"$32","address":"https://avcs.example:8443"}"#
        }
        _ => r#""releases":"<moved>","returnOid":"<server_key>","carries":["<hide>"]"#,
    };
    format!(
        r#"{{"type":"moved","step":"{step}","lastCommit":{PAIR},{fields},"nonce":"$32",
        "serverKeyOid":"<server_key>",{END}}}"#
    )
}

const BY_COMPUTER: &str = r#""serverKeyOid":null,"by":"KEY""#;
const BY_SERVER: &str = r#""serverKeyOid":"<server_key>","by":null"#;

/// A step by a computer, except the one that a server takes.
fn hide(step: &str) -> String {
    let prev = match step {
        "hide" => "null",
        _ => r#""<hide>""#,
    };
    let more = match step {
        "cancel_erase" | "cancel_unhide" => r#""via":"key","#,
        _ => "",
    };
    let signer = match step {
        "unhide" => BY_SERVER,
        _ => BY_COMPUTER,
    };
    format!(
        r#"{{"type":"hide","targets":["<blob>","<operation>"],"why":"secret","step":"{step}","prev":{prev},
        {more}"nonce":"$32",{signer},{END}}}"#
    )
}

fn erase() -> String {
    format!(
        r##"{{"type":"erase","hideOid":"<hide>","askOid":"<hide>","targets":[
        {{"oid":"<blob>","kind":"blob","digest":null}},{{"oid":"<operation>","kind":"operation","digest":"#operation"}}],
        "firstSentAt":"2026-12-29T00:00:00.000Z","erasedAt":"2027-01-05T00:00:00.000Z","headCommit":"<commit>",
        "remains":["backup","clones"],"serverKeyOid":"<server_key>",{END}}}"##
    )
}

const OF_REPO: &str = r#"{"repoId":"$32"}"#;
const OF_ACCOUNT: &str = r#"{"serverId":"$32","account":"$32"}"#;

/// The kinds of requests, with the least that each has.
fn asked() -> Vec<(&'static str, &'static str, String)> {
    let keys = format!(r#""keys":[{BACKUP},{PASSKEY}]"#);
    let commit = format!(r#""commit":{PAIR}"#);
    vec![
        ("register", OF_ACCOUNT, format!(r#"{keys},"place":"separate""#)),
        (
            "accept",
            OF_REPO,
            format!(r#"{commit},"serverKeyOid":"<server_key>","computers":["KEY"]"#),
        ),
        ("owner_keys", OF_ACCOUNT, keys.clone()),
        (
            "recover",
            OF_ACCOUNT,
            format!(r#"{keys},"place":"separate",{RECOVERY}"#),
        ),
        ("delete", OF_REPO, commit.clone()),
        ("restore", OF_REPO, r#""deleteRequest":"<owner_request>""#.to_owned()),
        (
            "transfer",
            OF_ACCOUNT,
            r#""repos":["$32"],"receiveOid":"<owner_request>","receiveApprovals":["owner_approval_00000000000000000000000000000000","<owner_approval>"]"#
                .to_owned(),
        ),
        ("receive", OF_ACCOUNT, r#""repos":["$32"],"computers":["KEY"]"#.to_owned()),
        ("alerts", OF_ACCOUNT, r##""destinations":["#x"]"##.to_owned()),
        ("publish", OF_REPO, format!(r#"{commit},"target":"repo""#)),
        ("cancel", OF_REPO, r#""target":"<owner_request>""#.to_owned()),
        (
            "server_key",
            OF_REPO,
            format!(r#""prev":"<server_key>","publicKey":"KEY","throughCommit":{PAIR}"#),
        ),
        ("add_computer", OF_REPO, r#""publicKey":"KEY","can":["read"]"#.to_owned()),
        ("unhide", OF_REPO, r#""hideOid":"<hide>""#.to_owned()),
        ("limit", OF_REPO, r#""publicKey":"KEY","limit":null"#.to_owned()),
    ]
}

fn request(kind: &str) -> String {
    let asked = asked();
    let found = asked.iter().find(|(name, ..)| *name == kind);
    let (_, scope, params) = found.unwrap_or_else(|| panic!("no {kind}"));
    let list = match kind {
        "register" => "null",
        _ => r#""<owner_list>""#,
    };
    let signer = match kind {
        "recover" => r#""by":null"#,
        _ => r#""by":"KEY","sig":"SIG""#,
    };
    format!(
        r#"{{"type":"owner_request","scope":{scope},"kind":"{kind}","params":{{{params}}},"listOid":{list},
        "nonce":"$32","createdAt":"2026-12-29T00:00:00.000Z",{signer}}}"#
    )
}

/// One of each kind that this version uses, and what else there is of some.
fn all() -> Vec<String> {
    vec![
        change(),
        verification(),
        test_run(RUN_JOB),
        test_change(),
        commit(),
        first_commit(),
        local_commit(),
        returned("test_failed", ""),
        lines(&region("[0,1]", "[0,2]", "[3,3]")),
        proposal(),
        git_import(),
        grant(),
        revoke(),
        server_member(),
        owner_keys(),
        owner_list(),
        owner_approval(),
        server_key("first"),
        server_key("announce"),
        server_key("withdraw"),
        server_key("switch"),
        server_key("return"),
        moved("move"),
        moved("release"),
        hide("hide"),
        hide("cancel_erase"),
        hide("unhide"),
        erase(),
        request("register"),
        request("delete"),
        request("limit"),
    ]
}

#[track_caller]
fn right(text: &str) {
    let found = check_record(&record(text), &[]);
    assert!(found.is_ok(), "{found:?}: {text}");
}

#[track_caller]
fn wrong(text: &str) {
    let found = check_record(&record(text), &[]);
    assert!(
        matches!(found, Err(RecordError::Invalid(_))),
        "{found:?}: {text}"
    );
}

#[track_caller]
fn newer(text: &str, names: &[&str]) {
    let found = check_record(&record(text), &[]);
    let names = names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(found, Err(RecordError::Newer(names)), "{text}");
}

/// `text` with `from` as `to`. It has to be there.
#[track_caller]
fn with(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "no {from} in {text}");
    text.replacen(from, to, 1)
}

#[track_caller]
fn plus(text: &str, field: &str) -> String {
    with(text, "{", &format!("{{{field},"))
}

#[test]
fn what_follows_the_rules_is_right() {
    let all = all();
    all.iter().for_each(|text| right(text));
    let kinds = all
        .iter()
        .map(|text| record(text).str_field("type").unwrap().to_owned());
    let kinds: std::collections::BTreeSet<String> = kinds.collect();
    let is_there = |kind: &str| kinds.contains(kind) || kind == "owner_recovery";
    assert!(known_kinds().all(is_there));
}

#[test]
fn must_is_looked_at_first() {
    for text in all() {
        // Known names only.
        right(&plus(&text, r#""must":["oid","refs"]"#));
        for name in ["x", "jobs[].x", "scope=x", "rule:x/1"] {
            // Whatever else is wrong with it.
            let broken = plus(&text, r#""x":1,"refs":5"#);
            newer(&plus(&broken, &format!(r#""must":["{name}"]"#)), &[name]);
        }
        for must in [
            r#"[]"#,
            r#"null"#,
            r#""x""#,
            r#"["b","a"]"#,
            r#"["a","a"]"#,
            "[1]",
            r#"[""]"#,
        ] {
            wrong(&plus(&text, &format!(r#""must":{must}"#)));
        }
    }
    let run = test_run(RUN_JOB);
    right(&plus(
        &run,
        r#""must":["jobs[].place","jobs[].place=unknown","scope=all"]"#,
    ));
    let run = with(&run, r#""scope":"all""#, r#""scope":"x""#);
    newer(&plus(&run, r#""must":["scope=x"]"#), &["scope=x"]);
    wrong(&run);
}

#[test]
fn what_is_not_known_is_kept_and_only_a_returned_is_closed() {
    for text in all() {
        let outside = plus(&text, r#""x":{"y":1}"#);
        if text.contains(r#""type":"returned""#) {
            wrong(&outside);
            newer(&plus(&outside, r#""must":["x"]"#), &["x"]);
        } else {
            right(&outside);
        }
    }
    right(&test_run(&plus(RUN_JOB, r#""x":1"#)));
    let regions = region("[0,1]", "[0,1]", "[0,1]");
    wrong(&with(&lines(&regions), r#""path""#, r#""text":"a","path""#));
    wrong(&lines(&plus(&regions, r#""options":[]"#)));
}

#[test]
fn a_value_that_is_not_known_is_refused() {
    for (text, from, to) in [
        (verification(), r#""ok""#, r#""maybe""#),
        (verification(), r#""call""#, r#""guess""#),
        (test_run(RUN_JOB), r#""land""#, r#""x""#),
        (test_run(RUN_JOB), r#""scope":"all""#, r#""scope":"zone:""#),
        (test_run(RUN_JOB), r#""from":"commit""#, r#""from":"x""#),
        (
            test_run(RUN_JOB),
            r#""runnerOwner":"server""#,
            r#""runnerOwner":"x""#,
        ),
        (test_change(), r#""deleted""#, r#""gone""#),
        (first_commit(), r#""kind":"empty""#, r#""kind":"x""#),
        (returned("test_failed", ""), "test_failed", "x"),
        (
            lines(&region("[0,1]", "[0,1]", "[0,1]")),
            r#""lines""#,
            r#""x""#,
        ),
        (change(), r#""type":"change""#, r#""type":"x""#),
    ] {
        right(&text);
        wrong(&with(&text, from, to));
    }
}

#[test]
fn every_record_names_its_repository_signer_and_refs() {
    for text in all() {
        let whole = record(&text);
        let is_there = |name: &str| whole.as_obj().unwrap().contains_key(name);
        let put = |name: &str, to: Option<Value>| {
            let mut value = whole.clone();
            match to {
                Some(to) => set(&mut value, name, to),
                None => _ = map(&mut value).remove(name),
            }
            matches!(check_record(&value, &[]), Err(RecordError::Invalid(_)))
        };
        let has_none = [r#""type":"owner_list""#, r#""type":"owner_approval""#];
        let names = match text.contains(r#""type":"owner_request""#) {
            true => &["sig"][..],
            false => &["repoId", "sig"],
        };
        let names = match text.contains(r#""type":"server_member""#) {
            true => &["serverId", "sig"][..],
            false => names,
        };
        let of = match text.contains(r#""type":"server_member""#) {
            true => "serverId",
            false => "repoId",
        };
        // An owner and what an owner approves are of no repository, and nobody else signs them.
        if has_none.iter().any(|kind| text.contains(kind)) {
            for name in ["repoId", "sig", "by", "serverKeyOid"] {
                assert!(put(name, Some(Value::Null)), "{name}: {text}");
            }
        } else {
            for name in names {
                assert!(put(name, None), "{name}: {text}");
                assert!(put(name, Some(Value::Null)), "{name}: {text}");
                assert!(put(name, Some("".into())), "{name}: {text}");
            }
            for id in [
                digest("x")[..31].to_owned(),
                digest("x")[..32].to_uppercase(),
            ] {
                assert!(put(of, Some(id.into())), "{text}");
            }
            // Both, or none, or no word about the one that did not sign.
            for (name, by) in [("by", KEY.to_owned()), ("serverKeyOid", oid("server_key"))] {
                let is_signer = whole.str_field(name).is_some();
                let other = match is_signer {
                    true => Value::Null,
                    false => by.into(),
                };
                assert!(put(name, Some(other)), "{name}: {text}");
                match is_there(name) {
                    true => assert!(put(name, None), "{name}: {text}"),
                    false => assert!(put(name, Some(Value::Null)), "{name}: {text}"),
                }
            }
        }
        // What it refers to, with another hash or none.
        let refs = whole.get("refs").and_then(Value::as_obj);
        let refs = refs.cloned().unwrap_or_default();
        for oid in refs.keys() {
            for digest in [None, Some(digest("x"))] {
                let mut less = refs.clone();
                match digest {
                    None => _ = less.remove(oid),
                    Some(digest) => _ = less.insert(oid.clone(), digest.into()),
                }
                let mut value = whole.clone();
                set(&mut value, "refs", Value::Obj(less));
                assert!(check_record(&value, &[]).is_err(), "{oid}: {text}");
            }
        }
        let mut more = refs.clone();
        more.insert(oid("tree"), digest("tree").into());
        let mut value = whole.clone();
        set(&mut value, "refs", Value::Obj(more));
        assert!(check_record(&value, &[]).is_err());
        // The oid that is written in it.
        let own = avcs_core::compute_oid(whole.str_field("type").unwrap(), whole.as_obj().unwrap());
        let mut value = whole.clone();
        set(&mut value, "oid", own.unwrap().into());
        assert!(check_record(&value, &[]).is_ok());
        set(&mut value, "oid", oid("change").into());
        assert!(check_record(&value, &[]).is_err());
        assert!(put("oid", Some(Value::Null)), "{text}");
        assert!(put("refs", Some(Value::Obj(Map::new()))), "{text}");
    }
}

#[test]
fn another_oid_is_wrong_whatever_must_says() {
    for text in all() {
        let mut value = record(&plus(&text, r#""must":["x"]"#));
        let kind = value.str_field("type").unwrap().to_owned();
        let own = avcs_core::compute_oid(&kind, value.as_obj().unwrap()).unwrap();
        set(&mut value, "oid", own.into());
        let newer = Err(RecordError::Newer(vec!["x".to_owned()]));
        assert_eq!(check_record(&value, &[]), newer, "{text}");
        for other in [oid(&kind).into(), Value::Num(5.0)] {
            set(&mut value, "oid", other);
            let found = check_record(&value, &[]);
            assert!(
                matches!(found, Err(RecordError::Invalid(_))),
                "{found:?}: {text}"
            );
        }
    }
}

#[test]
fn refs_names_kinds_and_in_a_returned_only_what_it_refers_to() {
    for text in all() {
        let with_ref = |kind: &str| {
            let mut value = record(&text);
            let refs = value.get("refs").and_then(Value::as_obj);
            let mut refs = refs.cloned().unwrap_or_default();
            refs.insert(oid(kind), digest(kind).into());
            set(&mut value, "refs", Value::Obj(refs));
            check_record(&value, &[])
        };
        let is_closed = text.contains(r#""type":"returned""#);
        for kind in ["new-kind_2", "proposal"] {
            assert_eq!(with_ref(kind).is_err(), is_closed, "{kind}: {text}");
        }
        for kind in ["", "a b", "Change", "한글", "a.b", "a\nb"] {
            assert!(with_ref(kind).is_err(), "{kind:?}: {text}");
        }
    }
}

#[test]
fn a_key_is_written_in_one_way() {
    for key in [
        KEY.replace('\n', "\r\n"),
        KEY.trim_end().to_owned(),
        KEY.replace("MCow", "MC\now"),
        KEY.replace("PUBLIC", "PRIVATE"),
        // The point that is its own double.
        KEY.replace(
            "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
            &format!("AQ{}=", "A".repeat(41)),
        ),
        "ai:x".to_owned(),
    ] {
        let mut value = record(&change());
        set(&mut value, "by", key.into());
        assert!(check_record(&value, &[]).is_err());
    }
}

#[test]
fn a_change_has_operations_and_paths() {
    let text = change();
    wrong(&with(&text, r#""ops":["<operation>"]"#, r#""ops":[]"#));
    let ops = |n| format!(r#""ops":[{}]"#, vec![r#""<operation>""#; n].join(","));
    right(&with(&text, r#""ops":["<operation>"]"#, &ops(5000)));
    wrong(&with(&text, r#""ops":["<operation>"]"#, &ops(5001)));
    for deletes in [
        r#"["b","a"]"#,
        r#"["a","a"]"#,
        r#"["/a"]"#,
        r#"["a/../b"]"#,
        r#"[".git/config"]"#,
        r#"[""]"#,
    ] {
        wrong(&with(&text, r#"["a","b"]"#, deletes));
    }
    wrong(&with(&text, "00:00:00.000Z", "00:00:00Z"));
    wrong(&with(&text, "12-29", "02-29"));
    right(&with(&text, "2026-12-29", "2028-02-29"));
    wrong(&with(&verification(), r#""salt":"$32","#, ""));
    wrong(&with(&proposal(), r#""salt":"$32","#, ""));
    let long = |n| format!(r#""note":"{}""#, "한".repeat(n));
    right(&with(&verification(), r#""note":"n""#, &long(2000)));
    wrong(&with(&verification(), r#""note":"n""#, &long(2001)));
}

#[test]
fn a_step_tells_which_command_not_what_it_was() {
    let run = |command: &str| {
        test_run(&with(
            RUN_JOB,
            r#""command":1"#,
            &format!(r#""command":{command}"#),
        ))
    };
    right(&run("7"));
    right(&run(r#""avcs:notes/1""#));
    for command in ["0", "1.5", r#""npm test""#, r#""avcs:x/1""#, "null"] {
        wrong(&run(command));
    }
}

#[test]
fn the_jobs_of_a_test_run_fit_together() {
    let other = with(
        RUN_JOB,
        r#""configOid":"<blob>""#,
        r#""configOid":"blob_00000000000000000000000000000000""#,
    );
    right(&test_run(&format!("{RUN_JOB},{other}")));
    wrong(&test_run(&format!("{RUN_JOB},{RUN_JOB}")));
    wrong(&test_run(""));
    // The weakest place counts.
    let unknown = with(&other, r#""place":"runner""#, r#""place":"unknown""#);
    let both = test_run(&format!("{RUN_JOB},{unknown}"));
    wrong(&both);
    let at = both.rfind(r#""place":"runner""#).unwrap();
    right(&format!(
        "{}{}",
        &both[..at],
        both[at..].replacen("runner", "unknown", 1)
    ));
    // It passes if all of it did.
    wrong(&test_run(&with(
        RUN_JOB,
        r#""result":"pass""#,
        r#""result":"fail""#,
    )));
    wrong(&test_run(&with(
        RUN_JOB,
        r#""exitCode":0"#,
        r#""exitCode":1"#,
    )));
    wrong(&test_run(&with(
        RUN_JOB,
        r#""runnerSig":"SIG""#,
        r#""runnerSig":null"#,
    )));
    newer(
        &test_run(&with(
            RUN_JOB,
            r#""runnerOwner":"server""#,
            r#""runnerOwner":"repo""#,
        )),
        &["jobs[].runnerOwner=repo"],
    );
}

#[test]
fn a_result_that_is_used_again_says_where_it_is_from() {
    let from = r##""reusedFrom":{"oid":"<test_run>","digest":"#run","configOid":"<blob>"}"##;
    let job = with(RUN_JOB, r#""reusedFrom":null"#, from);
    let job = with(
        &job,
        r#"[{"name":null,"command":1,"exitCode":0,"ms":5}]"#,
        "[]",
    );
    let job = with(&job, r#""logOid":"<blob>""#, r#""logOid":null"#);
    wrong(&test_run(&job));
    let unsigned = with(&job, r#""runnerSig":"SIG""#, r#""runnerSig":null"#);
    // Right, but not for this version.
    newer(&test_run(&unsigned), &["jobs[].reusedFrom"]);
    // Another hash than refs has.
    wrong(&test_run(&with(&unsigned, "#run", "#x")));
    wrong(&test_run(&with(
        &unsigned,
        r#","configOid":"<blob>"}"#,
        "}",
    )));
    let recheck = |job: &str| {
        let run = with(&test_run(job), r#""land""#, r#""recheck""#);
        with(&run, r#""changes":["<change>"]"#, r#""changes":[]"#)
    };
    wrong(&recheck(&unsigned));
    newer(&recheck(RUN_JOB), &["purpose=recheck"]);
}

#[test]
fn without_a_server_there_are_no_runners() {
    let job = with(RUN_JOB, r#""runner":"KEY""#, r#""runner":null"#);
    let job = with(&job, r#""runnerOwner":"server""#, r#""runnerOwner":null"#);
    let job = with(&job, r#""runnerSig":"SIG""#, r#""runnerSig":null"#);
    let job = with(&job, r#""place":"runner""#, r#""place":"same_computer""#);
    let local = |job: &str| {
        let run = with(&test_run(job), r#""<server_key>""#, "null");
        let run = with(&run, r#""by":null"#, r#""by":"KEY""#);
        let at = run.rfind(r#""place":"runner""#).unwrap();
        format!(
            "{}{}",
            &run[..at],
            run[at..].replacen("runner", "same_computer", 1)
        )
    };
    wrong(&local(&job));
    let run = with(&local(&job), r#""ticket":"$32""#, r#""ticket":null"#);
    right(&run);
    wrong(&with(&run, r#""runner":null"#, r#""runner":"KEY""#));
}

#[test]
fn the_first_commit_is_unlike_the_others() {
    let (first, local, next) = (first_commit(), local_commit(), commit());
    wrong(&with(&next, r#""seq":1"#, r#""seq":0"#));
    wrong(&with(&first, r#""seq":0"#, r#""seq":1"#));
    wrong(&with(&next, r#""prev":"<commit>""#, r#""prev":null"#));
    wrong(&with(
        &next,
        r#""testRun":"<test_run>""#,
        r#""testRun":null"#,
    ));
    wrong(&with(&next, r#"["<verification>"]"#, "[]"));
    wrong(&with(
        &first,
        r#""founderSig":"SIG""#,
        r#""founderSig":null"#,
    ));
    wrong(&with(
        &local,
        r#""founderSig":null"#,
        r#""founderSig":"SIG""#,
    ));
    wrong(&with(
        &local,
        r#""founderAccount":null"#,
        r#""founderAccount":"$32""#,
    ));
    let account = |to: &str| {
        let to = format!(r#""founderAccount":"{to}""#);
        with(&first, r#""founderAccount":null"#, &to)
    };
    right(&account("$32"));
    for id in NO_ACCOUNTS {
        wrong(&account(id));
    }
    wrong(&with(
        &first,
        r#""serverKeyOid":"<server_key>""#,
        r#""serverKeyOid":null"#,
    ));
    let grant = r#"{"oid":"<grant>","kind":"grant"}"#;
    wrong(&with(&first, grant, &format!("{grant},{grant}")));
    wrong(&with(&first, grant, r#"{"oid":"<grant>","kind":"revoke"}"#));
    wrong(&with(
        &local,
        r#""auth":[]"#,
        &format!(r#""auth":[{grant}]"#),
    ));
}

#[test]
fn a_returned_change_tells_where_lines_overlap() {
    let first = region("[0,1]", "[0,2]", "[4,4]");
    let next = |b: &str, h: &str, c: &str| lines(&format!("{first},{}", region(b, h, c)));
    right(&next("[1,1]", "[2,5]", "[4,6]"));
    // Before the one before it, in one of the files only.
    wrong(&next("[0,1]", "[2,5]", "[4,6]"));
    wrong(&next("[1,1]", "[1,5]", "[4,6]"));
    wrong(&next("[1,1]", "[2,5]", "[3,6]"));
    for wrong_one in ["[2,1]", "[-1,1]", "[0.5,1]", "[0]", "[0,1,2]", "null"] {
        wrong(&lines(&region(wrong_one, "[0,1]", "[0,1]")));
    }
    wrong(&lines(""));
    wrong(&returned("conflict", ""));
    let binary = r#"{"path":"a","kind":"binary","regions":[]}"#;
    right(&returned("conflict", binary));
    wrong(&returned("test_failed", binary));
    wrong(&returned(
        "conflict",
        &with(binary, "[]", &format!("[{first}]")),
    ));
    let link = with(binary, "binary", "link");
    right(&returned("conflict", &format!("{binary},{link}")));
    wrong(&returned("conflict", &format!("{link},{binary}")));
    wrong(&returned("conflict", &format!("{binary},{binary}")));
    let later = with(binary, r#""a""#, r#""b""#);
    wrong(&returned("conflict", &format!("{later},{binary}")));
}

#[test]
fn a_runner_signs_all_that_its_result_says() {
    let run = record(&test_run(RUN_JOB));
    let of = |run: &Value| inner_text(run, Inner::Runner(0)).unwrap();
    let text = of(&run);
    assert_eq!(text.len(), "avcs/2:runner_result:".len() + 64);
    let mut other = run.clone();
    for name in [
        "repoId",
        "ticket",
        "attempt",
        "scope",
        "purpose",
        "baseCommit",
        "changes",
        "treeOid",
        "treeDigest",
    ] {
        let mut other = run.clone();
        set(&mut other, name, "x".into());
        assert_ne!(of(&other), text, "{name}");
    }
    let set_job = |run: &mut Value, name: &str| match map(run).get_mut("jobs") {
        Some(Value::Arr(jobs)) => set(&mut jobs[0], name, "x".into()),
        _ => panic!("no jobs"),
    };
    for name in [
        "name",
        "runner",
        "runnerOwner",
        "inputsDigest",
        "runsOn",
        "image",
        "needs",
        "configOid",
        "place",
        "isolation",
        "result",
        "steps",
        "logOid",
    ] {
        let mut other = run.clone();
        set_job(&mut other, name);
        assert_ne!(of(&other), text, "{name}");
    }
    // What the server adds is not the runner's.
    for name in ["reusedFrom", "runnerSig"] {
        set_job(&mut other, name);
    }
    set(&mut other, "finishedAt", "x".into());
    assert_eq!(of(&other), text);
    assert!(inner_text(&run, Inner::Runner(1)).is_err());
}

#[test]
fn what_is_signed_names_the_kind_and_the_whole_hash() {
    let value = record(&change());
    let whole = avcs_core::compute_digest("change", value.as_obj().unwrap()).unwrap();
    let text = signed_text("change", value.as_obj().unwrap()).unwrap();
    assert_eq!(text, format!("avcs/2:change:{whole}"));
    let (a, b) = (digest("a"), digest("b"));
    let both = ops_digest([a.as_str(), b.as_str()]);
    assert_eq!(both, sha256_hex(format!("avcs/2:ops:{a}\n{b}\n")));
    assert_ne!(both, ops_digest([b.as_str(), a.as_str()]));
}

#[test]
fn a_grant_has_a_limit_only_for_a_newer_version() {
    let text = grant();
    right(&with(&text, r#""<grant>""#, "null"));
    wrong(&with(&text, r#""parent":"<grant>","#, ""));
    wrong(&with(&text, r#""write""#, r#""own""#));
    wrong(&with(&text, r#""nonce":"$32","#, ""));
    wrong(&plus(&text, r#""expiresAt":"tomorrow""#));
    newer(&plus(&text, r#""limit":["read"]"#), &["limit"]);
    right(&plus(&text, r#""approvals":["<owner_approval>"]"#));
    wrong(&plus(&text, r#""approvals":[]"#));
    let twice = r#""approvals":["<owner_approval>","<owner_approval>"]"#;
    wrong(&plus(&text, twice));
    wrong(&plus(&text, r#""limit":[]"#));
    for can in [r#"["write","read"]"#, r#"["read","read"]"#] {
        wrong(&with(&text, r#"["read","write"]"#, can));
        wrong(&plus(&text, &format!(r#""limit":{can}"#)));
    }
    right(&plus(&text, r#""account":"$32""#));
    for id in NO_ACCOUNTS {
        wrong(&plus(&text, &format!(r#""account":"{id}""#)));
    }
}

#[test]
fn a_revoke_names_keys_as_its_mode_says() {
    let text = revoke();
    let mode = |mode: &str| with(&text, "single", mode);
    right(&mode("below"));
    right(&plus(&mode("below"), r#""keep":["KEY"]"#));
    wrong(&plus(&text, r#""keep":["KEY"]"#));
    wrong(&plus(&mode("below"), r#""keep":[]"#));
    wrong(&plus(&mode("below"), r#""keep":["KEY","KEY"]"#));
    wrong(&with(&text, r#"["KEY"]"#, r#"["<grant>"]"#));
    wrong(&with(&text, r#"["KEY"]"#, "[]"));
    let (a, b) = match KEY < other_key().as_str() {
        true => ("KEY", "OTHER"),
        false => ("OTHER", "KEY"),
    };
    let two = &format!(r#"["{a}","{b}"]"#);
    wrong(&with(&mode("below"), r#"["KEY"]"#, two));
    let account = with(
        &mode("account"),
        r#"["KEY"]"#,
        &format!(r#"{two},"account":"$32""#),
    );
    right(&account);
    wrong(&with(&account, two, &format!(r#"["{b}","{a}"]"#)));
    wrong(&with(&account, two, &format!(r#"["{a}","{a}"]"#)));
    for id in NO_ACCOUNTS {
        let id = format!(r#""account":"{id}""#);
        wrong(&with(&account, r#""account":"$32""#, &id));
    }
    wrong(&with(&account, r#"account""#, r#"single""#));
    wrong(&mode("account"));
    wrong(&mode("owner"));
    let owner = plus(&mode("owner"), r#""approvals":["<owner_approval>"]"#);
    wrong(&owner);
    let owner = with(
        &owner,
        r#""serverKeyOid":null,"by":"KEY""#,
        r#""serverKeyOid":"<server_key>","by":null"#,
    );
    right(&owner);
    right(&with(&owner, r#"["KEY"]"#, two));
    let approvals = r#"["<owner_approval>"]"#;
    wrong(&with(&owner, approvals, "[]"));
    let twice = r#"["<owner_approval>","<owner_approval>"]"#;
    wrong(&with(&owner, approvals, twice));
}

#[test]
fn a_record_that_nobody_vouches_for_stops_nothing() {
    for kind in [
        "hide",
        "revoke",
        "erase",
        "server_key",
        "owner_keys",
        "owner_approval",
        "owner_recovery",
    ] {
        assert_eq!(halt(kind, false, false), Halt::Record, "{kind}");
        assert_eq!(halt(kind, false, true), Halt::Receiving, "{kind}");
        assert_eq!(halt(kind, true, false), Halt::Commits, "{kind}");
    }
    for kind in ["change", "grant", "returned", "proposal"] {
        assert_eq!(halt(kind, false, true), Halt::Record, "{kind}");
        assert_eq!(halt(kind, true, false), Halt::Commits, "{kind}");
        assert_eq!(halt(kind, true, true), Halt::Commits, "{kind}");
    }
}

/// As [`right`] and [`wrong`], for what this version does not use yet.
#[track_caller]
fn unused(text: &str, names: &[&str], is_right: bool) {
    newer(text, names);
    let found = check_unused_parts(&record(text));
    match is_right {
        true => assert!(found.is_ok(), "{found:?}: {text}"),
        false => assert!(
            matches!(found, Err(RecordError::Invalid(_))),
            "{found:?}: {text}"
        ),
    }
}

#[test]
fn an_owner_has_two_keys_that_differ() {
    for text in [owner_keys(), owner_list()] {
        let both = format!("{BACKUP},{PASSKEY}");
        let keys = |keys: &[&str]| with(&text, &both, &keys.join(","));
        wrong(&keys(&[]));
        wrong(&keys(&[BACKUP]));
        wrong(&keys(&[BACKUP, BACKUP]));
        // Another key as the same credential.
        let same_id = OTHER_BACKUP.replace("#other", "#key");
        wrong(&keys(&[BACKUP, &same_id]));
        wrong(&keys(&[&same_id, BACKUP]));
        // The same key as another credential.
        wrong(&keys(&[BACKUP, PASSKEY, &PASSKEY.replace("AQID", "AQIE")]));
        // In the order of the keys. That of the two others is not the order here.
        wrong(&keys(&[PASSKEY, BACKUP]));
        let (a, b) = match KEY < other_key().as_str() {
            true => (BACKUP, OTHER_BACKUP),
            false => (OTHER_BACKUP, BACKUP),
        };
        right(&keys(&[a, b]));
        wrong(&keys(&[b, a]));
        for (from, to) in [
            (r#""ES256""#, r#""Ed25519""#),
            (r#""ES256""#, r#""RS256""#),
            (r#""Ed25519""#, r#""ES256""#),
            (r#""backup""#, r#""x""#),
            (r#""synced":true"#, r#""synced":"true""#),
            (r#","synced":true"#, ""),
            (r#""rpId":"r","#, ""),
            (r#""kind":"backup""#, r#""kind":"backup","synced":false"#),
            ("#key", "#other"),
            ("AQID", "AQID="),
            ("AQID", ""),
            (r#""place":""#, r#""place":"x"#),
            (r#""rpId":"r""#, r#""rpId":"""#),
            (r#""rpId":"r""#, r#""rpId":"https://Evil/x y""#),
            (r#""rpId":"r""#, r#""rpId":"r.""#),
            (r#""kind":"backup""#, r#""kind":"backup","rpId":null"#),
        ] {
            wrong(&with(&text, from, to));
        }
    }
}

#[test]
fn a_key_of_p256_is_written_in_one_way() {
    let with_key = |pem: &str| {
        let mut value = record(&owner_list());
        let Some(Value::Arr(keys)) = map(&mut value).get_mut("keys") else {
            panic!("no keys")
        };
        set(&mut keys[1], "publicKey", pem.into());
        check_record(&value, &[])
    };
    assert_eq!(with_key(P256), Ok(()));
    let line = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEaxfR8uEsQkf4vOblY6RA8ncDfYEt";
    for pem in [
        P256.replace('\n', "\r\n"),
        P256.trim_end().to_owned(),
        P256.replace(&format!("{line}\n"), line),
        format!("{P256}\n"),
        format!(" {P256}"),
        P256.replace("PUBLIC", "PRIVATE"),
        // Not on the curve.
        P256.replace("R9Q==", "R9g=="),
        // Bits that nothing reads.
        P256.replace("R9Q==", "R9R=="),
        "x".to_owned(),
    ] {
        assert_ne!(pem, P256);
        let found = with_key(&pem);
        assert!(matches!(found, Err(RecordError::Invalid(_))), "{pem:?}");
    }
    // Computers have the other kind of key.
    wrong(&with(&change(), "KEY", "P256"));
}

#[test]
fn the_keys_of_a_repository_are_approved_or_released() {
    let text = owner_keys();
    let approvals = r#""approvals":["<owner_approval>"]"#;
    wrong(&with(&text, approvals, r#""approvals":[]"#));
    wrong(&with(&text, r#""listOid":"<owner_list>","#, ""));
    let next = with(
        &text,
        r#""seq":0,"prev":null"#,
        r#""seq":5,"prev":"<owner_keys>""#,
    );
    right(&next);
    let release = |text: &str| plus(text, r#""releaseOid":"<moved>""#);
    wrong(&release(&next));
    right(&with(&release(&next), approvals, r#""approvals":[]"#));
    wrong(&with(&release(&text), approvals, r#""approvals":[]"#));

    let confirmed = |text: &str| plus(text, r#""confirmOid":"<owner_recovery>""#);
    unused(&confirmed(&next), &["confirmOid"], true);
    unused(&confirmed(&text), &["confirmOid"], false);
    // It waits for a newer version whatever is in there.
    let odd = plus(&next, r#""confirmOid":1"#);
    unused(&odd, &["confirmOid"], false);
}

#[test]
fn a_list_of_keys_has_approvals_and_no_signature() {
    let text = owner_list();
    for field in [
        r#""sig":"SIG""#,
        r#""by":"KEY""#,
        r#""serverKeyOid":"<server_key>""#,
        r#""repoId":"$32""#,
    ] {
        wrong(&plus(&text, field));
        wrong(&plus(&owner_approval(), field));
    }
    // When it was made is not known, and no matter.
    for field in [r#""createdAt":null"#, r#""createdAt":"tomorrow""#] {
        right(&plus(&text, field));
        right(&plus(&owner_approval(), field));
    }
    let approvals = r#"["<owner_approval>"]"#;
    wrong(&with(&text, approvals, "[]"));
    let account = r#""account":"$32""#;
    right(&with(&text, &format!(",{account}"), ""));
    for id in NO_ACCOUNTS {
        wrong(&with(&text, account, &format!(r#""account":"{id}""#)));
    }
    wrong(&with(&text, "$32", "s"));
    // Each key of the first list approves it.
    let first = with(
        &text,
        r#""seq":1,"prev":"<owner_list>""#,
        r#""seq":0,"prev":null"#,
    );
    wrong(&first);
    wrong(&with(
        &first,
        approvals,
        r#"["<owner_approval>","<owner_approval>"]"#,
    ));
    let mut value = record(&first);
    let other = format!("owner_approval_{}", &digest("other")[..32]);
    let mut oids = vec![oid("owner_approval"), other.clone()];
    oids.sort();
    let both = |oids: &[String]| Value::Arr(oids.iter().cloned().map(Value::from).collect());
    set(&mut value, "approvals", both(&oids));
    assert!(matches!(
        check_record(&value, &[]),
        Err(RecordError::Invalid(_))
    ));
    let Some(Value::Obj(refs)) = map(&mut value).get_mut("refs") else {
        panic!("no refs")
    };
    refs.insert(other, digest("other").into());
    assert_eq!(check_record(&value, &[]), Ok(()));
    oids.reverse();
    set(&mut value, "approvals", both(&oids));
    assert!(check_record(&value, &[]).is_err());
}

#[test]
fn what_recovers_a_list_waits_for_a_newer_version() {
    let text = plus(&owner_list(), RECOVERY);
    unused(&text, &["recovery"], true);
    for (from, to) in [
        ("#x", &digest("x")[..63]),
        ("#x", &digest("x").to_uppercase()),
        (
            r#""publicKey":"KEY","alg":"Ed25519","enr"#,
            r#""publicKey":"KEY","alg":"ES256","enr"#,
        ),
    ] {
        unused(&with(&text, from, to), &["recovery"], false);
    }
    let recovered = plus(&text, r#""recoveryOid":"<owner_recovery>""#);
    unused(&recovered, &["recovery", "recoveryOid"], true);
    let first = with(
        &recovered,
        r#""seq":1,"prev":"<owner_list>""#,
        r#""seq":0,"prev":null"#,
    );
    unused(&first, &["recovery", "recoveryOid"], false);
}

#[test]
fn an_approval_is_of_a_passkey_or_of_another_key() {
    let text = owner_approval();
    let passkey = r#","authenticatorData":"AQID","clientDataJSON":"e30=""#;
    right(&with(&text, passkey, r#","origin":"https://example.com""#));
    wrong(&with(&text, passkey, ""));
    wrong(&with(&text, r#","clientDataJSON":"e30=""#, ""));
    wrong(&plus(&text, r#""origin":"https://example.com""#));
    wrong(&with(&text, "#request", "#x"));
    for (from, to) in [
        ("SIG", "AQID"),
        ("SIG", ""),
        ("AQID", "AQI"),
        ("e30=", "e30"),
        ("e30=", "e31="),
    ] {
        wrong(&with(&text, from, to));
    }
    let at = |origin: &str| with(&text, passkey, &format!(r#","origin":"{origin}""#));
    right(&at("https://a-1.example.com:8443"));
    right(&at("https://xn--9t4b11yi5a.com"));
    right(&at("https://127.0.0.1:8443"));
    right(&at("https://1.example"));
    for origin in [
        "http://example.com",
        "https://",
        "https://example.com/",
        "https://Example.com",
        "https://example..com",
        "https://example.com:443",
        "https://example.com:",
        "https://example.com:080",
        "https://example.com:65536",
        "https://a@example.com",
        "https://한글.com",
        "https://127.1",
        "https://0x7f.1",
        "https://127.0.0.0x1",
        "https://127.0.0.01",
        "https://127.0.0.256",
        "https://a.127.0.0.1",
        "https://[::1]",
        "https://a_b.example.com",
        "https://example.com.",
    ] {
        wrong(&at(origin));
    }
}

#[test]
fn a_recovery_follows_its_start() {
    let kind = &["owner_recovery"];
    let start = r#""<owner_recovery>""#;
    for step in ["start", "confirm"] {
        unused(&owner_recovery(step, "null"), kind, true);
        unused(&owner_recovery(step, start), kind, false);
    }
    for step in ["cancel", "finish"] {
        unused(&owner_recovery(step, start), kind, true);
        unused(&owner_recovery(step, "null"), kind, false);
    }
    let text = owner_recovery("start", "null");
    unused(&plus(&text, r#""repoId":"$32""#), kind, false);
    // Who it says signed it comes before everything else.
    for field in [r#""by":"KEY""#, r#""serverKeyOid":"<server_key>""#] {
        wrong(&plus(&text, field));
    }
    unused(&owner_recovery("x", "null"), kind, false);
    unused(&with(&text, "#request", "#x"), kind, false);
    let factors = r#"["google","something new"]"#;
    unused(&with(&text, factors, r#"["b","a"]"#), kind, false);
    // What it says it needs comes first.
    newer(&plus(&text, r#""must":["x"]"#), &["x"]);
}

/// What may be left out of some record, and what is null in some, by the kind and the path.
#[test]
fn there_is_one_way_to_say_nothing() {
    let run = test_run(RUN_JOB);
    let owner = with(&revoke(), r#""single""#, r#""owner""#);
    for (text, field) in [
        (change(), "proposalOid"),
        (change(), "replaces"),
        (first_commit(), "must"),
        (commit(), "root"),
        (commit(), "origin"),
        (returned("test_failed", ""), "testRun"),
        (returned("test_failed", ""), "resigns"),
        (proposal(), "replaces"),
        (git_import(), "prev"),
        (grant(), "limit"),
        (grant(), "replaces"),
        (grant(), "approvals"),
        (grant(), "account"),
        (grant(), "expiresAt"),
        (revoke(), "keep"),
        (revoke(), "approvals"),
        (owner_keys(), "releaseOid"),
        (owner_keys(), "confirmOid"),
        (owner_list(), "replacesList"),
        (owner_list(), "recovery"),
        (owner_list(), "recoveryOid"),
        (owner_approval(), "origin"),
    ] {
        right(&text);
        wrong(&plus(&text, &format!(r#""{field}":null"#)));
    }
    wrong(&with(
        &revoke(),
        r#"{"keys":["KEY"]}"#,
        r#"{"keys":["KEY"],"account":null}"#,
    ));
    wrong(&owner);
    for (text, field) in [
        (first_commit(), r#""prev":null,"#),
        (first_commit(), r#""testRun":null,"#),
        (first_commit(), r#""founderAccount":null,"#),
        (first_commit(), r#""ref":null,"#),
        (first_commit(), r#","legacyHead":null"#),
        (first_commit(), r#","legacyRoots":[]"#),
        (local_commit(), r#""founderSig":null,"#),
        (test_change(), r#","after":null"#),
        (run.clone(), r#""runnerOwner":"server","#),
        (run.clone(), r#""inputsDigest":null,"#),
        (run.clone(), r#""reusedFrom":null,"#),
        (run.clone(), r#""image":null,"#),
        (run.clone(), r#""name":null,"#),
        (run.clone(), r#""logOid":"<blob>","#),
        (run, r#","runnerSig":"SIG""#),
        (server_member(), r#""parent":null,"#),
        (owner_keys(), r#""prev":null,"#),
        (change(), r#""deletes":["a","b"],"#),
    ] {
        right(&text);
        wrong(&with(&text, field, ""));
    }
}

#[test]
fn a_list_without_an_order_of_its_own_is_in_that_of_its_bytes() {
    let (a, b) = (r#"{"from":"a","to":"b/c"}"#, r#"{"from":"b","to":"a"}"#);
    let moves = |list: &[&str]| with(&change(), a, &list.join(","));
    right(&moves(&[a, b]));
    wrong(&moves(&[b, a]));
    wrong(&moves(&[a, a]));
    let why = r#"{"path":"tests/a.rs","reason":"why"}"#;
    // Names that cannot be the key of an object, and the second is not normalized.
    let more = [
        r#"{"path":"tests/\ud83d\ude00.rs","reason":""}"#,
        r#"{"path":"tests/e\u0301.rs","reason":""}"#,
    ];
    let reasons = |list: &[&str]| with(&verification(), why, &list.join(","));
    right(&reasons(&[why, more[1], more[0]]));
    wrong(&reasons(&[why, more[0], more[1]]));
    wrong(&reasons(&[why, why]));
    wrong(&reasons(&[&with(why, "tests/a.rs", "../a")]));
    let (from_change, from_commit) = (
        r#"{"oid":"<blob>","from":"change"}"#,
        r#"{"oid":"<blob>","from":"commit"}"#,
    );
    let configs = |list: &[&str]| with(&test_run(RUN_JOB), from_commit, &list.join(","));
    right(&configs(&[from_change, from_commit]));
    wrong(&configs(&[from_commit, from_change]));
    wrong(&configs(&[from_commit, from_commit]));
    let rules = |list: &str| with(&test_change(), r#"["tests/"]"#, list);
    right(&rules(r#"["test/","tests/"]"#));
    wrong(&rules(r#"["tests/","test/"]"#));
    let twice = r#"["<verification>","<verification>"]"#;
    wrong(&with(&commit(), r#"["<verification>"]"#, twice));
    let merged = |list: &str| with(&commit(), r#""merged":[]"#, &format!(r#""merged":{list}"#));
    right(&merged(r#"["a","b"]"#));
    wrong(&merged(r#"["b","a"]"#));
}

#[test]
fn a_signature_is_one_text() {
    let signature = format!("{}==", "A".repeat(86));
    for to in [
        r#"{"keyId":"k","alg":"ed25519","sig":"SIG"}"#.to_owned(),
        format!(r#""{}""#, signature.trim_end_matches('=')),
        format!(r#""{}B==""#, &signature[..85]),
        format!(r#""{}-_A==""#, &signature[..83]),
        r#""s""#.to_owned(),
    ] {
        for (text, name) in [
            (change(), "sig"),
            (first_commit(), "founderSig"),
            (test_run(RUN_JOB), "runnerSig"),
        ] {
            let from = format!(r#""{name}":"SIG""#);
            wrong(&with(&text, &from, &format!(r#""{name}":{to}"#)));
        }
    }
}

/// `text` without the field `name`, and with it as null.
fn less(text: &str, name: &str) -> [Value; 2] {
    let mut value = record(text);
    let mut null = value.clone();
    assert!(map(&mut value).remove(name).is_some(), "no {name}: {text}");
    set(&mut null, name, Value::Null);
    [value, null]
}

#[track_caller]
fn wrong_value(value: &Value) {
    let found = check_unused_parts(value);
    assert!(
        matches!(found, Err(RecordError::Invalid(_))),
        "{found:?}: {value:?}"
    );
}

#[test]
fn a_step_of_a_server_key_has_its_own_fields() {
    let steps = ["first", "announce", "withdraw", "switch", "cut", "return"];
    let some = [
        (r#""publicKey":"KEY""#, "publicKey", &steps[..]),
        (
            r#""uses":["commit"]"#,
            "uses",
            &["first", "announce", "switch", "cut", "return"],
        ),
        (r#""wait":86400"#, "wait", &["announce", "cut"]),
        (r#""newKeySig":"SIG""#, "newKeySig", &["announce"]),
        (r#""moveOid":"<moved>""#, "moveOid", &["cut", "return"]),
        (r#""approvals":["<owner_approval>"]"#, "approvals", &["cut"]),
        (
            r##""throughCommit":{"oid":"<commit>","digest":"#commit"}"##,
            "throughCommit",
            &["switch", "cut", "return"],
        ),
    ];
    for step in steps {
        let text = server_key(step);
        assert_eq!(check_unused_parts(&record(&text)), Ok(()), "{step}");
        for (field, name, with_it) in some {
            let has = with_it.contains(&step) && (name, step) != ("publicKey", "withdraw");
            if has {
                let [without, null] = less(&text, name);
                wrong_value(&without);
                if (name, step) != ("moveOid", "cut") {
                    wrong_value(&null);
                }
            } else {
                wrong_value(&record(&plus(&text, field)));
                wrong_value(&record(&plus(&text, &format!(r#""{name}":null"#))));
            }
        }
        less(&text, "prev").iter().take(1).for_each(wrong_value);
        // Who signs.
        for signer in [BY_COMPUTER, BY_SERVER, r#""serverKeyOid":null,"by":null"#] {
            let from = text.rfind(r#""serverKeyOid""#).unwrap();
            let to = from + text[from..].find(r#","repoId""#).unwrap();
            let other = format!("{}{signer}{}", &text[..from], &text[to..]);
            let is_right = match step {
                "first" | "cut" => !signer.contains("KEY") && !signer.contains("<"),
                "withdraw" => signer != r#""serverKeyOid":null,"by":null"#,
                _ => signer == BY_SERVER,
            };
            let found = check_unused_parts(&record(&other));
            assert_eq!(found.is_ok(), is_right, "{found:?}: {other}");
        }
    }
}

#[test]
fn the_first_key_of_a_server_may_have_the_word_of_an_older_root() {
    let root = r#""legacyRootSig":{"key":"KEY","sig":"SIG"}"#;
    right(&plus(&server_key("first"), root));
    for step in ["announce", "withdraw", "switch", "return"] {
        wrong(&plus(&server_key(step), root));
    }
    wrong(&with(
        &server_key("first"),
        r#""prev":null"#,
        r#""prev":"<server_key>""#,
    ));
    let announce = server_key("announce");
    wrong(&with(
        &announce,
        r#""prev":"<server_key>""#,
        r#""prev":null"#,
    ));
    for wait in ["0", "86399", "-1", "null"] {
        wrong(&with(&announce, "86400", wait));
    }
    right(&with(&announce, "86400", "86401"));
    let first = server_key("first");
    for uses in [
        "[]",
        r#"["test","commit"]"#,
        r#"["test","test"]"#,
        r#"["x"]"#,
    ] {
        wrong(&with(&first, r#"["commit","test"]"#, uses));
    }
    wrong(&with(&first, "KEY", "P256"));
    let switch = server_key("switch");
    wrong(&with(&switch, "#commit", "#x"));
    wrong(&with(&switch, "#commit", "x"));
}

#[test]
fn a_cut_waits_for_a_newer_version() {
    let cut = server_key("cut");
    unused(&cut, &["step=cut"], true);
    let moved = with(&cut, r#""moveOid":null"#, r#""moveOid":"<moved>""#);
    unused(&moved, &["step=cut"], true);
    // What is wrong with it is said by this version.
    wrong(&with(&cut, r#"["<owner_approval>"]"#, "[]"));
    wrong(&with(
        &cut,
        r#"["<owner_approval>"]"#,
        r#"["<owner_approval>","<owner_approval>"]"#,
    ));
    wrong(&with(&cut, "86400", "0"));
}

#[test]
fn a_repository_moves_and_is_released() {
    let (there, back) = (moved("move"), moved("release"));
    for name in ["switchOid", "toServer", "approvals", "lastCommit", "nonce"] {
        less(&there, name).iter().for_each(wrong_value);
    }
    for name in ["releases", "returnOid", "lastCommit"] {
        less(&back, name).iter().for_each(wrong_value);
    }
    let none = with(&back, r#","carries":["<hide>"]"#, "");
    right(&none);
    wrong(&plus(&none, r#""carries":[]"#));
    wrong(&plus(&none, r#""carries":["<commit>"]"#));
    for field in [
        r#""releases":"<moved>""#,
        r#""returnOid":"<server_key>""#,
        r#""carries":["<hide>"]"#,
    ] {
        wrong(&plus(&there, field));
    }
    for field in [
        r#""switchOid":"<server_key>""#,
        r#""approvals":["<owner_approval>"]"#,
        r#""toServer":{"serverId":"$32","address":"https://a.example"}"#,
    ] {
        wrong(&plus(&back, field));
    }
    for text in [there, back] {
        right(&plus(&text, r#""resigns":"<moved>""#));
        wrong(&plus(&text, r#""resigns":null"#));
        wrong(&with(&text, "#commit", "#x"));
    }
    let text = moved("move");
    for address in [
        "http://avcs.example",
        "https://avcs.example/",
        "https://127.1",
    ] {
        wrong(&with(&text, "https://avcs.example:8443", address));
    }
}

#[test]
fn a_step_of_hiding_is_signed_by_a_computer_or_by_the_server() {
    let steps = [
        "hide",
        "ask_erase",
        "cancel_erase",
        "ask_unhide",
        "cancel_unhide",
        "unhide",
    ];
    for step in steps {
        let text = hide(step);
        right(&text);
        match step {
            "unhide" => wrong(&with(&text, BY_SERVER, BY_COMPUTER)),
            _ => wrong(&with(&text, BY_COMPUTER, BY_SERVER)),
        }
        let approved = plus(&text, r#""approvals":["<owner_approval>"]"#);
        match step {
            "unhide" => right(&approved),
            _ => wrong(&approved),
        }
        let link = r#""via":"link""#;
        match step.starts_with("cancel") {
            true => {
                let linked = with(&text, r#""via":"key""#, link);
                wrong(&linked);
                right(&with(&linked, BY_COMPUTER, BY_SERVER));
                wrong(&with(&text, r#""via":"key","#, ""));
            }
            false => wrong(&plus(&text, link)),
        }
        let from = plus(&text, r#""from":{"repoId":"$32","hideOid":"<hide>"}"#);
        wrong(&from);
        if step == "hide" {
            right(&with(&from, BY_COMPUTER, BY_SERVER));
            right(&with(&text, r#""prev":null"#, r#""prev":"<hide>""#));
        } else {
            wrong(&with(&text, r#""prev":"<hide>""#, r#""prev":null"#));
        }
        right(&plus(&text, r#""masked":"<blob>""#));
        wrong(&plus(&text, r#""masked":null"#));
    }
}

#[test]
fn what_is_hidden_need_not_be_here_or_of_a_kind_that_can_be() {
    let targets = r#"["<blob>","<operation>"]"#;
    let of = |oids: &[String]| {
        let mut oids: Vec<_> = oids.iter().map(|oid| format!("{oid:?}")).collect();
        oids.sort();
        with(&hide("hide"), targets, &format!("[{}]", oids.join(",")))
    };
    // Not in refs, and with another hash there.
    let id = "0".repeat(32);
    let ours = [
        "blob",
        "intent",
        "operation",
        "proposal",
        "session",
        "verification",
    ];
    let ours = ours.map(|kind| format!("{kind}_{id}"));
    let others = ["commit", "revoke", "tree", "new-kind"].map(|kind| format!("{kind}_{id}"));
    let text = of(&[&ours[..], &others[..]].concat());
    right(&text);
    let mut value = record(&text);
    assert_eq!(hidden(&value), ours);
    let refs = [(ours[3].clone(), format!("{id}{}", "1".repeat(32)).into())];
    set(&mut value, "refs", Value::Obj(refs.into_iter().collect()));
    assert_eq!(check_record(&value, &[]), Ok(()));
    for odd in [
        "blob_1",
        "blob",
        "",
        "한글_00000000000000000000000000000000",
    ] {
        wrong(&of(&[ours[0].clone(), odd.to_owned()]));
    }
    wrong(&of(&[ours[0].clone(), ours[0].clone()]));
    wrong(&with(&hide("hide"), targets, r#"["<operation>","<blob>"]"#));
    // Other fields are in refs as in any record.
    let mut value = record(&hide("ask_erase"));
    map(&mut value).remove("refs");
    wrong_value(&value);
}

#[test]
fn an_erase_says_what_is_gone_and_when() {
    let text = erase();
    for (from, to) in [
        (r#""kind":"blob""#, r#""kind":"intent""#),
        (
            r#"{"oid":"<blob>","kind":"blob","digest":null}"#,
            r##"{"oid":"<commit>","kind":"commit","digest":null}"##,
        ),
        (
            r#""kind":"blob","digest":null"#,
            r##""kind":"blob","digest":"#x""##,
        ),
        (r#""kind":"blob","digest":null"#, r#""kind":"blob""#),
        ("#operation", "#x"),
        ("2027-01-05T00:00:00.000Z", "2027-01-04T23:59:59.999Z"),
        ("2027-01-05T00:00:00.000Z", "2026-12-28T00:00:00.000Z"),
        (r#"["backup","clones"]"#, r#"["clones","backup"]"#),
        (r#"["backup","clones"]"#, r#"["x"]"#),
        (r#""remains""#, r#""x""#),
        (r#""headCommit":"<commit>","#, ""),
        (r#""askOid":"<hide>","#, ""),
    ] {
        wrong(&with(&text, from, to));
    }
    // Even the right hash of a blob: what was erased could be guessed with it.
    let hash = format!(r#""kind":"blob","digest":"{}""#, digest("blob"));
    let blob = with(&text, r#""kind":"blob","digest":null"#, &hash);
    wrong(&blob);
    right(&with(&text, r#"["backup","clones"]"#, "[]"));
    // An operation without a salt has no hash here.
    right(&with(&text, r##""#operation""##, "null"));
    right(&plus(&text, r#""resigns":"<erase>""#));
    let last = r##"{"oid":"<operation>","kind":"operation","digest":"#operation"}"##;
    wrong(&with(&text, last, &format!("{last},{last}")));
    right(&with(&text, r#""askOid""#, r#""x":null,"askOid""#));
}

#[test]
fn a_request_has_what_its_kind_has_and_nothing_else() {
    for (kind, scope, _) in asked() {
        let text = request(kind);
        if kind == "recover" {
            // Its own test looks at it.
            continue;
        }
        right(&text);
        let other = match scope {
            OF_REPO => OF_ACCOUNT,
            _ => OF_REPO,
        };
        let moved = with(&text, scope, other);
        match kind {
            "cancel" => right(&moved),
            _ => wrong(&moved),
        }
        wrong(&with(&text, scope, "{}"));
        wrong(&with(&text, scope, r#"{"repoId":"$32","serverId":"$32"}"#));
        wrong(&with(&text, scope, r#"{"account":"$32"}"#));
        if scope == OF_ACCOUNT {
            right(&with(&text, scope, r#"{"serverId":"$32"}"#));
        }
        for x in ["1", "null"] {
            let more = with(&text, r#""params":{"#, &format!(r#""params":{{"x":{x},"#));
            wrong(&more);
            newer(&plus(&more, r#""must":["params.x"]"#), &["params.x"]);
        }
        // Each of them, with the parameters of the others.
        for (other, _, params) in asked() {
            let (_, _, own) = asked()
                .into_iter()
                .find(|(name, ..)| *name == kind)
                .unwrap();
            if own != params && !(own.contains(&params) || params.contains(&own)) {
                let text = with(&text, &format!("{{{own}}}"), &format!("{{{params}}}"));
                let found = check_record(&record(&text), &[]);
                assert!(found.is_err(), "{kind} with what is for {other}");
            }
        }
        let params = record(&text)
            .get("params")
            .unwrap()
            .as_obj()
            .unwrap()
            .clone();
        for name in params.keys() {
            let mut value = record(&text);
            let mut fewer = params.clone();
            fewer.remove(name);
            set(&mut value, "params", Value::Obj(fewer.clone()));
            wrong_value(&value);
            if (kind, name.as_str()) != ("limit", "limit") {
                fewer.insert(name.clone(), Value::Null);
                set(&mut value, "params", Value::Obj(fewer));
                wrong_value(&value);
            }
        }
        let list = match kind {
            "register" => (r#""listOid":null"#, r#""listOid":"<owner_list>""#),
            _ => (r#""listOid":"<owner_list>""#, r#""listOid":null"#),
        };
        wrong(&with(&text, list.0, list.1));
        right(&plus(&text, r#""saidOid":"<blob>""#));
        wrong(&plus(&text, r#""saidOid":null"#));
        wrong(&plus(&text, r#""repoId":"$32""#));
    }
    let text = with(
        &request("unhide"),
        r#""kind":"unhide""#,
        r#""kind":"runners""#,
    );
    wrong(&text);
    newer(
        &plus(&text, r#""must":["kind=runners"]"#),
        &["kind=runners"],
    );
}

#[test]
fn a_request_to_recover_waits_for_a_newer_version() {
    let names = &["kind=recover"];
    let text = request("recover");
    unused(&text, names, true);
    unused(&with(&text, RECOVERY, r#""x":1"#), names, false);
    unused(
        &with(&text, "Ed25519\",\"enr", "ES256\",\"enr"),
        names,
        false,
    );
    unused(&with(&text, OF_ACCOUNT, OF_REPO), names, false);
}

#[test]
fn who_signed_comes_before_what_is_newer() {
    let must = r#""must":["x"]"#;
    // As the server and a computer at once.
    let both = with(
        &returned("test_failed", ""),
        r#""by":null"#,
        r#""by":"KEY""#,
    );
    wrong(&plus(&both, must));
    let both = with(&server_key("withdraw"), r#""by":null"#, r#""by":"KEY""#);
    wrong(&plus(&both, must));
    // As who does not sign this kind.
    wrong(&plus(&plus(&erase(), r#""by":"KEY""#), must));
    wrong(&plus(&plus(&erase(), r#""by":null"#), must));
    newer(&plus(&erase(), must), &["x"]);
}

#[test]
fn who_asks_in_the_window_of_the_owner_does_not_sign() {
    let (signed, unsigned) = (r#""by":"KEY","sig":"SIG""#, r#""by":null"#);
    for (kind, ..) in asked() {
        let text = request(kind);
        if kind == "recover" {
            let names = &["kind=recover"];
            unused(&with(&text, unsigned, signed), names, false);
            let odd = with(&text, unsigned, r#""by":null,"sig":"SIG""#);
            unused(&odd, names, false);
            continue;
        }
        right(&with(&text, signed, unsigned));
        wrong(&with(&text, signed, r#""by":"KEY""#));
        wrong(&with(&text, signed, r#""by":null,"sig":"SIG""#));
        wrong(&with(&text, signed, r#""by":null,"sig":null"#));
        wrong(&with(&text, signed, r#""sig":"SIG""#));
    }
}

#[test]
fn what_is_left_out_of_a_request_asks_for_nothing_more() {
    let param = |kind: &str, field: &str| {
        with(
            &request(kind),
            r#""params":{"#,
            &format!(r#""params":{{{field},"#),
        )
    };
    let limit = |to: &str| {
        with(
            &request("limit"),
            r#""limit":null"#,
            &format!(r#""limit":{to}"#),
        )
    };
    right(&limit(r#"["read"]"#));
    for to in [
        "[]",
        r#"["write","read"]"#,
        r#"["read","read"]"#,
        r#"["own"]"#,
    ] {
        wrong(&limit(to));
    }
    right(&param("add_computer", r#""endOthers":true"#));
    wrong(&param("add_computer", r#""endOthers":false"#));
    right(&param("accept", r#""replacesRepo":"$32""#));
    right(&param("server_key", r#""moveOid":"<moved>""#));
    wrong(&param("server_key", r#""moveOid":null"#));
    wrong(&with(
        &request("receive"),
        r#""computers":["KEY"]"#,
        r#""computers":[]"#,
    ));
    wrong(&with(&request("alerts"), "#x", "someone@example.com"));
    // Nowhere to go, and nothing to give or to take.
    wrong(&with(&request("alerts"), r##"["#x"]"##, "[]"));
    for kind in ["transfer", "receive"] {
        let repos = r#""repos":["$32"]"#;
        wrong(&with(&request(kind), repos, r#""repos":[]"#));
    }
    let transfer = request("transfer");
    wrong(&with(&transfer, r#","<owner_approval>""#, ""));

    for kind in ["register", "owner_keys"] {
        right(&param(kind, RECOVERY));
        let other = with(RECOVERY, "Ed25519", "ES256");
        wrong(&param(kind, &other));
        let both = format!("{BACKUP},{PASSKEY}");
        wrong(&with(&request(kind), &both, BACKUP));
        wrong(&with(&request(kind), &both, &format!("{PASSKEY},{BACKUP}")));
        let hidden = plus(BACKUP, r#""x":1"#);
        wrong(&with(&request(kind), BACKUP, &hidden));
    }
    let to = r#""moveTo":{"serverId":"$32","address":"https://a.example","publicKey":"KEY",
        "listOid":"<owner_list>","repos":["$32"]}"#;
    right(&param("owner_keys", to));
    wrong(&param(
        "owner_keys",
        &with(to, "https://a.example", "https://a.example/"),
    ));
    wrong(&param(
        "owner_keys",
        &with(to, r#""repos""#, r#""x":1,"repos""#),
    ));
    wrong(&param("register", to));

    let publish = |to: &str| {
        let to = format!(r#""target":"{to}""#);
        with(&request("publish"), r#""target":"repo""#, &to)
    };
    right(&publish("https://github.com/a-b/c.d_e-f"));
    for to in [
        "",
        "Repo",
        "https://github.com/a",
        "https://github.com/a/",
        "https://github.com/a/..",
        "https://github.com/a/b/c",
        "https://github.com/a/b?c",
        "https://github.com.example.com/a/b",
        "http://github.com/a/b",
    ] {
        wrong(&publish(to));
    }
}

#[test]
fn two_keys_of_an_owner_do_not_share_an_id() {
    let second = PASSKEY.replace("ES256", "Ed25519").replace("P256", "OTHER");
    let two = |id: &str| {
        let mut keys = [PASSKEY.to_owned(), second.replace("AQID", id)];
        keys.sort_by_key(|key| record(key).str_field("publicKey").map(str::to_owned));
        keys.join(",")
    };
    for text in [owner_keys(), owner_list()] {
        let keys = |id: &str| with(&text, &format!("{BACKUP},{PASSKEY}"), &two(id));
        right(&keys("AQIE"));
        wrong(&keys("AQID"));
    }
}

#[test]
fn only_the_first_keys_have_the_number_0_and_follow_none() {
    let first = owner_keys();
    right(&first);
    wrong(&with(&first, r#""seq":0"#, r#""seq":5"#));
    wrong(&with(&first, r#""prev":null"#, r#""prev":"<owner_keys>""#));
    let next = owner_list();
    right(&next);
    wrong(&with(&next, r#""prev":"<owner_list>""#, r#""prev":null"#));
    wrong(&with(&next, r#""seq":1"#, r#""seq":0"#));
}

#[test]
fn a_recovery_with_another_oid_is_wrong_and_not_newer() {
    let text = owner_recovery("start", "null");
    newer(&text, &["owner_recovery"]);
    let mut value = record(&text);
    let other = format!("owner_recovery_{}", &digest("another")[..32]);
    set(&mut value, "oid", other.into());
    let found = check_record(&value, &[]);
    assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
}

#[test]
fn nothing_is_twice_among_the_roots_and_the_changes_of_tests() {
    let roots = |of: &str| {
        let field = format!(r#""legacyRoots":[{of}]"#);
        with(&first_commit(), r#""legacyRoots":[]"#, &field)
    };
    let rules = &[Rule::LegacyHead];
    let named = |of: &str| record(&plus(&roots(of), r#""must":["rule:legacy_head/1"]"#));
    assert_eq!(check_record(&named(r#""KEY""#), rules), Ok(()));
    let twice = check_record(&named(r#""KEY","KEY""#), rules);
    assert!(matches!(twice, Err(RecordError::Invalid(_))), "{twice:?}");
    let one = r#"["<test_change>"]"#;
    wrong(&with(
        &commit(),
        one,
        r#"["<test_change>","<test_change>"]"#,
    ));

    let items = |of: [&str; 2]| {
        let item = |path| {
            format!(r#"{{"path":"{path}","kind":"deleted","before":"<blob>","after":null}}"#)
        };
        let both = of.map(item).join(",");
        with(&test_change(), &item("t"), &both)
    };
    right(&items(["a", "b"]));
    wrong(&items(["b", "a"]));
    wrong(&items(["a", "a"]));
}

#[test]
fn the_name_of_a_file_of_tests_stays_as_it_is() {
    // The second has a letter and its accent apart, as another form of the third.
    for name in ["tests/\u{1f600}.rs", "tests/e\u{301}.rs", "tests/\u{e9}.rs"] {
        let text = with(&verification(), "tests/a.rs", name);
        right(&text);
        let Some(Value::Arr(reasons)) = record(&text).get("testReasons").cloned() else {
            panic!("no reasons");
        };
        assert_eq!(reasons[0].str_field("path"), Some(name));
    }
}

/// The first commit of a repository that was there before it had commits. It goes on from the
/// checkpoint `head`, and has these older roots, and names the rule for that.
fn commit_after_older(tree: &str, head: &str, roots: &str) -> String {
    let origin = r#""legacyTreeHash":null,"legacyHead":null"#;
    let text = with(
        &first_commit(),
        origin,
        &format!(r#""legacyTreeHash":{tree},"legacyHead":{head}"#),
    );
    let text = with(
        &text,
        r#""legacyRoots":[]"#,
        &format!(r#""legacyRoots":[{roots}]"#),
    );
    plus(&text, r#""must":["rule:legacy_head/1"]"#)
}

const FOLLOWS: &[Rule] = &[Rule::LegacyHead];

/// Whether `value` is refused, by one that follows the rule and by one that does not.
#[track_caller]
fn wrong_for_all(value: &Value) {
    for rules in [FOLLOWS, &[]] {
        let found = check_record(value, rules);
        assert!(
            matches!(found, Err(RecordError::Invalid(_))),
            "{rules:?}: {found:?}"
        );
    }
}

#[test]
fn the_first_commit_after_older_records_names_the_rule_for_that() {
    let head = format!(r#""{}""#, oid("checkpoint"));
    for (tree, head, roots) in [
        (r##""#x""##, head.as_str(), r#""KEY""#),
        (r##""#x""##, &head, ""),
        // It had no checkpoint.
        (r##""#x""##, "null", r#""KEY""#),
        (r##""#x""##, "null", ""),
        ("null", "null", r#""KEY""#),
    ] {
        let text = commit_after_older(tree, head, roots);
        assert_eq!(check_record(&record(&text), FOLLOWS), Ok(()), "{text}");
        newer(&text, &["rule:legacy_head/1"]);
        // Another rule, or another version of this, is not this one.
        for name in ["rule:legacy_head/2", "rule:x/1"] {
            let other = record(&with(&text, "rule:legacy_head/1", name));
            let names = vec![name.to_owned()];
            assert_eq!(
                check_record(&other, FOLLOWS),
                Err(RecordError::Newer(names))
            );
        }
        let must = r#""must":["rule:legacy_head/1"],"#;
        wrong_for_all(&record(&with(&text, must, "")));
        wrong_for_all(&record(&with(&text, must, r#""must":["origin"],"#)));
    }
}

#[test]
fn an_older_head_is_a_checkpoint_with_the_hash_of_its_files() {
    let head = format!(r#""{}""#, oid("checkpoint"));
    let text = commit_after_older(r##""#x""##, &head, "");
    let refused = |text: &str| {
        let found = check_record(&record(text), FOLLOWS);
        assert!(
            matches!(found, Err(RecordError::Invalid(_))),
            "{found:?}: {text}"
        );
    };
    refused(&with(&text, &format!(r#","legacyHead":{head}"#), ""));
    for other in [r#""""#, r#""x""#, r#""<commit>""#, "1"] {
        refused(&with(&text, &head, other));
    }
    for roots in ["", r#""KEY""#] {
        refused(&commit_after_older("null", &head, roots));
    }
    // There is nothing older here that would take the rule.
    let field = format!(r#""legacyHead":{head}"#);
    let text = with(&first_commit(), r#""legacyHead":null"#, &field);
    wrong_for_all(&record(&text));
}

#[test]
fn an_older_head_is_not_in_refs() {
    let head = format!(r#""{}""#, oid("checkpoint"));
    let mut value = record(&commit_after_older(r##""#x""##, &head, ""));
    assert_eq!(check_record(&value, FOLLOWS), Ok(()));
    let mut refs = value.get("refs").and_then(Value::as_obj).unwrap().clone();
    refs.insert(oid("checkpoint"), digest("checkpoint").into());
    set(&mut value, "refs", Value::Obj(refs));
    let found = check_record(&value, FOLLOWS);
    assert!(matches!(found, Err(RecordError::Invalid(_))), "{found:?}");
}

#[test]
fn a_rule_is_for_one_kind() {
    for text in all() {
        let text = plus(&text, r#""must":["rule:legacy_head/1"]"#);
        let found = check_record(&record(&text), FOLLOWS);
        let is_for_it = text.contains(r#""type":"commit""#);
        assert_eq!(found.is_ok(), is_for_it, "{found:?}: {text}");
    }
}
