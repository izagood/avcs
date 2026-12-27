//! What a client can read by a URI.

use std::collections::BTreeSet;

use serde_json::{Value as Json, json};

use crate::answer::{Failure, json as to_json};
use crate::context::{self, Asked, keys_in};
use crate::query::Repo;
use crate::surface;

/// What is at `uri`.
pub fn read(repo: &mut Repo, uri: &str) -> Result<Json, Failure> {
    if uri == "avcs://guide" {
        return Ok(surface::guide(None));
    }
    let parts = uri
        .strip_prefix("avcs://view/")
        .and_then(|rest| rest.split_once('/'));
    let Some((view, what @ ("head" | "conflicts" | "context"))) =
        parts.filter(|(view, _)| !view.is_empty())
    else {
        return Err(format!("unknown resource uri: {uri}"));
    };
    let view = decoded(view).ok_or("URI malformed")?;
    let r = repo.fold(&view)?.reduction;
    match what {
        "head" => Ok(json!({ "view": view, "head": repo.head(&view)?, "treeHash": r.tree_hash })),
        "conflicts" => to_json(&r.conflicts),
        _ => {
            // What is contended, and what was worked on last.
            let mut keys: BTreeSet<String> = r.conflicts.iter().map(|c| c.key.clone()).collect();
            let mut ops = repo.all("operation")?;
            ops.retain(|op| op.str_field("line").unwrap_or("main") == view);
            let place = |op: &avcs_core::Value| {
                let lamport = op.get("lamport").and_then(avcs_core::Value::as_int);
                (lamport, op.str_field("oid").map(str::to_owned))
            };
            ops.sort_by_cached_key(place);
            keys.extend(ops.iter().rev().take(20).flat_map(keys_in));
            if keys.is_empty() {
                let budget = json!({ "maxBytes": 8192, "usedBytes": 0, "truncated": [] });
                let mut pack =
                    json!({ "v": 1, "view": view, "treeHash": r.tree_hash, "budget": budget });
                for section in context::SECTIONS {
                    pack[section] = json!([]);
                }
                return Ok(pack);
            }
            let asked = Asked {
                keys: keys.into_iter().collect(),
                view: Some(view),
                ..Asked::default()
            };
            context::build(repo, &asked)
        }
    }
}

/// `text` without percent encoding, or `None` if it is not text then.
pub fn decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((first, more)) = rest.split_first() {
        rest = more;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digit = |i: usize| more.get(i).and_then(|b| char::from(*b).to_digit(16));
        bytes.push((digit(0)? * 16 + digit(1)?) as u8);
        rest = &more[2..];
    }
    String::from_utf8(bytes).ok()
}
