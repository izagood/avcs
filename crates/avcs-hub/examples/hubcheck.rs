//! Test driver for `test/cross/hub.test.ts`: `hubcheck '{"cmd": …}'` does one thing and prints what
//! came of it as JSON. Not a user-facing tool.

use avcs_core::identity::PublicKey;
use avcs_hub::{Address, Hub, PullOptions, PushOptions, Signer};
use avcs_store::ObjectStore;
use serde_json::{Value as Json, json};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn main() -> Res<()> {
    let args: Json = serde_json::from_str(&std::env::args().nth(1).ok_or("what to do?")?)?;
    let text = |name: &str| args[name].as_str();
    let list = |name: &str| -> Vec<String> {
        let all = args[name].as_array().into_iter().flatten();
        all.filter_map(Json::as_str).map(str::to_owned).collect()
    };
    let signer = match (text("keyId"), text("privateKey")) {
        (Some(id), Some(key)) => Some(Signer::new(id, key)?),
        _ => None,
    };
    let address = Address::parse(text("url").ok_or("no url")?)?;
    // Whoever calls this names the hub that the token is for.
    let origin = address.origin().clone();
    let hub = Hub::new(address, signer).with_token_for(text("token"), Some(&origin));
    let roots = list("roots");
    let roots = roots.iter().map(|pem| PublicKey::from_pem(pem));
    let roots = roots.collect::<Result<Vec<_>, _>>()?;
    let store = ObjectStore::new(text("dir").ok_or("no dir")?).with_roots(roots);
    let answer = match text("cmd") {
        Some("pull") => hub
            .pull(
                &store,
                &PullOptions {
                    again: list("again"),
                    ..PullOptions::default()
                },
            )
            .map(|p| {
                json!({ "pulled": p.pulled, "replaced": p.replaced, "maxLamport": p.max_lamport,
                    "withheld": p.withheld.first, "unusable": p.unusable.first,
                    "missing": p.missing.first, "applied": p.redactions.applied,
                    "refused": p.redactions.refused })
            }),
        Some("push") => hub
            .push(
                &store,
                &PushOptions {
                    again: list("again"),
                    ..PushOptions::default()
                },
            )
            .map(|p| {
                json!({ "pushed": p.pushed, "refused": p.refused.count, "private": p.private,
                    "reasons": p.refused.first.iter().map(|r| r.reason.raw()).collect::<Vec<_>>(),
                    "evicted": p.evicted, "landed": p.landed })
            }),
        _ => return Err("pull or push?".into()),
    };
    println!(
        "{}",
        answer.unwrap_or_else(|e| json!({ "err": e.to_string() }))
    );
    Ok(())
}
