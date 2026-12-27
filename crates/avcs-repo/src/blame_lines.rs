//! Which operation each line of a file is from.

use std::collections::HashMap;
use std::sync::Arc;

use avcs_objects::{Operation, OperationStatus};
use avcs_reducer::Reduction;
use avcs_reducer::merge3::{diff_hunks, diff_size};
use avcs_store::{ObjectStore, StoreError};

use crate::read::Source;
use crate::view::fold_from;
use crate::{Blame, CheckoutError, file_content};

/// The most bytes that comparing two versions of a file may take, by [`diff_size`]. Enough for any two
/// that a merge compares by line: those have up to 50,000 lines.
pub(crate) const MAX_DIFF: u64 = 320 << 20;

/// A line of a file, and who it is by.
#[derive(Debug, Clone, PartialEq)]
pub struct BlamedLine {
    /// Which line it is. The first is 1.
    pub line: usize,
    /// The line, without its line break.
    pub text: String,
    /// Who wrote it, and why. The lines of one operation share this, and the operations of one
    /// intent its title.
    pub by: Arc<Blame>,
}

/// The lines of the file at `path` in the view `view`, whose state is `reduction`. `key` is the
/// entity of the file, such as `file:a.txt`. None if the view has no such file.
///
/// If an operation changed too much of a long file at once, this is
/// [`CheckoutError::TooManyLines`].
pub fn blame_lines(
    store: &ObjectStore,
    view: &str,
    reduction: &Reduction,
    key: &str,
    path: &str,
) -> Result<Vec<BlamedLine>, CheckoutError> {
    blame_lines_until(store, view, reduction, key, path, &|| false)
}

/// [`blame_lines`], which gives up soon after `stop` returns true; [`CheckoutError::is_stopped`]
/// tells that this is why there is no answer.
///
/// The view is folded once for each operation on the file, so this can take much longer than
/// folding it. `stop` is asked as by [`fold_view_until`](crate::fold_view_until) in each of these, and
/// between them. It is not asked while two versions of the file are compared.
pub fn blame_lines_until(
    store: &ObjectStore,
    view: &str,
    reduction: &Reduction,
    key: &str,
    path: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<BlamedLine>, CheckoutError> {
    let source = Source::until(store, stop);
    source.go_on()?;
    let Some(content) = text_at(store, reduction, path)? else {
        return Ok(Vec::new());
    };
    let mut history = entity_history(store, key)?;
    // An operation that another one replaced has still written the lines that are left of it.
    history.retain(|(oid, _)| {
        matches!(
            reduction.statuses.get(oid),
            Some(OperationStatus::Accepted | OperationStatus::Superseded)
        )
    });
    let mut before = String::new();
    let mut owners: Vec<usize> = Vec::new();
    for (i, (oid, _)) in history.iter().enumerate() {
        let then = fold_from(source, view, vec![oid.clone()])?;
        let after = text_at(store, &then.reduction, path)?.unwrap_or_default();
        source.go_on()?;
        // Before anything is taken for it, also the lists of lines.
        if diff_size(lines_of(&before), lines_of(&after)) > MAX_DIFF {
            return Err(CheckoutError::TooManyLines {
                path: path.to_owned(),
                operation: oid.clone(),
                before: lines_of(&before).count(),
                after: lines_of(&after).count(),
            });
        }
        owners = {
            let (old, new) = (text_lines(&before), text_lines(&after));
            let mut next = Vec::with_capacity(new.len());
            let mut at = 0;
            for hunk in diff_hunks(&old, &new) {
                next.extend_from_slice(&owners[at..hunk.start]);
                next.extend(hunk.lines.iter().map(|_| i));
                at = hunk.end;
            }
            next.extend_from_slice(&owners[at..]);
            next
        };
        before = after;
    }
    let mut origins: HashMap<usize, Arc<Blame>> = HashMap::new();
    let mut titles: HashMap<&str, Option<Arc<str>>> = HashMap::new();
    let mut found = Vec::new();
    for (i, line) in text_lines(&content).into_iter().enumerate() {
        let Some(&owner) = owners.get(i).or(owners.last()) else {
            continue;
        };
        let by = origins.entry(owner).or_insert_with(|| {
            let (oid, op) = &history[owner];
            let title = titles.entry(&op.intent_oid).or_insert_with(|| {
                let intent = store.get(&op.intent_oid).ok()?;
                let title = intent.str_field("title").filter(|t| !t.is_empty());
                title.map(Arc::from)
            });
            Arc::new(Blame {
                operation: oid.clone(),
                actor: op.actor.clone(),
                purpose: op.declared_purpose.clone(),
                intent: title.clone(),
                at: op.created_at.clone(),
            })
        });
        found.push(BlamedLine {
            line: i + 1,
            text: line.to_owned(),
            by: by.clone(),
        });
    }
    Ok(found)
}

/// The operations on the entity `key` that are here, oldest first.
pub fn entity_history(
    store: &ObjectStore,
    key: &str,
) -> Result<Vec<(String, Operation)>, StoreError> {
    let mut ops: Vec<(String, Operation)> = Vec::new();
    for oid in store.read_entity_index(key)? {
        if store.has(&oid)? {
            let op = store.get(&oid)?.to_typed()?;
            ops.push((oid, op));
        }
    }
    ops.sort_by(|(a, x), (b, y)| (x.lamport, a).cmp(&(y.lamport, b)));
    Ok(ops)
}

/// The file at `path` as text.
fn text_at(
    store: &ObjectStore,
    reduction: &Reduction,
    path: &str,
) -> Result<Option<String>, CheckoutError> {
    let content = file_content(store, reduction, path)?;
    Ok(content.map(|c| String::from_utf8_lossy(&c).into_owned()))
}

/// The lines of `text`. A line break at its end does not start another one.
pub fn text_lines(text: &str) -> Vec<&str> {
    lines_of(text).collect()
}

/// [`text_lines`], one at a time.
fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines = (!text.is_empty()).then(|| body.split('\n'));
    lines.into_iter().flatten()
}
