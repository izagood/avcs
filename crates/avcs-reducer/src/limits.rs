//! How much work one reduction may take on.
//!
//! A reduction that goes over fails as a whole. Returning part of a tree, or merging some
//! other way, would let replicas that hold the same operations disagree.

use std::cell::Cell;
use std::collections::HashMap;

use avcs_core::bytes::is_binary;
use avcs_objects::{Operation, OperationKind};
use serde::Serialize;

use crate::graph::Graph;
use crate::merge3::MAX_LINES;
use crate::reducer::{ReduceError, ReduceInput, keys_of};

/// What a reduction had too much of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// Operations.
    Operations,
    /// Concurrent edits of one file.
    ConcurrentEdits,
    /// Lines in all the contents that are merged or compared, each counted once.
    TotalLines,
    /// Lines of one file times its concurrent edits.
    LinesTimesEdits,
    /// Lines compared, over all comparisons. Each counts the lines of both files, 16 for itself
    /// and one for every 256 pairs of lines.
    ComparedLines,
    /// Bytes of merged files held at one time. Also of the three texts that go into one merge: the
    /// base, the edit and the current file, checked before merging them. The size is
    /// also checked before comparing an edit from before.
    MergedBytes,
    /// Bytes of the contents read to apply edits, as text, counted each time.
    ReadBytes,
    /// Bytes of the contents of files with concurrent edits, as the text a conflict may quote,
    /// and of the lists of who changed what.
    ConflictBytes,
    /// Bytes that what is read of a view takes up in memory, all together: its operations, what was
    /// said about them, and the contents that they name. The reduction itself does not count them;
    /// whoever reads them does.
    ObjectBytes,
    /// Edits looked at to settle lines that a later one changes too, counted for each place.
    SettledEdits,
    /// Names of operations that others were built on, counted for each that names them.
    CausalDeps,
    /// Bytes of the table that tells what each operation was built on, however indirectly.
    /// Operations that name the same others share a row.
    AncestorBytes,
    /// Bytes of that table read to fill it in.
    MergedAncestorBytes,
}

impl Limit {
    /// The name shown to people and sent to clients.
    pub fn name(self) -> &'static str {
        match self {
            Limit::Operations => "operations",
            Limit::ConcurrentEdits => "concurrent_edits",
            Limit::TotalLines => "total_lines",
            Limit::LinesTimesEdits => "lines_times_edits",
            Limit::ComparedLines => "compared_lines",
            Limit::MergedBytes => "merged_bytes",
            Limit::ReadBytes => "read_bytes",
            Limit::ConflictBytes => "conflict_bytes",
            Limit::ObjectBytes => "object_bytes",
            Limit::SettledEdits => "settled_edits",
            Limit::CausalDeps => "causal_deps",
            Limit::AncestorBytes => "ancestor_bytes",
            Limit::MergedAncestorBytes => "merged_ancestor_bytes",
        }
    }

    /// The most that is allowed.
    pub const fn max(self) -> u64 {
        match self {
            Limit::Operations => 60_000,
            Limit::ConcurrentEdits => 200,
            Limit::TotalLines => 100_000_000,
            Limit::LinesTimesEdits => 500_000,
            Limit::ComparedLines => 75_000_000,
            Limit::MergedBytes => 256 << 20,
            Limit::ReadBytes => 5 << 28,
            Limit::ConflictBytes => 256 << 20,
            Limit::ObjectBytes => 3 << 29,
            Limit::SettledEdits => 100_000_000,
            Limit::CausalDeps => 40_000_000,
            Limit::AncestorBytes => 512 << 20,
            Limit::MergedAncestorBytes => 64 << 30,
        }
    }
}

/// How much a reduction, or a part of it, takes of what is limited.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    /// See [`Limit::TotalLines`].
    pub total_lines: u64,
    /// See [`Limit::ComparedLines`].
    pub compared_lines: u64,
    /// See [`Limit::ReadBytes`].
    pub read_bytes: u64,
    /// See [`Limit::SettledEdits`].
    pub settled_edits: u64,
    /// See [`Limit::ConflictBytes`].
    pub conflict_bytes: u64,
    /// The most bytes of merged files that were held; see [`Limit::MergedBytes`].
    pub held_bytes: u64,
    /// The most bytes that went into one merge; see [`Limit::MergedBytes`]. Parts do not add up.
    pub merging_bytes: u64,
    /// The most concurrent edits of one file.
    pub concurrent_edits: u64,
    /// The most lines of one file times its concurrent edits.
    pub lines_times_edits: u64,
}

impl Cost {
    /// Those that add up over the parts of a reduction.
    pub(crate) const SUMS: [Limit; 6] = [
        Limit::TotalLines,
        Limit::ComparedLines,
        Limit::ReadBytes,
        Limit::SettledEdits,
        Limit::ConflictBytes,
        Limit::MergedBytes,
    ];

    /// One of [`Self::SUMS`].
    pub(crate) fn sum(&mut self, limit: Limit) -> &mut u64 {
        match limit {
            Limit::TotalLines => &mut self.total_lines,
            Limit::ComparedLines => &mut self.compared_lines,
            Limit::ReadBytes => &mut self.read_bytes,
            Limit::SettledEdits => &mut self.settled_edits,
            Limit::ConflictBytes => &mut self.conflict_bytes,
            _ => &mut self.held_bytes,
        }
    }

