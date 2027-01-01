//! Looking at a commit that is there already: whether its changes come out as it says.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use avcs_objects::record::MOST_PARTS;
use avcs_objects::tree::{EntryKind, TreeRef};

use crate::{
    Batch, Change, File, Folders, LandError, MERGE_VERSION, MOST_CONTENT, Outcome, Removed, Step,
};

/// What a commit says about its folder.
#[derive(Debug, Clone)]
pub struct Commit {
    /// The rules that its changes were merged by.
    pub merge_version: String,
    /// The folder.
    pub root: TreeRef,
    /// Which files of the commit before are elsewhere or gone.
    pub step: Step,
    /// The files whose lines were merged.
    pub merged: BTreeSet<String>,
}

/// What came of looking at a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// It is what comes out.
    Right {
        /// The paths of which that cannot be told, because a content that it takes was removed.
        unchecked: BTreeSet<String>,
    },
    /// It is not, or it is what no commit may be.
    Wrong(String),
    /// A newer version of avcs is needed, for these rules of merging.
    Newer(String),
}

fn wrong(why: impl Into<String>) -> Result<Checked, LandError> {
    Ok(Checked::Wrong(why.into()))
}

impl Folders<'_> {
    /// Look at the first commit: at all of its files, and at what a folder may be.
    ///
    /// `removed` is what may be missing. An error says that it cannot be told yet, or that what is
    /// stored is not in order, and nothing about the commit.
    pub fn check_first_commit(
        &self,
        commit: &Commit,
        removed: &Removed,
    ) -> Result<Checked, LandError> {
        if commit.merge_version != MERGE_VERSION {
            return Ok(Checked::Newer(commit.merge_version.clone()));
        }
        if commit.step != Step::default() || !commit.merged.is_empty() {
            return wrong("the first commit has nothing to move, delete or merge");
        }
        let why = match self.summary(&commit.root)? {
            Err(why) => Some(why),
            Ok(all) => self.wrong_link(&commit.root, &all.links, removed, false)?,
        };
        match why {
            Some(why) => wrong(why),
            None => self.check_contents(None, &commit.root, removed, BTreeSet::new()),
        }
    }

    /// Merge the `changes` of a commit again into `before`, the folder of the one before it, and
    /// look at the contents that it brings. Each change comes with what the commits after the one
    /// that it began with did, up to the one before this.
    ///
    /// `removed` is what may be missing, and `Err` is, as for
    /// [`check_first_commit`](Self::check_first_commit).
    pub fn check_commit(
        &self,
        commit: &Commit,
        before: &TreeRef,
        changes: &[(Change, Vec<Step>)],
        removed: &Removed,
    ) -> Result<Checked, LandError> {
        if commit.merge_version != MERGE_VERSION {
            return Ok(Checked::Newer(commit.merge_version.clone()));
        }
        let mut batch = Batch::again(self, before, removed);
        for (n, (change, since)) in changes.iter().enumerate() {
            match batch.add(change, since) {
                Ok(Outcome::Merged) => {}
                Ok(Outcome::Returned(why)) => {
                    return wrong(format!("its change {n} does not merge: {why:?}"));
                }
                Err(LandError::Change(why)) => return wrong(format!("its change {n}: {why}")),
                Err(e) => return Err(e),
            }
        }
        if batch.step()? != commit.step {
            return wrong("other files are moved or deleted");
        }
        if batch.merged() != &commit.merged {
            return wrong("the lines of other files are merged");
        }
        let mut unchecked = batch.unsure().clone();
        let mut told = BTreeMap::new();
        if batch.root() != &commit.root {
            let (ours, its) = (Some(batch.root()), &commit.root);
            for (path, files) in self.first_differences(ours, its)? {
                match files {
                    (Some(ours), Some(its))
                        if batch.is_unread(&ours)
                            && (its.kind, its.mode) == (EntryKind::File, ours.mode) => {}
                    _ => return wrong(format!("{path:?} is not what comes out")),
                }
            }
            for (path, (_, its)) in self.differences(ours, its)? {
                unchecked.insert(path.clone());
                told.insert(path, its);
            }
        }
        if self.with(batch.root(), &told, &BTreeMap::new())?.0 != commit.root {
            return wrong("its folder is not what comes out");
        }
        self.check_contents(Some(before), &commit.root, removed, unchecked)
    }

    /// Read the files in `root` that `before` does not have, down to the last part. How large they
    /// are is what was read and not what is said.
    fn check_contents(
        &self,
        before: Option<&TreeRef>,
        root: &TreeRef,
        removed: &Removed,
        unchecked: BTreeSet<String>,
    ) -> Result<Checked, LandError> {
        let files = self.first_differences(before, root)?;
        let key = |file: &File| (file.oid.clone(), file.digest.clone());
        let old = files.values().filter_map(|(old, _)| old.as_ref());
        let mut seen: HashSet<_> = old.map(key).collect();
        for (path, (_, file)) in &files {
            let Some(file) = file else {
                continue;
            };
            if !seen.insert(key(file)) {
                continue;
            }
            match self.look_at(file) {
                Ok(()) => {}
                Err(LandError::TooLarge(_)) => {
                    return wrong(format!(
                        "{path:?} has more than {MOST_CONTENT} bytes or {MOST_PARTS} parts"
                    ));
                }
                Err(e) if removed.explains(&e, file) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Checked::Right { unchecked })
    }
}
