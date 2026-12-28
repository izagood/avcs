//! Whether the signatures of a record are right.
//!
//! Each of these takes a record as it is and looks only at a signature and at what it signs. What
//! [`check_record`](crate::record::check_record) looks at is not looked at again, and neither is
//! whether the key may sign such a record.

use avcs_core::signature::{RecordKey, SignatureBytes};
use avcs_core::value::Map;
use avcs_core::{Value, base64, compute_digest, sha256, sha256_hex};

use crate::record::{RecordError, signed_text};

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// The kinds with a `sig`. The older kinds have one of another form, over their oid.
const SIGNED: &[&str] = &[
    "change",
    "verification",
    "proposal",
    "test_run",
    "test_change",
    "returned",
    "commit",
    "server_key",
    "moved",
    "erase",
    "owner_keys",
    "grant",
    "revoke",
    "hide",
    "server_member",
    "owner_request",
    "owner_recovery",
    "git_import",
];

fn fields(value: &Value) -> Result<&Map, RecordError> {
    match value.as_obj() {
        Some(map) => Ok(map),
        None => invalid("not an object"),
    }
}

fn text<'m>(map: &'m Map, name: &str) -> Result<&'m str, RecordError> {
    match map.get(name).and_then(Value::as_str) {
        Some(text) => Ok(text),
        None => invalid(format!("{name} is not a text")),
    }
}

/// The object in the field `name` of `map`.
fn inside<'m>(map: &'m Map, name: &str) -> Result<&'m Map, RecordError> {
    match map.get(name).and_then(Value::as_obj) {
        Some(map) => Ok(map),
        None => invalid(format!("{name} is not an object")),
    }
}

fn key(pem: &str) -> Result<RecordKey, RecordError> {
    match RecordKey::from_pem(pem) {
        Some(key) => Ok(key),
        None => invalid("not a public key, or not written in the one way"),
    }
}

/// The key of a computer, a server or a runner.
fn machine_key(pem: &str) -> Result<RecordKey, RecordError> {
    match key(pem)? {
        RecordKey::P256(_) => invalid("only the key of an owner can be one of P-256"),
        key => Ok(key),
    }
}

/// The signature in the field `name` of `map` is that of `key` for `message`.
fn check(key: &RecordKey, message: &[u8], map: &Map, name: &str) -> Checked {
    let Some(signature) = SignatureBytes::from_text(text(map, name)?) else {
        return invalid(format!("{name} is not 64 bytes in base64"));
    };
    match key.verify(message, &signature) {
        true => Ok(()),
        false => invalid(format!("{name} is not the signature of its key")),
    }
}

/// Check the `sig` of `record`, with the PEM of the key that has to have made it.
///
/// If the record says in `by` who signed it, `signer` has to be that key. Else it is for the
/// caller to know the key: the one that `serverKeyOid` stands for, for example.
pub fn check_signature(record: &Value, signer: &str) -> Checked {
    let map = fields(record)?;
    let kind = text(map, "type")?;
    if !SIGNED.contains(&kind) {
        return invalid(format!("the kind {kind:?} has no such signature"));
    }
    if !matches!(map.get("by"), None | Some(Value::Null)) && text(map, "by")? != signer {
        return invalid("by is another key");
    }
    let key = match kind {
        "owner_recovery" => key(signer)?,
        _ => machine_key(signer)?,
    };
    check(&key, signed_text(kind, map)?.as_bytes(), map, "sig")
}

/// A signature inside a record, by another key than that of `sig`, which covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inner {
    /// `newKeySig` of a `server_key`, by the key in `publicKey`.
    NewKey,
    /// `legacyRootSig` of a `server_key`, by the key in it.
    LegacyRoot,
    /// `root.founderSig` of the first `commit`, by the key in `root.founder`.
    Founder,
    /// `runnerSig` of the job at this place of a `test_run`, by the key in its `runner`.
    Runner(usize),
}

impl Inner {
    fn kind(self) -> &'static str {
        match self {
            Self::NewKey | Self::LegacyRoot => "server_key",
            Self::Founder => "commit",
            Self::Runner(_) => "test_run",
        }
    }
}

