//! The records that a repository with commits consists of, as far as each can be checked by itself.
//!
//! [`check_record`] looks at the fields of one record. It does not look at signatures, at what the
//! record refers to, or at who may make it.
//!
//! Unlike the objects in the rest of this crate, these have closed lists of values: one that is
//! not known here is refused. What a later version adds and an earlier one must not pass over is
//! named in the field `must`, and then the record is [newer](RecordError::Newer), not wrong.
//!
//! There is one way to write what a record says, as another way would give it another oid: a list
//! without an order of its own is in the order of its bytes, and a field that need not be there is
//! left out, and not null or empty.

mod older;
mod owner;
mod request;
mod server;

use std::collections::BTreeSet;

use avcs_core::signature::{RecordKey, SignatureBytes};
use avcs_core::value::Map;
use avcs_core::{CoreError, Value, base64, compute_digest, sha256_hex};

use crate::tree::check_name;

pub use older::{MOST_PARTS, check_for_change, check_masked, check_salt};
pub use server::hidden;

/// Why a record is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// It breaks a rule.
    #[error("not a valid record: {0}")]
    Invalid(String),
    /// It needs a newer version of avcs, for the parts that are named. Nothing is known to be wrong
    /// with it, but what was not looked at can be, and that may be the signature: see
    /// [`check_signed`](crate::verify::check_signed).
    #[error("a newer avcs is needed for {}", .0.join(", "))]
    Newer(Vec<String>),
    /// The records with these oids, at least one, are needed to tell, and are not here.
    #[error("{}", not_here(.0))]
    Missing(Vec<String>),
    /// It has no canonical form.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Says that the records with these oids are missing. There can be thousands.
pub(crate) fn not_here(oids: &[String]) -> String {
    match oids {
        [] => "a record is not here".to_owned(),
        [oid] => format!("{oid} is not here"),
        [oid, others @ ..] => format!("{oid} and {} more are not here", others.len()),
    }
}

/// A rule that a record names in `must`, as `rule:name/version`.
///
/// This crate looks only at what the record itself says. The rest of a rule is for whoever uses the
/// record, so they always have to say which rules they follow. Name one only where all that it asks
/// of that place is done: for the others the record is [newer](RecordError::Newer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The first commit of a repository that was there before it had commits says in
    /// `origin.legacyHead` which checkpoint it goes on from, and that is compared with the one that
    /// is known here.
    LegacyHead,
}

impl Rule {
    /// How `must` names it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::LegacyHead => "rule:legacy_head/1",
        }
    }

    /// The kind of the records that it is for.
    const fn kind(self) -> &'static str {
        match self {
            Self::LegacyHead => "commit",
        }
    }
}

