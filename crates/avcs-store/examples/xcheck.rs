//! Test driver for `test/cross`: exposes this implementation to the TypeScript suite.
//!
//! Reads one JSON request per line, `{"cmd": …}`, and answers each with one line:
//! `{"ok": …}` or `{"err": "…"}`. Not a user-facing tool.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use avcs_core::base64::decode_lenient;
use avcs_core::identity::PublicKey;
use avcs_core::{Value, assert_interop_safe, canonicalize, decode_cbor, encode_cbor, identity};
use avcs_import::{GitCli, GitTarget, ImportOptions, import_git_history};
use avcs_objects::{AnyObject, Decision};
use avcs_reducer::merge3::{OnConflict, diff_hunks, merge3};
use avcs_reducer::policy::{MATERIALIZER_VERSION, compute_reliability, default_policy, owners_for};
use avcs_reducer::{ReduceInput, Reduction, SynthBlob, materialize, reduce};
use avcs_repo::{
    Concern, FileLimits, Finalize, FoldOptions, Integrate, Integrated, Signer, Verdict, Writer,
    checkpoint_file, contention, finalize, fold_view, integrate,
};
use avcs_store::keystore::{KeyFile, Keystore};
use avcs_store::lock::LockOptions;
use avcs_store::membership::Admins;
use avcs_store::redaction::apply_redactions;
use avcs_store::{ObjectStore, PackLimit, find_repo_root};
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

fn typed<T: serde::de::DeserializeOwned>(v: &Json) -> Res<T> {
    Ok(serde_json::from_value(v.clone())?)
}

fn show(r: Reduction, blobs: &HashMap<String, Vec<u8>>) -> Json {
    let synth = r.synth_blobs.iter();
    let synth: HashMap<_, _> = synth.map(|(k, v)| (k, hex(v.content(blobs)))).collect();
    json!({
        "tree": r.tree, "treeHash": r.tree_hash, "statuses": r.statuses,
        "conflicts": r.conflicts, "autoDecisions": r.auto_decisions, "headOps": r.head_ops,
        "blockedReasons": r.blocked_reasons, "synthBlobs": synth,
    })
}

/// What the blob `oid` holds, which may be stored in parts.
fn content(store: &ObjectStore, oid: &str) -> Res<Vec<u8>> {
    let blob = store.get(oid)?;
    let mut out = decode_lenient(blob.str_field("data").unwrap_or_default());
    for part in typed::<Option<Vec<String>>>(&Json::from(&blob)["chunks"])?.unwrap_or_default() {
        out.extend(content(store, &part)?);
    }
    Ok(out)
}

/// The store of the request, with the root keys it lists.
fn rooted(req: &Json) -> Res<ObjectStore> {
    let roots = typed::<Vec<String>>(&req["roots"])?;
    let roots = roots
        .iter()
        .map(|pem| PublicKey::from_pem(pem))
        .collect::<Result<Vec<_>, _>>()?;
    let dir = req["dir"].as_str().ok_or("missing string `dir`")?;
    Ok(ObjectStore::new(dir).with_roots(roots))
}

/// Reduce the request's input with and without the pass over overlapping edits.
fn reduction(req: &Json) -> Res<Json> {
    let mut blobs: HashMap<String, Vec<u8>> = HashMap::new();
    for (oid, bytes) in typed::<HashMap<String, String>>(&req["blobs"])? {
        blobs.insert(oid, unhex(&bytes)?);
    }
    let (ops, evidence, decisions) = (
        typed::<Vec<_>>(&req["ops"])?,
        typed::<Vec<_>>(&req["evidence"])?,
        typed::<Vec<_>>(&req["decisions"])?,
    );
    let reliability = compute_reliability(&ops, &evidence, &decisions);
    let deciders: HashMap<String, i64> = typed(&req["authority"])?;
    let weight = |d: &Decision| deciders.get(&d.decided_by.id).copied().unwrap_or(0);
    let authority: Vec<i64> = decisions.iter().map(weight).collect();
    let input = ReduceInput {
        ops: &ops,
        evidence: &evidence,
        decisions: &decisions,
        intents: &typed(&req["intents"])?,
        policy: &typed(&req["policy"])?,
        project: &typed::<Vec<_>>(&req["project"])?,
        blobs: &blobs,
        reliability: &reliability,
        authority: &authority,
        lifting: &[],
    };
    let (full, files) = materialize(input)?;
    Ok(json!({
        "reliability": reliability, "reduced": show(reduce(input)?, &blobs),
        "materialized": show(full, &blobs), "fileConflicts": files,
    }))
}

