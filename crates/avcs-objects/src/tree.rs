//! Folders: one `tree` record for each, so that a change stores only the folders it touches.
//!
//! A folder with more than [`MOST_ENTRIES`] names is split by the hash of the names, and a part
//! that is still too large is split again. How it is split follows from the names alone, so the
//! same names with the same content have the same oid, whoever built the folder and in whatever
//! order.

use std::collections::{BTreeMap, HashMap};

use avcs_core::value::Map;
use avcs_core::{CoreError, Value, canonicalize, compute_oid, sha256_hex};
use unicode_normalization::UnicodeNormalization;

/// How many names one record holds at most. With more than that the folder has parts.
pub const MOST_ENTRIES: usize = 1000;
/// How long a name may be, in bytes.
pub const LONGEST_NAME: usize = 255;
/// How long the target of a link may be, in bytes.
pub const LONGEST_TARGET: usize = 4096;
/// How often a folder can be split: once for each digit of the hash of a name.
const DEEPEST: usize = 64;
const SLOTS: &str = "0123456789abcdef";

/// Why something is not a folder.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TreeError {
    /// The record breaks a rule.
    #[error("not a valid tree: {0}")]
    Invalid(String),
    /// A record that the folder refers to is not here.
    #[error("tree not found: {0}")]
    Missing(String),
    /// It has no canonical form.
    #[error(transparent)]
    Core(#[from] CoreError),
}

fn invalid<T>(reason: impl Into<String>) -> Result<T, TreeError> {
    Err(TreeError::Invalid(reason.into()))
}

/// What a name in a folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A file.
    File,
    /// A folder.
    Dir,
    /// A symbolic link. Its content is the target, without a line break at the end.
    Link,
}

impl EntryKind {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Link => "link",
        }
    }
}

/// Whether a file is executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryMode {
    /// It is not, or it is no file.
    Normal,
    /// It is.
    Exec,
}

impl EntryMode {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Exec => "exec",
        }
    }
}

/// One name in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// The name, without the path.
    pub name: String,
    /// What it is.
    pub kind: EntryKind,
    /// The blob with the content or the target, or the tree.
    pub oid: String,
    /// Whether it is executable.
    pub mode: EntryMode,
    /// The whole SHA-256: of the content, of the target, or [`Tree::digest`].
    pub digest: String,
}

/// One part of a folder that is split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreePart {
    /// The digit that the hashes of the names in it have in common, after those of the parts
    /// around it.
    pub slot: char,
    /// The tree with the names.
    pub oid: String,
    /// Its [`Tree::digest`].
    pub digest: String,
    /// How many names there are in it and in its parts.
    pub count: u64,
}

/// A `tree` record that is in order by itself. Whether it is where it may be, only
/// [`check_tree`] tells: a part is a record like that of a folder with the same names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tree {
    /// All names of the folder, or of one part of it.
    Entries(Vec<TreeEntry>),
    /// The parts of what has too many names.
    Parts(Vec<TreePart>),
}

/// Where a tree is, and the hash of all that is in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeRef {
    /// The record.
    pub oid: String,
    /// Its [`Tree::digest`].
    pub digest: String,
}

/// The records of one folder.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltTree {
    /// The folder.
    pub root: TreeRef,
    /// The records to store, by oid: the folder and its parts, not the folders in it.
    pub records: BTreeMap<String, Value>,
}

fn text(s: &str) -> Value {
    Value::Str(s.to_owned())
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| SLOTS.as_bytes().contains(&b))
}

fn is_oid_of(oid: &str, kind: &str) -> bool {
    oid.rsplit_once('_')
        .is_some_and(|(prefix, hex)| prefix == kind && is_hex(hex, 32))
}

/// The fields of `value`, if those are `names` and nothing else.
fn exact_fields<'v>(value: &'v Value, names: &[&str], what: &str) -> Result<&'v Map, TreeError> {
    let Some(map) = value.as_obj() else {
        return invalid(format!("{what} is not an object"));
    };
    if let Some(name) = map.keys().find(|key| !names.contains(&key.as_str())) {
        return invalid(format!("{what} has an unknown field {name:?}"));
    }
    match names.iter().find(|name| !map.contains_key(**name)) {
        Some(name) => invalid(format!("{what} has no {name}")),
        None => Ok(map),
    }
}

fn text_field(map: &Map, name: &str) -> Result<String, TreeError> {
    match map.get(name).and_then(Value::as_str) {
        Some(text) => Ok(text.to_owned()),
        None => invalid(format!("{name} is not a text")),
    }
}