type Checked = Result<(), RecordError>;

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// What a value has to look like.
enum Shape {
    /// A text of at most so many characters.
    Text(usize),
    /// A whole number, at least this.
    Int(i64),
    /// 32 hex digits.
    Hex32,
    /// 64 hex digits.
    Digest,
    /// The oid of an object of one of these kinds.
    Oid(&'static [&'static str]),
    /// An oid of any kind, known here or not, that `refs` need not have.
    AnyOid,
    /// The id of a commit of git.
    GitCommit,
    /// The PEM of a public key of Ed25519, written in the one way there is.
    Key,
    /// The PEM of a public key of Ed25519 or P-256, written in the one way there is.
    AnyKey,
    Bool,
    /// Anything.
    Any,
    /// Bytes in base64, written in the one way there is.
    Base64,
    /// 64 bytes in base64: a signature.
    Sig64,
    /// The name of a host, as an [`Address`] has it.
    Host,
    /// Where a server is, as a browser writes it: `https://name` or `https://name:port`.
    Address,
    /// A time in UTC with milliseconds.
    Time,
    /// A path in the repository.
    Path,
    /// One of these texts.
    One(&'static [&'static str]),
    /// The command of a step: its place among the commands of the job, or a name of avcs.
    Command,
    /// The tests that were run: `all` or `zone:` and a name.
    Scope,
    /// Two whole numbers, the second not smaller.
    Range,
    /// The whole hashes of the records that this one refers to, by oid.
    Refs,
    /// A list in an order that means something.
    List(&'static Shape),
    /// A list in the order of the bytes of its texts, or of these fields of its objects, with
    /// nothing twice.
    Set(&'static Shape, &'static [&'static str]),
    Obj(&'static [Field]),
    /// As [`Obj`], but a field that is not known is refused, in what is in it, too.
    Closed(&'static [Field]),
    OrNull(&'static Shape),
}

/// A field, what it looks like, and whether it has to be there. If there is nothing to say, one
/// that has to be there is null, where its shape has that, and any other is left out.
struct Field(&'static str, Shape, bool);

const REQUIRED: bool = true;
const OPTIONAL: bool = false;

use Shape::*;

const LONG: usize = usize::MAX;
const BLOB: &[&str] = &["blob"];
const CHANGE: Shape = Oid(&["change"]);
const COMMIT: Shape = Oid(&["commit"]);
const TREE: Shape = Oid(&["tree"]);

const MOVES: Shape = Set(
    &Obj(&[Field("from", Path, REQUIRED), Field("to", Path, REQUIRED)]),
    &["from"],
);
const PATHS: Shape = Set(&Path, &[]);
const CONVERSATION: Shape = Obj(&[
    Field("id", Text(LONG), REQUIRED),
    Field("tool", Text(LONG), REQUIRED),
    Field("source", One(&["call", "process", "made"]), REQUIRED),
]);

/// What any of the records has.
const COMMON: &[Field] = &[
    Field("type", Text(LONG), REQUIRED),
    Field("oid", Text(LONG), OPTIONAL),
    Field("sig", Sig64, REQUIRED),
    Field("must", Set(&Text(LONG), &[]), OPTIONAL),
    Field("refs", Refs, OPTIONAL),
    Field("repoId", Hex32, REQUIRED),
    Field("createdAt", Time, REQUIRED),
];

/// Who signs a kind of record, and so which fields say who did. The others are not there, not even
/// as null.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signer {
    Computer,
    Server,
    /// One of the two. The field of the other is null.
    ComputerOrServer,
    /// As before, and the rules of the kind say which, or that both are null.
    ByStep,
    /// A computer, or nobody if `by` is null.
    Request,
    /// Neither of them: something else in the record tells who vouches for it.
    Other,
}

impl Signer {
    fn fields(self) -> &'static [Field] {
        const SERVER_KEY: Shape = Oid(&["server_key"]);
        match self {
            Self::Computer => &[Field("by", Key, REQUIRED)],
            Self::Server => &[Field("serverKeyOid", SERVER_KEY, REQUIRED)],
            Self::ComputerOrServer | Self::ByStep => &[
                Field("serverKeyOid", OrNull(&SERVER_KEY), REQUIRED),
                Field("by", OrNull(&Key), REQUIRED),
            ],
            Self::Request => &[Field("by", OrNull(&Key), REQUIRED)],
            Self::Other => &[],
        }
    }

    /// Refuse a field of a signer that the kind does not have.
    fn check(self, map: &Map) -> Checked {
        match self {
            Self::Computer | Self::Request => check_absent(map, &["serverKeyOid"]),
            Self::Server => check_absent(map, &["by"]),
            Self::ComputerOrServer if is_null(map, "serverKeyOid") == is_null(map, "by") => {
                invalid("not exactly one of serverKeyOid and by")
            }
            Self::ByStep if !is_null(map, "serverKeyOid") && !is_null(map, "by") => {
                invalid("both serverKeyOid and by")
            }
            Self::ComputerOrServer | Self::ByStep => Ok(()),
            Self::Other => check_absent(map, &["serverKeyOid", "by"]),
        }
    }
}

const CHANGE_FIELDS: &[Field] = &[
    Field("view", Text(LONG), REQUIRED),
    Field("baseCommit", COMMIT, REQUIRED),
    Field("ops", List(&Oid(&["operation"])), REQUIRED),
    Field("opsDigest", Digest, REQUIRED),
    Field("resultTree", TREE, REQUIRED),
    Field("resultDigest", Digest, REQUIRED),
    Field("intentOid", Oid(&["intent"]), REQUIRED),
    Field("intentDigest", Digest, REQUIRED),
    Field("sessionOid", Oid(&["session"]), REQUIRED),
    Field("sessionDigest", Digest, REQUIRED),
    Field("moves", MOVES, REQUIRED),
    Field("deletes", PATHS, REQUIRED),
    Field("proposalOid", Oid(&["proposal"]), OPTIONAL),
    Field("replaces", CHANGE, OPTIONAL),
];
const VERIFICATION_FIELDS: &[Field] = &[
    Field("changeOid", CHANGE, REQUIRED),
    Field("verdict", One(&["ok", "reject"]), REQUIRED),
    Field("conversation", CONVERSATION, REQUIRED),
    Field("note", Text(2000), REQUIRED),
    Field(
        "testReasons",
        Set(
            &Obj(&[
                Field("path", Path, REQUIRED),
                Field("reason", Text(LONG), REQUIRED),
            ]),
            &["path"],
        ),
        REQUIRED,
    ),
    Field("salt", Hex32, REQUIRED),
];
/// From the weakest to the strongest.
const PLACES: &[&str] = &["same_computer", "unknown", "server_host", "runner"];
/// From the weakest to the strongest.
const ISOLATIONS: &[&str] = &["none", "container", "machine"];
const RESULTS: &[&str] = &["pass", "fail", "error"];
const JOB: &[Field] = &[
    Field("name", Text(LONG), REQUIRED),
    Field("runner", OrNull(&Key), REQUIRED),
    Field("runnerOwner", OrNull(&One(&["server", "repo"])), REQUIRED),
    Field("inputsDigest", OrNull(&Digest), REQUIRED),
    Field(
        "reusedFrom",
        OrNull(&Obj(&[
            Field("oid", Oid(&["test_run"]), REQUIRED),
            Field("digest", Digest, REQUIRED),
            Field("configOid", Oid(BLOB), REQUIRED),
        ])),
        REQUIRED,
    ),
    Field("runsOn", OrNull(&Text(LONG)), REQUIRED),
    Field("image", OrNull(&Text(LONG)), REQUIRED),
    Field("needs", List(&Text(LONG)), REQUIRED),
    Field("configOid", Oid(BLOB), REQUIRED),
    Field("place", One(PLACES), REQUIRED),
    Field("isolation", One(ISOLATIONS), REQUIRED),
    Field("result", One(RESULTS), REQUIRED),
    Field(
        "steps",
        List(&Obj(&[
            Field("name", OrNull(&Text(LONG)), REQUIRED),
            Field("command", Command, REQUIRED),
            Field("exitCode", Int(i64::MIN), REQUIRED),
            Field("ms", Int(0), REQUIRED),
        ])),
        REQUIRED,
    ),
    Field("logOid", OrNull(&Oid(BLOB)), REQUIRED),
    Field("runnerSig", OrNull(&Sig64), REQUIRED),
];
const TEST_RUN_FIELDS: &[Field] = &[
    Field("baseCommit", COMMIT, REQUIRED),
    Field("changes", List(&CHANGE), REQUIRED),
    Field("treeOid", TREE, REQUIRED),
    Field("treeDigest", Digest, REQUIRED),
    Field("purpose", One(&["land", "proposal", "recheck"]), REQUIRED),
    Field("scope", Scope, REQUIRED),
    Field("result", One(RESULTS), REQUIRED),
    Field("jobs", List(&Obj(JOB)), REQUIRED),
    Field(
        "configs",
        Set(
            &Obj(&[
                Field("oid", Oid(BLOB), REQUIRED),
                Field("from", One(&["commit", "change"]), REQUIRED),
            ]),
            &["from", "oid"],
        ),
        REQUIRED,
    ),
    Field("place", One(PLACES), REQUIRED),
    Field("isolation", One(ISOLATIONS), REQUIRED),
    Field("ticket", OrNull(&Hex32), REQUIRED),
    Field("attempt", Int(1), REQUIRED),
    Field("startedAt", Time, REQUIRED),
    Field("finishedAt", Time, REQUIRED),
];
const TEST_CHANGE_FIELDS: &[Field] = &[
    Field("changeOid", CHANGE, REQUIRED),
    Field(
        "items",
        Set(
            &Obj(&[
                Field("path", Path, REQUIRED),
                Field(
                    "kind",
                    One(&["added", "modified", "deleted", "config"]),
                    REQUIRED,
                ),
                Field("before", OrNull(&Oid(BLOB)), REQUIRED),
                Field("after", OrNull(&Oid(BLOB)), REQUIRED),
            ]),
            &["path"],
        ),
        REQUIRED,
    ),
    Field("matchedBy", Set(&Text(LONG), &[]), REQUIRED),
];
const AUTH_KINDS: &[&str] = &["grant", "revoke", "owner_keys", "server_key"];
const COMMIT_FIELDS: &[Field] = &[
    Field("view", Text(LONG), REQUIRED),
    Field("seq", Int(0), REQUIRED),
    Field("prev", OrNull(&COMMIT), REQUIRED),
    Field("treeOid", TREE, REQUIRED),
    Field("treeDigest", Digest, REQUIRED),
    Field("changes", List(&CHANGE), REQUIRED),
    Field("verifications", Set(&Oid(&["verification"]), &[]), REQUIRED),
    Field("testRun", OrNull(&Oid(&["test_run"])), REQUIRED),
    Field("testChanges", Set(&Oid(&["test_change"]), &[]), REQUIRED),
    Field(
        "auth",
        List(&Obj(&[
            Field("oid", Oid(AUTH_KINDS), REQUIRED),
            Field("kind", One(AUTH_KINDS), REQUIRED),
        ])),
        REQUIRED,
    ),
    Field(
        "root",
        Obj(&[
            Field("founder", Key, REQUIRED),
            Field("founderAccount", OrNull(&Hex32), REQUIRED),
            Field("founderSig", OrNull(&Sig64), REQUIRED),
            Field("serverKeyOid", OrNull(&Oid(&["server_key"])), REQUIRED),
            Field("legacyRoots", Set(&Key, &[]), REQUIRED),
        ]),
        OPTIONAL,
    ),
    Field("merged", PATHS, REQUIRED),
    Field("moves", MOVES, REQUIRED),
    Field("deletes", PATHS, REQUIRED),
    Field("mergeVersion", Text(LONG), REQUIRED),
    Field(
        "origin",
        Obj(&[
            Field("kind", One(&["git", "avcs", "local", "empty"]), REQUIRED),
            Field("ref", OrNull(&Text(LONG)), REQUIRED),
            Field("legacyTreeHash", OrNull(&Text(LONG)), REQUIRED),
            Field("legacyHead", OrNull(&Oid(&["checkpoint"])), REQUIRED),
        ]),
        OPTIONAL,
    ),
];
const CONFLICT_KINDS: &[&str] = &[
    "lines",
    "binary",
    "edit_delete",
    "move_delete",
    "move_move",
    "add_add",
    "link",
    "file_dir",
];
const REASONS: &[&str] = &[
    "conflict",
    "test_failed",
    "key_revoked",
    "content_removed",
    "invalid_tree",
    "incomplete",
    "rejected",
];
const RETURNED_FIELDS: &[Field] = &[
    Field("changeOid", CHANGE, REQUIRED),
    Field("headCommit", COMMIT, REQUIRED),
    Field("reason", One(REASONS), REQUIRED),
    Field(
        "conflicts",
        Set(
            &Obj(&[
                Field("path", Path, REQUIRED),
                Field("kind", One(CONFLICT_KINDS), REQUIRED),
                Field(
                    "regions",
                    List(&Obj(&[
                        Field("base", Range, REQUIRED),
                        Field("head", Range, REQUIRED),
                        Field("change", Range, REQUIRED),
                    ])),
                    REQUIRED,
                ),
            ]),
            &["path", "kind"],
        ),
        REQUIRED,
    ),
    Field("testRun", Oid(&["test_run"]), OPTIONAL),
    Field("resigns", Oid(&["returned"]), OPTIONAL),
];
const PROPOSAL_FIELDS: &[Field] = &[
    Field("view", Text(LONG), REQUIRED),
    Field("baseCommit", COMMIT, REQUIRED),
    Field("ops", List(&Oid(&["operation"])), REQUIRED),
    Field("opsDigest", Digest, REQUIRED),
    Field("resultTree", TREE, REQUIRED),
    Field("resultDigest", Digest, REQUIRED),
    Field("moves", MOVES, REQUIRED),
    Field("deletes", PATHS, REQUIRED),
    Field("title", Text(200), REQUIRED),
    Field("words", Text(4000), REQUIRED),
    Field("replaces", Oid(&["proposal"]), OPTIONAL),
    Field("salt", Hex32, REQUIRED),
];
const GIT_IMPORT_FIELDS: &[Field] = &[
    Field("headCommit", GitCommit, REQUIRED),
    Field("prev", Oid(&["git_import"]), OPTIONAL),
    Field("listOids", List(&Oid(BLOB)), REQUIRED),
    Field(
        "counts",
        Obj(&[
            Field("commits", Int(0), REQUIRED),
            Field("prCommits", Int(0), REQUIRED),
            Field("tags", Int(0), REQUIRED),
            Field("masked", Int(0), REQUIRED),
            Field("missing", Int(0), REQUIRED),
        ]),
        REQUIRED,
    ),
    Field("nonce", Hex32, REQUIRED),
];

/// All that a computer can be let do.
pub(crate) const CAN: &[&str] = &[
    "read",
    "write",
    "invite",
    "hide",
    "proposals",
    "mirror",
    "settings",
];
const CAN_SET: Shape = Set(&One(CAN), &[]);
const COMPUTERS: Shape = Set(&Key, &[]);
const APPROVALS: Shape = Set(&Oid(&["owner_approval"]), &[]);
const GRANT_FIELDS: &[Field] = &[
    Field("key", Key, REQUIRED),
    Field("can", CAN_SET, REQUIRED),
    Field("limit", CAN_SET, OPTIONAL),
    Field("parent", OrNull(&Oid(&["grant"])), REQUIRED),
    Field("replaces", Oid(&["grant"]), OPTIONAL),
    Field("approvals", APPROVALS, OPTIONAL),
    Field("account", Hex32, OPTIONAL),
    Field("expiresAt", Time, OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
const REVOKE_FIELDS: &[Field] = &[
    Field(
        "target",
        Obj(&[
            Field("keys", COMPUTERS, REQUIRED),
            Field("account", Hex32, OPTIONAL),
        ]),
        REQUIRED,
    ),
    Field(
        "mode",
        One(&["below", "single", "account", "owner"]),
        REQUIRED,
    ),
    Field("keep", COMPUTERS, OPTIONAL),
    Field("approvals", APPROVALS, OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
const SERVER_MEMBER_FIELDS: &[Field] = &[
    Field("serverId", Hex32, REQUIRED),
    Field("step", One(&["add", "end"]), REQUIRED),
    Field("key", Key, REQUIRED),
    Field("parent", OrNull(&Oid(&["server_member"])), REQUIRED),
    Field("nonce", Hex32, REQUIRED),
];

/// A kind of record: its own fields, who signs it, and what else holds for it.
struct Kind {
    name: &'static str,
    fields: &'static [Field],
    signer: Signer,
    /// Whether a field that is not known is refused, not kept.
    is_closed: bool,
    rules: fn(&Map) -> Checked,
}

const KINDS: &[Kind] = &[
    Kind {
        name: "change",
        fields: CHANGE_FIELDS,
        signer: Signer::Computer,
        is_closed: false,
        rules: change_rules,
    },
    Kind {
        name: "verification",
        fields: VERIFICATION_FIELDS,
        signer: Signer::Computer,
        is_closed: false,
        rules: |_| Ok(()),
    },
    Kind {
        name: "test_run",
        fields: TEST_RUN_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: test_run_rules,
    },
    Kind {
        name: "test_change",
        fields: TEST_CHANGE_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: |_| Ok(()),
    },
    Kind {
        name: "commit",
        fields: COMMIT_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: commit_rules,
    },
    Kind {
        name: "returned",
        fields: RETURNED_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: true,
        rules: returned_rules,
    },
    Kind {
        name: "proposal",
        fields: PROPOSAL_FIELDS,
        signer: Signer::Computer,
        is_closed: false,
        rules: change_rules,
    },
    Kind {
        name: "git_import",
        fields: GIT_IMPORT_FIELDS,
        signer: Signer::Computer,
        is_closed: false,
        rules: |_| Ok(()),
    },
    Kind {
        name: "grant",
        fields: GRANT_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: grant_rules,
    },
    Kind {
        name: "revoke",
        fields: REVOKE_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: revoke_rules,
    },
    Kind {
        name: "server_member",
        fields: SERVER_MEMBER_FIELDS,
        signer: Signer::Computer,
        is_closed: false,
        rules: |_| Ok(()),
    },
    Kind {
        name: "owner_keys",
        fields: owner::KEYS_FIELDS,
        signer: Signer::Server,
        is_closed: false,
        rules: owner::keys_rules,
    },
    Kind {
        name: "owner_list",
        fields: owner::LIST_FIELDS,
        signer: Signer::Other,
        is_closed: false,
        rules: owner::list_rules,
    },
    Kind {
        name: "owner_approval",
        fields: owner::APPROVAL_FIELDS,
        signer: Signer::Other,
        is_closed: false,
        rules: owner::approval_rules,
    },
    Kind {
        name: "owner_recovery",
        fields: owner::RECOVERY_FIELDS,
        signer: Signer::Other,
        is_closed: false,
        rules: owner::recovery_rules,
    },
    Kind {
        name: "owner_request",
        fields: request::FIELDS,
        signer: Signer::Request,
        is_closed: false,
        rules: request::rules,
    },
    Kind {
        name: "server_key",
        fields: server::KEY_FIELDS,
        signer: Signer::ByStep,
        is_closed: false,
        rules: server::key_rules,
    },
    Kind {
        name: "moved",
        fields: server::MOVED_FIELDS,
        signer: Signer::Server,
        is_closed: false,
        rules: server::moved_rules,
    },
    Kind {
        name: "hide",
        fields: server::HIDE_FIELDS,
        signer: Signer::ComputerOrServer,
        is_closed: false,
        rules: server::hide_rules,
    },
    Kind {
        name: "erase",
        fields: server::ERASE_FIELDS,
        signer: Signer::Server,
        is_closed: false,
        rules: server::erase_rules,
    },
];

/// The names of the kinds that [`check_record`] knows.
pub fn known_kinds() -> impl Iterator<Item = &'static str> {
    KINDS.iter().map(|kind| kind.name)
}

/// The kinds that `refs` does not name: other fields have their whole hash, or none. For the
/// checkpoint in `origin.legacyHead`, `legacyTreeHash` has that of its files.
const NOT_IN_REFS: &[&str] = &[
    "tree",
    "operation",
    "intent",
    "session",
    "blob",
    "checkpoint",
];

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn kind_of(oid: &str) -> Option<&str> {
    let (kind, hex) = oid.rsplit_once('_')?;
    is_hex(hex, 32).then_some(kind)
}

fn is_time(s: &str) -> bool {
    let shape = b"0000-00-00T00:00:00.000Z";
    if s.len() != shape.len() {
        return false;
    }
    let fits = s.bytes().zip(shape).all(|(b, want)| match want {
        b'0' => b.is_ascii_digit(),
        _ => b == *want,
    });
    let number = |at: std::ops::Range<usize>| s.get(at).and_then(|n| n.parse::<u32>().ok());
    let is_in =
        |at, most: std::ops::RangeInclusive<u32>| number(at).is_some_and(|n| most.contains(&n));
    let days = match (number(0..4), number(5..7)) {
        (Some(y), Some(2)) if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        (_, Some(2)) => 28,
        (_, Some(4 | 6 | 9 | 11)) => 30,
        _ => 31,
    };
    fits && is_in(5..7, 1..=12)
        && is_in(8..10, 1..=days)
        && is_in(11..13, 0..=23)
        && is_in(14..16, 0..=59)
        && is_in(17..19, 0..=59)
}

/// Whether `name` is the name of a host, or an address of IPv4, as a browser writes it.
fn is_host(name: &str) -> bool {
    let is_label = |label: &str| {
        let fits = |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-');
        !label.is_empty() && label.bytes().all(fits)
    };
    let last = name.rsplit('.').next().unwrap_or_default();
    // A browser reads such a name as numbers, whatever is before it.
    if last.starts_with("0x") || last.bytes().all(|b| b.is_ascii_digit()) {
        return name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.to_string() == name);
    }
    name.split('.').all(is_label)
}

/// The name of the host in `address`, if that is written as a browser writes it.
pub(crate) fn host_of(address: &str) -> Option<&str> {
    let at = address.strip_prefix("https://")?;
    let (name, port) = match at.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (at, None),
    };
    // 443 is not written, and neither is a zero in front.
    let is_port = |port: &str| {
        let number = port.parse::<u16>();
        number.is_ok_and(|n| n != 0 && n != 443 && n.to_string() == port)
    };
    (is_host(name) && port.is_none_or(is_port)).then_some(name)
}

/// The start and the end of a [`Range`].
fn range(value: &Value) -> Option<(i64, i64)> {
    let Value::Arr(ends) = value else {
        return None;
    };
    match ends.as_slice() {
        [start, end] => {
            let (start, end) = (start.as_int()?, end.as_int()?);
            (0 <= start && start <= end).then_some((start, end))
        }
        _ => None,
    }
}

/// Goes through a record and collects the oids in it.
#[derive(Default)]
struct Walk {
    is_closed: bool,
    /// Whether null is as good as a field that is left out, as in the older kinds.
    is_lenient: bool,
    oids: BTreeSet<String>,
    /// The hashes that are written next to an oid.
    digests: Vec<(String, String)>,
}

impl Walk {
    fn fields<'f>(
        &mut self,
        map: &Map,
        fields: impl Iterator<Item = &'f Field> + Clone,
        at: &str,
    ) -> Checked {
        for Field(name, shape, required) in fields.clone() {
            let at = format!("{at}{name}");
            match map.get(*name) {
                None if *required => return invalid(format!("{at} is missing")),
                None => {}
                Some(Value::Null) if !required && self.is_lenient => {}
                Some(Value::Arr(items)) if items.is_empty() && !required && !self.is_lenient => {
                    return invalid(format!("{at} has nothing in it, and is not left out"));
                }
                Some(value) => self.value(value, shape, &at)?,
            }
        }
        if let (Some(oid), Some(digest)) = (map.get("oid"), map.get("digest"))
            && let (Some(oid), Some(digest)) = (oid.as_str(), digest.as_str())
        {
            self.digests.push((oid.to_owned(), digest.to_owned()));
        }
        let is_known = |key: &String| fields.clone().any(|field| field.0 == key);
        match map.keys().find(|key| self.is_closed && !is_known(key)) {
            Some(key) => invalid(format!("{at}{key} is not known")),
            None => Ok(()),
        }
    }

    fn value(&mut self, value: &Value, shape: &Shape, at: &str) -> Checked {
        let text = value.as_str();
        let is_text = |fits: fn(&str) -> bool| text.is_some_and(fits);
        let fits = match shape {
            Text(most) => text.is_some_and(|s| *most == LONG || s.chars().count() <= *most),
            Int(least) => value.as_int().is_some_and(|n| n >= *least),
            Hex32 => is_text(|s| is_hex(s, 32)),
            Digest => is_text(|s| is_hex(s, 64)),
            GitCommit => is_text(|s| is_hex(s, 40) || is_hex(s, 64)),
            Key => is_text(|s| matches!(RecordKey::from_pem(s), Some(RecordKey::Ed25519(_)))),
            AnyKey => is_text(|s| RecordKey::from_pem(s).is_some()),
            Any => true,
            Bool => matches!(value, Value::Bool(_)),
            Base64 => is_text(is_base64),
            Sig64 => is_text(|s| SignatureBytes::from_text(s).is_some()),
            Host => is_text(is_host),
            Address => is_text(|s| host_of(s).is_some()),
            Time => is_text(is_time),
            Path => is_text(is_path),
            Scope => {
                is_text(|s| s == "all" || s.strip_prefix("zone:").is_some_and(|z| !z.is_empty()))
            }
            One(known) => text.is_some_and(|s| known.contains(&s)),
            Command => value.as_int().is_some_and(|n| n >= 1) || text == Some("avcs:notes/1"),
            Range => range(value).is_some(),
            Refs => value
                .as_obj()
                .is_some_and(|refs| !refs.is_empty() && refs.iter().all(is_ref)),
            Oid(kinds) => match text.filter(|s| kind_of(s).is_some_and(|k| kinds.contains(&k))) {
                Some(oid) => {
                    self.oids.insert(oid.to_owned());
                    true
                }
                None => false,
            },
            AnyOid => is_text(|s| kind_of(s).is_some_and(is_kind_name)),
            List(item) | Set(item, _) => {
                let Value::Arr(items) = value else {
                    return invalid(format!("{at} is not a list"));
                };
                for (n, value) in items.iter().enumerate() {
                    self.value(value, item, &format!("{at}[{n}]"))?;
                }
                if let Set(_, by) = shape
                    && !is_in_order(items, by)
                {
                    return invalid(format!("{at} is not in order, or has something twice"));
                }
                true
            }
            Obj(fields) => {
                let Some(map) = value.as_obj() else {
                    return invalid(format!("{at} is not an object"));
                };
                return self.fields(map, fields.iter(), &format!("{at}."));
            }
            Closed(fields) => {
                // And everything in it.
                let was_closed = std::mem::replace(&mut self.is_closed, true);
                let found = self.value(value, &Obj(fields), at);
                self.is_closed = was_closed;
                return found;
            }
            OrNull(shape) => {
                return match value {
                    Value::Null => Ok(()),
                    value => self.value(value, shape, at),
                };
            }
        };
        match fits {
            true => Ok(()),
            false => invalid(format!("{at} has a value that is not known or not right")),
        }
    }
}

/// Whether `items` are in the order of their bytes, or of those of the fields `by`, with none
/// twice.
fn is_in_order(items: &[Value], by: &[&str]) -> bool {
    let is_before = |a: &Value, b: &Value| match by {
        [] => a.as_str() < b.as_str(),
        by => {
            let of = |item: &Value, name: &&str| item.str_field(name).map(str::to_owned);
            by.iter()
                .map(|name| of(a, name))
                .lt(by.iter().map(|name| of(b, name)))
        }
    };
    items.is_sorted_by(is_before)
}

fn is_base64(text: &str) -> bool {
    base64::decode(text).is_some_and(|bytes| !bytes.is_empty())
}

fn is_path(path: &str) -> bool {
    path.split('/').all(|name| check_name(name).is_ok())
}

/// The shape of what `path` names, such as `jobs[].place`.
fn shape_at<'f>(fields: impl Iterator<Item = &'f Field>, path: &str) -> Option<&'f Shape> {
    let (name, rest) = match path.split_once('.') {
        Some((name, rest)) => (name, Some(rest)),
        None => (path, None),
    };
    let (name, is_list) = match name.strip_suffix("[]") {
        Some(name) => (name, true),
        None => (name, false),
    };
    let mut fields = fields;
    let mut shape = &fields.find(|field| field.0 == name)?.1;
    while let OrNull(inner) = shape {
        shape = inner;
    }
    if is_list {
        let (List(item) | Set(item, _)) = shape else {
            return None;
        };
        shape = item;
    }
    match (rest, shape) {
        (None, shape) => Some(shape),
        (Some(rest), Obj(fields) | Closed(fields)) => shape_at(fields.iter(), rest),
        _ => None,
    }
}

fn is_known_value(shape: &Shape, value: &str) -> bool {
    match shape {
        One(known) => known.contains(&value),
        Scope => value == "all",
        Command => value == "avcs:notes/1",
        OrNull(shape) | List(shape) | Set(shape, _) => is_known_value(shape, value),
        _ => false,
    }
}

/// Look at `must` before anything else is made of the record, of the kind `kind`.
fn check_must<'f, I>(map: &Map, kind: &str, known: impl Fn() -> I, rules: &[Rule]) -> Checked
where
    I: Iterator<Item = &'f Field>,
{
    let is_known = |name: &str| {
        if name.starts_with("rule:") {
            let mut rules = rules.iter().filter(|rule| rule.kind() == kind);
            return rules.any(|rule| rule.name() == name);
        }
        match name.split_once('=') {
            Some((path, value)) => {
                shape_at(known(), path).is_some_and(|shape| is_known_value(shape, value))
            }
            None => shape_at(known(), name).is_some(),
        }
    };
    let names = match map.get("must") {
        None => return Ok(()),
        Some(Value::Arr(names)) if !names.is_empty() => names,
        Some(_) => return invalid("must is not a list with something in it"),
    };
    let names: Option<Vec<&str>> = names.iter().map(Value::as_str).collect();
    let Some(names) = names.filter(|names| names.iter().all(|name| !name.is_empty())) else {
        return invalid("must has something that is not a name");
    };
    // The order of strings is that of their bytes.
    if !names.is_sorted_by(|a, b| a < b) {
        return invalid("must is not in order, or has a name twice");
    }
    let unknown = names.into_iter().filter(|name| !is_known(name));
    let unknown: Vec<String> = unknown.map(str::to_owned).collect();
    match unknown.is_empty() {
        true => Ok(()),
        false => Err(RecordError::Newer(unknown)),
    }
}

/// Check the fields of `record`, one of the [`known_kinds`]. Its signature, and what it refers to,
/// are not looked at.
///
/// What this version does not use yet is [newer](RecordError::Newer), right or wrong, and so is what
/// follows a [`Rule`] that is not among `rules`.
pub fn check_record(record: &Value, rules: &[Rule]) -> Checked {
    check(record, true, rules)
}

/// As [`check_record`], and also checks the parts of the records of owners that this version does
/// not use yet. That they are right does not mean that they can be used. No [`Rule`] is for them.
pub fn check_unused_parts(record: &Value) -> Checked {
    check(record, false, &[])
}

fn check(record: &Value, only_used: bool, rules: &[Rule]) -> Checked {
    let Some(map) = record.as_obj() else {
        return invalid("not an object");
    };
    let name = record.str_field("type").unwrap_or_default();
    let Some(kind) = KINDS.iter().find(|kind| kind.name == name) else {
        return invalid(format!("the kind {name:?} is not known"));
    };
    // A record with another oid, or that does not say who signed it, is wrong for every version.
    check_oid(name, map)?;
    kind.signer.check(map)?;
    let is_own = |field: &&Field| match field.0 {
        // A test run has two times of its own instead of the one.
        "createdAt" => name != "test_run" && !owner::is_unsigned(name),
        // A member of a server belongs to no repository, and neither does an account.
        "repoId" => name != "server_member" && !owner::has_no_repo(name),
        "sig" => !owner::is_unsigned(name) && name != "owner_request",
        _ => true,
    };
    let params = match name {
        "owner_request" => request::params(map),
        _ => &[],
    };
    let own = [kind.signer.fields(), kind.fields, params];
    let known = || {
        COMMON
            .iter()
            .filter(is_own)
            .chain(own.into_iter().flatten())
    };
    check_must(map, name, known, rules)?;
    if only_used {
        owner::check_used(name, map)?;
    }
    let mut walk = Walk {
        is_closed: kind.is_closed,
        ..Walk::default()
    };
    walk.fields(map, known(), "")?;
    check_refs(map, &walk)?;
    (kind.rules)(map)?;
    // It is right, but this version does not know how to go on after it.
    match only_used && name == "server_key" && text(map, "step") == "cut" {
        true => Err(RecordError::Newer(vec!["step=cut".to_owned()])),
        false => Ok(()),
    }
}

/// Refuse a record of the kind `kind` with a field of a signer that the kind does not have, or
/// with two signers.
pub(crate) fn check_signer(kind: &str, map: &Map) -> Checked {
    match KINDS.iter().find(|known| known.name == kind) {
        Some(known) => known.signer.check(map),
        None => invalid(format!("the kind {kind:?} is not known")),
    }
}

/// Whether the oid that is written in a record of the kind `kind`, if one is, is its own.
pub(crate) fn check_oid(kind: &str, map: &Map) -> Checked {
    match map.get("oid") {
        None => Ok(()),
        Some(oid) if oid.as_str() == Some(&avcs_core::compute_oid(kind, map)?) => Ok(()),
        Some(_) => invalid("it has another oid"),
    }
}

/// Whether `kind` can be the name of a kind, known here or not.
fn is_kind_name(kind: &str) -> bool {
    let fits = |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
    !kind.is_empty() && kind.bytes().all(fits)
}

/// Whether `digest` is a whole hash that `oid` starts with.
fn is_ref_of(oid: &str, digest: &str) -> bool {
    let hex = oid.rsplit_once('_').map_or("", |(_, hex)| hex);
    is_hex(digest, 64) && digest.starts_with(hex)
}

fn is_in_refs(oid: &str) -> bool {
    kind_of(oid).is_some_and(|kind| is_kind_name(kind) && !NOT_IN_REFS.contains(&kind))
}

/// Whether `digest` can be the whole hash of `oid`, which is one that `refs` names.
fn is_ref((oid, digest): (&String, &Value)) -> bool {
    is_in_refs(oid) && digest.as_str().is_some_and(|digest| is_ref_of(oid, digest))
}

/// Whether `refs` has each oid in the record that it has to name, with the hash that is written
/// next to it if one is. It may have others, as what is not known here can refer to something,
/// too, unless the record is closed.
fn check_refs(map: &Map, walk: &Walk) -> Checked {
    let refs = map.get("refs").and_then(Value::as_obj);
    let digest_of = |oid: &String| refs.and_then(|refs| refs.get(oid)).and_then(Value::as_str);
    let mut to_name = walk.oids.iter().filter(|oid| is_in_refs(oid));
    if let Some(oid) = to_name.find(|oid| digest_of(oid).is_none()) {
        return invalid(format!("refs does not have {oid}"));
    }
    let differs = |(oid, digest): &&(String, String)| {
        walk.oids.contains(oid) && is_in_refs(oid) && digest_of(oid) != Some(digest)
    };
    if let Some((oid, _)) = walk.digests.iter().find(differs) {
        return invalid(format!("refs has another hash of {oid}"));
    }
    let mut named = refs.into_iter().flat_map(Map::keys);
    match named.find(|oid| walk.is_closed && !walk.oids.contains(*oid)) {
        Some(oid) => invalid(format!("refs has {oid}, which nothing else in it names")),
        None => Ok(()),
    }
}

/// Refuse fields that the kind does not have, even as null.
fn check_absent(map: &Map, names: &[&str]) -> Checked {
    match names.iter().find(|name| map.contains_key(**name)) {
        Some(name) => invalid(format!("{name} does not belong here")),
        None => Ok(()),
    }
}

fn list<'m>(map: &'m Map, name: &str) -> &'m [Value] {
    match map.get(name) {
        Some(Value::Arr(items)) => items,
        _ => &[],
    }
}

