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

use std::collections::HashSet;
use std::fmt;

use avcs_core::sha256;

pub use record::{in_record, left_in_record};

/// What stands in a text in the place of what was found. It is the same for every length.
pub const HIDDEN: &str = "[hidden]";

/// How many finds are told. The others are only counted.
pub const MOST_TOLD: usize = 1000;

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

/// Which part of a file or a record something was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// The bytes of a file, by themselves or in a field of a record that holds them.
    File,
    /// The name of a field.
    Name,
    /// The value of a field, as it is written.
    Value,
}

/// Where something was found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// The field of the record, such as `body.x` or `ops[2]`; `None` in a file. What was found in
    /// the name of a field is [`HIDDEN`] here, and the middle of a very long one is left out.
    pub field: Option<String>,
    /// What the line and the first byte are counted in.
    pub part: Part,
    /// The line, from 1.
    pub line: usize,
    /// The first byte.
    pub start: usize,
    /// How many bytes it takes.
    pub len: usize,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(field) = &self.field {
            let what = if self.part == Part::Name {
                "name of "
            } else {
                ""
            };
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

/// What was found, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Finds {
    /// The first [`MOST_TOLD`].
    pub told: Vec<Found>,
    /// How many more there are.
    pub more: usize,
}

impl Finds {
    /// Whether nothing was found.
    pub fn is_empty(&self) -> bool {
        self.told.is_empty() && self.more == 0
    }
}

/// Tells whether two values are the same. A short value can be guessed from it, so it is never
/// shown or handed out.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Mark {
    hash: [u8; 32],
    len: usize,
}

impl Mark {
    fn of(value: &[u8]) -> Self {
        Self {
            hash: sha256(value),
            len: value.len(),
        }
    }
}

impl fmt::Debug for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("..")
    }
}

/// What is given as the reason why something is no secret cannot be kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BadReason {
    /// There is none.
    #[error("say why this is no secret")]
    Empty,
    /// It holds the value itself, or something else that would be found in a file.
    #[error("the reason holds a value that may be a secret: say it without the value")]
    HasSecret,
}

/// Says that one value in one file is no secret. It holds for no other file and no other value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    file: String,
    mark: Mark,
    reason: String,
}

impl Pass {
    /// `found` in `file` is no secret, because of `reason`. The reason is for others to read, so
    /// it may not hold the value.
    pub fn new(file: &str, found: &Found, reason: &str) -> Result<Self, BadReason> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(BadReason::Empty);
        }
        let mut parts = reason.as_bytes().windows(found.mark.len.max(1));
        if scan::spans(reason.as_bytes(), None).next().is_some()
            || parts.any(|part| Mark::of(part) == found.mark)
        {
            return Err(BadReason::HasSecret);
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

/// Everything in the bytes of a file, in order. A file that is stored in parts has to be put
/// together first: a value may lie across two of them.
pub fn in_bytes(bytes: &[u8]) -> Finds {
    let mut search = Search::default();
    search.file(bytes, &|| None);
    search.finds
}

/// What [`in_bytes`] finds in `file` that none of `passes` is for.
pub fn left_in_bytes(file: &str, bytes: &[u8], passes: &[Pass]) -> Finds {
    let mut search = Search::new(file, passes);
    search.file(bytes, &|| None);
    search.finds
}

/// `text` with [`HIDDEN`] in the place of everything that is found in it, such as a path to show.
pub fn hide(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut from = 0;
    for span in scan::spans(text.as_bytes(), None) {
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

/// What was found so far, without what may pass.
#[derive(Default)]
struct Search<'p> {
    passed: HashSet<&'p Mark>,
    finds: Finds,
}

/// A text to look at, and what is told of it.
struct Text<'t> {
    text: &'t [u8],
    /// The name that the whole text is given to.
    name: Option<&'t str>,
    part: Part,
    /// How many bytes one byte of the text stands for.
    unit: usize,
    /// How many bytes come before those.
    skip: usize,
}

impl<'t> Text<'t> {
    fn new(text: &'t [u8], part: Part) -> Self {
        Self {
            text,
            name: None,
            part,
            unit: 1,
            skip: 0,
        }
    }
}

impl<'p> Search<'p> {
    /// Without what `passes` are for in `file`.
    fn new(file: &str, passes: &'p [Pass]) -> Self {
        let passes = passes.iter().filter(|pass| pass.file == file);
        Self {
            passed: passes.map(|pass| &pass.mark).collect(),
            finds: Finds::default(),
        }
    }

    /// Look at the bytes of a file. `field` tells which field of a record holds them.
    fn file(&mut self, bytes: &[u8], field: &dyn Fn() -> Option<String>) {
        let narrow = match bytes {
            [0xff, 0xfe, rest @ ..] => narrowed(rest, u16::from_le_bytes),
            [0xfe, 0xff, rest @ ..] => narrowed(rest, u16::from_be_bytes),
            _ => return self.text(&Text::new(bytes, Part::File), field, |_| true),
        };
        let text = Text {
            unit: 2,
            skip: 2,
            ..Text::new(&narrow, Part::File)
        };
        self.text(&text, field, |_| true);
    }

    /// Look at `text`, and keep what is found for a reason that `is_kept`. `field` is only asked
    /// for what is told.
    fn text(
        &mut self,
        text: &Text<'_>,
        field: &dyn Fn() -> Option<String>,
        is_kept: impl Fn(Why) -> bool,
    ) {
        let (mut line, mut counted) = (1, 0);
        for span in scan::spans(text.text, text.name).filter(|span| is_kept(span.why)) {
            let is_told = self.finds.told.len() < MOST_TOLD;
            if !is_told && self.passed.is_empty() {
                self.finds.more += 1;
                continue;
            }
            let mark = Mark::of(&text.text[span.start..span.end]);
            if self.passed.contains(&mark) {
                continue;
            }
            if !is_told {
                self.finds.more += 1;
                continue;
            }
            let lines = text.text[counted..span.start].iter();
            line += lines.filter(|b| **b == b'\n').count();
            counted = span.start;
            self.finds.told.push(Found {
                place: Place {
                    field: field(),
                    part: text.part,
                    line,
                    start: text.skip + span.start * text.unit,
                    len: (span.end - span.start) * text.unit,
                },
                why: span.why,
                mark,
            });
        }
    }
}