/// `name` as file systems compare it that tell fewer names apart.
fn folded(name: &str) -> String {
    let is_shown = |c: &char| {
        !c.is_control()
            && !matches!(*c,
                '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}'
                | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}')
    };
    let shown: String = name.chars().filter(is_shown).nfc().collect();
    // Some letters have the same upper case but not the same lower case.
    let same = shown.to_uppercase().to_lowercase();
    same.trim_end_matches(['.', ' ']).to_owned()
}

fn is_reserved(name: &str) -> bool {
    matches!(folded(name).as_str(), ".git" | ".avcs" | "git~1" | "avcs~1")
}

/// Whether a file, folder or link may have this name.
pub fn check_name(name: &str) -> Result<(), TreeError> {
    let refuse = |reason: &str| invalid(format!("the name {name:?} {reason}"));
    match name {
        "" | "." | ".." => return refuse("is not one"),
        _ if name.len() > LONGEST_NAME => return refuse("is too long"),
        _ => {}
    }
    if name.contains(['/', '\\', '\0', ':']) {
        return refuse("has a character that no name has");
    }
    match is_reserved(name) {
        true => refuse("is reserved"),
        false => Ok(()),
    }
}

/// Whether a link in the folder `folder`, given by the names on the way there, may have this
/// target: a relative path that does not leave the repository. Links on the way are not looked at.
pub fn check_link_target(folder: &[&str], target: &str) -> Result<(), TreeError> {
    let refuse = |reason: &str| invalid(format!("the link target {target:?} {reason}"));
    if target.is_empty() || target.len() > LONGEST_TARGET {
        return refuse("is empty or too long");
    }
    if target.starts_with('/') || target.contains(['\\', '\0', ':']) {
        return refuse("is not a relative path");
    }
    let mut depth = folder.len();
    for name in target.split('/') {
        match name {
            "" | "." => {}
            ".." if depth == 0 => return refuse("leaves the repository"),
            ".." => depth -= 1,
            _ if is_reserved(name) => return refuse("leads to a reserved name"),
            _ => depth += 1,
        }
    }
    Ok(())
}

impl TreeEntry {
    fn check(&self) -> Result<(), TreeError> {
        check_name(&self.name)?;
        let kind = match self.kind {
            EntryKind::Dir => "tree",
            EntryKind::File | EntryKind::Link => "blob",
        };
        if !is_oid_of(&self.oid, kind) || !is_hex(&self.digest, 64) {
            return invalid(format!("{:?} has no {kind} and its digest", self.name));
        }
        match self.kind != EntryKind::File && self.mode != EntryMode::Normal {
            true => invalid(format!("{:?} is executable but no file", self.name)),
            false => Ok(()),
        }
    }

    fn from_value(value: &Value) -> Result<Self, TreeError> {
        let map = exact_fields(
            value,
            &["digest", "kind", "mode", "name", "oid"],
            "an entry",
        )?;
        let kind = match text_field(map, "kind")?.as_str() {
            "file" => EntryKind::File,
            "dir" => EntryKind::Dir,
            "link" => EntryKind::Link,
            kind => return invalid(format!("unknown kind {kind:?}")),
        };
        let mode = match text_field(map, "mode")?.as_str() {
            "normal" => EntryMode::Normal,
            "exec" => EntryMode::Exec,
            mode => return invalid(format!("unknown mode {mode:?}")),
        };
        Ok(Self {
            name: text_field(map, "name")?,
            kind,
            oid: text_field(map, "oid")?,
            mode,
            digest: text_field(map, "digest")?,
        })
    }

    fn to_value(&self) -> Value {
        let fields = [
            ("digest", text(&self.digest)),
            ("kind", text(self.kind.as_str())),
            ("mode", text(self.mode.as_str())),
            ("name", text(&self.name)),
            ("oid", text(&self.oid)),
        ];
        Value::Obj(fields.map(|(k, v)| (k.to_owned(), v)).into())
    }
}

impl TreePart {
    fn from_value(value: &Value) -> Result<Self, TreeError> {
        let map = exact_fields(value, &["count", "digest", "oid", "slot"], "a part")?;
        let slot = text_field(map, "slot")?;
        let count = map.get("count").and_then(Value::as_int);
        let part = Self {
            slot: match SLOTS.chars().find(|c| slot == c.to_string()) {
                Some(slot) => slot,
                None => return invalid(format!("unknown slot {slot:?}")),
            },
            oid: text_field(map, "oid")?,
            digest: text_field(map, "digest")?,
            count: count.and_then(|n| u64::try_from(n).ok()).unwrap_or(0),
        };
        if part.count == 0 {
            return invalid("a part without a count");
        }
        match is_oid_of(&part.oid, "tree") && is_hex(&part.digest, 64) {
            true => Ok(part),
            false => invalid("a part has no tree and its digest"),
        }
    }

