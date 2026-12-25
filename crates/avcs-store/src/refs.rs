//! Named pointers. A ref name is opaque and may contain `/`, so it is encoded to stay one
//! flat file name.

use std::collections::BTreeMap;

use crate::fsio::{decode_segment, encode_segment, is_temporary, names, read_opt, read_text};
use crate::{ObjectStore, StoreError};

impl ObjectStore {
    /// Point `name` at `oid`. A name that ends like that of a temporary file is refused.
    pub fn set_ref(&self, name: &str, oid: &str) -> Result<(), StoreError> {
        if is_temporary(name) {
            return Err(StoreError::Invalid(format!(
                "ref is named like a temporary file: {name:?}"
            )));
        }
        let path = self.root.join("refs").join(encode_segment(name));
        self.disk.write_atomic(&path, oid.as_bytes())
    }

    /// What `name` points at, or `None`.
    pub fn get_ref(&self, name: &str) -> Result<Option<String>, StoreError> {
        let raw = read_opt(&self.root.join("refs").join(encode_segment(name)))?;
        Ok(raw.map(|b| String::from_utf8_lossy(&b).trim().to_owned()))
    }

    /// Every ref, name to oid.
    pub fn list_refs(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let dir = self.root.join("refs");
        names(&dir, false)?
            .into_iter()
            .filter(|f| !is_temporary(f))
            .map(|f| {
                let oid = read_text(&dir.join(&f))?.trim().to_owned();
                Ok((decode_segment(&f), oid))
            })
            .collect()
    }

    /// Set the active view name.
    pub fn set_head(&self, view: &str) -> Result<(), StoreError> {
        self.disk
            .write_atomic(&self.root.join("HEAD"), view.as_bytes())
    }

    /// The active view name.
    pub fn get_head(&self) -> Result<String, StoreError> {
        read_opt(&self.root.join("HEAD"))?
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .ok_or_else(|| StoreError::NotFound("HEAD".into()))
    }
}