    pub(crate) fn get(mut self, limit: Limit) -> u64 {
        *self.sum(limit)
    }

    /// What this and another part take together.
    pub(crate) fn and(mut self, mut other: Self) -> Self {
        for limit in Self::SUMS {
            let sum = self.sum(limit);
            *sum = sum.saturating_add(*other.sum(limit));
        }
        self.merging_bytes = self.merging_bytes.max(other.merging_bytes);
        self.concurrent_edits = self.concurrent_edits.max(other.concurrent_edits);
        self.lines_times_edits = self.lines_times_edits.max(other.lines_times_edits);
        self
    }

    /// What is left of this once `other` is taken away, of what adds up.
    pub(crate) fn less(mut self, mut other: Self) -> Self {
        for limit in Self::SUMS {
            let sum = self.sum(limit);
            *sum = sum.saturating_sub(*other.sum(limit));
        }
        self
    }

    /// The lesser of both, of what adds up.
    pub(crate) fn at_most(mut self, mut other: Self) -> Self {
        for limit in Self::SUMS {
            let sum = self.sum(limit);
            *sum = (*sum).min(*other.sum(limit));
        }
        self
    }

    /// The first limit, of those that add up, of which this is more than `most`.
    pub(crate) fn exceeds(self, most: Self) -> Option<Limit> {
        let mut limits = Self::SUMS.into_iter();
        limits.find(|&l| self.get(l) > most.get(l))
    }
}

/// What comparing files of `a` and `b` lines counts for.
pub(crate) fn comparison(a: u64, b: u64) -> u64 {
    a.saturating_mul(b) / 256 + a + b + 16
}

/// The limits of one reduction, and what it has used of those that show only on the way.
pub(crate) struct Meter<'a> {
    max: &'a dyn Fn(Limit) -> u64,
    /// Whether to give up; see [`materialize_until`](crate::materialize_until).
    stop: &'a dyn Fn() -> bool,
    compared: Cell<u64>,
    read: Cell<u64>,
    quoted: Cell<u64>,
    settled: Cell<u64>,
    split: Cell<u64>,
    held: Cell<u64>,
    merging: Cell<u64>,
    edits: Cell<u64>,
    lines_times_edits: Cell<u64>,
    /// What the part at hand may use of what adds up, if that is not all.
    share: Cell<Option<Cost>>,
    /// The number of the part at hand.
    part: Cell<u32>,
}

/// What it takes to read a content as text, where whatever is not UTF-8 is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextShape {
    /// The bytes of the text.
    pub bytes: u64,
    /// Nothing has to be replaced. The size does not tell: a replacement can be as long as what
    /// it stands for.
    pub utf8: bool,
}

impl TextShape {
    pub const EMPTY: Self = Self::utf8(0);

    /// The shape of `bytes` bytes of UTF-8.
    pub const fn utf8(bytes: u64) -> Self {
        Self { bytes, utf8: true }
    }

    pub fn of(content: &[u8]) -> Self {
        if std::str::from_utf8(content).is_ok() {
            return Self::utf8(content.len() as u64);
        }
        let replacement = char::REPLACEMENT_CHARACTER.len_utf8();
        let len = |c: std::str::Utf8Chunk| {
            let replaced = if c.invalid().is_empty() {
                0
            } else {
                replacement
            };
            c.valid().len() + replaced
        };
        Self {
            bytes: content.utf8_chunks().map(|c| len(c) as u64).sum(),
            utf8: false,
        }
    }
}

/// What the limits need to know about a content.
#[derive(Debug, Clone)]
pub(crate) struct Shape {
    pub lines: usize,
    pub text: TextShape,
    /// It can be merged by line: it is text, and not too long.
    pub mergeable: bool,
    /// It is not text, going by how it begins.
    pub binary: bool,
    /// The last part of the reduction in which its lines were counted; see [`Meter::split`].
    split: Cell<u32>,
}

impl Shape {
    fn of(content: &[u8]) -> Self {
        let lines = 1 + content.iter().filter(|b| **b == b'\n').count();
        Self {
            lines,
            text: TextShape::of(content),
            mergeable: lines <= MAX_LINES && !content.contains(&0),
            binary: is_binary(content),
            split: Cell::new(0),
        }
    }
}

/// The shapes of the contents that operations name, each looked at once.
pub(crate) struct Shapes<'a>(HashMap<&'a str, Shape>);

impl<'a> Shapes<'a> {
    pub fn new(input: &ReduceInput<'a>, meter: &Meter) -> Result<Self, ReduceError> {
        let mut shapes = HashMap::new();
        for op in input.ops {
            meter.go_on()?;
            for oid in [&op.body.blob_oid, &op.body.base_blob_oid]
                .into_iter()
                .flatten()
            {
                if let Some(content) = input.blobs.get(oid) {
                    shapes
                        .entry(oid.as_str())
                        .or_insert_with(|| Shape::of(content));
                }
            }
        }
        Ok(Self(shapes))
    }