    fn to_value(&self) -> Value {
        let fields = [
            ("count", Value::Num(self.count as f64)),
            ("digest", text(&self.digest)),
            ("oid", text(&self.oid)),
            ("slot", text(&self.slot.to_string())),
        ];
        Value::Obj(fields.map(|(k, v)| (k.to_owned(), v)).into())
    }
}

impl Tree {
    /// Read a `tree` record. Nothing is let pass that is not known: one more field would give the
    /// same folder another oid.
    pub fn from_value(value: &Value) -> Result<Self, TreeError> {
        let Some(map) = value.as_obj() else {
            return invalid("not an object");
        };
        if value.str_field("type") != Some("tree") {
            return invalid("not of the type tree");
        }
        let mut fields = map
            .keys()
            .filter(|key| !matches!(key.as_str(), "type" | "oid"));
        let (field, None) = (fields.next(), fields.next()) else {
            return invalid("more than entries or parts");
        };
        let items = match field.and_then(|field| map.get(field)) {
            Some(Value::Arr(items)) => items.as_slice(),
            _ => return invalid("neither a list of entries nor of parts"),
        };
        let tree = match field.map(String::as_str) {
            Some("entries") => {
                if items.len() > MOST_ENTRIES {
                    return invalid("too many entries");
                }
                let entries: Result<_, _> = items.iter().map(TreeEntry::from_value).collect();
                Self::Entries(entries?)
            }
            Some("parts") => {
                if items.len() > SLOTS.len() {
                    return invalid("too many parts");
                }
                let parts: Result<_, _> = items.iter().map(TreePart::from_value).collect();
                Self::Parts(parts?)
            }
            _ => return invalid("neither entries nor parts"),
        };
        tree.check()?;
        Ok(tree)
    }

    fn check(&self) -> Result<(), TreeError> {
        match self {
            Self::Entries(entries) => {
                entries.iter().try_for_each(TreeEntry::check)?;
                // The order of strings is that of their bytes.
                if !entries.is_sorted_by(|a, b| a.name < b.name) {
                    return invalid("the names are not in order, or one is there twice");
                }
            }
            Self::Parts(parts) => {
                if !parts.is_sorted_by(|a, b| a.slot < b.slot) {
                    return invalid("the slots are not in order, or one is there twice");
                }
                if self.count() <= MOST_ENTRIES as u64 {
                    return invalid("parts of what fits in one record");
                }
            }
        }
        Ok(())
    }

    /// How many names there are, in the parts too.
    pub fn count(&self) -> u64 {
        match self {
            Self::Entries(entries) => entries.len() as u64,
            Self::Parts(parts) => parts.iter().map(|part| part.count).sum(),
        }
    }

    fn items(&self) -> (&'static str, Value) {
        match self {
            Self::Entries(entries) => {
                let items = entries.iter().map(TreeEntry::to_value).collect();
                ("entries", Value::Arr(items))
            }
            Self::Parts(parts) => {
                let items = parts.iter().map(TreePart::to_value).collect();
                ("parts", Value::Arr(items))
            }
        }
    }

    /// The SHA-256 of the canonical JSON of the entries, or of the parts. As those have digests
    /// themselves, it covers all that is in the folder.
    pub fn digest(&self) -> Result<String, TreeError> {
        Ok(sha256_hex(canonicalize(&self.items().1)?))
    }

    /// The record to store.
    pub fn to_value(&self) -> Value {
        let (name, items) = self.items();
        let fields = [("type".to_owned(), text("tree")), (name.to_owned(), items)];
        Value::Obj(fields.into())
    }

    /// Where the record is, and its digest.
    pub fn reference(&self) -> Result<TreeRef, TreeError> {
        let value = self.to_value();
        let map = value.as_obj().cloned().unwrap_or_default();
        Ok(TreeRef {
            oid: compute_oid("tree", &map)?,
            digest: self.digest()?,
        })
    }
}

