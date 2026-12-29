//! Writing what people and agents do: operations, and what is said about them.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use avcs_core::identity::{Signature, sign_message};
use avcs_core::value::MAX_SAFE_INTEGER;
use avcs_core::{CoreError, Value, base64, compute_oid};
use avcs_objects::{
    AnyObject, Approval, Blob, Decision, Evidence, Intent, Operation, OperationKind, Protection,
    RoleName, Session, View, ViewQuery,
};
use avcs_reducer::keys_of;
use avcs_reducer::policy::default_policy;
use avcs_store::{Batch, ObjectStore, StoreError};

use crate::read::{Source, get_view, if_present, read};
use crate::{RepoError, Trust, missing_role};

/// Why something was not written.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// A file would be put where no file of a repository can be. A path is relative, with `/`
    /// between its parts, none of which is empty, `.`, `..`, `.git` or `.avcs`, and has no more than
    /// 4096 bytes.
    #[error("not a path inside a repository: {0:?}")]
    Path(String),
    /// It would not count, for want of a signature by a key that goes with this role.
    #[error("{actor} has to sign this with the key of a {needs} or a higher role")]
    Role {
        /// Who it is by.
        actor: String,
        /// The least role that counts.
        needs: RoleName,
    },
    /// There is a line of this name.
    #[error("line already exists: {0}")]
    LineExists(String),
    /// There is a view of this name that does not show a line, so the line could not be seen.
    #[error("a view that is not of a line has this name already: {0}")]
    ViewExists(String),
    /// No operation was made in a workspace of this name. Landing cannot be taken back, so whatever
    /// came under this name later would be landed as well.
    #[error("no operation is in a workspace of this name: {0}")]
    NoWorkspace(String),
    /// Others may have these operations.
    #[error("{count} of these op(s) have already been pushed ({first} → {})", .hubs.join(", "))]
    Pushed {
        /// How many they are.
        count: usize,
        /// The first of them.
        first: String,
        /// The hubs that have them.
        hubs: Vec<String>,
    },
    /// Another view has this operation as well, so its content has to stay.
    #[error("{operation} is also in {view}")]
    InOtherView {
        /// The operation.
        operation: String,
        /// The view.
        view: String,
    },
    /// No commit that is left was made here, but maybe where this comes from.
    #[error("{0} has no commit of its own left to undo")]
    NothingToUndo(String),
    /// These rules of a view are stored, but no admin signed them.
    #[error("no admin has signed the rules that {} has now", .0.view)]
    Unconfirmed(Box<Protection>),
    /// The bytes of this content are gone here, so there is nothing to evict.
    #[error("the content {0} was evicted here before")]
    Evicted(String),
    /// Something was stored since the person looked, so they have to look again.
    #[error("the repository has changed since this was looked at")]
    Changed,
    /// The repository could not be read, or not be written.
    #[error(transparent)]
    Repo(#[from] RepoError),
}

impl From<StoreError> for WriteError {
    fn from(e: StoreError) -> Self {
        Self::Repo(e.into())
    }
}

impl From<avcs_core::CoreError> for WriteError {
    fn from(e: avcs_core::CoreError) -> Self {
        StoreError::from(e).into()
    }
}

/// Who signs what is written.
#[derive(Clone)]
pub struct Signer {
    /// Which key it is; usually the id of the actor.
    pub key_id: String,
    /// PKCS#8 PEM.
    pub private_key: String,
}

/// Leaves the key out, so that it does not get into a log.
impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// Writes objects of a repository: gives them their time, their place in the order of operations
/// and a signature.
///
/// They are kept until [`flush`](Self::flush), and then written together, so that there is no
/// operation without its content when something fails in between. Without it nothing is written,
/// except where a function says so.
///
/// Intents, sessions, views, lines, checkpoints and leases are not signed, as in the reference
/// implementation. Whether something counts that somebody says is not looked at here, except for
/// an [approval](Self::approval): it is up to who reads it, and members may come later.
/// [`missing_role`](Self::missing_role) tells it beforehand, for the person to know.
#[must_use = "nothing is written until it is flushed"]
pub struct Writer<'s> {
    pub(crate) store: &'s ObjectStore,
    batch: Batch<'s>,
    refs: Vec<(String, String)>,
    signer: Option<Signer>,
    at: Option<SystemTime>,
    /// The highest time of an operation, once it is known.
    lamport: Option<i64>,
}

