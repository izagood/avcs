//! Where links lead.

use avcs_objects::tree::{EntryKind, TreeRef, check_link_target};

use crate::{File, Folders, LandError, Removed};

/// How many links are followed for one before it is given up.
const MOST_FOLLOWED: usize = 40;

/// A link in a folder, with the path from there.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    pub path: String,
    pub file: File,
}

/// What is wrong with a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wrong {
    /// It is too long or stored in parts, or too many are followed for it.
    Size,
    /// It leads to where it may not, or it is no path.
    Lead,
}

/// The names of a target, the last one first.
fn names(target: &str) -> Vec<String> {
    target.split('/').rev().map(str::to_owned).collect()
}

impl Folders<'_> {
    /// The target of `link`, which is in the folder `at`.
    fn target(&self, link: &File, at: &[String]) -> Result<Result<String, Wrong>, LandError> {
        let Some(target) = self.link_target(link)? else {
            return Ok(Err(Wrong::Size));
        };
        let at: Vec<&str> = at.iter().map(String::as_str).collect();
        let target = String::from_utf8(target).ok();
        let target = target.filter(|target| check_link_target(&at, target).is_ok());
        Ok(target.ok_or(Wrong::Lead))
    }

    /// Why one of the `links` in `root` may not be there, if one may not. Those of `removed` are
    /// passed over: where they lead is not known any more. With `size_only` it does not matter
    /// where they lead.
    pub(crate) fn wrong_link(
        &self,
        root: &TreeRef,
        links: &[Link],
        removed: &Removed,
        size_only: bool,
    ) -> Result<Option<String>, LandError> {
        for link in links {
            if removed.has_one(&link.file) {
                continue;
            }
            let why = match self.wrong_with(root, link, removed)? {
                Some(Wrong::Size) => "is too long, in parts, or leads through too many others",
                Some(Wrong::Lead) if !size_only => "may not lead there",
                _ => continue,
            };
            return Ok(Some(format!("the link {:?} {why}", link.path)));
        }
        Ok(None)
    }

    fn wrong_with(
        &self,
        root: &TreeRef,
        link: &Link,
        removed: &Removed,
    ) -> Result<Option<Wrong>, LandError> {
        let mut at: Vec<String> = link.path.split('/').map(str::to_owned).collect();
        at.pop();
        let target = match self.target(&link.file, &at)? {
            Ok(target) => target,
            Err(wrong) => return Ok(Some(wrong)),
        };
        let mut left = names(&target);
        let mut followed = 1;
        while let Some(name) = left.pop() {
            match name.as_str() {
                "" | "." => continue,
                ".." => match at.pop() {
                    Some(_) => continue,
                    None => return Ok(Some(Wrong::Lead)),
                },
                _ => at.push(name),
            }
            let Some(entry) = self.entry(root, &at.join("/"))? else {
                continue;
            };
            if entry.kind != EntryKind::Link {
                continue;
            }
            let next = File {
                kind: entry.kind,
                mode: entry.mode,
                oid: entry.oid,
                digest: entry.digest,
            };
            if removed.has_one(&next) {
                return Ok(None);
            }
            at.pop();
            followed += 1;
            if followed > MOST_FOLLOWED {
                return Ok(Some(Wrong::Size));
            }
            let target = match self.target(&next, &at)? {
                Ok(target) => target,
                Err(wrong) => return Ok(Some(wrong)),
            };
            left.extend(names(&target));
        }
        Ok(None)
    }
}