/// The records of a folder with these names, in whatever order they are given.
pub fn build_tree(mut entries: Vec<TreeEntry>) -> Result<BuiltTree, TreeError> {
    entries.iter().try_for_each(TreeEntry::check)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(twice) = entries.windows(2).find(|two| two[0].name == two[1].name) {
        return invalid(format!("the name {:?} is there twice", twice[0].name));
    }
    let hashed = entries.into_iter().map(|e| (sha256_hex(&e.name), e));
    let mut records = BTreeMap::new();
    let root = build_part(hashed.collect(), 0, &mut records)?;
    Ok(BuiltTree { root, records })
}

/// Build the record of `entries`, each with the hash of its name, of which the first `depth`
/// digits are the same.
fn build_part(
    entries: Vec<(String, TreeEntry)>,
    depth: usize,
    records: &mut BTreeMap<String, Value>,
) -> Result<TreeRef, TreeError> {
    let tree = if entries.len() <= MOST_ENTRIES {
        Tree::Entries(entries.into_iter().map(|(_, entry)| entry).collect())
    } else if depth == DEEPEST {
        return invalid("split too often");
    } else {
        let mut slots: BTreeMap<char, Vec<_>> = BTreeMap::new();
        for (hash, entry) in entries {
            let slot = char::from(hash.as_bytes()[depth]);
            slots.entry(slot).or_default().push((hash, entry));
        }
        let mut parts = Vec::with_capacity(slots.len());
        for (slot, entries) in slots {
            let count = entries.len() as u64;
            let TreeRef { oid, digest } = build_part(entries, depth + 1, records)?;
            parts.push(TreePart {
                slot,
                oid,
                digest,
                count,
            });
        }
        Tree::Parts(parts)
    };
    let root = tree.reference()?;
    records.insert(root.oid.clone(), tree.to_value());
    Ok(root)
}

/// The trees that were found to be in order, with how many names each has. Where a tree was found
/// is part of it: elsewhere the same record may be wrong.
#[derive(Debug, Clone, Default)]
pub struct CheckedTrees(HashMap<(TreeRef, String), u64>);

/// A tree to look at.
struct Wanted {
    tree: TreeRef,
    /// The digits that the hashes of the names in it begin with; empty for a folder.
    prefix: String,
    /// How many names it is said to have.
    count: Option<u64>,
    /// Whether it may be empty, which only the topmost folder may.
    may_be_empty: bool,
}

impl Wanted {
    fn check_count(&self, count: u64) -> Result<(), TreeError> {
        let oid = &self.tree.oid;
        if self.count.is_some_and(|said| said != count) {
            return invalid(format!("{oid} has another count than it is said to have"));
        }
        match count == 0 && !self.may_be_empty {
            true => invalid(format!("{oid} is an empty folder")),
            false => Ok(()),
        }
    }
}

/// The record at `wanted`, if it is what is wanted there.
fn read_at(
    wanted: &Wanted,
    read: &mut impl FnMut(&str) -> Result<Option<Value>, TreeError>,
) -> Result<Tree, TreeError> {
    let TreeRef { oid, .. } = &wanted.tree;
    let value = read(oid)?.ok_or_else(|| TreeError::Missing(oid.clone()))?;
    let tree = Tree::from_value(&value)?;
    // Whatever is written in it as its oid.
    if tree.reference()? != wanted.tree {
        return invalid(format!("{oid} has other content"));
    }
    wanted.check_count(tree.count())?;
    match &tree {
        Tree::Entries(entries) if !wanted.prefix.is_empty() => {
            let is_here = |e: &TreeEntry| sha256_hex(&e.name).starts_with(&wanted.prefix);
            if let Some(entry) = entries.iter().find(|e| !is_here(e)) {
                let name = &entry.name;
                return invalid(format!("{name:?} is in the wrong part"));
            }
        }
        Tree::Parts(_) if wanted.prefix.len() >= DEEPEST => return invalid("split too often"),
        _ => {}
    }
    Ok(tree)
}

fn part_of(prefix: &str, part: &TreePart) -> Wanted {
    Wanted {
        tree: TreeRef {
            oid: part.oid.clone(),
            digest: part.digest.clone(),
        },
        prefix: format!("{prefix}{}", part.slot),
        count: Some(part.count),
        may_be_empty: false,
    }
}