/// The text that an inner signature signs.
///
/// The hash in it is that of the record without the inner signatures that this kind can have, each
/// in its own place, and of nothing else that has such a name.
pub fn inner_text(record: &Value, which: Inner) -> Result<String, RecordError> {
    let map = fields(record)?;
    let kind = which.kind();
    if text(map, "type")? != kind {
        return invalid(format!("only a {kind} has this signature"));
    }
    let (name, digest) = match which {
        Inner::NewKey | Inner::LegacyRoot => {
            let mut rest = map.clone();
            rest.remove("newKeySig");
            rest.remove("legacyRootSig");
            let name = match which {
                Inner::NewKey => "server_key.newKey",
                _ => "server_key.legacyRoot",
            };
            (name, compute_digest(kind, &rest)?)
        }
        Inner::Founder => {
            let mut root = inside(map, "root")?.clone();
            root.remove("founderSig");
            let mut rest = map.clone();
            rest.insert("root".to_owned(), Value::Obj(root));
            ("commit.founder", compute_digest(kind, &rest)?)
        }
        Inner::Runner(at) => {
            let result = runner_result(map, job(map, at)?);
            ("runner_result", compute_digest("runner_result", &result)?)
        }
    };
    Ok(format!("avcs/2:{name}:{digest}"))
}

fn job(run: &Map, at: usize) -> Result<&Map, RecordError> {
    let job = match run.get("jobs") {
        Some(Value::Arr(jobs)) => jobs.get(at).and_then(Value::as_obj),
        _ => None,
    };
    match job {
        Some(job) => Ok(job),
        None => invalid("no such job"),
    }
}

/// What a runner says about a job. What is not there is null.
fn runner_result(run: &Map, job: &Map) -> Map {
    const OF_RUN: &[&str] = &[
        "repoId",
        "ticket",
        "attempt",
        "scope",
        "purpose",
        "baseCommit",
        "changes",
        "treeOid",
        "treeDigest",
    ];
    const OF_JOB: &[&str] = &[
        "name",
        "runner",
        "runnerOwner",
        "inputsDigest",
        "runsOn",
        "image",
        "needs",
        "configOid",
        "place",
        "isolation",
        "result",
        "steps",
        "logOid",
    ];
    let of = |from: &Map, name: &str| {
        let value = from.get(name).cloned().unwrap_or(Value::Null);
        (name.to_owned(), value)
    };
    let of_run = OF_RUN.iter().map(|name| of(run, name));
    of_run
        .chain(OF_JOB.iter().map(|name| of(job, name)))
        .collect()
}

/// Check an inner signature with the key that the record names for it. One that is not there is
/// not right.
///
/// Whether that key is the right one is not looked at: whether the root is one of `legacyRoots`,
/// or whether the runner is registered.
pub fn check_inner(record: &Value, which: Inner) -> Checked {
    let message = inner_text(record, which)?;
    let map = fields(record)?;
    let (signer, holder, name) = match which {
        Inner::NewKey => (text(map, "publicKey")?, map, "newKeySig"),
        Inner::LegacyRoot => {
            let signature = inside(map, "legacyRootSig")?;
            (text(signature, "key")?, signature, "sig")
        }
        Inner::Founder => {
            let root = inside(map, "root")?;
            (text(root, "founder")?, root, "founderSig")
        }
        Inner::Runner(at) => {
            let job = job(map, at)?;
            (text(job, "runner")?, job, "runnerSig")
        }
    };
    check(&machine_key(signer)?, message.as_bytes(), holder, name)
}

/// What the signature of an owner shows, apart from the request that it approves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    /// The public key that approved. Two approvals by the same one count as one.
    pub public_key: String,
    /// The address that it was approved at. The caller has to compare it with that of the server.
    pub origin: String,
}

