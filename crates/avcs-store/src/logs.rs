//! The append-only logs and the entity index: rebuildable caches over the objects.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use avcs_core::{Value, sha256_hex};

use crate::error::AtPath;
use crate::fsio::{mkdir, read_opt, read_text};
use crate::oid::{has_type, is_oid};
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
    log_line(oid, op_meta(op).as_ref())
}

fn log_line(oid: &str, meta: Option<&OpMeta>) -> String {
    match meta {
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

/// Refuse what is not an oid before it gets into a line of its own.
pub(crate) fn check_oids<'o>(oids: impl IntoIterator<Item = &'o str>) -> Result<(), StoreError> {
    match oids.into_iter().find(|oid| !is_oid(oid)) {
        Some(bad) => Err(StoreError::InvalidOid(bad.to_owned())),
        None => Ok(()),
    }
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
        let named: Vec<(&str, &Value)> = ops
            .iter()
            .filter_map(|op| Some((op.str_field("oid")?, op)))
            .collect();
        check_oids(named.iter().map(|(oid, _)| *oid))?;
        let records: Vec<String> = named
            .into_iter()
            .map(|(oid, op)| op_log_line(oid, op))
            .filter(|l| l.contains('\t'))
            .collect();
        if !records.is_empty() {
            self.disk
                .append(&self.root.join("oplog"), &records.concat())?;
        }
        Ok(records.len())
    }

    /// Rewrite the op-log from the stored operations, in oid order — a scan cannot recover
    /// arrival order, so this is for a missing or damaged log only. Nobody else may be writing to
    /// the store: what is logged meanwhile would be lost. [`fsck`](Self::fsck) has no such limit.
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

    /// Add stored operations that the op-log does not mention to its end, and repair the lines
    /// that a crash left damaged; returns how many lines were added. Others may append meanwhile:
    /// the file is never replaced, and only lines that are complete are touched.
    ///
    /// Until the last step something is missing from the log, so a repair that was cut short is
    /// taken up again by the next one.
    pub(crate) fn repair_op_log(&self) -> Result<usize, StoreError> {
        let path = self.root.join("oplog");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .at(&path)?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw).at(&path)?;
        // End a line that was cut short. If somebody was just writing it, this adds an empty one.
        if raw.last().is_some_and(|b| *b != b'\n') {
            self.disk.append(&path, "\n")?;
            raw.clear();
            file.seek(SeekFrom::Start(0)).at(&path)?;
            file.read_to_end(&mut raw).at(&path)?;
        }

        let stored: HashSet<String> = self.list_oids(Some("operation"))?.into_iter().collect();
        // What the line of an operation has to say, or `None` if the operation cannot be read. The
        // operations themselves can be too large to hold all at once.
        let mut known: HashMap<String, Option<Option<OpMeta>>> = HashMap::new();
        let mut damaged = Vec::new();
        let (mut mentioned, mut described) = (HashSet::new(), HashSet::new());
        let mut bare = Vec::new();
        let mut start = 0;
        for line in raw.split_inclusive(|b| *b == b'\n') {
            let range = start..start + line.len();
            start = range.end;
            let Some(text) = line.strip_suffix(b"\n").filter(|text| !text.is_empty()) else {
                continue;
            };
            let entry = parse_line(&String::from_utf8_lossy(text));
            if !stored.contains(&entry.oid) {
                // The operation may have been garbage-collected, or be newer than the list.
                if !(has_type(&entry.oid, "operation") && is_oid(&entry.oid)) {
                    damaged.push(range);
                }
                continue;
            }
            if !known.contains_key(&entry.oid) {
                let op = match self.get(&entry.oid) {
                    Ok(op) => Some(op_meta(&op)),
                    Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => None,
                    Err(e) => return Err(e),
                };
                known.insert(entry.oid.clone(), op);
            }
            mentioned.insert(entry.oid.clone());
            let Some(expected) = &known[&entry.oid] else {
                continue;
            };
            match entry.meta {
                meta if meta.is_some() && meta == *expected => {
                    described.insert(entry.oid);
                }
                Some(_) => {
                    damaged.push(range);
                    bare.push(entry.oid);
                }
                None => bare.push(entry.oid),
            }
        }

        let mut seen = HashSet::new();
        let mut added = 0;
        let mut again = String::new();
        for oid in bare {
            if described.contains(&oid) || !seen.insert(oid.clone()) {
                continue;
            }
            if let Some(meta) = &known[&oid] {
                again.push_str(&log_line(&oid, meta.as_ref()));
                added += 1;
            }
        }
        if !again.is_empty() {
            self.disk.append(&path, &again)?;
        }
        // Readers skip empty lines, and see the operations of these ones further down by now.
        for range in &damaged {
            file.seek(SeekFrom::Start(range.start as u64)).at(&path)?;
            file.write_all(&vec![b'\n'; range.len()]).at(&path)?;
        }
        if !damaged.is_empty() {
            self.disk.sync_file(&file, &path)?;
        }
        let mut missing: Vec<&String> = stored.difference(&mentioned).collect();
        missing.sort();
        let mut rest = String::new();
        for oid in missing {
            rest.push_str(&match self.get(oid) {
                Ok(op) => op_log_line(oid, &op),
                // Its line can say more once it can be read.
                Err(StoreError::Corrupt { .. }) => log_line(oid, None),
                Err(e) => return Err(e),
            });
            added += 1;
        }
        self.disk.append(&path, &rest)?;
        Ok(added)
    }

    /// Every object ever written, in arrival order, each once. A store that predates this log is
    /// backfilled on first use.
    pub fn read_obj_log(&self) -> Result<Vec<String>, StoreError> {
        Ok(dedup(lines(&self.obj_log_text()?).map(str::to_owned)))
    }

    /// The lines of the object log. An object comes again when another copy of it is seen from
    /// then on: one that is better vouched for, or that can be read. It may also come again when
    /// nothing changed.
    ///
    /// Positions in this list are stable, so they serve as sync cursors. A line that is still
    /// being written is not in it.
    pub fn read_obj_log_lines(&self) -> Result<Vec<String>, StoreError> {
        let text = self.obj_log_text()?;
        let complete = text.rfind('\n').map_or("", |end| &text[..end]);
        Ok(lines(complete).map(str::to_owned).collect())
    }

    /// Append stored objects to the object log once more, now that another copy of them is seen.
    /// Nobody can tell later that such a line is missing, so it must not run into one that was
    /// cut short.
    pub(crate) fn log_again<'o>(
        &self,
        oids: impl IntoIterator<Item = &'o str>,
    ) -> Result<(), StoreError> {
        let mut text = String::new();
        for oid in oids {
            text.push_str(oid);
            text.push('\n');
        }
        let path = self.root.join("objlog");
        if text.is_empty() {
            return Ok(());
        }
        let mut file = match File::open(&path) {
            Ok(file) => file,
            // Written whole when it is first read.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).at(path),
        };
        if file.metadata().at(&path)?.len() > 0 {
            let mut last = [0];
            file.seek(SeekFrom::End(-1)).at(&path)?;
            file.read_exact(&mut last).at(&path)?;
            if last != *b"\n" {
                text.insert(0, '\n');
            }
        }
        self.disk.append(&path, &text)
    }

    /// The text of the object log, which is written first if there is none.
    fn obj_log_text(&self) -> Result<String, StoreError> {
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
        read_text(&path)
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
            .filter_map(|oid| Some(self.loose_path(oid).ok()?.parent()?.to_owned()))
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
        check_oids(entries.iter().map(|(_, oid)| oid.as_str()))?;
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
