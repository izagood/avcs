//! A repository with members, for the tests of this crate.
#![allow(dead_code, reason = "each test file uses a part of it")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use avcs_core::identity::{self, Keypair, PublicKey};
use avcs_core::{Outline, Value, base64, compute_oid};
use avcs_repo::{FoldOptions, fold_view};
use avcs_store::ObjectStore;
use serde_json::{Value as Json, json};

pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-repo-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A repository with a root key.
pub struct Repo {
    pub store: ObjectStore,
    pub root: Keypair,
    pub dir: Dir,
}

pub fn keypair() -> Keypair {
    identity::generate_keypair().unwrap()
}

impl Repo {
    pub fn new() -> Self {
        let (dir, root) = (Dir::new(), keypair());
        let store = ObjectStore::new(&dir.0);
        store.init().unwrap();
        let store = store.with_roots([PublicKey::from_pem(&root.public_key).unwrap()]);
        Self { store, root, dir }
    }

    /// The same repository, opened without a root key.
    pub fn unrooted(&self) -> ObjectStore {
        ObjectStore::new(&self.dir.0)
    }

    pub fn put(&self, obj: Json, signer: Option<&Keypair>) -> String {
        let mut obj: Value = obj.into();
        if let (Some(key), Value::Obj(m)) = (signer, &mut obj) {
            let kind = m["type"].as_str().unwrap().to_owned();
            let oid = compute_oid(&kind, m).unwrap();
            let sig = identity::sign_message(&key.private_key, &oid).unwrap();
            let sig = json!({ "keyId": "k", "alg": "ed25519", "sig": sig });
            m.insert("sig".into(), sig.into());
        }
        self.store.put(&obj).unwrap()
    }

    /// Store `obj` with more in it than is read; returns its oid.
    pub fn put_heavy(&self, obj: Json, signer: Option<&Keypair>) -> String {
        let Value::Obj(mut m) = Value::from(obj) else {
            panic!()
        };
        // Each of these maps weighs 752 bytes.
        let one = Value::from(json!({ "": 0 }));
        let heavy = vec![one; avcs_core::MAX_WEIGHT / 752];
        m.insert("more".into(), Value::Arr(heavy));
        let kind = m["type"].as_str().unwrap().to_owned();
        let oid = compute_oid(&kind, &m).unwrap();
        m.insert("oid".into(), oid.as_str().into());
        if let Some(key) = signer {
            let sig = identity::sign_message(&key.private_key, &oid).unwrap();
            let sig = json!({ "keyId": "k", "alg": "ed25519", "sig": sig });
            m.insert("sig".into(), sig.into());
        }
        let raw = avcs_core::encode_cbor(&Value::Obj(m)).unwrap();
        self.put_raw(&oid, &raw);
        oid
    }

    /// Store `obj` with something in it that nests deeper than what is read; returns its oid.
    pub fn put_deep(&self, mut obj: Json, signer: Option<&Keypair>) -> String {
        obj["more"] = json!("deep");
        let levels = 2 * avcs_core::MAX_DEPTH;
        let nested = "[".repeat(levels) + &"]".repeat(levels);
        let raw = |obj: &Json| obj.to_string().replace("\"deep\"", &nested);
        let kind = obj["type"].as_str().unwrap().to_owned();
        let oid = Outline::of(&kind, raw(&obj).as_bytes()).unwrap().oid;
        obj["oid"] = json!(oid);
        if let Some(key) = signer {
            let sig = identity::sign_message(&key.private_key, &oid).unwrap();
            obj["sig"] = json!({ "keyId": "k", "alg": "ed25519", "sig": sig });
        }
        self.put_raw(&oid, raw(&obj).as_bytes());
        oid
    }

    /// Store `raw` as `oid`, whatever is there.
    pub fn put_raw(&self, oid: &str, raw: &[u8]) {
        let hex = &oid[oid.rfind('_').unwrap() + 1..][..2];
        let dir = self.store.root().join("objects").join(hex);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{oid}.json")), raw).unwrap();
    }

    pub fn membership(&self, actor: &str, role: &str, key: &Keypair) -> Json {
        json!({ "type": "membership", "actorId": actor, "publicKey": key.public_key,
            "role": role, "issuedBy": "root", "createdAt": "t" })
    }

    pub fn member(&self, actor: &str, role: &str) -> Keypair {
        let key = keypair();
        self.put(self.membership(actor, role, &key), Some(&self.root));
        key
    }

    pub fn revoke(&self, actor: &str, role: &str, key: &Keypair) {
        let mut m = self.membership(actor, role, key);
        m["revokedAt"] = json!("t");
        self.put(m, Some(&self.root));
    }