impl<'s> Writer<'s> {
    /// Contents that are longer are stored in parts.
    pub const CHUNK_THRESHOLD: usize = 256 * 1024;
    /// How long a part is.
    pub const CHUNK_SIZE: usize = 64 * 1024;

    /// A writer that does not sign.
    pub fn new(store: &'s ObjectStore) -> Self {
        Self {
            store,
            batch: store.batch(),
            refs: Vec::new(),
            signer: None,
            at: None,
            lamport: None,
        }
    }

    /// Sign what is written from now on.
    pub fn signed_by(mut self, signer: Signer) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Take `time` for the time of everything, and not the clock.
    pub fn at(mut self, time: SystemTime) -> Self {
        self.at = Some(time);
        self
    }

    /// The store that it writes to.
    pub fn store(&self) -> &'s ObjectStore {
        self.store
    }

    /// Whether a file can be put at `path`; see [`WriteError::Path`].
    pub fn takes_path(path: &str) -> bool {
        check_path(path).is_ok()
    }

    /// Write what was put here so far. If that fails, it is given up.
    pub fn flush(&mut self) -> Result<(), WriteError> {
        let batch = std::mem::replace(&mut self.batch, self.store.batch());
        let refs = std::mem::take(&mut self.refs);
        // Operations of others may have come by the next one.
        self.lamport = None;
        batch.commit()?;
        for (name, oid) in refs {
            self.store.set_ref(&name, &oid)?;
        }
        Ok(())
    }

    pub(crate) fn time(&self) -> SystemTime {
        self.at.unwrap_or_else(SystemTime::now)
    }

    pub(crate) fn now(&self) -> String {
        iso(self.time())
    }

    /// Set the ref `name` once everything is written.
    pub(crate) fn set_ref(&mut self, name: String, oid: &str) {
        self.refs.push((name, oid.to_owned()));
    }

    /// Put `obj` with the others as it is.
    pub(crate) fn put(&mut self, obj: impl Into<AnyObject>) -> Result<String, WriteError> {
        Ok(self.batch.put(&obj.into().to_value()?)?)
    }

    /// [`put`](Self::put) for a type of object that only has fields.
    pub(crate) fn put_value(&mut self, obj: &Value) -> Result<String, WriteError> {
        Ok(self.batch.put(obj)?)
    }

    /// `obj` with its oid and, if somebody signs, a signature.
    pub(crate) fn sign(&self, obj: AnyObject) -> Result<(String, Value), WriteError> {
        let mut value = obj.to_value()?;
        let Value::Obj(fields) = &mut value else {
            unreachable!("an object has fields")
        };
        let oid = compute_oid(obj.object_type().as_str(), fields)?;
        fields.remove("sig");
        if let Some(signer) = &self.signer {
            let sig = Signature {
                key_id: signer.key_id.clone(),
                alg: "ed25519".into(),
                sig: sign_message(&signer.private_key, &oid)?,
            };
            fields.insert("sig".into(), Value::from_serialize(&sig)?);
        }
        Ok((oid, value))
    }

    /// What [`missing_role`](crate::missing_role) says of `obj` if it is written by this writer. For
    /// a decision that would not count, tell the person and do not write it.
    pub fn missing_role(&self, obj: impl Into<AnyObject>) -> Result<Option<RoleName>, WriteError> {
        let (_, value) = self.sign(obj.into())?;
        Ok(missing_role(self.store, &value)?)
    }

    /// Who signs, if anybody does.
    pub(crate) fn signer(&self) -> Option<&Signer> {
        self.signer.as_ref()
    }

    pub(crate) fn put_signed(&mut self, obj: impl Into<AnyObject>) -> Result<String, WriteError> {
        let (_, value) = self.sign(obj.into())?;
        Ok(self.batch.put(&value)?)
    }

    /// Write a content and return the oid of its blob.
    ///
    /// If the content was evicted from this repository, that is the oid of what is there instead.
    pub fn blob(&mut self, content: &[u8]) -> Result<String, WriteError> {
        if content.len() <= Self::CHUNK_THRESHOLD {
            return self.put(blob(base64::encode(content), None));
        }
        let parts = content.chunks(Self::CHUNK_SIZE);
        let parts = parts.map(|part| self.put(blob(base64::encode(part), None)));
        let parts = parts.collect::<Result<_, _>>()?;
        self.put(blob(String::new(), Some(parts)))
    }

    /// Write a text that a record refers to by its oid only, such as what somebody said, and return
    /// the oid of its blob. It has a random `salt`, so that nobody can guess the text from the oid.
    /// If it is stored in parts, each has another one.
    ///
    /// The same text gets another oid each time. The contents of files go to [`blob`](Self::blob).
    pub fn blob_with_salt(&mut self, content: &[u8]) -> Result<String, WriteError> {
        if content.len() <= Self::CHUNK_THRESHOLD {
            return self.put(with_salt(blob(base64::encode(content), None))?);
        }
        let parts = content.chunks(Self::CHUNK_SIZE);
        let parts = parts.map(|part| self.put(with_salt(blob(base64::encode(part), None))?));
        let parts = parts.collect::<Result<_, _>>()?;
        self.put(with_salt(blob(String::new(), Some(parts)))?)
    }

    /// Write an intent. Its `created_at` is filled in.
    pub fn intent(&mut self, mut intent: Intent) -> Result<String, WriteError> {
        intent.created_at = self.now();
        self.put(intent)
    }

    /// Write a session. Its `started_at` is filled in, and `main` as the view it starts from if it
    /// names none.
    pub fn session(&mut self, mut session: Session) -> Result<String, WriteError> {
        session.started_at = self.now();
        if session.base_view_oid.is_none() {
            session.base_view_oid = self.store.get_ref("view:main")?;
        }
        self.put(session)
    }

    /// Write an operation, which comes after all that are here. Its `created_at` and `lamport` are
    /// filled in. What says no more than leaving it out would, such as the line `main`, is left
    /// out.
    ///
    /// A file cannot be put outside of the repository. One that is there already can be deleted or
    /// moved away.
    pub fn operation(&mut self, mut op: Operation) -> Result<String, WriteError> {
        use OperationKind::{EditFile, PutFile, RenameFile};
        if matches!(op.body.kind, PutFile | EditFile | RenameFile) {
            check_path(op.body.path.as_ref().unwrap_or(&op.target.entity_id))?;
        }
        op.created_at = self.now();
        let is_said = |text: &String| !text.is_empty();
        op.line = op.line.filter(|l| is_said(l) && l != "main");
        op.workspace = op.workspace.filter(is_said);
        op.derived_from = op.derived_from.filter(is_said);
        op.revert_of = op.revert_of.filter(is_said);
        op.co_authors = op.co_authors.filter(|all| !all.is_empty());
        op.private = op.private.filter(|p| *p);
        // Fails for a kind that is not known here.
        let keys = keys_of(&op).map_err(RepoError::from)?;
        let last = match self.lamport {
            Some(last) => last,
            None => max_lamport(self.store)?,
        };
        // Beyond this a number is not the same everywhere. Operations with the same are ordered by
        // what they were built on and their oids.
        op.lamport = last.saturating_add(1).min(MAX_SAFE_INTEGER as i64);
        let lamport = op.lamport;
        let oid = self.put_signed(op)?;
        self.lamport = Some(lamport);
        for key in keys {
            self.batch.append_entity_index(&key, &oid);
        }
        Ok(oid)
    }

    /// Write what a check came to. Its `created_at` is filled in.
    pub fn evidence(&mut self, mut evidence: Evidence) -> Result<String, WriteError> {
        evidence.created_at = self.now();
        evidence.tree_hash = evidence.tree_hash.filter(|t| !t.is_empty());
        evidence.from_untrusted_runner = evidence.from_untrusted_runner.filter(|u| *u);
        self.put_signed(evidence)
    }

    /// Write a decision. Its `created_at` is filled in.
    pub fn decision(&mut self, mut decision: Decision) -> Result<String, WriteError> {
        decision.created_at = self.now();
        self.put_signed(decision)
    }

    /// Write what a reviewer thinks of a checkpoint. Its `created_at` is filled in.
    ///
    /// Whoever it is by has to sign it with the key of a reviewer or a higher role; a repository
    /// without members has none. Show what [`leaving`](crate::leaving) tells before somebody
    /// approves, and name its [`head`](crate::Leaving::head) in `replaces`.
    pub fn approval(&mut self, mut approval: Approval) -> Result<String, WriteError> {
        approval.created_at = self.now();
        let actor = approval.by.clone();
        let (oid, value) = self.sign(approval.into())?;
        let (trust, needs) = (Trust::load(self.store)?, RoleName::Reviewer);
        if !trust.is_governed() || !trust.counts(&oid, &value, &needs) {
            return Err(WriteError::Role { actor, needs });
        }
        Ok(self.batch.put(&value)?)
    }

    /// Write a view, which takes the place of the one with this name.
    pub fn view(
        &mut self,
        name: &str,
        query: ViewQuery,
        base_view_oid: Option<String>,
    ) -> Result<String, WriteError> {
        let created_at = self.now();
        let oid = self.put(View {
            name: name.to_owned(),
            query,
            created_at,
            base_view_oid,
            oid: None,
            sig: None,
            extra: Default::default(),
        })?;
        self.set_ref(format!("view:{name}"), &oid);
        Ok(oid)
    }

    /// Write the policy and the view `main` if they are not there yet, as a new repository has them.
    pub fn defaults(&mut self) -> Result<(), WriteError> {
        self.policy_oid()?;
        self.view_oid("main")?;
        Ok(())
    }

    /// The oid of the view `name`. `main` is written if it is not stored yet.
    pub(crate) fn view_oid(&mut self, name: &str) -> Result<String, WriteError> {
        match self.store.get_ref(&format!("view:{name}"))? {
            Some(oid) => Ok(oid),
            None => {
                let view = get_view(self.store, name)?;
                self.view(name, view.query, None)
            }
        }
    }

    /// The oid of the policy in force. The default is written if there is no other.
    pub(crate) fn policy_oid(&mut self) -> Result<String, WriteError> {
        if let Some(oid) = self.store.get_ref("policy")? {
            return Ok(oid);
        }
        let oid = self.put(default_policy(&self.now()))?;
        self.set_ref("policy".into(), &oid);
        Ok(oid)
    }
}

