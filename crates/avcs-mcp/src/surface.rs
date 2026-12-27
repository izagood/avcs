//! The names, descriptions and schemas that clients see.

use std::sync::LazyLock;

use serde_json::{Value, json};

use crate::tools::TOOLS;

/// What the reference advertises.
static ALL: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("surface.json")).expect("the file is part of the program")
});

fn list(name: &str) -> &'static [Value] {
    ALL[name].as_array().map_or(&[], Vec::as_slice)
}

/// Whether the reference has a tool of this name.
pub fn is_known(tool: &str) -> bool {
    list("tools").iter().any(|t| t["name"] == tool)
}

/// The tools to advertise for a profile: all that are here, unless it is `core`.
pub fn tools(profile: Option<&str>) -> Vec<&'static Value> {
    let core = list("core");
    let is_wanted = |t: &&Value| {
        TOOLS.iter().any(|name| t["name"] == *name)
            && (profile != Some("core") || core.contains(&t["name"]))
    };
    list("tools").iter().filter(is_wanted).collect()
}

pub fn resources() -> &'static Value {
    &ALL["resources"]
}

pub fn prompts() -> &'static Value {
    &ALL["prompts"]
}

/// How to use AVCS. Without a topic, or with one that there is not, this is the canonical loop.
pub fn guide(topic: Option<&str>) -> Value {
    match topic {
        Some("tools") => {
            let line = |t: &Value| json!({ "name": t["name"], "description": t["description"] });
            let all: Vec<Value> = tools(None).into_iter().map(line).collect();
            json!({ "v": 1, "tools": all })
        }
        Some(topic @ ("rules" | "sync" | "errors")) => ALL["guide"][topic].clone(),
        _ => ALL["guide"]["workflow"].clone(),
    }
}

/// The hint and what to do next for the `i`th kind of error.
pub fn recovery(i: usize) -> &'static Value {
    &ALL["guide"]["errors"]["errors"][i]
}
