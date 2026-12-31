//! The check for repositories of notes.
//!
//! What was tested once has to come out the same when it is tested again, so these rules stay as
//! they are. Others need a name of their own.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag};

use crate::config::Notes;
use crate::links::{Lead, Links};
use crate::shown::shown;

/// The name of this check, in `avcs-ci.yml` and in the results of tests.
pub const NOTES: &str = "avcs:notes/1";

/// A note with more bytes is not read.
pub const MOST_NOTE_BYTES: usize = 16 * 1024 * 1024;
/// More problems are only counted.
pub const MOST_PROBLEMS: usize = 1000;

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A file.
    File,
    /// A symbolic link, and where it leads.
    Link(String),
}

/// What is wrong at a line. Targets are as they are shown: cut where they are long, and with what
/// would act on a terminal written as `\u202e`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    /// The file has more than [`MOST_NOTE_BYTES`].
    TooLarge,
    /// The file is not UTF-8, or there is a NUL in it.
    NotText,
    /// The marks of a merge that was not finished.
    MergeMarks,
    /// A link to what is not there.
    MissingTarget(String),
    /// A link that leads out of the repository.
    OutsideTarget(String),
}

/// What is wrong in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The file.
    pub path: String,
    /// The first line is 1.
    pub line: usize,
    /// What is wrong.
    pub kind: ProblemKind,
}

/// As one line that is safe to show, with the path as targets are.
impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: ", shown(&self.path), self.line)?;
        match &self.kind {
            ProblemKind::TooLarge => f.write_str("the file is too large"),
            ProblemKind::NotText => f.write_str("not UTF-8, or a NUL"),
            ProblemKind::MergeMarks => f.write_str("marks of a merge that was not finished"),
            ProblemKind::MissingTarget(to) => write!(f, "`{to}` is not there"),
            ProblemKind::OutsideTarget(to) => write!(f, "`{to}` leads out of the repository"),
        }
    }
}

/// What is wrong in the notes of a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problems {
    /// In the order of the paths and lines, [`MOST_PROBLEMS`] at most.
    pub first: Vec<Problem>,
    /// How many there are after them.
    pub more: usize,
}

impl Problems {
    /// Whether the check passes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.first.is_empty()
    }

    fn add(&mut self, path: &str, line: usize, kind: impl FnOnce() -> ProblemKind) {
        if self.first.len() == MOST_PROBLEMS {
            self.more += 1;
            return;
        }
        self.first.push(Problem {
            path: path.to_owned(),
            line,
            kind: kind(),
        });
    }
}

fn line_at(text: &[u8], offset: usize) -> usize {
    1 + text[..offset].iter().filter(|&&b| b == b'\n').count()
}

/// The line of the first mark, if all three are there in their order.
fn merge_marks(text: &str) -> Option<usize> {
    let mut lines = text.split('\n').zip(1..);
    let (_, first) = lines.find(|(line, _)| line.starts_with("<<<<<<<"))?;
    lines.find(|(line, _)| line.starts_with("======="))?;
    lines.find(|(line, _)| line.starts_with(">>>>>>>"))?;
    Some(first)
}

/// How many bytes the frontmatter at the top of the file fills, with the lines around it: a first
/// line of `---`, and the next one of `---` or `...`. Both can have blanks and tabs at the end. If
/// one of them is missing, or the line after the first one is blank, there is no frontmatter.
fn frontmatter(text: &str) -> usize {
    let mut lines = text.split_inclusive('\n').scan(0, |end, line| {
        *end += line.len();
        Some((*end, line.trim_end_matches([' ', '\t', '\r', '\n'])))
    });
    if !lines.next().is_some_and(|(_, first)| first == "---") {
        return 0;
    }
    let mut lines = lines.peekable();
    if lines.peek().is_some_and(|(_, second)| second.is_empty()) {
        return 0;
    }
    let last = lines.find(|(_, line)| matches!(*line, "---" | "..."));
    last.map_or(0, |(end, _)| end)
}

