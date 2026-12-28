//! Records, rule by rule. Each case changes one thing in a record that is right.

use avcs_core::value::Map;
use avcs_core::{Value, sha256_hex};
use avcs_objects::record::*;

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
        .replace("#x", &digest("x"))
        .replace("$32", &digest("x")[..32]);
    let mut value = Value::from_json(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    set(&mut value, "refs", Value::Obj(refs.into_iter().collect()));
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

const END: &str = r#""repoId":"r","createdAt":"2026-12-29T00:00:00.000Z""#;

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
        "conversation":{{"id":"c","tool":"t","source":"call"}},"testReasons":{{"tests/a.rs":"why"}},"by":"KEY",{END}}}"#
    )
}

const RUN_JOB: &str = r#"{"name":"j","runner":"KEY","runnerOwner":"server","inputsDigest":null,"reusedFrom":null,
    "runsOn":"linux","image":null,"needs":[],"configOid":"<blob>","place":"runner","isolation":"machine",
    "result":"pass","steps":[{"name":null,"command":1,"exitCode":0,"ms":5}],"logOid":"<blob>","runnerSig":"s"}"#;

fn test_run(jobs: &str) -> String {
    format!(
        r##"{{"type":"test_run","baseCommit":"<commit>","changes":["<change>"],"treeOid":"<tree>","treeDigest":"#x",
        "purpose":"land","scope":"all","result":"pass","jobs":[{jobs}],"configs":[{{"oid":"<blob>","from":"commit"}}],
        "place":"runner","isolation":"machine","ticket":"$32","attempt":1,"startedAt":"2026-12-29T00:00:00.000Z",
        "finishedAt":"2026-12-29T00:00:01.000Z","repoId":"r","serverKeyOid":"<server_key>","by":null}}"##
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
        "root":{{"founder":"KEY","founderAccount":null,"founderSig":"s","serverKeyOid":"<server_key>","legacyRoots":[]}},
        "merged":[],"moves":[],"deletes":[],"mergeVersion":"change3/1",
        "origin":{{"kind":"empty","ref":null,"legacyTreeHash":null}},"serverKeyOid":"<server_key>","by":null,{END}}}"##
    )
}

fn local_commit() -> String {
    first_commit()
        .replace(r#""<server_key>""#, "null")
        .replace(r#""founderSig":"s""#, r#""founderSig":null"#)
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
        "conflicts":[{conflicts}],"testRun":null,"serverKeyOid":"<server_key>","by":null,{END}}}"#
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
        "resultTree":"<tree>","resultDigest":"#x","moves":[],"deletes":[],"title":"t","words":"w","replaces":null,
        "salt":"$32","by":"KEY",{END}}}"##
    )
}

fn git_import() -> String {
    format!(
        r#"{{"type":"git_import","headCommit":"0123456789012345678901234567890123456789","prev":null,"listOids":["<blob>"],
        "counts":{{"commits":1,"prCommits":0,"tags":0,"masked":0,"missing":0}},"nonce":"$32","by":"KEY",{END}}}"#
    )
}

fn grant() -> String {
    format!(
        r#"{{"type":"grant","key":"KEY","can":["read","write"],"parent":"<grant>","replaces":null,"nonce":"$32",
        "serverKeyOid":null,"by":"KEY",{END}}}"#
    )
}

fn revoke() -> String {
    format!(
        r#"{{"type":"revoke","target":{{"keys":["KEY"]}},"mode":"single","nonce":"$32","serverKeyOid":null,"by":"KEY",{END}}}"#
    )
}

fn server_member() -> String {
    r#"{"type":"server_member","serverId":"s","step":"add","key":"KEY","parent":null,"nonce":"$32","by":"KEY",
        "createdAt":"2026-12-29T00:00:00.000Z"}"#
        .to_owned()
}

const BACKUP: &str = r##"{"id":"#key","kind":"backup","alg":"Ed25519","publicKey":"KEY"}"##;
const OTHER_BACKUP: &str =
    r##"{"id":"#other","kind":"backup","alg":"Ed25519","publicKey":"OTHER"}"##;
const PASSKEY: &str =
    r#"{"id":"AQID","kind":"passkey","alg":"ES256","publicKey":"P256","rpId":"r","synced":true}"#;

fn owner_keys() -> String {
    format!(
        r#"{{"type":"owner_keys","seq":0,"prev":null,"keys":[{BACKUP},{PASSKEY}],"listOid":"<owner_list>",
        "approvals":["<owner_approval>"],"releaseOid":null,"confirmOid":null,"place":"unknown",
        "serverKeyOid":"<server_key>","by":null,{END}}}"#
    )
}

