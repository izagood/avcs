//! Where a link in a Markdown file leads.

use std::collections::{BTreeMap, HashMap};
use std::str::Split;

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

/// Where a path or a symbolic link leads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The path of a folder, empty for the top.
    Folder(String),
    /// A file, or a symbolic link that nothing follows.
    Entry,
    Missing,
    Outside,
}

/// A path that is being followed.
struct Walk<'f, 'p> {
    /// The symbolic link whose target this is. None for the path in the note.
    link: Option<&'f str>,
    /// The folder so far.
    at: String,
    left: Split<'p, char>,
    /// Symbolic links that were followed, with `link` itself.
    followed: usize,
}

enum Next<'f> {
    End(End),
    /// Follow a symbolic link, by its path and its target.
    Follow(&'f str, &'f str),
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

pub(crate) fn is_folder(files: &BTreeMap<String, Entry>, path: &str) -> bool {
    let within = format!("{path}/");
    let mut after = files.range(within.clone()..);
    after.next().is_some_and(|(p, _)| p.starts_with(&within))
}

/// Go up from the folder `at`. False at the top.
fn up(at: &mut String) -> bool {
    let is_below = !at.is_empty();
    at.truncate(at.rfind('/').unwrap_or(0));
    is_below
}

/// The links of one folder. Where a symbolic link leads, and through how many others, is found out
/// only once.
pub(crate) struct Links<'f> {
    files: &'f BTreeMap<String, Entry>,
    /// None while it is being followed: what comes back to it never ends.
    known: HashMap<&'f str, Option<(End, usize)>>,
}

impl<'f> Links<'f> {
    pub(crate) fn new(files: &'f BTreeMap<String, Entry>) -> Self {
        let known = HashMap::new();
        Self { files, known }
    }

    /// Follow `path` from the folder `at`.
    fn follow(&mut self, at: String, path: &str) -> End {
        // Not by recursion: links can lead to each other in a long row.
        let mut waiting = Vec::new();
        let mut walk = Walk {
            link: None,
            at,
            left: path.split('/'),
            followed: 0,
        };
        loop {
            let end = match self.go_on(&mut walk) {
                Next::End(end) => end,
                Next::Follow(link, target) => {
                    self.known.insert(link, None);
                    let next = Walk {
                        link: Some(link),
                        at: walk.at.clone(),
                        left: target.split('/'),
                        followed: 1,
                    };
                    waiting.push(std::mem::replace(&mut walk, next));
                    continue;
                }
            };
            let (Some(link), Some(before)) = (walk.link, waiting.pop()) else {
                return end;
            };
            self.known.insert(link, Some((end, walk.followed)));
            // It is at the same link again, which is known now.
            walk = before;
        }
    }