/// The links and images of a Markdown file that do not lead anywhere, each with its line. What
/// is in the frontmatter is not read as Markdown.
fn wrong_targets<'t>(
    text: &'t str,
    mut lead: impl FnMut(&str) -> Lead,
) -> Vec<(usize, Lead, CowStr<'t>)> {
    let front = frontmatter(text);
    let options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES;
    let mut found = Vec::new();
    for (event, range) in Parser::new_ext(&text[front..], options).into_offset_iter() {
        let Event::Start(
            Tag::Link {
                link_type,
                dest_url,
                ..
            }
            | Tag::Image {
                link_type,
                dest_url,
                ..
            },
        ) = event
        else {
            continue;
        };
        if matches!(link_type, LinkType::Autolink | LinkType::Email) {
            continue;
        }
        match lead(&dest_url) {
            Lead::Fine => {}
            wrong => found.push((front + range.start, wrong, dest_url)),
        }
    }
    // Footnotes come last, wherever they are.
    found.sort_by_key(|(offset, ..)| *offset);
    let (mut line, mut at) = (1, 0);
    for (offset, ..) in &mut found {
        line += line_at(&text.as_bytes()[at..], *offset - at) - 1;
        at = *offset;
        *offset = line;
    }
    found
}

fn is_skipped(path: &str, skip: &HashSet<&str>) -> bool {
    let folders = path.match_indices('/').map(|(end, _)| &path[..end]);
    folders.chain([path]).any(|p| skip.contains(p))
}

fn ends_with(path: &str, end: &str) -> bool {
    let start = path.len().checked_sub(end.len());
    start.is_some_and(|at| path.as_bytes()[at..].eq_ignore_ascii_case(end.as_bytes()))
}

/// Look at every note among `files`, which are all files of the folder by their paths. `read` gives
/// the content of one, or None as soon as it has more than [`MOST_NOTE_BYTES`]. The check passes if
/// nothing is wrong. An error of `read` says nothing about the notes.
///
/// Notes are the files that end with `.md`, `.markdown` or `.txt`, in small letters or not. Links
/// are looked at in the first two only. Those in code, in HTML and in the frontmatter at the top, to
/// addresses, to headings and with a `/` at the beginning are not. A carriage return without a line
/// feed after it is a line break as well. A byte order mark at the top is as if it were not there.
pub fn check_notes<E>(
    files: &BTreeMap<String, Entry>,
    options: &Notes,
    mut read: impl FnMut(&str) -> Result<Option<Vec<u8>>, E>,
) -> Result<Problems, E> {
    let without_slash = |s: &'_ String| s.strip_suffix('/').map_or(s.len(), str::len);
    let skip = options
        .skip
        .iter()
        .map(|s| &s[..without_slash(s)])
        .collect();
    let mut problems = Problems::default();
    let mut links = Links::new(files);
    for (path, entry) in files {
        let is_markdown = ends_with(path, ".md") || ends_with(path, ".markdown");
        let is_note = is_markdown || ends_with(path, ".txt");
        if !is_note || *entry != Entry::File || is_skipped(path, &skip) {
            continue;
        }
        let content = read(path)?.filter(|c| c.len() <= MOST_NOTE_BYTES);
        let Some(mut content) = content else {
            problems.add(path, 1, || ProblemKind::TooLarge);
            continue;
        };
        // As a line feed it takes the same room, so everything stays where it is.
        let mut at = 0;
        while let Some(cr) = content[at..].iter().position(|&b| b == b'\r') {
            at += cr;
            if content.get(at + 1) != Some(&b'\n') {
                content[at] = b'\n';
            }
            at += 1;
        }
        let valid = match std::str::from_utf8(&content) {
            Ok(text) => text.len(),
            Err(e) => e.valid_up_to(),
        };
        let wrong = content[..valid].iter().position(|&b| b == 0);
        let text = match (wrong, std::str::from_utf8(&content)) {
            (None, Ok(text)) => text,
            (nul, _) => {
                let line = line_at(&content, nul.unwrap_or(valid));
                problems.add(path, line, || ProblemKind::NotText);
                continue;
            }
        };
        // A byte order mark is no part of the first line.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if let Some(line) = merge_marks(text) {
            problems.add(path, line, || ProblemKind::MergeMarks);
        }
        if !is_markdown {
            continue;
        }
        for (line, lead, target) in wrong_targets(text, |target| links.lead(path, target)) {
            problems.add(path, line, || match lead {
                Lead::Outside => ProblemKind::OutsideTarget(shown(&target)),
                _ => ProblemKind::MissingTarget(shown(&target)),
            });
        }
    }
    Ok(problems)
}
