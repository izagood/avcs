//! Who made a file what it is, and why.

use std::sync::Arc;

use avcs_objects::{Actor, Operation, OperationStatus};
use avcs_reducer::Reduction;
use avcs_store::ObjectStore;

use crate::RepoError;
use crate::read::{Source, if_present, read_typed};

/// Who a file or another entity is by.
#[derive(Debug, Clone, PartialEq)]
pub struct Blame {
    /// The operation.
    pub operation: String,
    /// Who did it.
    pub actor: Actor,
    /// What they say that it is for.
    pub purpose: String,
    /// The title of its intent, if that is here.
    pub intent: Option<Arc<str>>,
    /// When.
    pub at: String,
}

/// The operations on the entity `key`, such as `file:a.txt`, that the entity index has, in their order.
pub fn history_of(store: &ObjectStore, key: &str) -> Result<Vec<(String, Operation)>, RepoError> {
    let mut all = Vec::new();
    for oid in store.read_entity_index(key)? {
        let op = read_typed::<Operation>(Source::new(store), &oid, "operation");
        if let Some(op) = if_present(op)? {
            all.push((oid, op));
        }
    }
    all.sort_by(|(a, x), (b, y)| (x.lamport, a).cmp(&(y.lamport, b)));
    Ok(all)
}

/// The last operation on the entity `key` that was accepted in the view with the state `reduction`.
pub fn blame(
    store: &ObjectStore,
    reduction: &Reduction,
    key: &str,
) -> Result<Option<Blame>, RepoError> {
    let mut all = history_of(store, key)?;
    let is_accepted =
        |oid: &String| reduction.statuses.get(oid) == Some(&OperationStatus::Accepted);
    all.retain(|(oid, _)| is_accepted(oid));
    let Some((operation, op)) = all.pop() else {
        return Ok(None);
    };
    let intent = store.get(&op.intent_oid).ok();
    let title = intent.and_then(|intent| Some(intent.str_field("title")?.into()));
    Ok(Some(Blame {
        operation,
        actor: op.actor,
        purpose: op.declared_purpose,
        intent: title,
        at: op.created_at,
    }))
}
