//! The append-only logs and the entity index: rebuildable caches over the objects.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use avcs_core::{Value, sha256_hex};

use crate::fsio::{mkdir, read_opt, read_text};
use crate::{ObjectStore, StoreError};

/// What an op-log record says about its operation, so that a view can be filtered without
/// reading the operation itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpMeta {
    /// Lamport time.
    pub lamport: i64,
    /// The line it was authored on.
    pub line: String,
    /// The workspace it is scoped to, if any.
    pub workspace: Option<String>,
}

/// One operation in the op-log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpLogEntry {
    /// The operation.
    pub oid: String,
    /// Absent for a line in the original bare-oid format.
    pub meta: Option<OpMeta>,
}

// A line or workspace name must not be able to contain the record's own separators.
fn encode_field(v: &str) -> String {
    v.replace('%', "%25")
        .replace('\t', "%09")
        .replace('\n', "%0A")
        .replace('\r', "%0D")
}

fn decode_field(v: &str) -> String {
    v.replace("%09", "\t")
        .replace("%0A", "\n")
        .replace("%0D", "\r")
        .replace("%25", "%")
}

/// The record fields of an operation, or `None` if it carries no Lamport time.
pub(crate) fn op_meta(op: &Value) -> Option<OpMeta> {
    Some(OpMeta {
        lamport: op.get("lamport")?.as_int()?,
        line: op.str_field("line").unwrap_or("main").to_owned(),
        workspace: op
            .str_field("workspace")
            .filter(|w| !w.is_empty())
            .map(str::to_owned),
    })
}

/// `<oid>\t<lamport>\t<line>\t<workspace>`, or a bare oid when there is no metadata.
pub(crate) fn op_log_line(oid: &str, op: &Value) -> String {
    match op_meta(op) {
        Some(m) => format!(
            "{oid}\t{}\t{}\t{}\n",
            m.lamport,
            encode_field(&m.line),
            encode_field(m.workspace.as_deref().unwrap_or(""))
        ),
        None => format!("{oid}\n"),
    }
}

/// Fields beyond the fourth are ignored, so a later format stays readable.
fn parse_line(line: &str) -> OpLogEntry {
    let f: Vec<&str> = line.split('\t').collect();
    let meta = match f[..] {
        [_, lamport, line, ws, ..] => lamport.parse().ok().map(|lamport| OpMeta {
            lamport,
            line: decode_field(line),
            workspace: Some(decode_field(ws)).filter(|w| !w.is_empty()),
        }),
        _ => None,
    };
    OpLogEntry {
        oid: f[0].to_owned(),
        meta,
    }
}

/// Collects op-log entries: the first mention of an oid fixes its position, and the first
/// one with metadata supplies that. Upgrading a bare line is therefore a plain append.
#[derive(Default)]
pub(crate) struct OpLogReader {
    at: HashMap<String, usize>,
    pub(crate) entries: Vec<OpLogEntry>,
}

impl OpLogReader {
    pub(crate) fn add(&mut self, e: OpLogEntry) {
        if let Some(&i) = self.at.get(&e.oid) {
            let known = &mut self.entries[i].meta;
            if known.is_none() {
                *known = e.meta;
            }
        } else {
            self.at.insert(e.oid.clone(), self.entries.len());
            self.entries.push(e);
        }
    }
}

/// Keep the first occurrence of each line.
pub(crate) fn dedup(lines: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    lines.filter(|l| seen.insert(l.clone())).collect()
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n').filter(|l| !l.is_empty())
}

impl ObjectStore {
    /// Every operation ever written, in arrival order. May name operations garbage collection
    /// has since removed.
    pub fn read_op_log(&self) -> Result<Vec<OpLogEntry>, StoreError> {
        let mut r = OpLogReader::default();
        for line in lines(&read_text(&self.root.join("oplog"))?) {
            r.add(parse_line(line));
        }
        Ok(r.entries)
    }

