//! Releases: a checkpoint, with a list of what is in it.

use std::collections::BTreeMap;

use avcs_core::canonical::sha256_hex;
use avcs_objects::{ArtifactRef, Checkpoint, Release, Sbom, SbomComponent};
use avcs_reducer::{Reduction, cmp_utf16};
use avcs_store::ObjectStore;
use serde_json::Value as Json;

use crate::read::{Source, read_typed};
use crate::view::{Fold, FoldOptions, fold_view};
use crate::worktree::Tree;
use crate::write::Writer;
use crate::{CaptureError, CheckoutError};

/// What came of a release.
#[derive(Debug, Clone, PartialEq)]
pub enum Released {
    /// It was written, with this oid.
    Done(String, Box<Release>),
    /// Nothing was written, for this reason.
    Refused(String),
}

/// The files of `reduction` with their contents, in the order of their paths.
pub fn files_of(
    store: &ObjectStore,
    reduction: &Reduction,
) -> Result<BTreeMap<String, Vec<u8>>, CheckoutError> {
    let tree = Tree { store, reduction };
    let paths = reduction.tree.keys();
    paths
        .map(|path| Ok((path.clone(), tree.content(path)?)))
        .collect()
}

/// Why nobody can release `fold`.
fn unfit(fold: &Fold) -> Option<String> {
    let (open, text) = (fold.reduction.conflicts.len(), fold.file_conflicts.len());
    if open + text > 0 {
        return Some(format!(
            "view has {open} open conflict(s) and {text} text merge conflict(s); resolve them before releasing"
        ));
    }
    let left = fold.set_aside.len() + fold.unmerged.len();
    (left > 0).then(|| {
        format!("{left} edit(s) or file(s) of the view were too much to merge; resolve them before releasing")
    })
}

/// What `files` consist of.
fn sbom(files: &BTreeMap<String, Vec<u8>>) -> Sbom {
    let component = |kind: &str, name: &str| SbomComponent {
        r#type: Some(kind.to_owned()),
        name: Some(name.to_owned()),
        version: None,
        hash: None,
        extra: Default::default(),
    };
    let mut components = Vec::new();
    let mut paths: Vec<&String> = files.keys().collect();
    paths.sort_by(|a, b| cmp_utf16(a, b));
    for path in paths {
        let content = &files[path];
        components.push(SbomComponent {
            hash: Some(sha256_hex(content)),
            ..component("file", path)
        });
        if !path.ends_with("package.json") {
            continue;
        }
        // One that cannot be read has no dependencies.
        let package: Json = serde_json::from_slice(content).unwrap_or_default();
        let mut all = BTreeMap::new();
        for field in ["dependencies", "devDependencies"] {
            for (name, version) in package
                .get(field)
                .and_then(Json::as_object)
                .into_iter()
                .flatten()
            {
                let version = version
                    .as_str()
                    .map_or_else(|| version.to_string(), str::to_owned);
                all.insert(name, version);
            }
        }
        // As the reference orders them: by the name and the version, with a comma between them.
        let mut all: Vec<_> = all.into_iter().collect();
        all.sort_by_cached_key(|(name, version)| {
            format!("{name},{version}")
                .encode_utf16()
                .collect::<Vec<_>>()
        });
        components.extend(all.into_iter().map(|(name, version)| SbomComponent {
            version: Some(version),
            ..component("library", name)
        }));
    }
    Sbom {
        bom_format: "CycloneDX".into(),
        spec_version: "1.5".into(),
        components,
        extra: Default::default(),
    }
}

impl Writer<'_> {
    /// Write a checkpoint of `view` and a release of it, unless something in it waits for a decision.
    /// What was put here before is [flushed](Self::flush) first, and so is this.
    ///
    /// `artifacts` and `signed_by` are written into it as they are, and nobody checks them.
    pub fn release(
        &mut self,
        view: &str,
        summary: &str,
        artifacts: Vec<ArtifactRef>,
        signed_by: Vec<String>,
    ) -> Result<Released, CaptureError> {
        self.flush()?;
        let fold = fold_view(self.store, view, &FoldOptions::default())?;
        if let Some(reason) = unfit(&fold) {
            return Ok(Released::Refused(reason));
        }
        let checkpoint_oid = self.checkpoint(view, summary, None)?;
        let made: Checkpoint = read_typed(Source::new(self.store), &checkpoint_oid, "checkpoint")?;
        let release = Release {
            checkpoint_oid,
            tree_hash: fold.reduction.tree_hash.clone(),
            sbom: sbom(&files_of(self.store, &fold.reduction)?),
            artifacts,
            evidence: made.evidence,
            signed_by,
            status: "released".into(),
            created_at: self.now(),
            oid: None,
            sig: None,
            version: None,
            support_status: None,
            extra: Default::default(),
        };
        let oid = self.put(release.clone())?;
        self.set_ref(format!("release:{view}:latest"), &oid);
        self.flush()?;
        Ok(Released::Done(oid, Box::new(release)))
    }
}
