//! The check for repositories of notes.
//!
//! What was tested once has to come out the same when it is tested again, so these rules stay as
//! they are. Others need a name of their own.

use std::collections::{BTreeMap, HashSet};

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};

use crate::config::Notes;
use crate::links::{Lead, lead};

/// The name of this check, in `avcs-ci.yml` and in the results of tests.
pub const NOTES: &str = "avcs:notes/1";

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A file.
    File,
    /// A symbolic link, and where it leads.
    Link(String),
}

/// What is wrong at a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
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

/// The links and images of a Markdown file, each with its line.
fn targets(text: &str) -> Vec<(usize, String)> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut found = Vec::new();
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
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
        if !matches!(link_type, LinkType::Autolink | LinkType::Email) {
            found.push((range.start, dest_url.into_string()));
        }
    }
    // Footnotes come last, wherever they are.
    found.sort_by_key(|(offset, _)| *offset);
    let (mut line, mut at) = (1, 0);
    for (offset, _) in &mut found {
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

/// Look at every note among `files`, which are all files of the folder by their paths. `read` gives
/// the content of one. The check passes if nothing is wrong. An error of `read` says nothing about
/// the notes.
///
/// Notes are the files that end with `.md`, `.markdown` or `.txt`. Links are looked at in the first
/// two only, and those in code, to addresses and to headings are not.
pub fn check_notes<E>(
    files: &BTreeMap<String, Entry>,
    options: &Notes,
    mut read: impl FnMut(&str) -> Result<Vec<u8>, E>,
) -> Result<Vec<Problem>, E> {
    let without_slash = |s: &'_ String| s.strip_suffix('/').map_or(s.len(), str::len);
    let skip = options
        .skip
        .iter()
        .map(|s| &s[..without_slash(s)])
        .collect();
    let mut problems = Vec::new();
    for (path, entry) in files {
        let is_markdown = path.ends_with(".md") || path.ends_with(".markdown");
        let is_note = is_markdown || path.ends_with(".txt");
        if !is_note || *entry != Entry::File || is_skipped(path, &skip) {
            continue;
        }
        let mut add = |line, kind| {
            problems.push(Problem {
                path: path.clone(),
                line,
                kind,
            });
        };
        let content = read(path)?;
        let valid = match std::str::from_utf8(&content) {
            Ok(text) => text.len(),
            Err(e) => e.valid_up_to(),
        };
        let wrong = content[..valid].iter().position(|&b| b == 0);
        let text = match (wrong, std::str::from_utf8(&content)) {
            (None, Ok(text)) => text,
            (nul, _) => {
                let line = line_at(&content, nul.unwrap_or(valid));
                add(line, ProblemKind::NotText);
                continue;
            }
        };
        if let Some(line) = merge_marks(text) {
            add(line, ProblemKind::MergeMarks);
        }
        if !is_markdown {
            continue;
        }
        for (line, target) in targets(text) {
            match lead(files, path, &target) {
                Lead::Fine => {}
                Lead::Missing => add(line, ProblemKind::MissingTarget(target)),
                Lead::Outside => add(line, ProblemKind::OutsideTarget(target)),
            }
        }
    }
    Ok(problems)
}
