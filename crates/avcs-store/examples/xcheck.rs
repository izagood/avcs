//! Test driver for `test/cross`: exposes this implementation to the TypeScript suite.
//!
//! Reads one JSON request per line, `{"cmd": …}`, and answers each with one line:
//! `{"ok": …}` or `{"err": "…"}`. Not a user-facing tool.

use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

use avcs_core::{Value, assert_interop_safe, canonicalize, decode_cbor, encode_cbor, identity};
use avcs_objects::AnyObject;
use avcs_store::keystore::{KeyFile, Keystore};
use avcs_store::lock::LockOptions;
use avcs_store::redaction::apply_redactions;
use avcs_store::{ObjectStore, find_repo_root};
use serde_json::{Value as Json, json};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Res<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&s[i..i + 2], 16)?))
        .collect()
}

/// Everything a reader can learn from a store.
fn dump(s: &ObjectStore, keys: &[Json]) -> Res<Json> {
    let mut objects = serde_json::Map::new();
    for oid in s.list_oids(None)? {
        objects.insert(oid.clone(), (&s.get(&oid)?).into());
    }
    let oplog: Vec<Json> = s
        .read_op_log()?
        .into_iter()
        .map(|e| match e.meta {
            Some(m) => json!({ "oid": e.oid, "meta": {
                "lamport": m.lamport, "line": m.line, "workspace": m.workspace } }),
            None => json!({ "oid": e.oid }),
        })
        .collect();
    let index = keys
        .iter()
        .filter_map(Json::as_str)
        .map(|k| Ok((k.to_owned(), json!(s.read_entity_index(k)?))))
        .collect::<Res<serde_json::Map<_, _>>>()?;
    Ok(json!({
        "objects": objects, "oplog": oplog, "objlog": s.read_obj_log()?, "index": index,
        "refs": s.list_refs()?, "head": s.get_head()?,
    }))
}

fn run(req: &Json) -> Res<Json> {
    let text = |k: &str| {
        req[k]
            .as_str()
            .ok_or_else(|| format!("missing string `{k}`"))
    };
    let list = |k: &str| req[k].as_array().cloned().unwrap_or_default();
    let store = || Ok::<_, String>(ObjectStore::new(text("dir")?));
    Ok(match text("cmd")? {
        "codec" => {
            let v: Value = req["value"].clone().into();
            json!({
                "canonical": canonicalize(&v)?,
                "cbor": hex(&encode_cbor(&v)?),
                "safe": assert_interop_safe(&v, "$").is_ok(),
            })
        }
        "decode" => (&decode_cbor(&unhex(text("hex")?)?)?).into(),
        "init" => {
            store()?.init()?;
            Json::Null
        }
        "put" => json!(store()?.put(&req["object"].clone().into())?),
        "putMany" => {
            let objs: Vec<Value> = list("objects").into_iter().map(Into::into).collect();
            let puts = store()?.put_many(&objs)?;
            json!(
                puts.iter()
                    .map(|p| json!([p.oid, p.existed]))
                    .collect::<Vec<_>>()
            )
        }
        "batch" => {
            let s = store()?;
            let mut b = s.batch();
            for o in list("objects") {
                b.put(&o.into())?;
            }
            b.commit()?;
            Json::Null
        }
        "index" => {
            store()?.append_entity_index(text("key")?, text("oid")?)?;
            Json::Null
        }
        "setRef" => {
            store()?.set_ref(text("name")?, text("oid")?)?;
            Json::Null
        }
        "setHead" => {
            store()?.set_head(text("name")?)?;
            Json::Null
        }
        "pack" => json!(store()?.pack()?),
        "redact" => json!(apply_redactions(&store()?)?),
        "fsck" => {
            let r = store()?.fsck(req["rebuild"] == true)?;
            let mut out = serde_json::to_value(&r)?;
            out["ok"] = r.ok().into();
            out
        }
        "dump" => dump(&store()?, &list("keys"))?,
        // Oids whose typed view does not reproduce the stored value exactly.
        "typedMismatches" => {
            let s = store()?;
            let mut bad = Vec::new();
            for v in s.list(None)? {
                let v = v?;
                match AnyObject::from_value(&v).and_then(|o| o.to_value()) {
                    Ok(back) if back == v => {}
                    Ok(_) => bad.push(format!("{:?}: changed", v.str_field("oid"))),
                    Err(e) => bad.push(format!("{:?}: {e}", v.str_field("oid"))),
                }
            }
            json!(bad)
        }
        "root" => json!(find_repo_root(Path::new(text("dir")?))),
        "storeDir" => json!(store()?.root()),
        "increment" => {
            let s = store()?;
            let file = Path::new(text("dir")?).join("counter");
            for _ in 0..req["times"].as_u64().unwrap_or(0) {
                let _guard = s.lock("a/b", &LockOptions::default())?;
                let n: u64 = std::fs::read_to_string(&file)?.parse()?;
                std::thread::sleep(Duration::from_millis(1));
                std::fs::write(&file, (n + 1).to_string())?;
            }
            Json::Null
        }
        "keygen" => {
            let k = identity::generate_keypair()?;
            json!({ "publicKey": k.public_key, "privateKey": k.private_key })
        }
        "publicKey" => json!(identity::public_key_from_private(text("privateKey")?)?),
        "sign" => json!(identity::sign_message(
            text("privateKey")?,
            text("message")?
        )?),
        "verify" => json!(identity::verify_message(
            text("publicKey")?,
            text("message")?,
            text("sig")?
        )),
        "saveKey" => {
            let key: KeyFile = serde_json::from_value(req["key"].clone())?;
            json!(Keystore::new(text("home")?).save(&key)?)
        }
        "loadKey" => json!(Keystore::new(text("home")?).load(text("actorId")?)?),
        "listKeys" => json!(Keystore::new(text("home")?).list()?),
        other => return Err(format!("unknown command {other}").into()),
    })
}

fn main() -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let answer = serde_json::from_str::<Json>(&line?)
            .map_err(Into::into)
            .and_then(|req| run(&req));
        let answer =
            answer.map_or_else(|e| json!({ "err": e.to_string() }), |v| json!({ "ok": v }));
        writeln!(out, "{answer}")?;
        out.flush()?;
    }
    Ok(())
}