fn blob(data: String, chunks: Option<Vec<String>>) -> Blob {
    Blob {
        data,
        encoding: "base64".into(),
        oid: None,
        sig: None,
        chunked: chunks.is_some().then_some(true),
        chunks,
        redacted: None,
        redaction_oid: None,
        undo_oid: None,
        extra: Default::default(),
    }
}

/// `blob` with a new random salt.
fn with_salt(mut blob: Blob) -> Result<Blob, StoreError> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|e| CoreError::Random(e.to_string()))?;
    let salt: String = salt.iter().map(|byte| format!("{byte:02x}")).collect();
    blob.extra.insert("salt".into(), salt.into());
    Ok(blob)
}

/// The oid of the blob that [`Writer::blob`] writes for `content`.
pub fn oid_of_content(content: &[u8]) -> Result<String, StoreError> {
    Ok(oids_of_content(content)?.swap_remove(0))
}

/// The oid of the blob that [`Writer::blob`] writes for `content`, and those of its parts.
pub(crate) fn oids_of_content(content: &[u8]) -> Result<Vec<String>, StoreError> {
    let oid = |blob: Blob| -> Result<String, StoreError> {
        let value = AnyObject::from(blob).to_value()?;
        let fields = value.as_obj().expect("an object has fields");
        Ok(compute_oid("blob", fields)?)
    };
    if content.len() <= Writer::CHUNK_THRESHOLD {
        return Ok(vec![oid(blob(base64::encode(content), None))?]);
    }
    let parts = content.chunks(Writer::CHUNK_SIZE);
    let parts = parts.map(|part| oid(blob(base64::encode(part), None)));
    let parts: Vec<String> = parts.collect::<Result<_, _>>()?;
    let mut all = vec![oid(blob(String::new(), Some(parts.clone())))?];
    all.extend(parts);
    Ok(all)
}

