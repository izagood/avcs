//! Writing what is made from the state of a view: checkpoints, lines, and operations taken over
//! from another line.

use std::collections::BTreeMap;

use avcs_objects::{
    Actor, ActorKind, Checkpoint, Evidence, Line, Operation, OperationStatus, RoleName, ViewQuery,
};
use avcs_reducer::policy::MATERIALIZER_VERSION;
use avcs_store::lock::LockOptions;

use crate::read::{
    LANDED, Source, get_view, if_present, landed, read, read_typed, typed, workspace_names,
};
use crate::view::{Fold, FoldOptions, fold_view};
use crate::write::{WriteError, Writer};
use crate::{RepoError, Trust};

impl Writer<'_> {
    /// Write a checkpoint of the state of `view`, or of what it is with `workspace`. What was put
    /// here before is [flushed](Self::flush) first, to be part of it.
    ///
    /// It is a `draft` if something waits for a decision, or did not fit; see [`Fold::set_aside`].
    /// Its `evidence` is for people to read. Whoever makes it the head looks at the evidence itself.
    pub fn checkpoint(
        &mut self,
        view: &str,
        summary: &str,
        workspace: Option<&str>,
    ) -> Result<String, WriteError> {
        let view_oid = self.view_oid(view)?;
        let policy_oid = self.policy_oid()?;
        self.flush()?;
        let options = FoldOptions {
            workspace: workspace.map(str::to_owned),
            include_statuses: None,
        };
        let fold = fold_view(self.store, view, &options)?;
        let (evidence, binding) = self.evidence_for(&fold)?;
        let is_whole = fold.reduction.conflicts.is_empty()
            && fold.set_aside.is_empty()
            && fold.unmerged.is_empty();
        let oid = self.put(Checkpoint {
            view_oid,
            head_ops: fold.reduction.head_ops,
            tree_hash: fold.reduction.tree_hash,
            policy_oid,
            materializer_version: MATERIALIZER_VERSION.into(),
            evidence,
            status: if is_whole { "verified" } else { "draft" }.into(),
            summary: summary.to_owned(),
            created_at: self.now(),
            oid: None,
            sig: None,
            evidence_binding: Some(binding).filter(|b| !b.is_empty()),
            workspace: workspace.map(str::to_owned),
            extra: Default::default(),
        })?;
        let latest = match workspace {
            Some(workspace) => format!("checkpoint:{view}:workspace:{workspace}:latest"),
            None => format!("checkpoint:{view}:latest"),
        };
        self.set_ref(latest, &oid);
        self.flush()?;
        Ok(oid)
    }

    /// The last result of each kind of check for what `fold` accepted, and whether it is about this
    /// very tree. One that is comes before one that does not say.
    #[allow(clippy::type_complexity)]
    fn evidence_for(
        &self,
        fold: &Fold,
    ) -> Result<(avcs_objects::EvidenceMap, BTreeMap<String, String>), WriteError> {
        let source = Source::new(self.store);
        let trust = Trust::load(self.store)?;
        let mut all: Vec<(String, Evidence)> = Vec::new();
        for oid in source.oids("evidence")? {
            let obj = match if_present(read(source, &oid)) {
                Err(RepoError::Malformed { .. }) => continue,
                obj => obj?,
            };
            let Some(obj) = obj.filter(|o| trust.counts(&oid, o, &RoleName::Proposer)) else {
                continue;
            };
            let Ok(e) = typed::<Evidence>(&oid, &obj) else {
                continue;
            };
            let statuses = &fold.reduction.statuses;
            let is_accepted = |op| statuses.get(op) == Some(&OperationStatus::Accepted);
            let tree = e.tree_hash.as_deref().filter(|t| !t.is_empty());
            if e.produced_by.kind != ActorKind::AiAgent
                && e.for_ops.iter().any(is_accepted)
                && tree.is_none_or(|t| t == fold.reduction.tree_hash)
            {
                all.push((oid, e));
            }
        }
        all.sort_by(|(a, x), (b, y)| (&x.created_at, a).cmp(&(&y.created_at, b)));
        let (mut results, mut binding) = (BTreeMap::new(), BTreeMap::new());
        for (_, e) in all {
            let kind = e.kind.as_str().to_owned();
            let is_bound = e.tree_hash.is_some_and(|t| !t.is_empty());
            if !is_bound && binding.get(&kind).is_some_and(|b| b == "bound") {
                continue;
            }
            let how = if is_bound { "bound" } else { "legacy" };
            binding.insert(kind.clone(), how.to_owned());
            results.insert(kind, e.result);
        }
        Ok((results, binding))
    }

    /// Fork the line `name` off `from` at `checkpoint`, or as it is now, and write a view of the
    /// same name that shows it. What was put here before is [flushed](Self::flush) first, and so is
    /// the line.
    pub fn line(
        &mut self,
        name: &str,
        from: &str,
        checkpoint: Option<&str>,
    ) -> Result<String, WriteError> {
        if self.store.get_ref(&format!("line:{name}"))?.is_some() {
            return Err(WriteError::LineExists(name.to_owned()));
        }
        // Every repository has `main`. Another view would lose what it is.
        if name == "main" || self.store.get_ref(&format!("view:{name}"))?.is_some() {
            return Err(WriteError::ViewExists(name.to_owned()));
        }
        let fork = match checkpoint {
            Some(oid) => {
                read_typed::<Checkpoint>(Source::new(self.store), oid, "checkpoint")?;
                oid.to_owned()
            }
            None => self.checkpoint(from, &format!("fork point for line {name}"), None)?,
        };
        let oid = self.put(Line {
            name: name.to_owned(),
            created_at: self.now(),
            base_line: Some(from.to_owned()),
            fork_checkpoint_oid: Some(fork),
            oid: None,
            sig: None,
            extra: Default::default(),
        })?;
        self.set_ref(format!("line:{name}"), &oid);
        let query = ViewQuery {
            include_statuses: vec![OperationStatus::Accepted],
            intent_oids: None,
            session_oids: None,
            exclude_ops: None,
            line: Some(name.to_owned()),
            extra: Default::default(),
        };
        self.view(name, query, None)?;
        self.flush()?;
        Ok(oid)
    }

    /// Let the operations of the workspace `name` join the base view, for good. Returns whether they
    /// had not yet. What was put here before is [flushed](Self::flush) first, and so is this.
    pub fn land(&mut self, name: &str) -> Result<bool, WriteError> {
        self.flush()?;
        // Two at once must not lose the name of the other.
        let _alone = self.store.lock(LANDED, &LockOptions::default())?;
        let mut names = landed(Source::new(self.store))?;
        if names.contains(name) {
            return Ok(false);
        }
        if !workspace_names(self.store)?.contains(name) {
            return Err(WriteError::NoWorkspace(name.to_owned()));
        }
        names.insert(name.to_owned());
        let names = serde_json::to_vec(&names).expect("names can be written as JSON");
        let oid = self.blob(&names)?;
        self.set_ref(LANDED.to_owned(), &oid);
        self.flush()?;
        Ok(true)
    }

    /// Do what the operation `oid` does on `line` as well, as a new operation by `actor` on top of
    /// what is there. What was put here before is [flushed](Self::flush) first.
    pub fn port(&mut self, oid: &str, line: &str, actor: Actor) -> Result<String, WriteError> {
        self.flush()?;
        let source = Source::new(self.store);
        let from: Operation = read_typed(source, oid, "operation")?;
        get_view(self.store, line)?;
        let fold = fold_view(self.store, line, &FoldOptions::default())?;
        let short: String = oid.chars().take(16).collect();
        let mut op = Operation::on_file(
            from.session_oid,
            from.intent_oid,
            actor,
            from.body.kind.clone(),
            "",
        );
        op.target = from.target;
        op.body = from.body;
        op.declared_purpose = format!("backport {short} → {line}: {}", from.declared_purpose);
        op.causal_deps = fold.reduction.head_ops.into();
        op.effects = from.effects;
        op.line = Some(line.to_owned());
        op.derived_from = Some(oid.to_owned());
        self.operation(op)
    }
}
