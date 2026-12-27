//! Whether the lines that edits of a protected head wrote are still there.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use avcs_objects::{Oids, Operation, OperationKind, OperationStatus};
use avcs_reducer::merge3::{diff_hunks, diff_size};
use avcs_reducer::{Reduction, SynthBlob};

use crate::RepoError;
use crate::blame_lines::MAX_DIFF;
use crate::read::{Contents, Source};

/// The edits of files where not all of them were built on each other, also those that others
/// replaced since, and what else was put there. None that was rejected.
#[derive(Debug, Clone, Default)]
pub(crate) struct Edits {
    files: Vec<Edited>,
    /// What each operation was built on. Nothing if there are no `files`.
    deps: HashMap<String, Oids>,
}

/// A file, under all names it had.
#[derive(Debug, Clone, Default)]
struct Edited {
    paths: BTreeSet<String>,
    edits: Vec<Edit>,
}

#[derive(Debug, Clone)]
struct Edit {
    op: String,
    base: Option<String>,
    blob: Option<String>,
    /// It put the file there, whatever it held before.
    whole: bool,
}

impl Edits {
    pub fn of(ops: &[Operation], now: &Reduction) -> Self {
        use OperationStatus::{Accepted, Superseded};
        let oid = |op: &Operation| op.oid.clone().unwrap_or_default();
        let there = |op: &&Operation| {
            let status = now.statuses.get(op.oid.as_deref().unwrap_or_default());
            matches!(status, Some(Accepted | Superseded))
        };
        let path = |op: &Operation, path: &Option<String>| {
            path.clone()
                .unwrap_or_else(|| op.target.entity_id.to_string())
        };
        let mut edits: HashMap<String, Vec<&Operation>> = HashMap::new();
        let mut names: Vec<[String; 2]> = Vec::new();
        for op in ops.iter().filter(there) {
            match op.body.kind {
                OperationKind::EditFile | OperationKind::PutFile => {
                    edits.entry(path(op, &op.body.path)).or_default().push(op);
                }
                OperationKind::RenameFile => {
                    names.push([path(op, &op.body.from_path), path(op, &op.body.path)]);
                }
                _ => {}
            }
        }
        let is_edit = |op: &&Operation| op.body.kind == OperationKind::EditFile;
        if !edits.values().flatten().any(is_edit) {
            return Self::default();
        }
        let mut files: Vec<Edited> = Vec::new();
        for paths in named_alike(edits.keys().cloned(), names) {
            let of = paths.iter().filter_map(|path| edits.get(path)).flatten();
            let of: Vec<&Operation> = of.copied().collect();
            let below: HashSet<&String> = of.iter().flat_map(|op| op.causal_deps.iter()).collect();
            let last = of.iter().filter(|op| !below.contains(&oid(op)));
            if last.take(2).count() < 2 || !of.iter().any(is_edit) {
                continue;
            }
            let edits = of.into_iter().map(|op| Edit {
                op: oid(op),
                base: op.body.base_blob_oid.clone(),
                blob: op.body.blob_oid.clone(),
                whole: !is_edit(&op),
            });
            files.push(Edited {
                paths,
                edits: edits.collect(),
            });
        }
        let deps = match files.is_empty() {
            true => HashMap::new(),
            false => {
                let deps = ops.iter().map(|op| (oid(op), op.causal_deps.clone()));
                deps.collect()
            }
        };
        Self { files, deps }
    }

    /// Whether an edit of the operations `head` may have lost lines to another one.
    pub fn may_lose(&self, head: &HashSet<String>) -> bool {
        self.files.iter().any(|file| file.is_of(head))
    }

