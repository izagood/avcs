//! The part of YAML that a config is written in: maps, lists and scalars. Anchors, tags and more
//! than one document are refused, and so is a key that is there twice.

use std::collections::HashSet;

use saphyr_parser::{Event, Parser, ScalarStyle, ScanError, Span};

use crate::config::ConfigError;
use crate::shown::shown;

/// Maps and lists in each other. The deepest that a config needs is five.
const MOST_DEPTH: usize = 16;

pub(crate) struct Node {
    /// The first line is 1.
    pub line: usize,
    pub kind: Kind,
}

pub(crate) enum Kind {
    Null,
    /// As it is written. What looks like a number or a boolean is text as well.
    Text(String),
    List(Vec<Node>),
    Map(Vec<Entry>),
}

pub(crate) struct Entry {
    pub line: usize,
    pub key: String,
    pub value: Node,
}

pub(crate) fn error<T>(line: usize, what: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError::At {
        line,
        what: what.into(),
    })
}

fn is_null(text: &str) -> bool {
    matches!(text, "" | "~" | "null" | "Null" | "NULL")
}

struct Reader<'t>(Parser<'t, saphyr_parser::StrInput<'t>>);

impl<'t> Reader<'t> {
    fn next(&mut self) -> Result<(Event<'t>, usize), ConfigError> {
        let wrong = |e: ScanError| ConfigError::At {
            line: e.marker().line(),
            what: format!("not YAML: {}", shown(e.info())),
        };
        match self.0.next_event() {
            Some(Ok((event, Span { start, .. }))) => Ok((event, start.line())),
            Some(Err(e)) => Err(wrong(e)),
            None => Ok((Event::StreamEnd, 0)),
        }
    }

    fn node(&mut self, event: Event<'t>, line: usize, depth: usize) -> Result<Node, ConfigError> {
        if depth > MOST_DEPTH {
            return error(line, "too many lists and maps in each other");
        }
        let (anchor, tag) = match &event {
            Event::Scalar(_, _, anchor, tag)
            | Event::SequenceStart(anchor, tag)
            | Event::MappingStart(anchor, tag) => (*anchor, tag),
            Event::Alias(_) => return error(line, "aliases (`*name`) are not read"),
            _ => return error(line, "a value is missing"),
        };
        if anchor != 0 || tag.is_some() {
            return error(line, "anchors (`&name`) and tags (`!name`) are not read");
        }
        let kind = match event {
            Event::Scalar(text, ScalarStyle::Plain, ..) if is_null(&text) => Kind::Null,
            Event::Scalar(text, ..) => Kind::Text(text.into_owned()),
            Event::SequenceStart(..) => {
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        (Event::SequenceEnd, _) => break Kind::List(items),
                        (event, line) => items.push(self.node(event, line, depth + 1)?),
                    }
                }
            }
            _ => self.map(depth)?,
        };
        Ok(Node { line, kind })
    }

    fn map(&mut self, depth: usize) -> Result<Kind, ConfigError> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let (event, line) = self.next()?;
            if event == Event::MappingEnd {
                return Ok(Kind::Map(entries));
            }
            let Kind::Text(key) = self.node(event, line, depth + 1)?.kind else {
                return error(line, "a key has to be text");
            };
            if !seen.insert(key.clone()) {
                return error(line, format!("`{}` is there twice", shown(&key)));
            }
            let (event, at) = self.next()?;
            let value = self.node(event, at, depth + 1)?;
            entries.push(Entry { line, key, value });
        }
    }
}

/// Read the one document in `text`. Nothing at all is null.
pub(crate) fn read(text: &str) -> Result<Node, ConfigError> {
    let mut reader = Reader(Parser::new_from_str(text));
    let mut document = None;
    loop {
        match reader.next()? {
            (Event::StreamEnd, _) => break,
            (Event::DocumentStart(_), line) => {
                if document.is_some() {
                    return error(line, "there is more than one document");
                }
                let (event, line) = reader.next()?;
                document = Some(reader.node(event, line, 0)?);
            }
            _ => {}
        }
    }
    Ok(document.unwrap_or(Node {
        line: 1,
        kind: Kind::Null,
    }))
}
