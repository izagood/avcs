//! How much work one reduction may take on.
//!
//! A reduction that goes over fails as a whole. Returning part of a tree, or merging some
//! other way, would let replicas that hold the same operations disagree.

use std::cell::Cell;
use std::collections::HashMap;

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
    /// Lines in all the contents passed in.
    TotalLines,
    /// Lines of one file times its concurrent edits.
    LinesTimesEdits,
    /// Lines compared: the product of the two line counts, over all comparisons.
    ComparedLines,
    /// Bytes of merged files held at one time.
    MergedBytes,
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
        }
    }

    /// The most that is allowed.
    pub const fn max(self) -> u64 {
        match self {
            Limit::Operations => 60_000,
            Limit::ConcurrentEdits => 200,
            Limit::TotalLines => 100_000_000,
            Limit::LinesTimesEdits => 500_000,
            Limit::ComparedLines => 10_000_000_000,
            Limit::MergedBytes => 256 << 20,
        }
    }
}

/// The limits of one reduction, and what it has used of those that show only on the way.
pub(crate) struct Meter<'a> {
    max: &'a dyn Fn(Limit) -> u64,
    compared: Cell<u64>,
}

impl<'a> Meter<'a> {
    pub fn new(max: &'a dyn Fn(Limit) -> u64) -> Self {
        Self {
            max,
            compared: Cell::new(0),
        }
    }

    pub fn check(&self, limit: Limit, actual: u64) -> Result<(), ReduceError> {
        let max = (self.max)(limit);
        if actual > max {
            return Err(ReduceError::LimitExceeded { limit, max, actual });
        }
        Ok(())
    }

    /// Account for comparing files of `a` and `b` lines, before doing it.
    pub fn compare(&self, a: usize, b: usize) -> Result<(), ReduceError> {
        let cost = (a as u64).saturating_mul(b as u64);
        self.compared.set(self.compared.get().saturating_add(cost));
        self.check(Limit::ComparedLines, self.compared.get())
    }

    /// Check what can be told from the contents alone.
    pub fn check_contents(&self, input: &ReduceInput) -> Result<(), ReduceError> {
        let total = input.blobs.values().map(|b| line_count(b) as u64).sum();
        self.check(Limit::TotalLines, total)
    }

    /// Check the edits of each file that nobody has built on yet.
    pub fn check_edits(&self, input: &ReduceInput, g: &Graph) -> Result<(), ReduceError> {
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
            let heads = g.heads(edits);
            most = most.max(heads.len() as u64);
            // Files that are too long are not merged by line, however many edits they have.
            let lines: Vec<u64> = heads
                .iter()
                .map(|&i| lines_of(input, g.ops[i]))
                .filter(|n| *n <= MAX_LINES as u64)
                .collect();
            let longest = lines.iter().max().copied().unwrap_or(0);
            largest = largest.max(longest * lines.len() as u64);
        }
        self.check(Limit::ConcurrentEdits, most)?;
        self.check(Limit::LinesTimesEdits, largest)
    }
}

/// The lines of the longer side of an edit.
fn lines_of(input: &ReduceInput, op: &Operation) -> u64 {
    let sides = [&op.body.blob_oid, &op.body.base_blob_oid];
    let sides = sides.into_iter().flatten();
    let lines = sides
        .filter_map(|oid| input.blobs.get(oid))
        .map(|b| line_count(b));
    lines.max().unwrap_or(0) as u64
}

fn line_count(content: &[u8]) -> usize {
    1 + content.iter().filter(|b| **b == b'\n').count()
}

#[cfg(test)]
mod tests {
    use avcs_core::Value;
    use avcs_objects::OperationStatus;

    use super::*;
    use crate::policy::default_policy;
    use crate::reducer::Reduction;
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
            authority: &HashMap::new(),
        };
        let only = |l| if l == limit { max } else { u64::MAX };
        materialize_within(input, &only).map(|r| r.0)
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
            // 3x3 lines: once per edit to look for conflicts, then 1 + 2 + 2 to merge them.
            (Limit::ComparedLines, 8 * 9),
            // Only the latest merge is held, not the ones it replaced.
            (Limit::MergedBytes, 5),
        ] {
            assert_limit(&ops, &blobs, limit, actual);
        }
    }

    #[test]
    fn comparisons_made_to_settle_a_conflict_count() {
        let blobs = contents(&[("base", "1\n2"), ("a", "X\n2"), ("b", "Y\n2")]);
        // 2x2 lines: 2 to look for conflicts, 1 + 2 to merge, 1 to see who changed the line.
        assert_limit(&edits(&["a", "b"]), &blobs, Limit::ComparedLines, 6 * 4);
    }

    #[test]
    fn edits_that_were_built_on_are_not_concurrent() {
        let blobs = contents(&[("base", "1"), ("a", "2"), ("b", "3")]);
        let mut ops = edits(&["a", "b"]);
        ops[1].causal_deps = vec!["o0".into()];
        assert_limit(&ops, &blobs, Limit::ConcurrentEdits, 1);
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
}