    /// The edits among `head` whose lines the files had `before`, but do not have `now`, as others
    /// have changed the same lines that were not built on them. Those for which that takes too long
    /// or too much memory to find out are taken for it.
    pub fn outdone(
        &self,
        store: Source,
        head: &HashSet<String>,
        [before, now]: [&Reduction; 2],
    ) -> Result<HashSet<String>, RepoError> {
        let mut outdone = HashSet::new();
        let mut above: Option<HashMap<&str, Vec<&str>>> = None;
        let mut left = WORK;
        for file in self.files.iter().filter(|file| file.is_of(head)) {
            store.go_on()?;
            let held = |r: &Reduction| -> Vec<String> {
                let blobs = file.paths.iter().filter_map(|path| r.tree.get(path));
                blobs.cloned().collect()
            };
            let (was, is) = (held(before), held(now));
            // Without a file there are no lines to contend for: whoever took it away did so with an
            // operation that replaces the others.
            if was == is || was.is_empty() || is.is_empty() {
                continue;
            }
            let mut look = Look {
                store,
                contents: Contents::default(),
                trees: [before, now],
                texts: HashMap::new(),
                changes: HashMap::new(),
                left: &mut left,
            };
            let own = file
                .edits
                .iter()
                .filter(|e| !e.whole && head.contains(&e.op));
            for edit in own {
                let above = above.get_or_insert_with(|| self.above());
                if look.is_outdone(edit, file, above, [&was, &is])? != Some(false) {
                    outdone.insert(edit.op.clone());
                }
            }
        }
        Ok(outdone)
    }

    /// What was built on each operation.
    fn above(&self) -> HashMap<&str, Vec<&str>> {
        let mut above: HashMap<&str, Vec<&str>> = HashMap::new();
        for (op, deps) in &self.deps {
            for dep in deps.iter() {
                above.entry(dep).or_default().push(op);
            }
        }
        above
    }
}

impl Edited {
    /// Whether some of the edits are among `head`. Those of the head can lose to each other as well.
    fn is_of(&self, head: &HashSet<String>) -> bool {
        self.edits.iter().any(|e| !e.whole && head.contains(&e.op))
    }
}

/// `paths`, those together that are names of one file: `names` are what files were called before and
/// after.
fn named_alike(
    paths: impl Iterator<Item = String>,
    names: Vec<[String; 2]>,
) -> Vec<BTreeSet<String>> {
    let mut also: HashMap<String, Vec<String>> = HashMap::new();
    for [from, to] in names {
        also.entry(from.clone()).or_default().push(to.clone());
        also.entry(to).or_default().push(from);
    }
    let mut paths: Vec<String> = paths.collect();
    paths.sort();
    let mut seen: HashSet<String> = HashSet::new();
    let mut all = Vec::new();
    for path in paths {
        let mut alike = BTreeSet::new();
        let mut todo = vec![path];
        while let Some(path) = todo.pop() {
            if seen.insert(path.clone()) {
                todo.extend(also.get(&path).into_iter().flatten().cloned());
                alike.insert(path);
            }
        }
        if !alike.is_empty() {
            all.push(alike);
        }
    }
    all
}

/// How much work it is at most to compare contents: about so many steps.
const WORK: u64 = 2_000_000_000;

/// Lines of a base that were replaced, and where what is there instead is in the other content.
struct Change {
    base: Range<usize>,
    new: Range<usize>,
}

impl Change {
    /// Whether it is one of the lines `span` of the base, or next to it where nothing is replaced.
    fn touches(&self, span: &Range<usize>) -> bool {
        match self.base.is_empty() || span.is_empty() {
            true => self.base.start <= span.end && span.start <= self.base.end,
            false => self.base.start < span.end && span.start < self.base.end,
        }
    }
}

/// Compares the contents of one file.
struct Look<'a> {
    store: Source<'a>,
    contents: Contents,
    trees: [&'a Reduction; 2],
    texts: HashMap<String, Rc<Vec<String>>>,
    changes: HashMap<[String; 2], Rc<Vec<Change>>>,
    left: &'a mut u64,
}

