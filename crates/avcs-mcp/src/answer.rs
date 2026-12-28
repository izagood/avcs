//! How answers are written.

use std::fmt::Display;

use avcs_core::Value;
use serde::Serialize;
use serde_json::{Map, Value as Json, json};

use crate::surface;

/// Why there is no answer, in words for whoever asked.
pub type Failure = String;

/// Any error as a [`Failure`].
pub fn told(e: impl Display) -> Failure {
    e.to_string()
}

/// `value` with the numbers written as the reference writes them: it has no `1.0`.
pub fn json(value: &impl Serialize) -> Result<Json, Failure> {
    let value = Value::from_serialize(value).map_err(told)?;
    serde_json::to_value(value).map_err(told)
}

pub fn text(value: &Json, verbose: bool) -> String {
    if verbose {
        format!("{value:#}")
    } else {
        value.to_string()
    }
}

/// How long `value` is as compact JSON, in the units that the reference counts in.
pub fn length(value: &Json) -> usize {
    value.to_string().encode_utf16().count()
}

/// What went wrong, and what to do about it if that is known.
pub fn envelope(error: &str) -> Json {
    let low = error.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let kinds: [&[&str]; 6] = [
        &["head moved", "not up to date", "stale parent", "stale head"],
        &["signing key", "keystore"],
        &["not an avcs repo", "no .avcs"],
        &[
            "open conflict",
            "conflict remain",
            "conflicts remain",
            "unresolved conflict",
        ],
        &["lease", "held by"],
        &[
            "validation failed",
            "check failed",
            "checks failed",
            "evidence",
        ],
    ];
    let mut answer = Map::from_iter([("error".to_owned(), json!(error))]);
    if let Some(i) = kinds.iter().position(|words| has(words)) {
        let known = surface::recovery(i);
        for field in ["hint", "nextActions"] {
            answer.insert(field.to_owned(), known[field].clone());
        }
    }
    Json::Object(answer)
}

/// `raw` if it is a positive number, rounded down, otherwise `fallback`.
pub fn bounded(raw: &Json, fallback: usize) -> usize {
    let number = match raw {
        Json::String(s) => s.trim().parse().ok(),
        Json::Bool(b) => Some(f64::from(u8::from(*b))),
        other => other.as_f64(),
    };
    match number {
        Some(n) if n.is_finite() && n > 0.0 => n as usize,
        _ => fallback,
    }
}

/// The text of an argument. The reference makes a text of whatever is given.
pub fn string(raw: &Json) -> String {
    match raw {
        Json::String(s) => s.clone(),
        Json::Null => "undefined".to_owned(),
        other => other.to_string(),
    }
}

/// The texts in a list.
pub fn strings(raw: &Json) -> Vec<String> {
    let all = raw.as_array().into_iter().flatten();
    all.map(string).collect()
}