/// Check the topmost folder `root` and all folders in it. `read` gives the record with an oid.
/// What is in `checked` is not read again; what this finds in order is added if all of it is.
///
/// The content of files and links is not looked at.
pub fn check_tree(
    root: &TreeRef,
    checked: &mut CheckedTrees,
    mut read: impl FnMut(&str) -> Result<Option<Value>, TreeError>,
) -> Result<(), TreeError> {
    let mut found = HashMap::new();
    let mut left = vec![Wanted {
        tree: root.clone(),
        prefix: String::new(),
        count: None,
        may_be_empty: true,
    }];
    while let Some(wanted) = left.pop() {
        let at = (wanted.tree.clone(), wanted.prefix.clone());
        if let Some(count) = checked.0.get(&at).or_else(|| found.get(&at)) {
            wanted.check_count(*count)?;
            continue;
        }
        let tree = read_at(&wanted, &mut read)?;
        found.insert(at, tree.count());
        match tree {
            Tree::Entries(entries) => {
                let folders = entries.into_iter().filter(|e| e.kind == EntryKind::Dir);
                left.extend(folders.map(|e| Wanted {
                    tree: TreeRef {
                        oid: e.oid,
                        digest: e.digest,
                    },
                    prefix: String::new(),
                    count: None,
                    may_be_empty: false,
                }));
            }
            Tree::Parts(parts) => {
                left.extend(parts.iter().map(|part| part_of(&wanted.prefix, part)));
            }
        }
    }
    checked.0.extend(found);
    Ok(())
}

/// All names of the folder `folder`, in order, however it is split. The folders in it are not
/// looked at. `read` gives the record with an oid.
pub fn read_folder(
    folder: &TreeRef,
    mut read: impl FnMut(&str) -> Result<Option<Value>, TreeError>,
) -> Result<Vec<TreeEntry>, TreeError> {
    let mut all = Vec::new();
    let mut left = vec![Wanted {
        tree: folder.clone(),
        prefix: String::new(),
        count: None,
        may_be_empty: true,
    }];
    while let Some(wanted) = left.pop() {
        match read_at(&wanted, &mut read)? {
            Tree::Entries(entries) => all.extend(entries),
            Tree::Parts(parts) => {
                left.extend(parts.iter().map(|part| part_of(&wanted.prefix, part)));
            }
        }
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

/// One name in two folders, as each of them has it.
pub type Differing = (Option<TreeEntry>, Option<TreeEntry>);

/// The names that the folders `a` and `b` do not have alike, in order. No folder is as one
/// without names. The folders in them are not looked at. `read` gives the record with an oid; it is
/// not asked for the parts that both have.
pub fn differing_names(
    a: Option<&TreeRef>,
    b: Option<&TreeRef>,
    mut read: impl FnMut(&str) -> Result<Option<Value>, TreeError>,
) -> Result<Vec<Differing>, TreeError> {
    let whole = |folder: &TreeRef| Wanted {
        tree: folder.clone(),
        prefix: String::new(),
        count: None,
        may_be_empty: true,
    };
    let mut names: BTreeMap<String, Differing> = BTreeMap::new();
    let mut left = vec![(a.map(whole), b.map(whole))];
    while let Some((a, b)) = left.pop() {
        // Both are at the same place, so what is right there on one side is on the other.
        if let (Some(a), Some(b)) = (&a, &b)
            && a.tree == b.tree
            && a.count == b.count
        {
            continue;
        }
        let mut read = |wanted: &Option<Wanted>| match wanted {
            Some(wanted) => read_at(wanted, &mut read).map(Some),
            None => Ok(None),
        };
        let (in_a, in_b) = (read(&a)?, read(&b)?);
        let prefix = a.or(b).map(|wanted| wanted.prefix).unwrap_or_default();
        let mut parts: BTreeMap<char, (Option<Wanted>, Option<Wanted>)> = BTreeMap::new();
        match in_a {
            Some(Tree::Entries(entries)) => {
                for entry in entries {
                    let name = entry.name.clone();
                    names.entry(name).or_default().0 = Some(entry);
                }
            }
            Some(Tree::Parts(all)) => {
                for part in &all {
                    parts.entry(part.slot).or_default().0 = Some(part_of(&prefix, part));
                }
            }
            None => {}
        }
        match in_b {
            Some(Tree::Entries(entries)) => {
                for entry in entries {
                    let name = entry.name.clone();
                    names.entry(name).or_default().1 = Some(entry);
                }
            }
            Some(Tree::Parts(all)) => {
                for part in &all {
                    parts.entry(part.slot).or_default().1 = Some(part_of(&prefix, part));
                }
            }
            None => {}
        }
        left.extend(parts.into_values());
    }
    Ok(names.into_values().filter(|(a, b)| a != b).collect())
}
