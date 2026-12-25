//! Reading what a repository's refs point at, and contents.

use std::collections::{BTreeSet, HashMap, HashSet};

use avcs_core::Value;
use avcs_core::base64::decode_lenient;
use avcs_objects::{Blob, Operation, OperationStatus, Policy, View, ViewQuery};
use avcs_reducer::policy::default_policy;
use avcs_reducer::{Limit, ReduceError};
use avcs_store::{ObjectStore, StoreError};
use serde::de::DeserializeOwned;

use crate::RepoError;

/// How deep the parts of a content may have parts themselves. They have none in practice.
const MAX_PARTS_DEPTH: usize = 4;

/// `obj`, stored as `oid`, as the type it says it has.
pub(crate) fn typed<T: DeserializeOwned>(oid: &str, obj: &Value) -> Result<T, RepoError> {
    obj.to_typed().map_err(|e| RepoError::malformed(oid, e))
}

/// Read the object `oid`, which has to be of type `kind`.
pub(crate) fn read_typed<T: DeserializeOwned>(
    store: &ObjectStore,
    oid: &str,
    kind: &str,
) -> Result<T, RepoError> {
    let obj = store.get(oid)?;
    if obj.str_field("type") != Some(kind) {
        return Err(RepoError::malformed(oid, format!("not a {kind}")));
    }
    typed(oid, &obj)
}

/// `None` in place of an object that is not there, or cannot be because `oid` is not one.
pub(crate) fn if_present<T>(got: Result<T, StoreError>) -> Result<Option<T>, StoreError> {
    match got {
        Ok(found) => Ok(Some(found)),
        Err(StoreError::NotFound(_) | StoreError::InvalidOid(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The view `name`. Every repository has `main`, also before it is stored; nothing is written.
pub fn get_view(store: &ObjectStore, name: &str) -> Result<View, RepoError> {
    if let Some(oid) = store.get_ref(&format!("view:{name}"))? {
        return read_typed(store, &oid, "view");
    }
    if name != "main" {
        return Err(RepoError::NoSuchView(name.to_owned()));
    }
    Ok(View {
        name: name.to_owned(),
        query: ViewQuery {
            include_statuses: vec![OperationStatus::Accepted],
            intent_oids: None,
            session_oids: None,
            exclude_ops: None,
            line: None,
            extra: Default::default(),
        },
        created_at: String::new(),
        base_view_oid: None,
        oid: None,
        sig: None,
        extra: Default::default(),
    })
}

/// The policy in force: the one the repository has set, or the default.
pub fn active_policy(store: &ObjectStore) -> Result<Policy, RepoError> {
    match store.get_ref("policy")? {
        Some(oid) => read_typed(store, &oid, "policy"),
        None => Ok(default_policy("")),
    }
}

/// The workspaces whose operations have joined their line.
pub fn landed_workspaces(store: &ObjectStore) -> Result<BTreeSet<String>, RepoError> {
    let Some(oid) = store.get_ref("workspaces.landed")? else {
        return Ok(BTreeSet::new());
    };
    let content = Contents::default().read(store, &oid)?;
    serde_json::from_slice(&content).map_err(|e| RepoError::malformed(&oid, e))
}

/// The operations that `heads` were built on, and `heads` themselves, as far as they are stored.
pub(crate) fn closure(
    store: &ObjectStore,
    heads: impl IntoIterator<Item = String>,
) -> Result<HashSet<String>, RepoError> {
    let mut seen = HashSet::new();
    let mut todo: Vec<String> = heads.into_iter().collect();
    while let Some(oid) = todo.pop() {
        if seen.contains(&oid) {
            continue;
        }
        if let Some(op) = if_present(store.get(&oid))?
            && let Some(Value::Arr(deps)) = op.get("causalDeps")
        {
            todo.extend(deps.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        seen.insert(oid);
    }
    Ok(seen)
}

/// Contents read so far, by the oid of the blob.
pub(crate) struct Contents {
    pub blobs: HashMap<String, Vec<u8>>,
    bytes: u64,
    max: u64,
}

impl Default for Contents {
    fn default() -> Self {
        Self::within(Limit::ReadBytes.max())
    }
}

impl Contents {
    /// To hold up to `max` bytes.
    fn within(max: u64) -> Self {
        Self {
            blobs: HashMap::new(),
            bytes: 0,
            max,
        }
    }

    /// Read the contents that `ops` name.
    pub fn of(store: &ObjectStore, ops: &[Operation]) -> Result<Self, RepoError> {
        let mut contents = Self::default();
        for op in ops {
            for oid in [&op.body.blob_oid, &op.body.base_blob_oid] {
                let Some(oid) = oid.as_ref().filter(|oid| !oid.is_empty()) else {
                    continue;
                };
                if !contents.blobs.contains_key(oid) {
                    let content = contents.read(store, oid)?;
                    contents.blobs.insert(oid.clone(), content);
                }
            }
        }
        Ok(contents)
    }

    /// Read one content.
    fn read(&mut self, store: &ObjectStore, oid: &str) -> Result<Vec<u8>, RepoError> {
        let mut out = Vec::new();
        self.append(store, oid, &mut out, 0)?;
        Ok(out)
    }

    fn append(
        &mut self,
        store: &ObjectStore,
        oid: &str,
        out: &mut Vec<u8>,
        depth: usize,
    ) -> Result<(), RepoError> {
        if depth > MAX_PARTS_DEPTH {
            return Err(RepoError::malformed(oid, "parts nest too deeply"));
        }
        let blob: Blob = read_typed(store, oid, "blob")?;
        match blob.chunks {
            Some(parts) if blob.chunked == Some(true) => {
                for part in &parts {
                    self.append(store, part, out, depth + 1)?;
                }
            }
            _ => {
                let part = decode_lenient(&blob.data);
                // A few small objects can name the same part many times, so what counts is what
                // is held in memory.
                self.bytes += part.len() as u64;
                check(Limit::ReadBytes, self.bytes, self.max)?;
                out.extend(part);
            }
        }
        Ok(())
    }
}

/// Fail if `actual` is more than `max`.
pub(crate) fn check(limit: Limit, actual: u64, max: u64) -> Result<(), RepoError> {
    if actual > max {
        return Err(ReduceError::LimitExceeded { limit, max, actual }.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_content_counts_each_time_it_is_held() {
        let dir = std::env::temp_dir().join(format!("avcs-repo-read-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let put = |blob: serde_json::Value| store.put(&blob.into()).unwrap();
        let part = put(json!({ "type": "blob", "data": "YWJj", "encoding": "base64" }));
        let whole = |parts: Vec<&String>| {
            put(
                json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
                "chunks": parts }),
            )
        };
        let twice = whole(vec![&part, &part]);
        assert_eq!(Contents::within(6).read(&store, &twice).unwrap(), b"abcabc");
        let err = Contents::within(5).read(&store, &twice).unwrap_err();
        assert_eq!(err.limit(), Some(Limit::ReadBytes));

        let deep = (0..=MAX_PARTS_DEPTH).fold(part, |oid, _| whole(vec![&oid]));
        let err = Contents::default().read(&store, &deep).unwrap_err();
        assert!(matches!(err, RepoError::Malformed { .. }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
