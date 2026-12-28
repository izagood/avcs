//! Texts that a client asks an agent with, with what is known filled in.

use avcs_core::Value;
use serde_json::Value as Json;

use crate::answer::{Failure, string, told};
use crate::query::Repo;
use crate::surface;

/// The text of the prompt `name`.
pub fn build(repo: &mut Repo, name: &str, args: &Json) -> Result<String, Failure> {
    match name {
        "avcs.onboard" => Ok(format!(
            "You are working in an AVCS repository. Follow this loop and these rules.\n\n{:#}",
            surface::guide(None)
        )),
        "avcs.propose-change" => {
            let intent = repo.store.get(&string(&args["intentOid"])).map_err(told)?;
            let title = intent.str_field("title").unwrap_or("undefined");
            let mut lines = vec![format!("Intent: {title}")];
            let lists = [
                ("constraints", "Constraints (do not violate)"),
                ("successCriteria", "Success criteria"),
                ("allowedScopes", "Allowed scopes"),
            ];
            for (field, says) in lists {
                if let Some(Value::Arr(all)) = intent.get(field)
                    && !all.is_empty()
                {
                    lines.push(format!("{says}:"));
                    let all = all.iter().filter_map(Value::as_str);
                    lines.extend(all.map(|one| format!("  - {one}")));
                }
            }
            if let Some(paths) = args["paths"].as_str().filter(|p| !p.is_empty()) {
                lines.push(format!("Paths you expect to touch: {paths}"));
            }
            lines.push(
                "Start with avcs.context.build on this intent. Author changes with \
                 avcs.operation.propose —\nnever write final files yourself. Declare effects \
                 honestly. Land with avcs.sync.land."
                    .to_owned(),
            );
            Ok(lines.join("\n"))
        }
        "avcs.resolve-repair" => {
            let ops = args["ops"]
                .as_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim);
            let ops: Vec<String> = ops.filter(|o| !o.is_empty()).map(str::to_owned).collect();
            Ok(format!(
                "These operations failed validation. Repair them, then re-run avcs.validate.run.\
                 \n\n{:#}",
                repo.repair(&ops)?
            ))
        }
        "avcs.review-change" => {
            let view = args["view"].as_str().unwrap_or("main");
            let protection = repo.protection(view)?;
            let head = repo.head(view)?;
            let r = repo.fold(view)?.reduction;
            let checkpoint = args["checkpointOid"].as_str().or(head.as_deref());
            let approvals = match checkpoint.filter(|c| !c.is_empty()) {
                Some(checkpoint) => repo.approvals(checkpoint)?,
                None => Vec::new(),
            };
            Ok(format!(
                "Review of view \"{view}\" (head {}, tree {}).\nProtection: {protection}\n\
                 Approvals so far: {}\nOpen conflicts: {}\n\nRead the diff with avcs.diff \
                 format:patch, check evidence, then record a verdict\nwith avcs.approval.record.",
                head.as_deref().unwrap_or("none"),
                r.tree_hash,
                Json::Array(approvals),
                r.conflicts.len()
            ))
        }
        _ => Err(format!("unknown prompt: {name}")),
    }
}