    /// Go on until the end, or until a symbolic link that is not known yet.
    fn go_on(&self, walk: &mut Walk<'f, '_>) -> Next<'f> {
        loop {
            let mut left = walk.left.clone();
            let Some(name) = left.next() else {
                return Next::End(End::Folder(std::mem::take(&mut walk.at)));
            };
            match name {
                "" | "." => {}
                ".." if up(&mut walk.at) => {}
                ".." => return Next::End(End::Outside),
                _ => {
                    let folder = walk.at.len();
                    if folder > 0 {
                        walk.at.push('/');
                    }
                    walk.at.push_str(name);
                    match self.files.get_key_value(&walk.at) {
                        // What a link leads to is not the last: something comes after the link.
                        Some(_) if walk.link.is_none() && left.clone().next().is_none() => {
                            return Next::End(End::Entry);
                        }
                        Some((_, Entry::File)) => return Next::End(End::Missing),
                        Some((link, Entry::Link(target))) => {
                            walk.at.truncate(folder);
                            let (end, followed) = match self.known.get(link.as_str()) {
                                None if target.starts_with('/') => (&End::Outside, 1),
                                None => return Next::Follow(link, target),
                                Some(None) => (&End::Missing, MOST_LINKS + 1),
                                Some(Some((end, followed))) => (end, *followed),
                            };
                            walk.followed += followed;
                            if walk.followed > MOST_LINKS {
                                return Next::End(End::Missing);
                            }
                            match end {
                                End::Folder(to) => walk.at.clone_from(to),
                                end => return Next::End(end.clone()),
                            }
                        }
                        None if is_folder(self.files, &walk.at) => {}
                        None => return Next::End(End::Missing),
                    }
                }
            }
            walk.left = left;
        }
    }

    /// Where `target` leads that is written in the file `from`. What begins with `/` is the address
    /// of a page on most sites, and not looked for.
    pub(crate) fn lead(&mut self, from: &str, target: &str) -> Lead {
        if has_scheme(target) {
            return Lead::Fine;
        }
        let path = target.split(['#', '?']).next().unwrap_or_default();
        if path.is_empty() {
            return Lead::Fine;
        }
        let Some(path) = decode(path) else {
            // Whatever the rest is, it begins with it.
            return if path.starts_with('/') {
                Lead::Fine
            } else {
                Lead::Missing
            };
        };
        if path.starts_with('/') {
            return Lead::Fine;
        }
        let folder = from.rsplit_once('/').map_or("", |(folder, _)| folder);
        match self.follow(folder.to_owned(), &path) {
            End::Folder(_) | End::Entry => Lead::Fine,
            End::Missing => Lead::Missing,
            End::Outside => Lead::Outside,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// The rule, one name after the other and without anything that is remembered.
    fn plainly(files: &BTreeMap<String, Entry>, from: &str, path: &str) -> Lead {
        let mut at: Vec<&str> = from.split('/').collect();
        at.pop();
        let mut left: VecDeque<&str> = path.split('/').collect();
        let mut followed = 0;
        while let Some(name) = left.pop_front() {
            match name {
                "" | "." => continue,
                ".." if at.pop().is_none() => return Lead::Outside,
                ".." => continue,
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

    #[test]
    fn what_is_remembered_changes_nothing() {
        let mut seed = 7u32;
        let mut next = |below: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize % below
        };
        let names = ["a", "b", "c", "d", "e", "..", "..", ".", "", "none"];
        let mut seen = [0; 3];
        for _ in 0..4_000 {
            let mut path = |most: usize| {
                let n = 1 + next(most);
                let all: Vec<_> = (0..n).map(|_| names[next(names.len())]).collect();
                all.join("/")
            };
            // A row of links, so that some paths go through about as many as are allowed.
            let mut files: BTreeMap<String, Entry> = (0..45)
                .map(|n| (format!("l{n}"), Entry::Link(format!("l{}", n + 1))))
                .collect();
            files.insert("l45/x".into(), Entry::File);
            files.insert("a/a/a".into(), Entry::File);
            for place in ["b", "c", "d", "a/b", "a/c", "a/a/b", "e/a", "e/b"] {
                let target = path(4);
                let entry = match target.len() % 7 {
                    0 => Entry::File,
                    1 => Entry::Link(format!("l{}/../{target}", 3 + target.len())),
                    2 => Entry::Link(format!("/{target}")),
                    _ => Entry::Link(target),
                };
                files.insert(place.to_owned(), entry);
            }
            let mut links = Links::new(&files);
            for _ in 0..12 {
                let target = path(6);
                let target = target.trim_start_matches('/');
                if target.is_empty() {
                    continue;
                }
                let lead = links.lead("a/note.md", target);
                assert_eq!(
                    lead,
                    plainly(&files, "a/note.md", target),
                    "{target} {files:?}"
                );
                seen[lead as usize] += 1;
            }
        }
        assert!(seen.iter().all(|&n| n > 1_000), "{seen:?}");
    }

    #[test]
    fn a_long_row_of_links_does_not_fill_the_stack() {
        let link = |n| (format!("l{n}"), Entry::Link(format!("l{}", n + 1)));
        let mut files: BTreeMap<_, _> = (0..100_000).map(link).collect();
        files.insert("l100000/x".into(), Entry::File);
        let mut links = Links::new(&files);
        assert_eq!(links.lead("a.md", "l0/x"), Lead::Missing);
        assert_eq!(links.lead("a.md", "l99960/x"), Lead::Fine);
        assert_eq!(links.lead("a.md", "l99959/x"), Lead::Missing);
    }
}