/// Write one thing at the time `at`, signed by `signer` if there is one, and return its oid.
fn write(req: &Json) -> Res<Json> {
    let store = rooted(req)?;
    let at = UNIX_EPOCH + Duration::from_millis(typed(&req["at"])?);
    let mut to = Writer::new(&store).at(at);
    if let Some(key_id) = req["signer"]["keyId"].as_str() {
        to = to.signed_by(Signer {
            key_id: key_id.to_owned(),
            private_key: typed(&req["signer"]["privateKey"])?,
        });
    }
    let obj = &req["object"];
    let text = |k: &str| {
        obj[k]
            .as_str()
            .ok_or_else(|| format!("missing string `{k}`"))
    };
    let oid = match req["what"].as_str().unwrap_or_default() {
        "blob" => to.blob(&unhex(text("hex")?)?)?,
        "intent" => to.intent(typed(obj)?)?,
        "session" => to.session(typed(obj)?)?,
        "operation" => to.operation(typed(obj)?)?,
        "evidence" => to.evidence(typed(obj)?)?,
        "decision" => to.decision(typed(obj)?)?,
        "approval" => to.approval(typed(obj)?)?,
        "checkpoint" => {
            to.checkpoint(text("view")?, text("summary")?, obj["workspace"].as_str())?
        }
        "line" => to.line(text("name")?, text("from")?, obj["checkpoint"].as_str())?,
        "port" => to.port(text("op")?, text("line")?, typed(&obj["actor"])?)?,
        "lease" => match to.lease(typed(obj)?, Duration::from_millis(typed(&req["ttl"])?))? {
            Ok(oid) => return Ok(json!({ "granted": true, "leaseOid": oid })),
            Err(conflicts) => return Ok(json!({ "granted": false, "conflicts": conflicts })),
        },
        other => return Err(format!("cannot write {other:?}").into()),
    };
    to.flush()?;
    Ok(json!(oid))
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
        "reduce" => reduction(req)?,
        "merge3" => {
            let variants: Vec<String> = typed(&req["variants"])?;
            let variants: Vec<&str> = variants.iter().map(String::as_str).collect();
            let on_conflict = match req["first"] == true {
                true => OnConflict::First,
                false => OnConflict::Base,
            };
            let pick = req["pick"].as_u64().map(|p| p as usize);
            json!(merge3(text("base")?, &variants, on_conflict, |_| pick))
        }
        "diff" => {
            let (a, b): (Vec<&str>, Vec<&str>) = (
                text("a")?.split('\n').collect(),
                text("b")?.split('\n').collect(),
            );
            json!(diff_hunks(&a, &b))
        }
        "owners" => json!(owners_for(text("key")?, &typed::<Vec<_>>(&req["rules"])?)),
        "defaultPolicy" => json!(AnyObject::from(default_policy(text("createdAt")?))),
        "materializerVersion" => json!(MATERIALIZER_VERSION),
        "init" => {
            store()?.init()?;
            Json::Null
        }
        "put" => json!(store()?.put(&req["object"].clone().into())?),
        "putMany" => {
            let objs: Vec<Value> = list("objects").into_iter().map(Into::into).collect();
            let puts = match req["roots"].is_null() {
                true => store()?,
                false => rooted(req)?,
            }
            .put_many(&objs)?;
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
        "packUpTo" => {
            let done = rooted(req)?.pack_up_to(PackLimit {
                bytes: typed(&req["most"])?,
                objects: typed::<Option<_>>(&req["objects"])?.unwrap_or(usize::MAX),
            })?;
            json!({ "packed": done.packed, "more": done.more })
        }
        "salvage" => {
            let done = rooted(req)?.salvage(&typed::<Vec<String>>(&req["giveUp"])?)?;
            json!({ "recovered": done.recovered, "setAside": done.set_aside.len(),
                "memberships": done.memberships, "missing": done.missing, "unconfirmed": done.unconfirmed, "unnamed": done.unnamed })
        }
        // As whoever opens a store does; tells whether it may be used, and who is an admin then.
        "open" => {
            let s = rooted(req)?;
            _ = s.remove_leftovers(Duration::ZERO)?;
            let lost = s.compare_copies()?.lost.count;
            let usable = !s.fsck(true)?.is_damaged() && lost == 0;
            json!({ "usable": usable, "noAdmin": Admins::load(&s).ok().map(|a| a.is_empty()) })
        }
        "redact" => json!(apply_redactions(&rooted(req)?)?.applied),
        "view" => {
            let options = FoldOptions {
                workspace: req["workspace"].as_str().map(str::to_owned),
                include_statuses: match &req["includeStatuses"] {
                    Json::Null => None,
                    statuses => Some(typed(statuses)?),
                },
            };
            let store = rooted(req)?;
            let fold = fold_view(&store, text("view")?, &options)?;
            let mut blobs = HashMap::new();
            for synth in fold.reduction.synth_blobs.values() {
                if let SynthBlob::Same(oid) = synth {
                    blobs.insert(oid.clone(), content(&store, oid)?);
                }
            }
            json!({
                "result": show(fold.reduction, &blobs), "fileConflicts": fold.file_conflicts,
                "pending": fold.pending, "untrusted": fold.untrusted,
            })
        }
        "write" => write(req)?,
        "import" => {
            let store = rooted(req)?;
            let at = UNIX_EPOCH + Duration::from_millis(typed(&req["at"])?);
            let reference = req["ref"].as_str();
            let target = GitTarget::guess(text("source")?);
            let mut history = GitCli::open(&target, reference, Some(GitCli::TIMEOUT))?;
            let mut seen = Vec::new();
            let mut tell = |n: usize, sha: &str| seen.push(json!([n, sha]));
            let options = ImportOptions {
                line: req["line"].as_str(),
                actor: typed(&req["actor"])?,
                on_commit: Some(&mut tell),
            };
            let done = import_git_history(&mut Writer::new(&store).at(at), &mut history, options)?;
            json!({ "result": { "commits": done.commits, "operations": done.operations,
                "intents": done.intents }, "leftOut": done.left_out, "seen": seen })
        }
        "contention" => json!(contention(
            &rooted(req)?,
            &Concern {
                keys: typed(&req["keys"])?,
                session: req["sessionOid"].as_str(),
                actor: req["actorId"].as_str(),
                line: req["line"].as_str(),
                across_lines: req["acrossLines"] == true,
                ..Concern::default()
            },
        )?),
        "file" => {
            let (view, checkpoint, path) = (text("view")?, text("checkpoint")?, text("path")?);
            let limits = FileLimits::default();
            match checkpoint_file(&rooted(req)?, view, checkpoint, path, &limits)? {
                Ok(content) => json!({ "hex": content.map(|c| hex(&c)) }),
                Err(why) => json!({ "refused": why.code() }),
            }
        }
        "finalize" => {
            let verdict = finalize(
                &rooted(req)?,
                &Finalize {
                    view: text("view")?,
                    checkpoint: text("checkpoint")?,
                    parent: req["parent"].as_str(),
                    by: text("by")?,
                    signature: req["signature"].as_str(),
                },
            )?;
            match verdict {
                Verdict::Finalized => json!({ "finalized": true }),
                Verdict::Refused(why) => {
                    json!({ "finalized": false, "code": why.code(), "reason": why.to_string() })
                }
            }
        }
        "integrate" => {
            let answer = integrate(
                &rooted(req)?,
                &Integrate {
                    view: text("view")?,
                    checkpoint: text("checkpoint")?,
                    by: text("by")?,
                    signature: req["signature"].as_str(),
                    ticket: req["ticketId"].as_str(),
                    dry_run: req["dryRun"] == true,
                },
            )?;
            match answer {
                Integrated::Advanced { head, integration } => {
                    json!({ "verdict": "advanced", "head": head, "integration": integration })
                }
                Integrated::Conflict {
                    conflicts,
                    integration,
                } => {
                    json!({ "verdict": "conflict", "packet": { "conflicts": conflicts }, "integration": integration })
                }
                Integrated::NeedsEvidence {
                    ticket,
                    checkpoint,
                    tree_hash,
                    required_checks,
                    missing_locally,
                    integration,
                    ..
                } => json!({ "verdict": "needs_evidence", "integratedCheckpoint": checkpoint,
                    "treeHash": tree_hash, "requiredChecks": required_checks,
                    "missingLocally": missing_locally, "ticketId": ticket, "integration": integration }),
                Integrated::Refused { why, integration } => json!({ "verdict": "rejected",
                    "code": why.code(), "reason": why.to_string(), "integration": integration }),
                Integrated::Queued {
                    behind,
                    retry_after,
                } => json!({ "verdict": "queued",
                    "behindTicket": behind, "retryAfterMs": retry_after.as_millis() as u64 }),
            }
        }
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