/// Check the signature in an `owner_approval` with the keys of owners that may approve: the `keys`
/// of an `owner_list`, or those that a request to recover brings.
///
/// How it is checked depends on what the list says of the key, not on what the approval has. That
/// `requestDigest` is that of the request is not looked at.
pub fn check_approval(approval: &Value, keys: &[Value]) -> Result<Approved, RecordError> {
    let map = fields(approval)?;
    if text(map, "type")? != "owner_approval" {
        return invalid("not an owner_approval");
    }
    let id = text(map, "keyId")?;
    let mut with_id = keys.iter().filter(|key| key.str_field("id") == Some(id));
    let (Some(owner), None) = (with_id.next(), with_id.next()) else {
        return invalid("keyId is not that of exactly one key");
    };
    let owner = fields(owner)?;
    let pem = text(owner, "publicKey")?;
    let key = key(pem)?;
    if [text(owner, "alg")?, text(map, "alg")?] != [key.alg(); 2] {
        return invalid("alg is not that of the key");
    }
    let Some(digest) = hex32(text(map, "requestDigest")?) else {
        return invalid("requestDigest is not a hash");
    };
    let only = |there: &[&str], not: &[&str]| {
        let has = |name: &&str| map.contains_key(*name);
        match there.iter().all(has) && !not.iter().any(has) {
            true => Ok(()),
            false => invalid("the approval has not what a key of this kind signs"),
        }
    };
    let origin = match text(owner, "kind")? {
        "passkey" => {
            only(&["authenticatorData", "clientDataJSON"], &["origin"])?;
            check_passkey(map, &key, text(owner, "rpId")?, &digest)?
        }
        "backup" => {
            only(&["origin"], &["authenticatorData", "clientDataJSON"])?;
            if id != sha256_hex(pem) {
                return invalid("the id of a backup key is not its hash");
            }
            let origin = text(map, "origin")?;
            let digest = text(map, "requestDigest")?;
            let message = format!("avcs/2:owner_approval:{origin}:{digest}");
            check(&key, message.as_bytes(), map, "signature")?;
            origin.to_owned()
        }
        _ => return invalid("the kind of the key is not known"),
    };
    Ok(Approved {
        public_key: pem.to_owned(),
        origin,
    })
}

/// The bytes of 64 lowercase hex digits.
fn hex32(text: &str) -> Option<[u8; 32]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let bytes = pairs
        .iter()
        .map(|[high, low]| Some(digit(*high)? << 4 | digit(*low)?));
    bytes.collect::<Option<Vec<u8>>>()?.try_into().ok()
}

/// Check what a passkey signed, and give the origin of the page that asked for it.
fn check_passkey(
    map: &Map,
    key: &RecordKey,
    rp_id: &str,
    digest: &[u8; 32],
) -> Result<String, RecordError> {
    let bytes = |name: &str| match base64::decode(text(map, name)?) {
        Some(bytes) => Ok(bytes),
        None => invalid(format!("{name} is not base64")),
    };
    let mut signed = bytes("authenticatorData")?;
    let client_json = bytes("clientDataJSON")?;

    // The hash of the rpId, a byte of flags and a counter of four bytes. More can follow.
    const LEAST: usize = 37;
    const USER_IS_PRESENT: u8 = 0x01;
    const USER_IS_VERIFIED: u8 = 0x04;
    if signed.len() < LEAST || !signed.starts_with(&sha256(rp_id)) {
        return invalid("authenticatorData is not for the rpId of the key");
    }
    let flags = signed.get(32).copied().unwrap_or_default();
    if flags & USER_IS_PRESENT == 0 || flags & USER_IS_VERIFIED == 0 {
        return invalid("the authenticator did not verify the user");
    }

    let Ok(client) = std::str::from_utf8(&client_json) else {
        return invalid("clientDataJSON is not text");
    };
    let client = Value::from_json(client)?;
    let client = fields(&client)?;
    if text(client, "type")? != "webauthn.get" {
        return invalid("clientDataJSON is not about an approval");
    }
    let challenge = base64::encode(digest)
        .replace('+', "-")
        .replace('/', "_")
        .replace('=', "");
    if text(client, "challenge")? != challenge {
        return invalid("the challenge is not requestDigest");
    }
    if !matches!(client.get("crossOrigin"), None | Some(Value::Bool(false))) {
        return invalid("approved inside a page of another origin");
    }
    let origin = text(client, "origin")?;
    if !is_at_host(origin, rp_id) {
        return invalid("the origin is not https at the rpId of the key");
    }

    signed.extend(sha256(&client_json));
    check(key, &signed, map, "signature")?;
    Ok(origin.to_owned())
}

/// Whether `origin` is `https://host` or that with a port, as a browser writes it.
fn is_at_host(origin: &str, host: &str) -> bool {
    let is_label = |label: &str| {
        let fits = |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-');
        !label.is_empty() && label.bytes().all(fits)
    };
    let rest = origin
        .strip_prefix("https://")
        .and_then(|at| at.strip_prefix(host));
    let is_port = |port: &str| {
        let number = port.parse::<u16>();
        number.is_ok_and(|n| n != 0 && n != 443 && n.to_string() == port)
    };
    let fits = |rest: &str| rest.is_empty() || rest.strip_prefix(':').is_some_and(is_port);
    host.split('.').all(is_label) && rest.is_some_and(fits)
}
