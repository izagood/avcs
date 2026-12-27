//! Removing contents that nothing in the repository names.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use avcs_core::Value;
use avcs_store::ObjectStore;

use crate::RepoError;

/// The contents that nothing names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unused {
    /// Those that were removed, or would be.
    pub blobs: Vec<String>,
    /// How many stay because they are new, and somebody may be about to use them.
    pub recent: usize,
}

/// Remove the contents that no object and no ref names, or only find them if `dry_run`.
///
/// It does not matter what kind of object names a content, or where in it: also one of a kind that
/// is not known here keeps it. What was put in place of an evicted content stays as well, since
/// without it the content could come back. Fails, and removes nothing, if an object cannot be read,
/// as that may name any of them.
///
/// Whoever writes stores a content before the operation that has it. So choose `older_than` longer
/// than writing takes. An old content that is stored again counts as new. That is looked at right
/// before it is removed, but somebody can still store it again in between. So better do not call this
/// while others are writing.
pub fn remove_unused(
    store: &ObjectStore,
    older_than: Duration,
    dry_run: bool,
) -> Result<Unused, RepoError> {
    let (mut named, mut seen) = (HashSet::new(), HashSet::new());
    let mut parts: HashMap<String, Vec<String>> = HashMap::new();
    let mut found = Vec::new();
    for oid in store.list_oids(None)? {
        let object = store.get(&oid)?;
        if object.str_field("type") != Some("blob") {
            name_all(&object, &mut named);
            seen.insert(oid);
            continue;
        }
        let mut of = HashSet::new();
        object
            .get("chunks")
            .iter()
            .for_each(|c| name_all(c, &mut of));
        if !of.is_empty() {
            parts.insert(oid.clone(), of.into_iter().collect());
        }
        let is_stub = object.get("redacted").and_then(Value::as_bool) == Some(true)
            || ["undoOid", "redactionOid"]
                .iter()
                .any(|k| object.get(k).is_some());
        match is_stub {
            true => _ = named.insert(oid),
            false => found.push(oid),
        }
    }
    // What came in the meantime counts, too.
    for oid in store.list_oids(None)? {
        if !oid.starts_with("blob_") && !seen.contains(&oid) {
            name_all(&store.get(&oid)?, &mut named);
        }
    }
    named.extend(store.list_refs()?.into_values());
    let whole: Vec<&String> = parts.keys().filter(|oid| named.contains(*oid)).collect();
    let of_whole: Vec<String> = whole.iter().flat_map(|oid| parts[*oid].clone()).collect();
    named.extend(of_whole);

    let mut unused = Unused::default();
    found.retain(|oid| !named.contains(oid));
    found.sort();
    for oid in found {
        match store.loose_age(&oid)? {
            // One in a pack stays where it is.
            None => continue,
            Some(age) if age < older_than => {
                unused.recent += 1;
                continue;
            }
            Some(_) => {}
        }
        if !dry_run {
            store.delete_object(&oid)?;
        }
        unused.blobs.push(oid);
    }
    Ok(unused)
}

/// Add every text in `value` that can be the oid of a content.
pub(crate) fn name_all(value: &Value, to: &mut HashSet<String>) {
    let mut add = |text: &str| {
        if text.starts_with("blob_") {
            to.insert(text.to_owned());
        }
    };
    match value {
        Value::Str(text) => add(text),
        Value::Arr(all) => all.iter().for_each(|v| name_all(v, to)),
        Value::Obj(all) => {
            all.keys().for_each(|k| add(k));
            all.values().for_each(|v| name_all(v, to));
        }
        _ => {}
    }
}