    /// The shape of a content; a missing one reads as empty.
    pub fn get(&self, oid: Option<&str>) -> Shape {
        let known = oid.and_then(|o| self.0.get(o));
        known.cloned().unwrap_or_else(|| Shape::of(&[]))
    }
}

impl<'a> Meter<'a> {
    pub fn new(max: &'a dyn Fn(Limit) -> u64, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            max,
            stop,
            compared: Cell::new(0),
            read: Cell::new(0),
            quoted: Cell::new(0),
            settled: Cell::new(0),
            split: Cell::new(0),
            held: Cell::new(0),
            merging: Cell::new(0),
            edits: Cell::new(0),
            lines_times_edits: Cell::new(0),
            share: Cell::new(None),
            part: Cell::new(1),
        }
    }

    /// Start to count from nothing, for a part of the reduction that may use `share` of what adds
    /// up.
    pub fn begin(&self, share: Cost) {
        let counts = [
            &self.compared,
            &self.read,
            &self.quoted,
            &self.settled,
            &self.split,
            &self.held,
            &self.merging,
            &self.edits,
            &self.lines_times_edits,
        ];
        counts.into_iter().for_each(|c| c.set(0));
        self.share.set(Some(share));
        self.part.set(self.part.get() + 1);
    }

    /// What was used since [`Self::begin`].
    pub fn used(&self) -> Cost {
        Cost {
            total_lines: self.split.get(),
            compared_lines: self.compared.get(),
            read_bytes: self.read.get(),
            settled_edits: self.settled.get(),
            conflict_bytes: self.quoted.get(),
            held_bytes: self.held.get(),
            merging_bytes: self.merging.get(),
            concurrent_edits: self.edits.get(),
            lines_times_edits: self.lines_times_edits.get(),
        }
    }

    /// The most that is allowed of `limit` in the whole reduction.
    pub fn most(&self, limit: Limit) -> u64 {
        (self.max)(limit)
    }

    /// Fail if whoever asked wants no answer any more. Called before each piece of work that takes
    /// a while, and once in a while where there are many small ones.
    pub fn go_on(&self) -> Result<(), ReduceError> {
        match (self.stop)() {
            true => Err(ReduceError::Stopped),
            false => Ok(()),
        }
    }

    pub fn check(&self, limit: Limit, actual: u64) -> Result<(), ReduceError> {
        let max = (self.max)(limit);
        if actual > max {
            return Err(ReduceError::LimitExceeded { limit, max, actual });
        }
        Ok(())
    }

    fn add(&self, sum: &Cell<u64>, more: u64, limit: Limit) -> Result<(), ReduceError> {
        self.go_on()?;
        sum.set(sum.get().saturating_add(more));
        self.check_share(limit, sum.get())
    }

    /// [`check`](Self::check) for what adds up over the parts.
    fn check_share(&self, limit: Limit, actual: u64) -> Result<(), ReduceError> {
        let max = self.most(limit);
        let share = self.share.get().map_or(max, |s| s.get(limit).min(max));
        if actual > share {
            // What the other parts take counts too.
            let actual = actual.saturating_add(max - share);
            return Err(ReduceError::LimitExceeded { limit, max, actual });
        }
        Ok(())
    }

    /// Check the size of the merged files that are held.
    pub fn hold(&self, bytes: u64) -> Result<(), ReduceError> {
        self.held.set(self.held.get().max(bytes));
        self.check_share(Limit::MergedBytes, bytes)
    }

    /// Check the size of what goes into one merge, before it.
    pub fn merge(&self, bytes: u64) -> Result<(), ReduceError> {
        self.merging.set(self.merging.get().max(bytes));
        self.check(Limit::MergedBytes, bytes)
    }

    /// Account for comparing files of `a` and `b` lines, before doing it.
    pub fn compare(&self, a: usize, b: usize) -> Result<(), ReduceError> {
        self.add(
            &self.compared,
            comparison(a as u64, b as u64),
            Limit::ComparedLines,
        )
    }

    /// Account for reading contents of `bytes` as text, before doing it.
    pub fn read(&self, bytes: u64) -> Result<(), ReduceError> {
        self.add(&self.read, bytes, Limit::ReadBytes)
    }

    /// Account for `bytes` of a list of conflicts.
    pub fn quote(&self, bytes: u64) -> Result<(), ReduceError> {
        self.add(&self.quoted, bytes, Limit::ConflictBytes)
    }

    /// Account for looking at `edits` to settle one place, before doing it.
    pub fn settle(&self, edits: usize) -> Result<(), ReduceError> {
        self.add(&self.settled, edits as u64, Limit::SettledEdits)
    }

    /// Check the concurrent edits `ops` of one file, whatever they call it.
    pub fn check_file(&self, shapes: &Shapes, g: &Graph, ops: &[usize]) -> Result<(), ReduceError> {
        let (edits, lines) = (ops.len() as u64, lines_times_edits(shapes, g, ops));
        self.edits.set(self.edits.get().max(edits));
        let most = self.lines_times_edits.get().max(lines);
        self.lines_times_edits.set(most);
        self.check(Limit::ConcurrentEdits, edits)?;
        self.check(Limit::LinesTimesEdits, lines)
    }

    /// Account for the lines of the content `oid`, before going through them, unless that was done.
    pub fn split(&self, shapes: &Shapes, oid: &str) -> Result<(), ReduceError> {
        match shapes.0.get(oid) {
            Some(s) if s.split.replace(self.part.get()) != self.part.get() => {
                self.add(&self.split, s.lines as u64, Limit::TotalLines)
            }
            _ => Ok(()),
        }
    }

    /// Check the edits of each file that nobody has built on yet.
    pub fn check_edits(&self, shapes: &Shapes, g: &Graph) -> Result<(), ReduceError> {
        let mut files: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, op) in g.ops.iter().enumerate() {
            if op.body.kind == OperationKind::EditFile {
                for key in keys_of(op)? {
                    files.entry(key).or_default().push(i);
                }
            }
        }
        // The worst file, so that the error does not depend on the order of the map.
        let (mut most, mut largest) = (0, 0);
        for edits in files.values() {
            self.go_on()?;
            let heads = g.heads(edits);
            most = most.max(heads.len() as u64);
            largest = largest.max(lines_times_edits(shapes, g, &heads));
        }
        self.check(Limit::ConcurrentEdits, most)?;
        self.check(Limit::LinesTimesEdits, largest)
    }
}

