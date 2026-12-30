//! Where a link in a Markdown file leads.

use std::collections::{BTreeMap, VecDeque};

use crate::notes::Entry;

/// Symbolic links that are followed for one path.
const MOST_LINKS: usize = 40;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lead {
    /// To something that is there, or that is not looked for: an address, or a place in the file.
    Fine,
    Missing,
    Outside,
}

/// Whether it begins like `https:` or `mailto:`.
fn has_scheme(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else {
        return false;
    };
    let is_part = |b: u8| b.is_ascii_alphanumeric() || b"+.-".contains(&b);
    scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.bytes().all(is_part)
}

/// `%20` is a space, and so on. A `%` without two digits is itself.
fn decode(text: &str) -> Option<String> {
    let digit = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let code = match (byte, digit(bytes.get(at + 1)), digit(bytes.get(at + 2))) {
            (b'%', Some(high), Some(low)) => u8::try_from(high * 16 + low).ok(),
            _ => None,
        };
        out.push(code.unwrap_or(byte));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).ok()
}

fn is_folder(files: &BTreeMap<String, Entry>, path: &str) -> bool {
    let within = format!("{path}/");
    let mut after = files.range(within.clone()..);
    after.next().is_some_and(|(p, _)| p.starts_with(&within))
}

/// Follow `path` from the folders `at`.
fn walk<'f>(files: &'f BTreeMap<String, Entry>, mut at: Vec<&'f str>, path: &'f str) -> Lead {
    let mut left: VecDeque<&str> = path.split('/').collect();
    let mut followed = 0;
    while let Some(name) = left.pop_front() {
        match name {
            "" | "." => continue,
            ".." => {
                if at.pop().is_none() {
                    return Lead::Outside;
                }
                continue;
            }
            _ => at.push(name),
        }
        let here = at.join("/");
        match files.get(&here) {
            Some(_) if left.is_empty() => return Lead::Fine,
            Some(Entry::File) => return Lead::Missing,
            Some(Entry::Link(target)) => {
                followed += 1;
                if followed > MOST_LINKS {
                    return Lead::Missing;
                }
                if target.starts_with('/') {
                    return Lead::Outside;
                }
                at.pop();
                for name in target.split('/').rev() {
                    left.push_front(name);
                }
            }
            None if is_folder(files, &here) => {}
            None => return Lead::Missing,
        }
    }
    Lead::Fine
}

/// Where `target` leads that is written in the file `from`. What begins with `/` is looked for from
/// the top of the repository.
pub(crate) fn lead(files: &BTreeMap<String, Entry>, from: &str, target: &str) -> Lead {
    if target.starts_with("//") || has_scheme(target) {
        return Lead::Fine;
    }
    let path = target.split(['#', '?']).next().unwrap_or_default();
    if path.is_empty() {
        return Lead::Fine;
    }
    let Some(path) = decode(path) else {
        return Lead::Missing;
    };
    let folder = match from.rsplit_once('/') {
        Some((folder, _)) if !path.starts_with('/') => folder.split('/').collect(),
        _ => Vec::new(),
    };
    walk(files, folder, &path)
}