impl Look<'_> {
    /// Whether some lines that `edit` wrote were in one of `was` and are in none of `is`, because of
    /// an edit of the `file` that was not built on it. `above` is what was built on what. Nothing if
    /// that is too much to compare.
    fn is_outdone(
        &mut self,
        edit: &Edit,
        file: &Edited,
        above: &HashMap<&str, Vec<&str>>,
        [was, is]: [&[String]; 2],
    ) -> Result<Option<bool>, RepoError> {
        let base = edit.base.clone().unwrap_or_default();
        let blob = edit.blob.clone().unwrap_or_default();
        let Some(own) = self.changes(&base, &blob)? else {
            return Ok(None);
        };
        let mut after: Option<HashSet<&str>> = None;
        for change in own.iter() {
            let wrote = self.text(&blob)?[change.new.clone()].to_vec();
            let mut had = Vec::new();
            for held in was {
                let Some(lines) = self.at(&base, held, &change.base)? else {
                    return Ok(None);
                };
                had.extend(lines.filter(|lines| contains(lines, &wrote)));
            }
            if had.is_empty() {
                continue;
            }
            let mut has = Vec::new();
            for held in is {
                match self.at(&base, held, &change.base)? {
                    None => return Ok(None),
                    Some(lines) => has.push(lines),
                }
            }
            // The same as before, or exactly what the edit says.
            let stays = |lines: &Option<Vec<String>>| {
                let lines = lines.as_ref();
                lines.is_some_and(|lines| *lines == wrote || had.contains(lines))
            };
            if has.iter().any(stays) {
                continue;
            }
            let after = match &after {
                Some(after) => after,
                None => {
                    let Some(found) = self.built_on(&edit.op, above)? else {
                        return Ok(None);
                    };
                    after.insert(found)
                }
            };
            // What others wrote there, and what is written there by whoever knew of the edit.
            let (mut others, mut later) = (HashSet::new(), HashSet::new());
            // Whether the latter took it back.
            let mut back = false;
            let mut seen = HashSet::new();
            for other in file.edits.iter().filter(|e| e.op != edit.op) {
                let is_later = after.contains(other.op.as_str());
                let blob = other.blob.clone().unwrap_or_default();
                if !seen.insert((blob.clone(), is_later)) {
                    continue;
                }
                match self.at(&base, &blob, &change.base)? {
                    None => return Ok(None),
                    Some(Some(lines)) if lines != wrote => {
                        let of = if is_later { &mut later } else { &mut others };
                        of.insert(lines);
                    }
                    Some(None) => back |= is_later,
                    Some(_) => {}
                }
            }
            let is_lost = |lines: &Option<Vec<String>>| {
                let Some(lines) = lines else {
                    return !back;
                };
                let theirs = |other: &&Vec<String>| {
                    !other.is_empty() && contains(lines, other) && !contains(&wrote, other)
                };
                if others.iter().any(|other| theirs(&other)) {
                    return !later.contains(lines);
                }
                let known =
                    contains(lines, &wrote) && !(wrote.is_empty() && others.contains(lines));
                !known && !later.iter().any(|l| contains(lines, l))
            };
            if has.iter().all(is_lost) {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    /// What was built on `op`, in any number of steps.
    fn built_on<'s>(
        &mut self,
        op: &str,
        above: &HashMap<&'s str, Vec<&'s str>>,
    ) -> Result<Option<HashSet<&'s str>>, RepoError> {
        let mut found = HashSet::new();
        let mut todo: Vec<&str> = above.get(op).into_iter().flatten().copied().collect();
        self.store.go_on()?;
        while let Some(op) = todo.pop() {
            if found.insert(op) {
                let next = above.get(op).map_or(&[][..], Vec::as_slice);
                if !self.spend(64 * (1 + next.len() as u64)) {
                    return Ok(None);
                }
                todo.extend(next);
            }
        }
        Ok(Some(found))
    }

    /// What `blob` has in place of the lines `span` of `base` and of those next to them that it
    /// changed together with them. The inner one is `None` if it changed none of them, the outer one
    /// if that is too much to compare.
    fn at(
        &mut self,
        base: &str,
        blob: &str,
        span: &Range<usize>,
    ) -> Result<Option<Option<Vec<String>>>, RepoError> {
        let Some(changes) = self.changes(base, blob)? else {
            return Ok(None);
        };
        let mut touching = changes.iter().filter(|c| c.touches(span));
        let Some(first) = touching.next() else {
            return Ok(Some(None));
        };
        let last = touching.next_back().unwrap_or(first);
        let start = first.new.start - first.base.start.saturating_sub(span.start);
        let end = last.new.end + span.end.saturating_sub(last.base.end);
        let text = self.text(blob)?;
        if !self.spend((end - start) as u64) {
            return Ok(None);
        }
        Ok(Some(Some(text[start..end].to_vec())))
    }

    /// What `blob` changed of `base`. Nothing if that is too much work or takes more than [`MAX_DIFF`].
    fn changes(&mut self, base: &str, blob: &str) -> Result<Option<Rc<Vec<Change>>>, RepoError> {
        let key = [base, blob].map(str::to_owned);
        if let Some(known) = self.changes.get(&key) {
            return Ok(Some(known.clone()));
        }
        self.store.go_on()?;
        let (a, b) = (self.text(base)?, self.text(blob)?);
        let (n, m) = (a.len() as u64, b.len() as u64);
        if !self.spend(n * m / 64 + 8 * (n + m) + 1_000) {
            return Ok(None);
        }
        // Before anything is taken for it.
        if diff_size(a.iter().map(String::as_str), b.iter().map(String::as_str)) > MAX_DIFF {
            return Ok(None);
        }
        let [a, b] = [&a, &b].map(|t| t.iter().map(String::as_str).collect::<Vec<_>>());
        let (mut at, mut from) = (0, 0);
        let changes = diff_hunks(&a, &b).into_iter().map(|h| {
            let start = at + (h.start - from);
            (at, from) = (start + h.lines.len(), h.end);
            Change {
                base: h.start..h.end,
                new: start..at,
            }
        });
        let changes = Rc::new(changes.collect::<Vec<_>>());
        self.changes.insert(key, changes.clone());
        Ok(Some(changes))
    }

    /// The lines of `blob`, or all of it as one if it is not compared by line.
    fn text(&mut self, blob: &str) -> Result<Rc<Vec<String>>, RepoError> {
        if let Some(known) = self.texts.get(blob) {
            return Ok(known.clone());
        }
        let left = self.trees.iter().find_map(|r| r.synth_blobs.get(blob));
        let read;
        let bytes: &[u8] = match left {
            Some(SynthBlob::Merged(merged)) => merged,
            None if blob.is_empty() => &[],
            _ => {
                let stored = match left {
                    Some(SynthBlob::Same(stored)) => stored,
                    _ => blob,
                };
                read = self.contents.content(self.store, stored)?;
                &read
            }
        };
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<String> = match text.contains('\0') {
            true => vec![text.into_owned()],
            false => text.split('\n').map(str::to_owned).collect(),
        };
        let lines = Rc::new(lines);
        self.texts.insert(blob.to_owned(), lines.clone());
        Ok(lines)
    }

    /// Whether there is that much work left, which is done then.
    fn spend(&mut self, work: u64) -> bool {
        let left = self.left.checked_sub(work);
        *self.left = left.unwrap_or(0);
        left.is_some()
    }
}

