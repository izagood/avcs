//! Finds values that should not leave this device: keys, long random-looking text, phone numbers
//! and mail addresses.
//!
//! What is found is told by its place and the reason, and never by the value: neither [`Found`],
//! nor [`Pass`], nor any error here holds it or shows it.

mod forms;
mod personal;
mod random;
mod record;
mod scan;

use std::fmt;

use avcs_core::sha256;

pub use record::in_record;

/// What stands in a text in the place of what was found. It is the same for every length.
pub const HIDDEN: &str = "[hidden]";

/// Why something was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Why {
    /// It has the form of this kind of key.
    Key(&'static str),
    /// It is a password in a URL.
    Password,
    /// It is given to a name such as `token` or `secret`, and looks random.
    Named,
    /// It is long and looks random.
    Random,
    /// It is a phone number.
    Phone,
    /// It is a mail address.
    Mail,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(kind) => write!(f, "looks like a key: {kind}"),
            Self::Password => f.write_str("a password in a URL"),
            Self::Named => f.write_str("a random-looking value with the name of a secret"),
            Self::Random => f.write_str("a long random-looking value"),
            Self::Phone => f.write_str("a phone number"),
            Self::Mail => f.write_str("a mail address"),
        }
    }
}

/// Where something was found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// The field of the record, such as `body.x` or `ops[2]`; `None` in a file. What was found in
    /// the name of a field is [`HIDDEN`] here.
    pub field: Option<String>,
    /// Whether it is in the name of the field, and not in its value.
    pub is_name: bool,
    /// The line, from 1.
    pub line: usize,
    /// The first byte. In a field that holds the bytes of a file, it counts in those.
    pub start: usize,
    /// How many bytes it takes.
    pub len: usize,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(field) = &self.field {
            let what = if self.is_name { "name of " } else { "" };
            write!(f, "{what}{field}, ")?;
        }
        write!(f, "line {}", self.line)
    }
}

/// Something that was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where it is.
    pub place: Place,
    /// Why it was found.
    pub why: Why,
    mark: Mark,
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.place, self.why)
    }
}

/// Tells whether two values are the same. A short value can be guessed from it, so it is never
/// shown or handed out.
#[derive(Clone, PartialEq, Eq)]
struct Mark([u8; 32]);

impl fmt::Debug for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("..")
    }
}

/// A person or an agent has to say why something is no secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("say why this is no secret")]
pub struct NoReason;

/// Says that one value in one file is no secret. It holds for no other file and no other value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    file: String,
    mark: Mark,
    reason: String,
}

impl Pass {
    /// `found` in `file` is no secret, because of `reason`.
    pub fn new(file: &str, found: &Found, reason: &str) -> Result<Self, NoReason> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(NoReason);
        }
        Ok(Self {
            file: file.to_owned(),
            mark: found.mark.clone(),
            reason: reason.to_owned(),
        })
    }

    /// The file that it is for.
    pub fn file(&self) -> &str {
        &self.file
    }

    /// Why it is no secret.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Whether it is for `found` in `file`.
    pub fn covers(&self, file: &str, found: &Found) -> bool {
        self.file == file && self.mark == found.mark
    }
}

/// What of `found` in `file` none of `passes` is for.
pub fn not_passed(file: &str, mut found: Vec<Found>, passes: &[Pass]) -> Vec<Found> {
    found.retain(|found| !passes.iter().any(|pass| pass.covers(file, found)));
    found
}

/// Everything in the bytes of a file, in order. A file that is stored in parts has to be put
/// together first: a value may lie across two of them.
pub fn in_bytes(bytes: &[u8]) -> Vec<Found> {
    let (narrow, unit, skip) = match bytes {
        [0xff, 0xfe, rest @ ..] => (narrowed(rest, u16::from_le_bytes), 2, 2),
        [0xfe, 0xff, rest @ ..] => (narrowed(rest, u16::from_be_bytes), 2, 2),
        _ => return told(bytes, None, false, 1, 0),
    };
    told(&narrow, None, false, unit, skip)
}

/// `text` with [`HIDDEN`] in the place of everything that is found in it, such as a path to show.
pub fn hide(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut from = 0;
    for span in scan::spans(text.as_bytes()) {
        shown.push_str(&text[from..span.start]);
        shown.push_str(HIDDEN);
        from = span.end;
    }
    shown.push_str(&text[from..]);
    shown
}

/// UTF-16 with one byte for each unit. Nothing that is looked for has a character that is not ASCII.
fn narrowed(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Vec<u8> {
    let units = bytes.as_chunks().0.iter().map(|two| unit(*two));
    units
        .map(|unit| u8::try_from(unit).unwrap_or(0xff))
        .collect()
}

/// Everything in `text`, each byte of which stands for `unit` bytes that come after `skip` others.
fn told(text: &[u8], field: Option<&str>, is_name: bool, unit: usize, skip: usize) -> Vec<Found> {
    let (mut line, mut counted) = (1, 0);
    let spans = scan::spans(text).into_iter();
    let found = spans.map(|span| {
        let lines = text[counted..span.start].iter().filter(|b| **b == b'\n');
        line += lines.count();
        counted = span.start;
        Found {
            place: Place {
                field: field.map(str::to_owned),
                is_name,
                line,
                start: skip + span.start * unit,
                len: (span.end - span.start) * unit,
            },
            why: span.why,
            mark: Mark(sha256(&text[span.start..span.end])),
        }
    });
    found.collect()
}
