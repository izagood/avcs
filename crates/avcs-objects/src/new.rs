//! Objects with what they need and nothing else. Whoever stores them fills in when that was.

use crate::{
    Actor, ActorKind, Approval, Decision, Evidence, EvidenceKind, EvidenceResult, Intent,
    IntentKind, Lease, Operation, OperationBody, OperationKind, OperationTarget, ScopeRef, Session,
};

impl Actor {
    /// Somebody of whom nothing but the id is known.
    pub fn new(kind: ActorKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            model: None,
            name: None,
            email: None,
            extra: Default::default(),
        }
    }
}

impl Intent {
    /// A feature of normal priority without constraints.
    pub fn new(title: impl Into<String>, owner: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            owner: owner.into(),
            kind: IntentKind::Feature,
            priority: "normal".into(),
            constraints: Vec::new(),
            success_criteria: Vec::new(),
            allowed_scopes: Vec::new(),
            created_at: String::new(),
            oid: None,
            sig: None,
            constraint_kinds: None,
            extra: Default::default(),
        }
    }
}

impl Session {
    /// A session about which nothing is said yet.
    pub fn new(intent_oid: impl Into<String>, actor: Actor) -> Self {
        Self {
            intent_oid: intent_oid.into(),
            actor,
            summary: String::new(),
            opened_entities: Vec::new(),
            tool_calls: Vec::new(),
            started_at: String::new(),
            base_view_oid: None,
            oid: None,
            sig: None,
            extra: Default::default(),
        }
    }
}

impl Operation {
    /// An operation on the file `path`, built on nothing. What its `kind` needs besides goes into
    /// the [`body`](Self::body): the oid of the content, or where a renamed file was.
    pub fn on_file(
        session_oid: impl Into<String>,
        intent_oid: impl Into<String>,
        actor: Actor,
        kind: OperationKind,
        path: impl Into<String>,
    ) -> Self {
        let path = path.into();
        Self {
            session_oid: session_oid.into(),
            intent_oid: intent_oid.into(),
            actor,
            target: OperationTarget {
                entity_kind: "file".into(),
                entity_id: path.clone(),
                extra: Default::default(),
            },
            body: OperationBody {
                kind,
                path: Some(path),
                from_path: None,
                blob_oid: None,
                base_blob_oid: None,
                extra: Default::default(),
            },
            causal_deps: Default::default(),
            declared_purpose: String::new(),
            lamport: 0,
            created_at: String::new(),
            oid: None,
            sig: None,
            effects: None,
            confidence: None,
            line: None,
            workspace: None,
            derived_from: None,
            revert_of: None,
            co_authors: None,
            private: None,
            extra: Default::default(),
        }
    }
}

impl Evidence {
    /// What a check of the operations `for_ops` came to.
    pub fn new(
        for_ops: Vec<String>,
        kind: EvidenceKind,
        result: EvidenceResult,
        produced_by: Actor,
    ) -> Self {
        Self {
            for_ops,
            kind,
            result,
            produced_by,
            created_at: String::new(),
            oid: None,
            sig: None,
            command: None,
            detail: None,
            tree_hash: None,
            from_untrusted_runner: None,
            extra: Default::default(),
        }
    }
}

impl Decision {
    /// A decision that neither takes nor rejects anything yet.
    pub fn new(
        conflict_id: impl Into<String>,
        reason: impl Into<String>,
        decided_by: Actor,
    ) -> Self {
        Self {
            conflict_id: conflict_id.into(),
            chosen_ops: Vec::new(),
            rejected_ops: Vec::new(),
            reason: reason.into(),
            decided_by,
            created_at: String::new(),
            oid: None,
            sig: None,
            future_policy: None,
            extra: Default::default(),
        }
    }
}

impl Approval {
    /// What `by` thinks of a checkpoint: `approve` or `request_changes`. It names no head.
    pub fn new(
        checkpoint_oid: impl Into<String>,
        by: impl Into<String>,
        verdict: impl Into<String>,
    ) -> Self {
        Self {
            checkpoint_oid: checkpoint_oid.into(),
            by: by.into(),
            verdict: verdict.into(),
            created_at: String::new(),
            oid: None,
            sig: None,
            reason: None,
            replaces: None,
            extra: Default::default(),
        }
    }
}

impl Lease {
    /// An exclusive lease of `write_scopes`.
    pub fn new(
        intent_oid: impl Into<String>,
        session_oid: impl Into<String>,
        actor: Actor,
        write_scopes: Vec<ScopeRef>,
    ) -> Self {
        Self {
            intent_oid: intent_oid.into(),
            session_oid: session_oid.into(),
            actor,
            write_scopes,
            mode: "exclusive".into(),
            acquired_at: String::new(),
            expires_at: String::new(),
            oid: None,
            sig: None,
            released_at: None,
            extra: Default::default(),
        }
    }
}