    /// The intent of every operation here.
    pub fn intent(&self) -> String {
        self.intent_with(json!("t"))
    }

    /// An intent with this title.
    pub fn intent_with(&self, title: Json) -> String {
        self.put(
            json!({ "type": "intent", "title": title, "owner": "o", "kind": "feature",
                "priority": "normal", "constraints": [], "successCriteria": [],
                "allowedScopes": [], "createdAt": "t" }),
            None,
        )
    }

    /// A content that is stored in parts.
    pub fn in_parts(&self, parts: &[&str]) -> String {
        self.put(
            json!({ "type": "blob", "data": "", "encoding": "base64", "chunked": true,
                "chunks": parts }),
            None,
        )
    }

    pub fn blob(&self, content: &str) -> String {
        let data = base64::encode(content.as_bytes());
        self.put(
            json!({ "type": "blob", "data": data, "encoding": "base64" }),
            None,
        )
    }

    /// Write `path`, changing behavior, which takes a passing test.
    pub fn risky(&self, path: &str, actor: &str, signer: Option<&Keypair>) -> String {
        self.write(path, actor, signer, json!({ "changesBehavior": true }))
    }

    pub fn write(
        &self,
        path: &str,
        actor: &str,
        signer: Option<&Keypair>,
        effects: Json,
    ) -> String {
        let blob = self.blob(path);
        self.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": self.intent(),
                "actor": { "kind": "ai_agent", "id": actor },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": [], "declaredPurpose": "p", "lamport": 1, "createdAt": "t",
                "effects": effects }),
            signer,
        )
    }

    /// Write `path` with the content `blob`, built on `deps`.
    pub fn write_blob(&self, path: &str, blob: &str, deps: &[&str], signer: &Keypair) -> String {
        self.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": self.intent(),
                "actor": { "kind": "ai_agent", "id": "ai:a" },
                "target": { "entityKind": "file", "entityId": path },
                "body": { "kind": "put_file", "path": path, "blobOid": blob },
                "causalDeps": deps, "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
            Some(signer),
        )
    }

    pub fn passes(&self, op: &str, by: &str, signer: Option<&Keypair>) -> String {
        self.put(
            json!({ "type": "evidence", "forOps": [op], "kind": "unit_test", "result": "pass",
                "producedBy": { "kind": "ci_bot", "id": by }, "createdAt": by }),
            signer,
        )
    }

    pub fn checkpoint(&self, ops: &[&str], tree: &str) -> String {
        self.put(
            json!({ "type": "checkpoint", "viewOid": "v", "headOps": ops, "treeHash": tree,
                "policyOid": "p", "materializerVersion": "m", "evidence": { "unit_test": "pass" },
                "evidenceBinding": { "unit_test": "bound" }, "status": "verified", "summary": "",
                "createdAt": "t" }),
            None,
        )
    }

    /// The hash of the tree that `main` has now.
    pub fn tree_hash(&self) -> String {
        let fold = fold_view(&self.store, "main", &FoldOptions::default());
        fold.unwrap().reduction.tree_hash
    }

    /// Make `ops` the protected head of `main`.
    pub fn protect(&self, ops: &[&str]) -> String {
        let head = self.checkpoint(ops, "h");
        self.store.set_ref("head:main", &head).unwrap();
        head
    }

    pub fn promote(&self, op: &str, by: &str, signer: &Keypair) {
        self.put(
            json!({ "type": "promotion", "ops": [op], "by": by, "createdAt": "t" }),
            Some(signer),
        );
    }

    /// Point `protection:main` at a protection with these fields besides the usual ones.
    pub fn protection(&self, fields: Json) -> String {
        let mut p = json!({ "type": "protection", "view": "main", "requiredApprovals": 0,
            "requireOwnerApproval": false, "requiredChecks": [], "finalizeRole": "maintainer",
            "requireSignedOps": false, "requireUpToDate": true, "allowForcePush": false,
            "createdAt": "t" });
        let set = p.as_object_mut().unwrap();
        set.extend(fields.as_object().unwrap().clone());
        let oid = self.put(p, None);
        self.store.set_ref("protection:main", &oid).unwrap();
        oid
    }

    /// Set a field of the stored object `oid`, which keeps its oid.
    pub fn alter(&self, oid: &str, field: &str, value: Json) {
        let mut obj = self.store.get(oid).unwrap();
        if let Value::Obj(m) = &mut obj {
            m.insert(field.into(), value.into());
        }
        self.store.overwrite_at(oid, &obj).unwrap();
    }
}