/// Fail unless a file can be at `path`. `\` is looked at as well, since it separates the parts of a
/// path on some systems.
fn check_path(path: &str) -> Result<(), WriteError> {
    match is_path(path) && path.split(['/', '\\']).all(|p| p != "..") {
        true => Ok(()),
        false => Err(WriteError::Path(path.to_owned())),
    }
}

/// How long a path may be, in bytes.
const PATH_BYTES: usize = 4096;

/// Whether a server takes a file with this path: it stays within the directory of whoever writes the
/// files, and out of what git and AVCS keep there. Some file systems do not tell upper from lower
/// case.
pub(crate) fn is_path(path: &str) -> bool {
    let is_own = |name: &str| {
        [".git", ".avcs"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    };
    let is_name = |name: &str| !matches!(name, "" | "." | "..") && !is_own(name);
    path.len() <= PATH_BYTES && !path.contains('\0') && path.split('/').all(is_name)
}

/// The highest time of an operation of `store`, or 0.
fn max_lamport(store: &ObjectStore) -> Result<i64, WriteError> {
    let mut log = store.read_op_log()?;
    if log.is_empty() {
        // It can always be made again from what is stored.
        store.rebuild_op_log()?;
        log = store.read_op_log()?;
    }
    let mut max = 0;
    for entry in log {
        let lamport = match entry.meta {
            Some(meta) => Some(meta.lamport),
            // Written before there was more in the log than oids.
            None => match if_present(read(Source::new(store), &entry.oid)) {
                Err(RepoError::Malformed { .. }) => None,
                op => op?.and_then(|op| op.get("lamport").and_then(Value::as_int)),
            },
        };
        max = max.max(lamport.unwrap_or(0));
    }
    Ok(max)
}

/// `time` as objects have it, in UTC with milliseconds.
pub fn iso(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let (days, secs) = (since.as_secs() / 86_400, since.as_secs() % 86_400);
    // Days are counted from March 1st of the year 0, in cycles of 400 years, so that a leap day is
    // the last of its year.
    let z = days + 719_468;
    let (era, day) = (z / 146_097, z % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let date = day - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + u64::from(month <= 2);
    let (hour, minute, second) = (secs / 3_600, secs / 60 % 60, secs % 60);
    let milli = since.subsec_millis();
    format!("{year:04}-{month:02}-{date:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_as_the_reference_implementation_does() {
        for (millis, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_399_999, "2000-02-28T23:59:59.999Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (951_868_800_001, "2000-03-01T00:00:00.001Z"),
            (1_798_761_599_050, "2026-12-31T23:59:59.050Z"),
            (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
        ] {
            assert_eq!(iso(UNIX_EPOCH + Duration::from_millis(millis)), text);
        }
    }

    #[test]
    fn files_are_inside_of_the_repository() {
        for path in ["a", "a/b.ts", ".hidden", "a..b/...", "한글/x y"] {
            assert!(check_path(path).is_ok(), "{path}");
        }
        for path in [
            "", "/a", "a/", "a//b", ".", "./a", "..", "../a", "a/../b", "a\\..\\b", "a\0",
        ] {
            assert!(check_path(path).is_err(), "{path}");
        }
    }
}
