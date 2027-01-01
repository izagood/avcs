//! Where links lead.

use std::collections::HashMap;
use std::rc::Rc;

use avcs_objects::tree::{EntryKind, TreeRef, check_link_target};

use crate::folders::{file_of, folder_of};
use crate::{File, Folders, LandError, Removed};

/// How many links are followed for one before it is given up.
const MOST_FOLLOWED: usize = 40;
/// How many names there are at most in the targets of all links of a folder: for each link that is
/// followed, those of its target, however often it was followed before. What is between two `/` is
/// a name, also if it is empty, `.` or `..`.
pub const MOST_LINK_NAMES: usize = 1_000_000;

/// A link in a folder, with the path from there.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    pub path: String,
    pub file: File,
}

/// What is wrong with a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrong {
    /// It is too long or stored in parts, or too many are followed for it.
    Size,
    /// It leads to where it may not, or it is no path.
    Lead,
    /// With it, the targets have too many names.
    Names,
}

/// The targets of links, by the oid and the digest; `None` if one is too long or stored in parts.
pub(crate) type Targets = HashMap<(String, String), Option<Rc<Target>>>;

/// The target of a link, wherever the link is.
pub(crate) struct Target {
    /// `None` if a link may not have it in any folder.
    path: Option<String>,
    /// How many folders the link has to be in for the target not to leave the repository.
    folders: usize,
    names: usize,
}

impl Target {
    fn new(target: Vec<u8>) -> Self {
        let names = target.split(|b| *b == b'/').count();
        let path = String::from_utf8(target).ok();
        let (mut up, mut folders) = (0_usize, 0);
        // `up` is how far above the lowest folder so far the target is.
        for name in path.iter().flat_map(|path| path.split('/')) {
            match name {
                "" | "." => {}
                ".." if up == 0 => folders += 1,
                ".." => up -= 1,
                _ => up += 1,
            }
        }
        let path = path.filter(|path| check_link_target(&vec![""; folders], path).is_ok());
        Self {
            path,
            folders,
            names,
        }
    }
}

/// The links of one folder while they are looked at.
struct Links<'a, 'r> {
    folders: &'a Folders<'r>,
    root: &'a TreeRef,
    removed: &'a Removed,
    names: usize,
}

impl Folders<'_> {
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
        let mut all = Links {
            folders: self,
            root,
            removed,
            names: 0,
        };
        for link in links {
            if removed.has_one(&link.file) {
                continue;
            }
            let why = match all.wrong_with(link)? {
                Some(Wrong::Size) => "is too long, in parts, or leads through too many others",
                Some(Wrong::Lead) if !size_only => "may not lead there",
                Some(Wrong::Names) => {
                    return Ok(Some(format!(
                        "the links lead through more than {MOST_LINK_NAMES} names"
                    )));
                }
                _ => continue,
            };
            return Ok(Some(format!("the link {:?} {why}", link.path)));
        }
        Ok(None)
    }
}

impl Links<'_, '_> {
    /// The target of `link`, which is in as many folders as `depth`.
    fn target(
        &mut self,
        link: &File,
        depth: usize,
    ) -> Result<Result<Rc<Target>, Wrong>, LandError> {
        let key = (link.oid.clone(), link.digest.clone());
        let known = self.folders.targets.borrow().get(&key).cloned();
        let target = match known {
            Some(known) => known,
            None => {
                let target = self.folders.link_target(link)?;
                let target = target.map(|target| Rc::new(Target::new(target)));
                let mut targets = self.folders.targets.borrow_mut();
                targets.insert(key, target.clone());
                target
            }
        };
        let Some(target) = target else {
            return Ok(Err(Wrong::Size));
        };
        self.names += target.names;
        if self.names > MOST_LINK_NAMES {
            return Ok(Err(Wrong::Names));
        }
        match target.path.is_some() && target.folders <= depth {
            true => Ok(Ok(target)),
            false => Ok(Err(Wrong::Lead)),
        }
    }

    fn wrong_with(&mut self, link: &Link) -> Result<Option<Wrong>, LandError> {
        let folders = self.folders;
        // The folders from `root` to where the path has come, `None` for what is no folder.
        let mut at = vec![Some(self.root.clone())];
        let mut names = link.path.split('/');
        names.next_back();
        for name in names {
            let entry = folders.entry_in(at.last().and_then(Option::as_ref), name)?;
            at.push(entry.as_ref().and_then(folder_of));
        }
        let target = match self.target(&link.file, at.len() - 1)? {
            Ok(target) => target,
            Err(wrong) => return Ok(Some(wrong)),
        };
        // The targets on the way, each with where in it the names begin that are left.
        let mut left = vec![(target, 0)];
        let mut followed = 1;
        while let Some((target, start)) = left.pop() {
            let path = target.path.as_deref().unwrap_or_default();
            let rest = &path[start..];
            let name = match rest.split_once('/') {
                Some((name, _)) => {
                    left.push((target.clone(), start + name.len() + 1));
                    name
                }
                None => rest,
            };
            match name {
                "" | "." => continue,
                ".." => {
                    at.pop();
                    if at.is_empty() {
                        return Ok(Some(Wrong::Lead));
                    }
                    continue;
                }
                _ => {}
            }
            let entry = folders.entry_in(at.last().and_then(Option::as_ref), name)?;
            let next = entry.as_ref().filter(|entry| entry.kind == EntryKind::Link);
            let Some(next) = next.and_then(file_of) else {
                at.push(entry.as_ref().and_then(folder_of));
                continue;
            };
            if self.removed.has_one(&next) {
                return Ok(None);
            }
            followed += 1;
            if followed > MOST_FOLLOWED {
                return Ok(Some(Wrong::Size));
            }
            match self.target(&next, at.len() - 1)? {
                Ok(target) => left.push((target, 0)),
                Err(wrong) => return Ok(Some(wrong)),
            }
        }
        Ok(None)
    }
}