/// The lines of the longest of these edits, for each of them. Files that are too long are not
/// merged by line, however many edits they have.
pub(crate) fn lines_times_edits(shapes: &Shapes, g: &Graph, edits: &[usize]) -> u64 {
    let lines: Vec<u64> = edits
        .iter()
        .map(|&i| lines_of(shapes, g.ops[i]))
        .filter(|n| *n <= MAX_LINES as u64)
        .collect();
    lines.iter().max().copied().unwrap_or(0) * lines.len() as u64
}

/// The lines of the longer side of an edit.
fn lines_of(shapes: &Shapes, op: &Operation) -> u64 {
    let lines = |oid: &Option<String>| shapes.get(oid.as_deref()).lines as u64;
    lines(&op.body.blob_oid).max(lines(&op.body.base_blob_oid))
}

#[cfg(test)]
mod tests {
    use avcs_core::Value;
    use avcs_objects::OperationStatus;

    use super::*;
    use crate::policy::default_policy;
    use crate::reducer::{Reduction, SynthBlob, reduce_within};
    use crate::regions::materialize_within;

    /// Concurrent edits of one file, each from `base` to one of `blobs`.
    fn edits(blobs: &[&str]) -> Vec<Operation> {
        let op = |(i, blob): (usize, &&str)| {
            let json = format!(
                r#"{{"oid":"o{i}","sessionOid":"s","intentOid":"i","actor":{{"kind":"ai_agent","id":"a"}},
                    "target":{{"entityKind":"file","entityId":"f"}},"causalDeps":[],"declaredPurpose":"p",
                    "body":{{"kind":"edit_file","path":"f","blobOid":"{blob}","baseBlobOid":"base"}},
                    "lamport":{i},"createdAt":"t"}}"#
            );
            Value::from_json(&json).unwrap().to_typed().unwrap()
        };
        blobs.iter().enumerate().map(op).collect()
    }

    fn contents(blobs: &[(&str, &str)]) -> HashMap<String, Vec<u8>> {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), v.as_bytes().to_vec());
        blobs.iter().map(own).collect()
    }

    /// Reduce with `limit` set to `max` and nothing else limited.
    fn run(
        ops: &[Operation],
        blobs: &HashMap<String, Vec<u8>>,
        limit: Limit,
        max: u64,
    ) -> Result<Reduction, ReduceError> {
        let input = ReduceInput {
            ops,
            evidence: &[],
            decisions: &[],
            intents: &HashMap::new(),
            policy: &default_policy("t"),
            project: &[OperationStatus::Accepted],
            blobs,
            reliability: &HashMap::new(),
            authority: &[],
            lifting: &[],
        };
        let only = |l| if l == limit { max } else { u64::MAX };
        let r = materialize_within(input, &only, &|| false).map(|r| r.0);
        // Asking only for the tree gives the same answer.
        match (&r, reduce_within(input, &only, &|| false)) {
            (Ok(full), Ok(tree)) => {
                assert_eq!(full.tree, tree.tree);
                assert_eq!(full.synth_blobs, tree.synth_blobs);
            }
            (full, tree) => assert_eq!(full.as_ref().err(), tree.err().as_ref()),
        }
        r
    }

    /// Exactly `actual` is allowed, and one less is not, whatever the order of the operations.
    fn assert_limit(
        ops: &[Operation],
        blobs: &HashMap<String, Vec<u8>>,
        limit: Limit,
        actual: u64,
    ) {
        let reversed: Vec<Operation> = ops.iter().rev().cloned().collect();
        let free = run(ops, blobs, limit, u64::MAX).unwrap();
        for ops in [ops, &reversed] {
            assert_eq!(run(ops, blobs, limit, actual).unwrap(), free, "{limit:?}");
            let max = actual - 1;
            let over = ReduceError::LimitExceeded { limit, max, actual };
            assert_eq!(run(ops, blobs, limit, max), Err(over));
        }
    }

    #[test]
    fn each_limit_allows_its_maximum_and_refuses_one_more() {
        let blobs = contents(&[
            ("base", "1\n2\n3"),
            ("top", "X\n2\n3"),
            ("mid", "1\nM\n3"),
            ("end", "1\n2\nY"),
        ]);
        let ops = edits(&["top", "mid", "end"]);
        for (limit, actual) in [
            (Limit::Operations, 3),
            (Limit::ConcurrentEdits, 3),
            (Limit::TotalLines, 12),
            (Limit::LinesTimesEdits, 9),
            // 3 + 3 lines: once per edit to look for conflicts, then 2 + 2 to merge all but the
            // first.
            (Limit::ComparedLines, 7 * (6 + 16)),
            // Base, edit and current file. Only the latest merge is held, not those it replaced.
            (Limit::MergedBytes, 15),
            // Base, edit and current file: 3 x 5 bytes each time, but not for the first edit.
            (Limit::ReadBytes, 30),
            (Limit::ConflictBytes, 20),
        ] {
            assert_limit(&ops, &blobs, limit, actual);
        }
    }

    #[test]
    fn comparisons_made_to_settle_a_conflict_count() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2"), ("b", "Y\n2")]);
        // 2 + 2 lines: 2 to look for conflicts, 2 to merge, 1 to see who changed the line.
        let actual = 5 * (4 + 16);
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::ComparedLines, actual);
    }

    #[test]
    fn pairs_of_lines_count_too_once_there_are_many() {
        let long = |last: &str| "x\n".repeat(99) + last;
        let (base, a, b) = (long("0"), long("1"), long("2"));
        let blobs = contents(&[("base", &base), ("a", &a), ("b", &b)]);
        // 100 x 100 pairs make 39.
        let actual = 5 * (200 + 16 + 39);
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::ComparedLines, actual);
    }

    #[test]
    fn the_tree_alone_is_refused_exactly_when_the_full_result_is() {
        let blobs = contents(&[
            ("base", "1\n2"),
            ("a", "X\n2"),
            ("b", "Y\n2"),
            ("c", "1\nZ"),
        ]);
        for limit in [
            Limit::ComparedLines,
            Limit::ReadBytes,
            Limit::ConflictBytes,
            Limit::SettledEdits,
        ] {
            let refused = |max| run(&edits(&["a", "b", "c"]), &blobs, limit, max).is_err();
            let most = (0..2_000).take_while(|max| refused(*max)).count();
            assert!((1..2_000).contains(&most), "{limit:?}: {most}");
        }
    }

    #[test]
    fn the_way_to_the_authors_of_a_line_counts_as_reading() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2"), ("b", "Y\n2")]);
        // 3 x 3 bytes to merge, 2 x 3 to see who changed the line.
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::ReadBytes, 15);
    }

    #[test]
    fn a_content_that_is_read_counts_as_text() {
        let mut blobs = contents(&[("base", "1\n2"), ("a", "1\nZ")]);
        // 4 bytes, and 8 as text.
        blobs.insert("raw".into(), b"\xff\xff\n2".to_vec());
        // Applied one after the other: base, edit and current file. An edit of UTF-8 that comes
        // first is not merged.
        let (raw_first, raw_last) = ((3 + 8 + 3) + (3 + 3 + 8), 3 + 8 + 3);
        assert_limit(&edits(&["raw", "a"]), &blobs, Limit::ReadBytes, raw_first);
        assert_limit(&edits(&["a", "raw"]), &blobs, Limit::ReadBytes, raw_last);
        // A merge that has more text than the edit it comes from, and the way to the authors of
        // its lines: base and each edit.
        let merged = raw_first + (3 + 3 + 8) + (3 + 8) + (3 + 3);
        assert_limit(&edits(&["raw", "a", "a"]), &blobs, Limit::ReadBytes, merged);
        // Two that contend, and the way to the authors of the line: base and the first edit.
        blobs.insert("b".into(), b"Y\n2".to_vec());
        let contended = raw_first + 3 + 8;
        assert_limit(&edits(&["raw", "b"]), &blobs, Limit::ReadBytes, contended);
        // As a base it counts for the base and, before the first edit, for the current file.
        blobs.insert("base".into(), b"\xff\xff\n2".to_vec());
        assert_limit(&edits(&["raw"]), &blobs, Limit::ReadBytes, 8 + 8 + 8);
        // A binary file is not merged, but counts the same way. The first edit puts it there.
        blobs.insert("bin".into(), b"\0\xff".to_vec());
        let binary = (8 + 4 + 8) + (8 + 3 + 4);
        assert_limit(&edits(&["bin", "a"]), &blobs, Limit::ReadBytes, binary);
    }

    #[test]
    fn the_size_of_a_merge_is_checked_before_it() {
        let mut blobs = contents(&[("base", "1\n2"), ("a", "1\nZ"), ("b", "Y")]);
        // Base, edit and current file, which is the base at first.
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::MergedBytes, 3 + 1 + 3);
        assert_limit(&edits(&["b", "a"]), &blobs, Limit::MergedBytes, 3 + 3 + 1);
        // 4 bytes, and 8 as text.
        blobs.insert("raw".into(), b"\xff\xff\n2".to_vec());
        assert_limit(&edits(&["raw"]), &blobs, Limit::MergedBytes, 3 + 8 + 3);
        // The merges held at the end can still be more than what goes into any one of them.
        blobs.insert("top".into(), b"0\n2".to_vec());
        let mut ops = edits(&["n0", "n1", "n2", "n3", "top", "top", "top", "top"]);
        for (i, op) in ops.iter_mut().enumerate() {
            op.body.path = Some(format!("f{}", i % 4));
            blobs.insert(format!("n{i}"), format!("1\n{}", i + 5).into_bytes());
        }
        assert_limit(&ops, &blobs, Limit::MergedBytes, 4 * 3);
    }

    #[test]
    fn an_edit_that_meets_no_other_is_taken_as_it_is() {
        let mut blobs = contents(&[("base", "1\n2")]);
        let mut ops = edits(&["n0", "n1", "n2", "n3"]);
        for (i, op) in ops.iter_mut().enumerate() {
            // Two files, each edited twice, one edit built on the other.
            op.body.path = Some(format!("f{}", i % 2));
            blobs.insert(format!("n{i}"), format!("1\n{i}").into_bytes());
            if i >= 2 {
                op.causal_deps = vec![format!("o{}", i - 2)].into();
                op.body.base_blob_oid = Some(format!("n{}", i - 2));
            }
        }
        for limit in [
            Limit::TotalLines,
            Limit::ComparedLines,
            Limit::MergedBytes,
            Limit::ReadBytes,
            Limit::ConflictBytes,
        ] {
            let r = run(&ops, &blobs, limit, 0).unwrap();
            let left: Vec<_> = r.tree.values().map(|oid| &r.synth_blobs[oid]).collect();
            // Not copied either.
            let same = ["n2", "n3"].map(|n| SynthBlob::Same(n.into()));
            assert_eq!(left, [&same[0], &same[1]]);
        }
    }

    #[test]
    fn a_binary_file_counts_only_for_what_is_held() {
        // It is not merged, so its base and the way it reads as text do not matter.
        let mut blobs = contents(&[("base", "1\n2")]);
        blobs.insert("bin".into(), b"\0\xff\xff\xff".to_vec());
        assert_limit(&edits(&["bin"]), &blobs, Limit::MergedBytes, 4);
        assert_limit(&edits(&["bin", "bin"]), &blobs, Limit::MergedBytes, 4);
    }

    #[test]
    fn a_file_too_long_to_merge_by_line_is_still_taken_whole() {
        let long = |last: &str| "\n".repeat(MAX_LINES) + last;
        let (base, a, b) = (long("0"), long("1"), long("2"));
        let blobs = contents(&[("base", &base), ("a", &a), ("b", &b)]);
        let size = MAX_LINES as u64 + 1;
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::MergedBytes, 3 * size);
    }

    #[test]
    fn the_size_of_a_comparison_is_checked_before_it() {
        let count = |base: &str, lines: usize| {
            let blobs = contents(&[
                ("base", base),
                ("a", &"\n".repeat(lines - 1)),
                ("b", "Y"),
                ("other", "Z"),
                ("c", "W"),
            ]);
            let mut ops = edits(&["a", "b", "c"]);
            ops[2].body.base_blob_oid = Some("other".into());
            (ops, blobs)
        };
        let size = MAX_LINES + 1;
        // Base, edit and current file, then the text, its lines and the pairs of lines.
        let (ops, blobs) = count("0", size);
        let actual = 3 + (size - 1) + size * 128 + size / 8;
        assert_limit(&ops, &blobs, Limit::MergedBytes, actual as u64);
        // The lines of the base count too.
        let (ops, mut blobs) = count("0", size);
        blobs.insert("other".into(), "\n".repeat(999).into_bytes());
        let actual = (1 + 1 + 999) + (size - 1) + size * 128 + 1000 * size / 8;
        assert_limit(&ops, &blobs, Limit::MergedBytes, actual as u64);
        // One line less can be merged by line, and only what goes into the merge counts.
        let (ops, blobs) = count("0", MAX_LINES);
        assert_limit(
            &ops,
            &blobs,
            Limit::MergedBytes,
            1 + 1 + (MAX_LINES as u64 - 1),
        );
    }

    #[test]
    fn both_ways_to_reduce_stop_at_the_same_read() {
        let max = Limit::ReadBytes.max();
        // 1 MiB as text, read twice by an edit that empties a file: as base and current file.
        let mut raw = vec![0xff; ((1 << 20) - 1) / 3];
        raw.insert(0, 0);
        let mut blobs = contents(&[("empty", ""), ("one", "1")]);
        blobs.insert("base".into(), raw);
        let count = usize::try_from(max >> 21).unwrap();
        let mut ops = edits(&vec!["empty"; count]);
        for (i, op) in ops.iter_mut().enumerate() {
            op.body.path = Some(format!("f{i}"));
        }
        let limits = |l: Limit| l.max();
        let both = |ops: &[Operation]| {
            let input = ReduceInput {
                ops,
                evidence: &[],
                decisions: &[],
                intents: &HashMap::new(),
                policy: &default_policy("t"),
                project: &[OperationStatus::Accepted],
                blobs: &blobs,
                reliability: &HashMap::new(),
                authority: &[],
                lifting: &[],
            };
            let full = materialize_within(input, &limits, &|| false).map(|r| r.0.tree);
            assert_eq!(
                full,
                reduce_within(input, &limits, &|| false).map(|r| r.tree)
            );
            full
        };
        assert_eq!(both(&ops).unwrap().len(), count);
        // One byte more.
        ops[0].body.blob_oid = Some("one".into());
        let (limit, actual) = (Limit::ReadBytes, max + 1);
        let over = ReduceError::LimitExceeded { limit, max, actual };
        assert_eq!(both(&ops), Err(over));
    }

    #[test]
    fn a_content_counts_once_and_only_if_an_operation_names_it() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2"), ("other", "\n\n\n\n")]);
        let ops = edits(&["a", "a", "a"]);
        assert_limit(&ops, &blobs, Limit::TotalLines, 4);
        assert_limit(&ops, &blobs, Limit::ConflictBytes, 6);
    }

    #[test]
    fn comparisons_count_for_every_edit_also_when_contents_are_shared() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2")]);
        // 2 + 2 lines: 3 to look for conflicts, 2 + 2 to merge.
        assert_limit(
            &edits(&["a", "a", "a"]),
            &blobs,
            Limit::ComparedLines,
            7 * (4 + 16),
        );
    }

    #[test]
    fn a_content_counts_as_the_text_that_a_conflict_quotes() {
        let mut blobs = contents(&[("base", "1\n2"), ("a", "X\n2")]);
        // Each byte that is not UTF-8 reads as one replacement character of 3 bytes, and so does
        // a character that is cut short.
        blobs.insert("raw".into(), b"\xff\xfe\n2\xe2\x82".to_vec());
        let ops = edits(&["a", "raw", "raw", "a", "raw"]);
        // One region with two options, and five edits behind them.
        let listed = 128 + 2 * 256 + 5 * 8;
        assert_limit(&ops, &blobs, Limit::ConflictBytes, 3 + 3 + 11 + listed);
        let quoted = String::from_utf8_lossy(&blobs["raw"]).len();
        assert_eq!(quoted, 11);
        // The base counts the same way.
        blobs.insert("base".into(), b"\xff\n2".to_vec());
        assert_limit(&ops, &blobs, Limit::ConflictBytes, 5 + 3 + 11 + listed);
    }

    /// `n` notes, each built on what `deps` says of its number.
    fn notes(n: usize, deps: impl Fn(usize) -> Vec<usize>) -> Vec<Operation> {
        let mut ops = edits(&vec!["a"; n]);
        for (i, op) in ops.iter_mut().enumerate() {
            op.body.kind = OperationKind::Note;
            let deps: Vec<String> = deps(i).iter().map(|d| format!("o{d}")).collect();
            op.causal_deps = deps.into();
        }
        ops
    }

    #[test]
    fn what_operations_were_built_on_is_limited() {
        let blobs = contents(&[]);
        // The first 100 have nothing before them. Then 50 name all of these, and 50 only one.
        let first: Vec<usize> = (0..100).collect();
        let ops = notes(200, |i| match i {
            0..100 => vec![],
            100..150 => first.clone(),
            _ => vec![7],
        });
        // Every name counts, also one that is not here.
        assert_limit(&ops, &blobs, Limit::CausalDeps, 50 * 100 + 50);
        let mut more = ops.clone();
        more[0].causal_deps = vec!["gone".to_owned()].into();
        assert_limit(&more, &blobs, Limit::CausalDeps, 50 * 100 + 51);
        // One row for each list: nothing, all, one. 200 operations take 4 words.
        assert_limit(&ops, &blobs, Limit::AncestorBytes, 3 * 4 * 8);
        assert_limit(&more, &blobs, Limit::AncestorBytes, 4 * 4 * 8);
        // Each list is gone through once, and neighbours that were built on the same are one.
        assert_limit(&ops, &blobs, Limit::MergedAncestorBytes, 2 * 4 * 8);
        // Here the first was built on something else than the rest.
        assert_limit(&more, &blobs, Limit::MergedAncestorBytes, 3 * 4 * 8);
        let mut mixed = more.clone();
        let turns: Vec<String> = (1..100)
            .flat_map(|i| [format!("o{i}"), "o0".into()])
            .collect();
        mixed[199].causal_deps = turns.into();
        assert_limit(
            &mixed,
            &blobs,
            Limit::MergedAncestorBytes,
            (3 + 198) * 4 * 8,
        );
    }

    #[test]
    fn edits_that_were_built_on_are_not_concurrent() {
        let blobs = contents(&[("base", "1"), ("a", "2"), ("b", "3")]);
        let mut ops = edits(&["a", "b"]);
        ops[1].causal_deps = vec!["o0".to_owned()].into();
        assert_limit(&ops, &blobs, Limit::ConcurrentEdits, 1);
    }

    #[test]
    fn edits_that_meet_in_one_file_are_concurrent_whatever_they_call_it() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2"), ("b", "1\nY")]);
        let mut ops = edits(&["a", "b", "a", "b"]);
        for (i, op) in ops.iter_mut().enumerate() {
            op.body.path = Some(format!("f{}", i % 2));
        }
        assert_limit(&ops, &blobs, Limit::ConcurrentEdits, 2);
        assert_limit(&ops, &blobs, Limit::LinesTimesEdits, 4);
        // Somebody who saw none of them moves both files to one place, one after the other.
        for (i, deps) in [(0, vec![]), (1, vec!["m0".to_owned()])] {
            let mut op = ops[0].clone();
            op.oid = Some(format!("m{i}"));
            op.lamport = 10 + i;
            op.causal_deps = deps.into();
            op.body.kind = OperationKind::RenameFile;
            op.body.from_path = Some(format!("f{i}"));
            op.body.path = Some("f".into());
            op.body.blob_oid = None;
            op.body.base_blob_oid = None;
            ops.push(op);
        }
        assert_limit(&ops, &blobs, Limit::ConcurrentEdits, 4);
        assert_limit(&ops, &blobs, Limit::LinesTimesEdits, 8);
    }

    #[test]
    fn edits_looked_at_to_settle_a_place_count() {
        let blobs = contents(&[
            ("base", "1\n2\n3"),
            ("a", "X\n2\n3"),
            ("b", "Y\n2\nY"),
            ("c", "Z\n2\nZ"),
        ]);
        // What the first changed is looked up once: 8. The second meets it in one place. The
        // third meets both in two places, and has to look up the second.
        assert_limit(
            &edits(&["a", "b", "c"]),
            &blobs,
            Limit::SettledEdits,
            (8 + 1) + (8 + 2 + 2),
        );
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::SettledEdits, 8 + 1);

        // What was looked up holds for one base only.
        let mut ops = edits(&["a", "b", "c"]);
        ops[2].body.base_blob_oid = Some("b".into());
        assert_limit(&ops, &blobs, Limit::SettledEdits, (8 + 1) + (2 * 8 + 2));
        // And not for a content that is missing, because it can still turn up.
        assert_limit(
            &edits(&["gone", "a", "b"]),
            &blobs,
            Limit::SettledEdits,
            (8 + 1) + (2 * 8 + 2),
        );
    }

    #[test]
    fn files_too_long_to_merge_by_line_keep_their_rule() {
        let long = |first: &str| first.to_owned() + &"\n".repeat(MAX_LINES);
        let (base, a, b) = (long("0"), long("1"), long("2"));
        let blobs = contents(&[("base", &base), ("a", &a), ("b", &b)]);
        for limit in [Limit::LinesTimesEdits, Limit::ComparedLines] {
            let r = run(&edits(&["a", "b"]), &blobs, limit, 0).unwrap();
            assert_eq!(r.conflicts.len(), 1);
        }
    }

    #[test]
    fn the_error_names_the_limit() {
        let blobs = contents(&[]);
        let e = run(&edits(&["a", "b"]), &blobs, Limit::Operations, 1).unwrap_err();
        assert_eq!(e.to_string(), "too many operations: 2, at most 1");
    }

    /// How often a reduction asks whether to go on. Wherever it is told to stop, it does.
    fn asked(ops: &[Operation], blobs: &HashMap<String, Vec<u8>>) -> usize {
        let input = ReduceInput {
            ops,
            evidence: &[],
            decisions: &[],
            intents: &HashMap::new(),
            policy: &default_policy("t"),
            project: &[OperationStatus::Accepted],
            blobs,
            reliability: &HashMap::new(),
            authority: &[],
            lifting: &[],
        };
        let asked = Cell::new(0);
        let run = |times: usize| {
            asked.set(0);
            let stop = || asked.replace(asked.get() + 1) >= times;
            crate::materialize_until(input, &stop).map(|r| r.0)
        };
        let whole = run(usize::MAX).unwrap();
        let all = asked.get();
        assert_eq!(whole.tree, crate::reduce(input).unwrap().tree);
        for times in 0..all {
            assert_eq!(run(times), Err(ReduceError::Stopped));
            assert_eq!(asked.get(), times + 1);
        }
        assert_eq!(run(all), Ok(whole));
        all
    }

    #[test]
    fn a_reduction_stops_wherever_it_is_told_to() {
        let blobs = contents(&[
            ("base", "1\n2"),
            ("a", "X\n2"),
            ("b", "Y\n2"),
            ("c", "1\nZ"),
        ]);
        let of_kind = |kind: OperationKind| {
            let mut ops = edits(&["a"; 20]);
            for (i, op) in ops.iter_mut().enumerate() {
                op.body.kind = kind.clone();
                op.body.path = Some(format!("f{i}"));
                op.body.from_path = Some("f".into());
            }
            ops
        };
        // How often it asks tells whether it does so in every step, for each operation, file,
        // comparison, contended place and list of dependencies, and now and then in a long one.
        let count = |ops: &[Operation]| asked(ops, &blobs);
        assert_eq!(count(&of_kind(OperationKind::PutFile)), 120);
        assert_eq!(count(&of_kind(OperationKind::EditFile)), 160);
        assert_eq!(count(&edits(&["a", "c"])), 24);
        assert_eq!(count(&edits(&["a", "b"])), 30);
        let mut long = edits(&["a", "b"]);
        long[1].causal_deps = vec!["o0".to_owned()].into();
        assert_eq!(count(&long), 12);
        long[1].causal_deps = vec!["o0".to_owned(); 10 * 256].into();
        assert_eq!(count(&long), 22);
    }
}
