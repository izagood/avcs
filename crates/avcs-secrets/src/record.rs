//! Records, with the names and the values of all their fields.

use std::cell::OnceCell;

use avcs_core::{Value, base64};

use crate::{Finds, Part, Pass, Search, Text, Why, hide, scan};

/// The most bytes of the path of a field that are told.
const MOST_PATH: usize = 1000;

/// Everything in `record`: in the names and the values of all its fields, whether they are known or
/// not. The name of a field is the name of its value. The contents of a file that the record holds
/// are looked at as [`in_bytes`](crate::in_bytes) does.
pub fn in_record(record: &Value) -> Finds {
    look(record, Search::default())
}

/// What [`in_record`] finds in the record of `file` that none of `passes` is for.
pub fn left_in_record(file: &str, record: &Value, passes: &[Pass]) -> Finds {
    look(record, Search::new(file, passes))
}

/// A step from a value to one in it.
enum Step<'r> {
    Item(usize),
    /// With how the name is shown, once that was asked for.
    Field(&'r str, OnceCell<String>),
}

impl Step<'_> {
    fn shown(&self, is_first: bool) -> String {
        match self {
            Self::Item(n) => format!("[{n}]"),
            Self::Field(name, shown) => {
                let shown = shown.get_or_init(|| shortened(&hide(name)));
                if is_first {
                    shown.clone()
                } else {
                    format!(".{shown}")
                }
            }
        }
    }
}

/// What is left to look at in a value.
enum Left<'r> {
    Items(std::iter::Enumerate<std::slice::Iter<'r, Value>>),
    Fields(Box<dyn Iterator<Item = (&'r String, &'r Value)> + 'r>),
}

fn look<'r>(record: &'r Value, mut search: Search<'_>) -> Finds {
    // Without recursion: a value that was not read from bytes may be nested to any depth. Only the
    // steps to the present value are kept, and its path is put together when something is found.
    let mut path: Vec<Step<'r>> = Vec::new();
    let mut left: Vec<Left<'r>> = Vec::new();
    let mut next = Some(record);
    loop {
        if let Some(value) = next.take() {
            match value {
                Value::Arr(items) => left.push(Left::Items(items.iter().enumerate())),
                Value::Obj(fields) => left.push(Left::Fields(Box::new(fields.iter()))),
                value => {
                    in_value(&mut search, record, &path, value);
                    path.pop();
                    if left.is_empty() {
                        return search.finds;
                    }
                }
            }
        }
        let step = match left.last_mut() {
            None => return search.finds,
            Some(Left::Items(items)) => items.next().map(|(n, item)| (Step::Item(n), item)),
            Some(Left::Fields(fields)) => fields
                .next()
                .map(|(name, field)| (Step::Field(name, OnceCell::new()), field)),
        };
        let Some((step, value)) = step else {
            left.pop();
            path.pop();
            continue;
        };
        path.push(step);
        if let Some(Step::Field(name, _)) = path.last() {
            let name = Text::new(name.as_bytes(), Part::Name);
            search.text(&name, &|| Some(shown(&path)), |_| true);
        }
        next = Some(value);
    }
}

/// Look at `value`, which is no list and no object, at `path` in `record`.
fn in_value(search: &mut Search<'_>, record: &Value, path: &[Step<'_>], value: &Value) {
    let field = || Some(shown(path));
    let text = match value {
        Value::Num(number) => {
            let number = number.to_string();
            let number = Text::new(number.as_bytes(), Part::Value);
            return search.text(&number, &field, |_| true);
        }
        Value::Str(text) => text,
        _ => return,
    };
    // The items of a list have the name of the list.
    let mut steps = path.iter().rev();
    let name = steps.find_map(|step| match step {
        Step::Field(name, _) => Some(*name),
        Step::Item(_) => None,
    });
    let name = name.unwrap_or_default();
    let is_file = matches!(path, [Step::Field("data", _)])
        && record.str_field("type") == Some("blob")
        && record.str_field("encoding") == Some("base64");
    let is_written_well = is_file && base64::decode(text).is_some();
    if is_file {
        search.file(&base64::decode_lenient(text), &field);
    }
    let whole = Text {
        name: Some(name),
        ..Text::new(text.as_bytes(), Part::Value)
    };
    // Base64 always looks random, and hardly ever has the form of a key.
    let is_client_data = matches!(path, [Step::Field("clientDataJSON", _)])
        && record.str_field("type") == Some("owner_approval")
        && is_open_client_data(record, text);
    let is_open = is_open(name, text) || is_client_data;
    search.text(&whole, &field, |why| match why {
        Why::Random | Why::Named => !is_written_well && !is_open,
        _ => true,
    });
}

/// `path` as it is told. Of a long one, only the start and the end are put together.
fn shown(path: &[Step<'_>]) -> String {
    let mut all = String::new();
    for (n, step) in path.iter().enumerate() {
        all.push_str(&step.shown(n == 0));
        if all.len() <= MOST_PATH {
            continue;
        }
        let (mut last, mut len) = (Vec::new(), 0);
        for (n, step) in path.iter().enumerate().skip(n + 1).rev() {
            last.push(step.shown(n == 0));
            len += last.last().map_or(0, String::len);
            if len > MOST_PATH {
                break;
            }
        }
        all.extend(last.into_iter().rev());
        return shortened(&all);
    }
    all
}

/// `text` without its middle, if it is long.
fn shortened(text: &str) -> String {
    const HALF: usize = MOST_PATH / 2;
    if text.len() <= MOST_PATH {
        return text.to_owned();
    }
    let is_cut = |at: &usize| text.is_char_boundary(*at);
    let first = &text[..(0..=HALF).rev().find(is_cut).unwrap_or(0)];
    let from = (text.len() - HALF..text.len()).find(is_cut);
    let last = &text[from.unwrap_or(text.len())..];
    format!("{first}…{last}")
}

/// Whether `text` in the field `name` is a signature. It looks random, and is for everybody to read. A
/// signature is 64 bytes, or about 70 if a passkey made it.
fn is_open(name: &str, text: &str) -> bool {
    let is_named = name == "sig" || name == "signature" || name.ends_with("Sig");
    is_named && base64::decode(text).is_some_and(|bytes| matches!(bytes.len(), 64 | 70..=72))
}

/// Whether `text` is what a browser wrote for the approval of a request with a passkey: it is about
/// the `requestDigest` of `record`, and nothing else is found in it.
fn is_open_client_data(record: &Value, text: &str) -> bool {
    let json = base64::decode(text).and_then(|bytes| String::from_utf8(bytes).ok());
    let Some(json) = json else {
        return false;
    };
    let Ok(client) = Value::from_json(&json) else {
        return false;
    };
    let Some(challenge) = client.str_field("challenge") else {
        return false;
    };
    let digest = base64::decode(&format!(
        "{}=",
        challenge.replace('-', "+").replace('_', "/")
    ));
    let digest = digest.map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
    digest.as_ref().is_some_and(|digest| digest.len() == 64)
        && digest.as_deref() == record.str_field("requestDigest")
        && client.str_field("type") == Some("webauthn.get")
        && scan::spans(json.replace(challenge, "").as_bytes(), None)
            .next()
            .is_none()
}
