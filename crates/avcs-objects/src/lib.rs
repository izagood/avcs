//! The AVCS object model: typed views over content-addressed objects.
//!
//! Field meanings are documented once, in `docs/02-object-model.md` and
//! `src/objects/types.ts`; the names here are the wire names in snake case.
//!
//! A typed object is a *view*. The store keeps and hashes [`Value`]s, and an address must
//! always be checked against the stored value, never against one rebuilt from a typed object.
//! Fields this version does not know are kept in `extra`, so reading and re-writing an object
//! from a newer version does not silently drop them.
#![allow(missing_docs)] // see above: one description per field, not two that can drift

pub mod chain;
mod grants;
mod new;
pub mod record;
pub mod relations;
pub mod signature;
pub mod tree;
pub mod verify;
mod waits;

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::Arc;

pub use avcs_core::identity::Signature;
use avcs_core::{CoreError, Value};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Fields not known to this version.
pub type Extra = BTreeMap<String, Value>;
/// A file or glob scope, e.g. `file:src/cache/*`.
pub type ScopeRef = String;

/// A list of oids that does not change. Copies of it share the memory: many operations were built
/// on the same others.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oids(Arc<[String]>);

impl Default for Oids {
    fn default() -> Self {
        Vec::new().into()
    }
}
impl From<Vec<String>> for Oids {
    fn from(oids: Vec<String>) -> Self {
        Self(oids.into())
    }
}
impl Deref for Oids {
    type Target = [String];
    fn deref(&self) -> &[String] {
        &self.0
    }
}
impl Borrow<[String]> for Oids {
    fn borrow(&self) -> &[String] {
        &self.0
    }
}
impl Serialize for Oids {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}
impl<'de> Deserialize<'de> for Oids {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::deserialize(d).map(Self::from)
    }
}

/// A string enum that keeps names it does not know instead of failing to read the object.
macro_rules! open_enum {
    ($(#[$m:meta])* $name:ident { $($var:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name { $($var,)+ /// A name this version does not know.
            Other(String) }
        impl $name {
            /// Every name this version knows.
            pub const KNOWN: &'static [$name] = &[$($name::$var),+];
            /// The wire name.
            pub fn as_str(&self) -> &str {
                match self { $($name::$var => $s,)+ $name::Other(s) => s }
            }
        }
        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s { $($s => $name::$var,)+ _ => $name::Other(s.to_owned()) }
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d).map(|s| s.as_str().into())
            }
        }
    };
}

