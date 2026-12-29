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

/// The names of a target, the last one first.
fn names(target: &str) -> Vec<String> {
    target.split('/').rev().map(str::to_owned).collect()
}

impl Folders<'_> {
    fn target(&self, link: &File) -> Result<Option<String>, LandError> {
        Ok(String::from_utf8(self.content(link)?).ok())
    }

    /// Why one of the `links` in `root` may not be there, if one may not. Those of `removed` are
    /// passed over: where they lead is not known any more.
    pub(crate) fn wrong_link(
        &self,
        root: &TreeRef,
        links: &[Link],
        removed: &Removed,
    ) -> Result<Option<String>, LandError> {
        for link in links {
            if !removed.has_one(&link.file) && !self.leads_inside(root, link, removed)? {
                return Ok(Some(format!("the link {:?} may not lead there", link.path)));
            }
        }
        Ok(None)
    }

    fn leads_inside(
        &self,
        root: &TreeRef,
        link: &Link,
        removed: &Removed,
    ) -> Result<bool, LandError> {
        let mut at: Vec<String> = link.path.split('/').map(str::to_owned).collect();
        at.pop();
        let may_lead = |at: &[String], target: &str| {
            let at: Vec<&str> = at.iter().map(String::as_str).collect();
            check_link_target(&at, target).is_ok()
        };
        let Some(target) = self.target(&link.file)? else {
            return Ok(false);
        };
        if !may_lead(&at, &target) {
            return Ok(false);
        }
        let mut left = names(&target);
        let mut followed = 1;
        while let Some(name) = left.pop() {
            match name.as_str() {
                "" | "." => continue,
                ".." => match at.pop() {
                    Some(_) => continue,
                    None => return Ok(false),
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
                return Ok(true);
            }
            at.pop();
            followed += 1;
            let target = self.target(&next)?;
            let Some(target) = target.filter(|target| may_lead(&at, target)) else {
                return Ok(false);
            };
            if followed > MOST_FOLLOWED {
                return Ok(false);
            }
            left.extend(names(&target));
        }
        Ok(true)
    }
}