fn is_null(map: &Map, name: &str) -> bool {
    map.get(name).is_none_or(|value| *value == Value::Null)
}

fn text<'m>(map: &'m Map, name: &str) -> &'m str {
    map.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// How many operations a change may have.
const MOST_OPS: usize = 5000;

fn change_rules(map: &Map) -> Checked {
    match (1..=MOST_OPS).contains(&list(map, "ops").len()) {
        true => Ok(()),
        false => invalid("ops has none or too many"),
    }
}

fn commit_rules(map: &Map) -> Checked {
    let is_first = map.get("seq").and_then(Value::as_int) == Some(0);
    for name in ["prev", "testRun"] {
        if is_null(map, name) != is_first {
            return invalid(format!(
                "{name} is null for the first commit and for no other"
            ));
        }
    }
    for name in ["root", "origin"] {
        if is_null(map, name) == is_first {
            return invalid(format!(
                "{name} is there for the first commit and for no other"
            ));
        }
    }
    let changes = list(map, "changes").len();
    if (changes == 0) != is_first || list(map, "verifications").len() < changes {
        return invalid("not a change, and a verification of each");
    }
    let mut seen = BTreeSet::new();
    for auth in list(map, "auth") {
        let oid = auth.str_field("oid").unwrap_or_default();
        if kind_of(oid) != auth.str_field("kind") || !seen.insert(oid) {
            return invalid("auth has something twice, or as another kind");
        }
    }
    let is_local = is_null(map, "serverKeyOid");
    if is_local && !list(map, "auth").is_empty() {
        return invalid("auth without a server");
    }
    let Some(root) = map.get("root").and_then(Value::as_obj) else {
        return Ok(());
    };
    if text(root, "serverKeyOid") != text(map, "serverKeyOid") {
        return invalid("root has another serverKeyOid");
    }
    if is_null(root, "founderSig") != is_local {
        return invalid("root.founderSig is null without a server and only then");
    }
    if is_local && (text(root, "founder") != text(map, "by") || !is_null(root, "founderAccount")) {
        return invalid("without a server the founder signs, and has no account");
    }
    let Some(origin) = map.get("origin").and_then(Value::as_obj) else {
        return Ok(());
    };
    let has_older_files = !is_null(origin, "legacyTreeHash");
    if !has_older_files && !is_null(origin, "legacyHead") {
        return invalid("origin.legacyHead without a legacyTreeHash");
    }
    // Whoever knows the rule and whoever does not have to say the same of a record without it.
    let rule = Rule::LegacyHead.name();
    let has_rule = list(map, "must").iter().any(|is| is.as_str() == Some(rule));
    if (has_older_files || !list(root, "legacyRoots").is_empty()) && !has_rule {
        return invalid(format!("must does not have {rule}"));
    }
    Ok(())
}