/// A list after the first one, so that one approval is enough.
fn owner_list() -> String {
    format!(
        r#"{{"type":"owner_list","scope":{{"serverId":"$32","account":"a"}},"seq":1,"prev":"<owner_list>",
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
        r##"{{"type":"owner_recovery","scope":{{"serverId":"$32","account":"a"}},"step":"{step}",
        "requestOid":"<owner_request>","requestDigest":"#request","listOid":"<owner_list>","prev":{prev},
        "factors":["google","something new"],"nonce":"$32","createdAt":"2026-12-29T00:00:00.000Z"}}"##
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
    ]
}

#[track_caller]
fn right(text: &str) {
    let found = check_record(&record(text));
    assert!(found.is_ok(), "{found:?}: {text}");
}

#[track_caller]
fn wrong(text: &str) {
    let found = check_record(&record(text));
    assert!(
        matches!(found, Err(RecordError::Invalid(_))),
        "{found:?}: {text}"
    );
}

#[track_caller]
fn newer(text: &str, names: &[&str]) {
    let found = check_record(&record(text));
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
        right(&plus(&text, r#""must":["refs"]"#));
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
        // An owner and what an owner approves are of no repository, and nobody else signs them.
        let is_owner = ["owner_list", "owner_approval"]
            .iter()
            .any(|kind| text.contains(&format!(r#""type":"{kind}""#)));
        if is_owner {
        } else if text.contains(r#""type":"server_member""#) {
            wrong(&with(&text, r#""serverId":"s""#, r#""x":1"#));
        } else {
            wrong(&with(&text, r#""repoId":"r""#, r#""x":1"#));
        }
        // Both, or none.
        let is_server = record(&text).str_field("serverKeyOid").is_some();
        if is_owner {
        } else if is_server {
            wrong(&with(&text, r#""by":null"#, r#""by":"KEY""#));
            let at = text.rfind(r#""serverKeyOid":"<server_key>""#).unwrap();
            wrong(&format!(
                "{}{}",
                &text[..at],
                text[at..].replacen(r#""<server_key>""#, "null", 1)
            ));
        } else {
            let at = text.rfind(r#""by":"KEY""#).unwrap();
            wrong(&format!(
                "{}{}",
                &text[..at],
                text[at..].replacen(r#""KEY""#, "null", 1)
            ));
        }
        // What it refers to, with another hash or none.
        let whole = record(&text);
        let refs = whole.get("refs").unwrap().as_obj().unwrap();
        for oid in refs.keys() {
            for digest in [None, Some(digest("x"))] {
                let mut less = refs.clone();
                match digest {
                    None => _ = less.remove(oid),
                    Some(digest) => _ = less.insert(oid.clone(), digest.into()),
                }
                let mut value = whole.clone();
                set(&mut value, "refs", Value::Obj(less));
                assert!(check_record(&value).is_err(), "{oid}: {text}");
            }
        }
        let mut more = refs.clone();
        more.insert(oid("tree"), digest("tree").into());
        let mut value = whole.clone();
        set(&mut value, "refs", Value::Obj(more));
        assert!(check_record(&value).is_err());
        // The oid that is written in it.
        let own = avcs_core::compute_oid(whole.str_field("type").unwrap(), whole.as_obj().unwrap());
        let mut value = whole.clone();
        set(&mut value, "oid", own.unwrap().into());
        assert!(check_record(&value).is_ok());
        set(&mut value, "oid", oid("change").into());
        assert!(check_record(&value).is_err());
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
        assert_eq!(check_record(&value), newer, "{text}");
        for other in [oid(&kind).into(), Value::Num(5.0)] {
            set(&mut value, "oid", other);
            let found = check_record(&value);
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
            let mut refs = value.get("refs").unwrap().as_obj().unwrap().clone();
            refs.insert(oid(kind), digest(kind).into());
            set(&mut value, "refs", Value::Obj(refs));
            check_record(&value)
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
        assert!(check_record(&value).is_err());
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
        r#""runnerSig":"s""#,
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
    let from = r##""reusedFrom":{"oid":"<test_run>","digest":"#x","configOid":"<blob>"}"##;
    let job = with(RUN_JOB, r#""reusedFrom":null"#, from);
    let job = with(
        &job,
        r#"[{"name":null,"command":1,"exitCode":0,"ms":5}]"#,
        "[]",
    );
    let job = with(&job, r#""logOid":"<blob>""#, r#""logOid":null"#);
    wrong(&test_run(&job));
    let unsigned = with(&job, r#""runnerSig":"s""#, r#""runnerSig":null"#);
    // Right, but not for this version.
    newer(&test_run(&unsigned), &["jobs[].reusedFrom"]);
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
    let job = with(&job, r#""runnerSig":"s""#, r#""runnerSig":null"#);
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
    wrong(&with(&first, r#""founderSig":"s""#, r#""founderSig":null"#));
    wrong(&with(&local, r#""founderSig":null"#, r#""founderSig":"s""#));
    wrong(&with(
        &local,
        r#""founderAccount":null"#,
        r#""founderAccount":"a""#,
    ));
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
    let of = |run: &Value| runner_result_text(run.as_obj().unwrap(), 0).unwrap();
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
    assert!(runner_result_text(run.as_obj().unwrap(), 1).is_err());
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
}

#[test]
fn a_revoke_names_keys_as_its_mode_says() {
    let text = revoke();
    let mode = |mode: &str| with(&text, "single", mode);
    right(&mode("below"));
    right(&plus(&mode("below"), r#""keep":["KEY"]"#));
    wrong(&plus(&text, r#""keep":["KEY"]"#));
    wrong(&with(&text, r#"["KEY"]"#, r#"["<grant>"]"#));
    wrong(&with(&text, r#"["KEY"]"#, "[]"));
    let two = r#"["KEY","OTHER"]"#;
    wrong(&with(&mode("below"), r#"["KEY"]"#, two));
    let account = with(
        &mode("account"),
        r#"["KEY"]"#,
        &format!(r#"{two},"account":"a""#),
    );
    right(&account);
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
    wrong(&with(&owner, r#"["<owner_approval>"]"#, "[]"));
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
        check_record(&value)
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
    // The server signs, and nobody else.
    let by = r#""serverKeyOid":null,"by":"KEY""#;
    wrong(&with(
        &text,
        r#""serverKeyOid":"<server_key>","by":null"#,
        by,
    ));

    let next = with(&text, r#""prev":null"#, r#""prev":"<owner_keys>""#);
    right(&next);
    let released = with(&next, r#""releaseOid":null"#, r#""releaseOid":"<moved>""#);
    wrong(&released);
    right(&with(&released, approvals, r#""approvals":[]"#));
    let first = with(&text, r#""releaseOid":null"#, r#""releaseOid":"<moved>""#);
    wrong(&with(&first, approvals, r#""approvals":[]"#));

    let confirmed = |text: &str| {
        with(
            text,
            r#""confirmOid":null"#,
            r#""confirmOid":"<owner_recovery>""#,
        )
    };
    unused(&confirmed(&next), &["confirmOid"], true);
    unused(&confirmed(&text), &["confirmOid"], false);
    // It waits for a newer version whatever is in there.
    let odd = with(&next, r#""confirmOid":null"#, r#""confirmOid":1"#);
    unused(&odd, &["confirmOid"], false);
}

#[test]
fn a_list_of_keys_has_approvals_and_no_signature() {
    let text = owner_list();
    for field in [
        r#""sig":"s""#,
        r#""by":"KEY""#,
        r#""serverKeyOid":"<server_key>""#,
        r#""repoId":"r""#,
    ] {
        wrong(&plus(&text, field));
        wrong(&plus(&owner_approval(), field));
    }
    let approvals = r#"["<owner_approval>"]"#;
    wrong(&with(&text, approvals, "[]"));
    right(&with(&text, r#","account":"a""#, ""));
    for (from, to) in [
        (r#""account":"a""#, r#""account":"a b""#.to_owned()),
        (r#""account":"a""#, r#""account":"""#.to_owned()),
        (
            r#""account":"a""#,
            format!(r#""account":"{}""#, "a".repeat(65)),
        ),
        ("$32", "s".to_owned()),
    ] {
        wrong(&with(&text, from, &to));
    }
    // Each key of the first list approves it.
    let first = with(&text, r#""prev":"<owner_list>""#, r#""prev":null"#);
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
    assert!(matches!(check_record(&value), Err(RecordError::Invalid(_))));
    let Some(Value::Obj(refs)) = map(&mut value).get_mut("refs") else {
        panic!("no refs")
    };
    refs.insert(other, digest("other").into());
    assert_eq!(check_record(&value), Ok(()));
    oids.reverse();
    set(&mut value, "approvals", both(&oids));
    assert!(check_record(&value).is_err());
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
    let first = with(&recovered, r#""prev":"<owner_list>""#, r#""prev":null"#);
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
    for field in [
        r#""by":"KEY""#,
        r#""serverKeyOid":"<server_key>""#,
        r#""repoId":"r""#,
    ] {
        unused(&plus(&text, field), kind, false);
    }
    unused(&owner_recovery("x", "null"), kind, false);
    unused(&with(&text, "#request", "#x"), kind, false);
    let factors = r#"["google","something new"]"#;
    unused(&with(&text, factors, r#"["b","a"]"#), kind, false);
    // What it says it needs comes first.
    newer(&plus(&text, r#""must":["x"]"#), &["x"]);
}