/// Whether `part` is somewhere in `lines`, in one piece.
fn contains(lines: &[String], part: &[String]) -> bool {
    part.is_empty() || lines.windows(part.len()).any(|some| some == part)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finalize::common::Repo;
    use crate::{FoldOptions, fold_view};

    /// Lines are lost also if nobody else changed exactly those: here whoever built on them lost.
    #[test]
    fn lines_are_lost_whoever_took_their_place() {
        let r = Repo::new();
        let text = |lines: &[&str]| r.blob(&lines.join("\n"));
        let base = text(&["0", "1", "2", "3", "4", "5"]);
        let edit = |op: &str, blob: &str| Edit {
            op: op.to_owned(),
            base: Some(base.clone()),
            blob: Some(blob.to_owned()),
            whole: false,
        };
        let own = edit("own", &text(&["own", "0", "1", "2", "3", "4", "5"]));
        let next = Edit {
            base: own.blob.clone(),
            ..edit("next", &text(&["own", "1", "2", "3", "4", "5"]))
        };
        let other = edit("other", &text(&["0", "x", "2", "x", "4", "5"]));
        let file = Edited {
            paths: BTreeSet::from(["a".to_owned()]),
            edits: vec![own, next, other],
        };
        let deps = |of: &[&str]| -> Oids { serde_json::from_value(of.into()).unwrap() };
        let edits = Edits {
            files: vec![file],
            deps: [
                ("own", deps(&[])),
                ("next", deps(&["own"])),
                ("other", deps(&[])),
            ]
            .map(|(op, deps)| (op.to_owned(), deps))
            .into(),
        };
        let options = FoldOptions::default();
        let holding = |lines: &[&str]| {
            let mut r = fold_view(&r.store, "main", &options).unwrap().reduction;
            r.tree.insert("a".to_owned(), text(lines));
            r
        };
        let before = holding(&["own", "0", "x", "2", "x", "4", "5"]);
        let head = HashSet::from(["own".to_owned()]);
        for (now, lost) in [
            (&["x", "y", "x", "4", "5"][..], true),
            (&["own", "y", "x", "4", "5"], false),
        ] {
            let now = holding(now);
            let store = Source::new(&r.store);
            let outdone = edits.outdone(store, &head, [&before, &now]).unwrap();
            assert_eq!(outdone.contains("own"), lost, "{outdone:?}");
        }
    }
    /// Up to as many lines as a merge compares, the answer is about the lines. Of longer files, an
    /// edit that is still there may be taken for a lost one, but never the other way round.
    #[test]
    fn lost_lines_of_long_files_are_never_taken_for_kept() {
        // Up to there all are compared, and from the last one on it was too much work before too.
        for (count, compared) in [
            (1_000, true),
            (50_000, true),
            (60_000, false),
            (360_000, false),
        ] {
            let r = Repo::new();
            let text = |second: &str, last: &str| {
                let mut text = format!("first\n{second}\n");
                text.extend((3..count).map(|i| format!("{i:x}\n")));
                r.blob(&(text + last))
            };
            let base = text("two", "end");
            let [own, other] = ["own", "other"].map(|op| Edit {
                op: op.to_owned(),
                base: Some(base.clone()),
                blob: Some(text(op, "end")),
                whole: false,
            });
            let file = Edited {
                paths: BTreeSet::from(["a".to_owned()]),
                edits: vec![own, other],
            };
            let edits = Edits {
                files: vec![file],
                deps: ["own", "other"]
                    .map(|op| (op.to_owned(), Oids::default()))
                    .into(),
            };
            let empty = fold_view(&r.store, "main", &FoldOptions::default());
            let empty = empty.unwrap().reduction;
            let holding = |blob: String| {
                let mut r = empty.clone();
                r.tree.insert("a".to_owned(), blob);
                r
            };
            let before = holding(text("own", "end"));
            let head = HashSet::from(["own".to_owned()]);
            for (now, lost) in [
                (text("own", "next"), false),
                (text("other", "end"), true),
                (text("other", "next"), true),
            ] {
                let trees = [&before, &holding(now)];
                let outdone = edits.outdone(Source::new(&r.store), &head, trees).unwrap();
                assert_eq!(outdone.contains("own"), lost || !compared, "{count} {lost}");
            }
        }
    }
}
