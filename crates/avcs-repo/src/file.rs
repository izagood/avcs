//! Reading a file of a checkpoint.

use std::collections::HashSet;

use avcs_reducer::{Limit, SynthBlob};
use avcs_store::ObjectStore;

use crate::finalize::{Folds, Refusal, history};
use crate::read::{Contents, Source, checkpoint, no_longer_than};
use crate::{RepoError, Trust};

/// How much [`checkpoint_file`] may take. What is more is an error that has a
/// [`limit`](RepoError::limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileLimits {
    /// The most bytes that the records of the view and the contents of its files may take up at one
    /// time, [`Limit::ObjectBytes`]. More than that limit has no effect. What the reduction takes
    /// itself comes on top.
    pub memory: u64,
    /// The most bytes that the file may have, [`Limit::ReadBytes`]. More than that limit has no
    /// effect.
    pub file: u64,
}

impl Default for FileLimits {
    /// What holds for everything else that looks at a view.
    fn default() -> Self {
        Self {
            memory: Limit::ObjectBytes.max(),
            file: Limit::ReadBytes.max(),
        }
    }
}

/// The content of the file `path` in the tree that `checkpoint`, one of `view`, stands for, or
/// `None` if the tree has no such file. Nothing is written.
///
/// It is refused if the history of the checkpoint is not in order, if its operations do not give its
/// tree, if the view shows others than the accepted ones, or if the state is not
/// [complete](Refusal::Unmerged), in the same way as by [`finalize`](crate::finalize). As there, it is
/// an error if a reviewer decided about an operation of the history or of the head in a form that is
/// not read here. So nobody gets a file of another state than the checkpoint says. That it is not
/// refused does not mean that the checkpoint can become the head: that also depends on who asks, the
/// checks, the approvals and what becomes of the head there is.
///
/// - Without members the history and the tree are looked at, and nothing else.
/// - What came after the checkpoint is not in the file. But a decision or evidence that came later
///   can change what its operations give, and then it is refused.
/// - If the file was redacted it is [`RepoError::Redacted`]. If this copy of it is damaged it is
///   [`Refusal::DamagedContents`], or [`RepoError::Mismatch`] if that happened just now. Another file
///   may be redacted, but not what a file is merged from: then the operations do not give the tree
///   any more, and every file is refused.
/// - A checkpoint of a workspace is refused, as by [`finalize`](crate::finalize).
pub fn checkpoint_file(
    store: &ObjectStore,
    view: &str,
    checkpoint: &str,
    path: &str,
    limits: &FileLimits,
) -> Result<Result<Option<Vec<u8>>, Refusal>, RepoError> {
    checkpoint_file_until(store, view, checkpoint, path, limits, &|| false)
}

/// [`checkpoint_file`], which gives up soon after `stop` returns true; [`RepoError::is_stopped`]
/// tells that this is why there is no answer. `stop` is asked as by
/// [`fold_view_until`](crate::fold_view_until).
pub fn checkpoint_file_until(
    store: &ObjectStore,
    view: &str,
    checkpoint_oid: &str,
    path: &str,
    limits: &FileLimits,
    stop: &dyn Fn() -> bool,
) -> Result<Result<Option<Vec<u8>>, Refusal>, RepoError> {
    let store = Source::until(store, stop).within(limits.memory);
    let proposed = checkpoint(store, checkpoint_oid)?;
    if let Some(workspace) = proposed.workspace.as_ref().filter(|w| !w.is_empty()) {
        return Ok(Err(Refusal::Workspace(workspace.clone())));
    }
    let trust = Trust::load(&store)?;
    let within: HashSet<String> = match history(store, &trust, view, &proposed.head_ops)? {
        Ok(history) => history.into_keys().collect(),
        Err(refusal) => return Ok(Err(refusal)),
    };
    let folds = Folds {
        store,
        trust: &trust,
        view,
        within: &within,
    };
    let fold = if trust.is_governed() {
        let head = store.get_ref(&format!("head:{view}"))?;
        let state = folds.state(&proposed, head.as_deref())?;
        state.map(|state| state.fold)
    } else {
        folds.matching(&proposed)?.map(|(fold, _)| fold)
    };
    let mut found = match fold {
        Ok(fold) => fold.reduction,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let Some(blob) = found.tree.remove(path) else {
        return Ok(Ok(None));
    };
    let blob = match found.synth_blobs.remove(&blob) {
        Some(SynthBlob::Merged(content)) => {
            no_longer_than(limits.file, &content)?;
            return Ok(Ok(Some(content)));
        }
        Some(SynthBlob::Same(oid)) => oid,
        None => blob,
    };
    Contents::exactly(store, &blob, limits.file).map(|content| Ok(Some(content)))
}