/// The first of `names` that one of `values` is.
fn weakest(names: &[&'static str], jobs: &[&Map], field: &str) -> Option<&'static str> {
    let is_there = |name: &&&str| jobs.iter().any(|job| text(job, field) == **name);
    names.iter().find(is_there).copied()
}

fn test_run_rules(map: &Map) -> Checked {
    let jobs: Vec<&Map> = list(map, "jobs").iter().filter_map(Value::as_obj).collect();
    if jobs.is_empty() {
        return invalid("no jobs");
    }
    let is_local = is_null(map, "serverKeyOid");
    if is_null(map, "ticket") != is_local {
        return invalid("ticket is null without a server and only then");
    }
    let is_recheck = text(map, "purpose") == "recheck";
    if is_recheck != list(map, "changes").is_empty() {
        return invalid("changes is empty for a recheck and only then");
    }
    let has_passed = text(map, "result") == "pass";
    let mut seen = BTreeSet::new();
    for job in &jobs {
        let name = text(job, "name");
        let refuse = |why: &str| invalid(format!("the job {name:?} {why}"));
        if !seen.insert((name, text(job, "configOid"))) {
            return refuse("is there twice for the same settings");
        }
        let is_reused = !is_null(job, "reusedFrom");
        if is_reused && is_recheck {
            return refuse("was not run, but this is a recheck");
        }
        if is_local {
            let names = ["runner", "runnerOwner", "runnerSig", "reusedFrom"];
            if names.iter().any(|name| !is_null(job, name)) || text(job, "place") != "same_computer"
            {
                return refuse("has a runner, but there is no server");
            }
        } else if is_null(job, "runner") || is_null(job, "runnerOwner") {
            return refuse("has no runner");
        } else if is_null(job, "runnerSig") != is_reused {
            return refuse("is signed by the runner if it was run and only then");
        }
        if is_reused && (!is_null(job, "logOid") || !list(job, "steps").is_empty()) {
            return refuse("was not run, but has steps or a log");
        }
        if has_passed {
            let is_zero = |step: &Value| step.get("exitCode").and_then(Value::as_int) == Some(0);
            if text(job, "result") != "pass" || !list(job, "steps").iter().all(is_zero) {
                return refuse("did not pass");
            }
        }
    }
    for (field, names) in [("place", PLACES), ("isolation", ISOLATIONS)] {
        if weakest(names, &jobs, field) != Some(text(map, field)) {
            return invalid(format!("{field} is not the weakest of the jobs"));
        }
    }
    // This version cannot check these yet.
    let mut newer = BTreeSet::new();
    if is_recheck {
        newer.insert("purpose=recheck");
    }
    for job in &jobs {
        for (field, name) in [
            ("reusedFrom", "jobs[].reusedFrom"),
            ("inputsDigest", "jobs[].inputsDigest"),
        ] {
            if !is_null(job, field) {
                newer.insert(name);
            }
        }
        if text(job, "runnerOwner") == "repo" {
            newer.insert("jobs[].runnerOwner=repo");
        }
    }
    match newer.is_empty() {
        true => Ok(()),
        false => Err(RecordError::Newer(
            newer.into_iter().map(str::to_owned).collect(),
        )),
    }
}

fn returned_rules(map: &Map) -> Checked {
    let conflicts = list(map, "conflicts");
    if (text(map, "reason") == "conflict") == conflicts.is_empty() {
        return invalid("conflicts are there if they are the reason and only then");
    }
    for conflict in conflicts.iter().filter_map(Value::as_obj) {
        let regions = list(conflict, "regions");
        if (text(conflict, "kind") == "lines") == regions.is_empty() {
            return invalid("regions are there for lines and only then");
        }
        let follows = |a: &Value, b: &Value| {
            ["base", "head", "change"].iter().all(|file| {
                let of = |region: &Value| region.get(file).and_then(range);
                matches!((of(a), of(b)), (Some((_, end)), Some((start, _))) if end <= start)
            })
        };
        if !regions.is_sorted_by(follows) {
            return invalid("the regions are not in order, or two overlap");
        }
    }
    Ok(())
}

fn grant_rules(map: &Map) -> Checked {
    // This version cannot check who set it.
    match is_null(map, "limit") {
        true => Ok(()),
        false => Err(RecordError::Newer(vec!["limit".to_owned()])),
    }
}

fn revoke_rules(map: &Map) -> Checked {
    let Some(target) = map.get("target").and_then(Value::as_obj) else {
        return invalid("no target");
    };
    let mode = text(map, "mode");
    let keys = list(target, "keys");
    if keys.is_empty() {
        return invalid("target.keys has none");
    }
    if matches!(mode, "below" | "single") && keys.len() != 1 {
        return invalid("more than one key at once");
    }
    for (name, from, only) in [
        ("target.account", is_null(target, "account"), "account"),
        ("approvals", is_null(map, "approvals"), "owner"),
        (
            "the signature of the server",
            is_null(map, "serverKeyOid"),
            "owner",
        ),
    ] {
        if from == (mode == only) {
            return invalid(format!("{name} goes with the mode {only} and no other"));
        }
    }
    match is_null(map, "keep") || mode == "below" {
        true => Ok(()),
        false => invalid("keep goes with the mode below"),
    }
}

/// How much waits for a newer avcs because of one record that needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    /// The commit that needs the record, and those after it. The ones before stay good.
    Commits,
    /// Nothing new is taken for the repository. What is there can still be worked on.
    Receiving,
    /// Only the record, which is passed over.
    Record,
}

/// What waits if a record of the kind `kind` needs a newer avcs.
///
/// `is_needed` is whether a commit in the chain cannot be checked without it. `is_confirmed` is
/// whether what is known already shows that who signed it may make it, or that the owner approved
/// it. Without that nobody can stop a repository with it.
pub fn halt(kind: &str, is_needed: bool, is_confirmed: bool) -> Halt {
    let is_power = matches!(kind, "hide" | "revoke" | "erase" | "server_key");
    match (is_needed, is_power || kind.starts_with("owner_")) {
        (true, _) => Halt::Commits,
        (false, true) if is_confirmed => Halt::Receiving,
        (false, _) => Halt::Record,
    }
}

/// The digest of the operations of a change, from the whole hash of each in their order.
pub fn ops_digest<'d>(digests: impl IntoIterator<Item = &'d str>) -> String {
    let mut all = "avcs/2:ops:".to_owned();
    for digest in digests {
        all.push_str(digest);
        all.push('\n');
    }
    sha256_hex(all)
}

/// The text that the signature of a record signs.
pub fn signed_text(kind: &str, record: &Map) -> Result<String, RecordError> {
    let digest = compute_digest(kind, record)?;
    Ok(format!("avcs/2:{kind}:{digest}"))
}
