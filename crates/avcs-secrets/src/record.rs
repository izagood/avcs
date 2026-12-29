//! Records, with the names and the values of all their fields.

use avcs_core::{Value, base64};

use crate::{Found, Why, hide, in_bytes, told};

/// Everything in `record`: in the names and the values of all its fields, whether they are known or
/// not. The contents of a file that it holds are looked at as [`in_bytes`] does.
pub fn in_record(record: &Value) -> Vec<Found> {
    let mut found = Vec::new();
    // Without recursion: a value that was not read from bytes may be nested to any depth.
    let mut left = vec![(String::new(), record)];
    while let Some((path, value)) = left.pop() {
        match value {
            Value::Null | Value::Bool(_) => {}
            Value::Num(number) => found.extend(told(
                number.to_string().as_bytes(),
                Some(&path),
                false,
                1,
                0,
            )),
            Value::Str(text) => found.extend(in_text(&path, text)),
            Value::Arr(items) => {
                let items = items.iter().enumerate();
                left.extend(items.map(|(n, item)| (format!("{path}[{n}]"), item)).rev());
            }
            Value::Obj(fields) => {
                let is_blob = value.str_field("type") == Some("blob") && path.is_empty();
                let mut inner = Vec::with_capacity(fields.len());
                for (name, field) in fields {
                    let shown = hide(name);
                    let at = match path.as_str() {
                        "" => shown,
                        path => format!("{path}.{shown}"),
                    };
                    found.extend(told(name.as_bytes(), Some(&at), true, 1, 0));
                    if is_blob
                        && name == "data"
                        && value.str_field("encoding") == Some("base64")
                        && let Some(data) = field.as_str()
                    {
                        found.extend(in_bytes(&base64::decode_lenient(data)).into_iter().map(
                            |mut one| {
                                one.place.field = Some(at.clone());
                                one
                            },
                        ));
                    } else {
                        inner.push((at, field));
                    }
                }
                left.extend(inner.into_iter().rev());
            }
        }
    }
    found
}

fn in_text(path: &str, text: &str) -> Vec<Found> {
    let mut found = told(text.as_bytes(), Some(path), false, 1, 0);
    if is_open(path, text) {
        found.retain(|one| !matches!(one.why, Why::Random | Why::Named));
    }
    found
}

/// Whether `text` at `path` is a signature. It looks random, and is for everybody to read. A
/// signature is 64 bytes, or about 70 if a passkey made it.
fn is_open(path: &str, text: &str) -> bool {
    let name = path.rsplit('.').next().unwrap_or_default();
    let is_named = name == "sig" || name == "signature" || name.ends_with("Sig");
    is_named && base64::decode(text).is_some_and(|bytes| matches!(bytes.len(), 64 | 70..=72))
}