    /// Append records for operations whose log lines carry no metadata; returns how many.
    pub fn append_op_log_records(&self, ops: &[Value]) -> Result<usize, StoreError> {
        let records: Vec<String> = ops
            .iter()
            .filter_map(|op| Some(op_log_line(op.str_field("oid")?, op)))
            .filter(|l| l.contains('\t'))
            .collect();
        if !records.is_empty() {
            self.disk
                .append(&self.root.join("oplog"), &records.concat())?;
        }
        Ok(records.len())
    }

    /// Rewrite the op-log from the stored operations, in oid order — a scan cannot recover
    /// arrival order, so this is for a missing or damaged log only.
    pub fn rebuild_op_log(&self) -> Result<usize, StoreError> {
        let mut oids = self.list_oids(Some("operation"))?;
        oids.sort();
        let mut out = String::new();
        for oid in &oids {
            out.push_str(&op_log_line(oid, &self.get(oid)?));
        }
        self.disk
            .write_atomic(&self.root.join("oplog"), out.as_bytes())?;
        Ok(oids.len())
    }

    /// Every object ever written, in arrival order; positions are stable sync cursors. A store
    /// that predates this log is backfilled on first use.
    pub fn read_obj_log(&self) -> Result<Vec<String>, StoreError> {
        let path = self.root.join("objlog");
        if !path.exists() {
            let all: String = self
                .list_oids(None)?
                .iter()
                .map(|o| format!("{o}\n"))
                .collect();
            if !all.is_empty() {
                self.disk.write_atomic(&path, all.as_bytes())?;
            }
        }
        Ok(dedup(lines(&read_text(&path)?).map(str::to_owned)))
    }

    /// What the object log mentions, or `None` if there is no log yet.
    pub(crate) fn logged_objects(&self) -> Result<Option<HashSet<String>>, StoreError> {
        let raw = read_opt(&self.root.join("objlog"))?;
        Ok(raw.map(|raw| {
            let text = String::from_utf8_lossy(&raw);
            lines(&text).map(str::to_owned).collect()
        }))
    }

    /// Add stored objects that the object log does not mention to its end.
    pub(crate) fn complete_obj_log(&self, oids: &[String]) -> Result<(), StoreError> {
        // Whoever stored them may not have got to this either.
        let shards: HashSet<PathBuf> = oids
            .iter()
            .filter_map(|oid| Some(self.path_for(oid).ok()?.parent()?.to_owned()))
            .collect();
        for shard in shards {
            self.disk.sync_dir(&shard)?;
        }
        let path = self.root.join("objlog");
        let torn = read_opt(&path)?.is_some_and(|raw| raw.last().is_some_and(|b| *b != b'\n'));
        let start = if torn { "\n" } else { "" };
        self.disk
            .append(&path, &format!("{start}{}\n", oids.join("\n")))
    }

    fn index_path(&self, key: &str) -> PathBuf {
        let h = sha256_hex(key);
        self.root
            .join("indexes/entity")
            .join(&h[..2])
            .join(format!("{}.idx", &h[..32]))
    }

    /// Record that the operation `oid` touched the entity `key`.
    pub fn append_entity_index(&self, key: &str, oid: &str) -> Result<(), StoreError> {
        self.append_entity_index_many(&[(key.to_owned(), oid.to_owned())])
    }

    /// Record many index entries with one durable append per key, keeping per-key order.
    pub fn append_entity_index_many(&self, entries: &[(String, String)]) -> Result<(), StoreError> {
        let mut by_path: HashMap<PathBuf, String> = HashMap::new();
        for (key, oid) in entries {
            let text = by_path.entry(self.index_path(key)).or_default();
            text.push_str(oid);
            text.push('\n');
        }
        for (path, text) in by_path {
            path.parent().map_or(Ok(()), mkdir)?;
            self.disk.append(&path, &text)?;
        }
        Ok(())
    }

    /// Operations that touched the entity `key`, oldest first.
    pub fn read_entity_index(&self, key: &str) -> Result<Vec<String>, StoreError> {
        let text = read_text(&self.index_path(key))?;
        Ok(dedup(lines(&text).map(str::to_owned)))
    }
}
