//! Following a file through what moved and deleted it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Which files of one state of the folders are elsewhere or gone in the next. All paths but those
/// moved to are those of the first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Step {
    /// The files that are elsewhere, and where.
    pub moves: BTreeMap<String, String>,
    /// The files that have ended, even if there is a new one at the same path.
    pub deletes: BTreeSet<String>,
}

impl Step {
    /// Where the file at `path` is afterwards, unless it has ended.
    pub fn follow<'p>(&'p self, path: &'p str) -> Option<&'p str> {
        match self.moves.get(path) {
            Some(to) => Some(to),
            None if self.deletes.contains(path) => None,
            None => Some(path),
        }
    }
}

/// Some steps, one after the other, to be gone through both ways.
pub(crate) struct Steps<'s>(Vec<(&'s Step, HashMap<&'s str, &'s str>)>);

impl<'s> Steps<'s> {
    pub fn new(steps: impl IntoIterator<Item = &'s Step>) -> Self {
        let back = |step: &'s Step| {
            let moves = step.moves.iter();
            (step, moves.map(|(from, to)| (&**to, &**from)).collect())
        };
        Self(steps.into_iter().map(back).collect())
    }

    /// Where the file at `path` is after all steps, unless it has ended.
    pub fn follow(&self, path: &str) -> Option<String> {
        let mut at = path;
        for (step, _) in &self.0 {
            at = step.follow(at)?;
        }
        Some(at.to_owned())
    }

    /// Where the file that is at `path` after all steps was before them, if it was there. If there
    /// was no file at the path that this gives, it is a new one.
    pub fn origin(&self, path: &str) -> Option<String> {
        let mut at = path;
        for (step, back) in self.0.iter().rev() {
            at = match back.get(at) {
                Some(from) => from,
                None if step.deletes.contains(at) || step.moves.contains_key(at) => return None,
                None => at,
            };
        }
        Some(at.to_owned())
    }
}