/// A struct whose optional fields are omitted when absent, plus `extra` for unknown ones.
macro_rules! record {
    ($(#[$m:meta])* $name:ident {
        $($req:ident : $rt:ty),* ; $($opt:ident : $ot:ty),* $(; nullable $($nul:ident : $nt:ty),+)?
    }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct $name {
            $(pub $req: $rt,)*
            // Required but nullable: `null` is part of the hashed content, absence is an error.
            $($(#[serde(deserialize_with = "Option::deserialize")] pub $nul: Option<$nt>,)+)?
            $(#[serde(default, skip_serializing_if = "Option::is_none")] pub $opt: Option<$ot>,)*
            #[serde(flatten)]
            pub extra: Extra,
        }
    };
}

/// A stored object: a [`record!`] with the `oid` and `sig` every object may carry.
macro_rules! objects {
    ($($(#[$m:meta])* $name:ident = $tag:literal {
        $($req:ident : $rt:ty),* ; $($opt:ident : $ot:ty),* $(; nullable $($nul:ident : $nt:ty),+)?
    })+) => {
        open_enum! {
            /// The kind of an object; also the prefix of its oid.
            ObjectType { $($name = $tag),+ }
        }
        $(record! { $(#[$m])* $name {
            $($req: $rt),* ; oid: String, sig: Signature $(, $opt: $ot)* $(; nullable $($nul: $nt),+)?
        } })+

        /// Any stored object, distinguished by its `type` field.
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type")]
        pub enum AnyObject { $(#[serde(rename = $tag)] $name(Box<$name>)),+ }

        impl AnyObject {
            /// This object's type.
            pub fn object_type(&self) -> ObjectType {
                match self { $(AnyObject::$name(_) => ObjectType::$name),+ }
            }
        }
        $(impl From<$name> for AnyObject {
            fn from(o: $name) -> Self { AnyObject::$name(Box::new(o)) }
        })+
    };
}

impl AnyObject {
    /// Read a stored value. Fails on an unknown type or a missing required field.
    pub fn from_value(v: &Value) -> Result<Self, CoreError> {
        v.to_typed()
    }
    /// The value to store or hash.
    pub fn to_value(&self) -> Result<Value, CoreError> {
        Value::from_serialize(self)
    }
}

open_enum!(ActorKind { Human = "human", AiAgent = "ai_agent", CiBot = "ci_bot" });
open_enum!(IntentKind {
    Feature = "feature", Bugfix = "bugfix", Refactor = "refactor",
    Formatting = "formatting", Generated = "generated",
});
open_enum!(ConstraintKind {
    ForbidPublicApiBreak = "forbid_public_api_break",
    ForbidBehaviorChange = "forbid_behavior_change",
    RequireTests = "require_tests",
});
open_enum!(OperationKind {
    PutFile = "put_file", EditFile = "edit_file", DeleteFile = "delete_file",
    RenameFile = "rename_file", Note = "note",
});
open_enum!(
    /// Derived from evidence, decisions and policy; never stored on the operation itself.
    OperationStatus {
        Proposed = "proposed", Validating = "validating", Accepted = "accepted",
        Rejected = "rejected", Superseded = "superseded", NeedsDecision = "needs_decision",
        Quarantined = "quarantined",
    }
);
open_enum!(
    /// What evidence attests to. `custom:<name>` kinds are `Other`, matched by exact equality.
    EvidenceKind {
        Parse = "parse", Typecheck = "typecheck", Lint = "lint", UnitTest = "unit_test",
        IntegrationTest = "integration_test", Benchmark = "benchmark",
        SecurityScan = "security_scan", ApiCompat = "api_compat",
    }
);
open_enum!(EvidenceResult { Pass = "pass", Fail = "fail", Partial = "partial", NotRun = "not_run" });
open_enum!(RoleName {
    Reader = "reader", Proposer = "proposer", Reviewer = "reviewer",
    Maintainer = "maintainer", Admin = "admin",
});

/// Evidence kind to result. Keys may be user-chosen (`custom:<name>`).
pub type EvidenceMap = BTreeMap<String, EvidenceResult>;

record!(Actor { kind: ActorKind, id: String; model: String, name: String, email: String });
record!(OperationTarget { entity_kind: String, entity_id: String; });
record!(OperationBody {
    kind: OperationKind;
    path: String, from_path: String, blob_oid: String, base_blob_oid: String
});
record!(Effects {; reads: Vec<ScopeRef>, changes_behavior: bool, breaks_public_api: bool });
record!(ViewQuery {
    include_statuses: Vec<OperationStatus>;
    intent_oids: Vec<String>, session_oids: Vec<String>, exclude_ops: Vec<String>, line: String
});
record!(PolicyWhen {;
    op_kind: OperationKind, breaks_public_api: bool, changes_behavior: bool, on_conflict: bool
});
record!(PolicyRule { name: String, when: PolicyWhen, effect: PolicyEffect; });
record!(OwnerRule { scope: ScopeRef, owners: Vec<String>; });
record!(SbomComponent {; r#type: String, name: String, version: String, hash: String });
record!(Sbom { bom_format: String, spec_version: String, components: Vec<SbomComponent>; });
record!(ArtifactRef { r#type: String, r#ref: String; digest: String });
record!(IntegrationPolicy { evidence_mode: String; carry_approvals: bool, reserve_ttl_ms: i64 });

/// What a policy rule does when it matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PolicyEffect {
    RequireHuman,
    RequireEvidence {
        evidence: EvidenceKind,
        result: EvidenceResult,
    },
    Priority {
        weight: f64,
    },
    PreferActor {
        kind: ActorKind,
    },
}

objects! {
    Blob = "blob" {
        data: String, encoding: String;
        chunked: bool, chunks: Vec<String>, redacted: bool, redaction_oid: String, undo_oid: String
    }
    Intent = "intent" {
        title: String, owner: String, kind: IntentKind, priority: String, constraints: Vec<String>,
        success_criteria: Vec<String>, allowed_scopes: Vec<ScopeRef>, created_at: String;
        constraint_kinds: Vec<ConstraintKind>
    }
    Session = "session" {
        intent_oid: String, actor: Actor, summary: String, opened_entities: Vec<ScopeRef>,
        tool_calls: Vec<String>, started_at: String; ;
        nullable base_view_oid: String
    }
    Operation = "operation" {
        session_oid: String, intent_oid: String, actor: Actor, target: OperationTarget,
        body: OperationBody, causal_deps: Oids, declared_purpose: String, lamport: i64,
        created_at: String;
        effects: Effects, confidence: f64, line: String, workspace: String, derived_from: String,
        revert_of: String, co_authors: Vec<Actor>, private: bool
    }
    Evidence = "evidence" {
        for_ops: Vec<String>, kind: EvidenceKind, result: EvidenceResult, produced_by: Actor,
        created_at: String;
        command: String, detail: String, tree_hash: String, from_untrusted_runner: bool
    }
    Decision = "decision" {
        conflict_id: String, chosen_ops: Vec<String>, rejected_ops: Vec<String>, reason: String,
        decided_by: Actor, created_at: String;
        future_policy: String
    }
    Checkpoint = "checkpoint" {
        view_oid: String, head_ops: Vec<String>, tree_hash: String, policy_oid: String,
        materializer_version: String, evidence: EvidenceMap, status: String, summary: String,
        created_at: String;
        evidence_binding: BTreeMap<String, String>, workspace: String
    }
    View = "view" {
        name: String, query: ViewQuery, created_at: String; ;
        nullable base_view_oid: String
    }
    Policy = "policy" {
        version: String, actor_trust: Vec<ActorKind>, rules: Vec<PolicyRule>, created_at: String;
        require_signed_evidence: bool, require_signed_decisions: bool, owners: Vec<OwnerRule>
    }
    Lease = "lease" {
        intent_oid: String, session_oid: String, actor: Actor, write_scopes: Vec<ScopeRef>,
        mode: String, acquired_at: String, expires_at: String;
        released_at: String
    }
    Release = "release" {
        checkpoint_oid: String, tree_hash: String, sbom: Sbom, artifacts: Vec<ArtifactRef>,
        evidence: EvidenceMap, signed_by: Vec<String>, status: String, created_at: String;
        version: String, support_status: String
    }
    Line = "line" {
        name: String, created_at: String; ;
        nullable base_line: String, fork_checkpoint_oid: String
    }
    Membership = "membership" {
        actor_id: String, public_key: String, role: RoleName, issued_by: String, created_at: String;
        scopes: Vec<ScopeRef>, revoked_at: String
    }
    Protection = "protection" {
        view: String, required_approvals: i64, require_owner_approval: bool,
        required_checks: Vec<EvidenceKind>, finalize_role: RoleName, require_signed_ops: bool,
        require_up_to_date: bool, allow_force_push: bool, created_at: String;
        require_bound_evidence: bool, integration: IntegrationPolicy
    }
    Promotion = "promotion" { ops: Vec<String>, by: String, created_at: String; reason: String }
    Redaction = "redaction" {
        blob_oid: String, length: i64, reason: String, by: String, created_at: String;
        // Not there if the blob had a `salt`.
        sha256: String
    }
    Undo = "undo" {
        view: String, ops: Vec<String>, view_oid: String, by: String, created_at: String;
        purged: Vec<String>, reason: String
    }
    Override = "override" {
        view: String, waive_checks: Vec<EvidenceKind>, reason: String, by: String,
        expires_at: String, created_at: String;
    }
    Approval = "approval" {
        checkpoint_oid: String, by: String, verdict: String, created_at: String;
        reason: String, replaces: String
    }
    Integration = "integration" {
        view: String, ticket_id: String, submitted_checkpoint: String, verdict: String, by: String,
        created_at: String;
        result_checkpoint: String, evidence_binding: String, carried_approvals: Vec<String>,
        conflict_keys: Vec<String>, reason: String;
        nullable base_head: String
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(json: &str) -> AnyObject {
        let v = Value::from_json(json).unwrap();
        let o = AnyObject::from_value(&v).unwrap();
        assert_eq!(o.to_value().unwrap(), v);
        o
    }

    #[test]
    fn a_list_in_an_unknown_field_has_no_room_to_spare() {
        let list = vec!["x"; 1025];
        let json =
            serde_json::json!({ "type": "blob", "data": "", "encoding": "base64", "more": list });
        let AnyObject::Blob(blob) = AnyObject::from_value(&json.into()).unwrap() else {
            panic!()
        };
        let Some(Value::Arr(list)) = blob.extra.get("more") else {
            panic!()
        };
        assert_eq!((list.len(), list.capacity()), (1025, 1025));
    }

    #[test]
    fn unknown_fields_and_names_survive_a_round_trip() {
        let o = round_trip(
            r#"{"type":"evidence","forOps":[],"kind":"custom:deploy","result":"pass",
                "producedBy":{"kind":"robot","id":"r","badge":{"n":1}},"createdAt":"t","future":[1,null]}"#,
        );
        let AnyObject::Evidence(e) = o else {
            panic!("wrong type")
        };
        assert_eq!(e.kind, EvidenceKind::Other("custom:deploy".into()));
        assert!(e.extra.contains_key("future") && e.produced_by.extra.contains_key("badge"));
    }

    #[test]
    fn approvals_that_name_no_head_are_what_they_were() {
        // Written by the reference implementation before there was `replaces`.
        let was = r#"{"type":"approval","checkpointOid":"checkpoint_00000000000000000000000000000001",
            "by":"human:r","verdict":"approve","createdAt":"2026-01-01T00:00:00.000Z","reason":"ok"}"#;
        let key = "-----BEGIN PUBLIC KEY-----\n\
            MCowBQYDK2VwAyEAqBln0oAymcjymABvkwrnSImFjtLKEtVkdYgvqyz5NQg=\n\
            -----END PUBLIC KEY-----\n";
        let sig = "zWFoLU6cr5/uZ8NRJ7zj9zVhqv7HdetKIKmfNBJx7UHXvxUdoSmKz3ZjvFvNSuTNuQM4h+Cf3IsMf2ayw6UqDg==";
        let oid_of = |o: &AnyObject| {
            let v = o.to_value().unwrap();
            avcs_core::compute_oid("approval", v.as_obj().unwrap()).unwrap()
        };
        let AnyObject::Approval(mut approval) = round_trip(was) else {
            panic!("wrong type")
        };
        assert_eq!(approval.replaces, None);
        let oid = oid_of(&AnyObject::Approval(approval.clone()));
        assert_eq!(oid, "approval_cd50754adc479b5c5526ee2c60e9ad32");
        assert!(avcs_core::identity::verify_message(key, &oid, sig));

        // It is part of what is signed.
        approval.replaces = Some("checkpoint_00000000000000000000000000000002".into());
        let oid = oid_of(&AnyObject::Approval(approval));
        assert_eq!(oid, "approval_826e1632c8f863be30039f5777c5b1dd");
        assert!(!avcs_core::identity::verify_message(key, &oid, sig));
    }

    #[test]
    fn null_is_kept_where_it_is_content_and_required_there() {
        round_trip(
            r#"{"type":"line","name":"main","baseLine":null,"forkCheckpointOid":null,"createdAt":"t"}"#,
        );
        let missing = Value::from_json(r#"{"type":"line","name":"main","createdAt":"t"}"#).unwrap();
        assert!(AnyObject::from_value(&missing).is_err());
    }

    #[test]
    fn policy_effects_keep_their_shape() {
        round_trip(
            r#"{"type":"policy","version":"1","actorTrust":["ai_agent","human"],"createdAt":"t","rules":[
                {"name":"a","when":{"onConflict":true},"effect":{"type":"require_human"}},
                {"name":"b","when":{},"effect":{"type":"priority","weight":5}},
                {"name":"c","when":{"opKind":"note"},"effect":{"type":"require_evidence","evidence":"lint","result":"pass"}}]}"#,
        );
    }
}
