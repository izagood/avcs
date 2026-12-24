//! Language-neutral N-way 3-way text merge.
//!
//! Each variant is diffed against the base by line. Hunks that do not overlap all apply; hunks
//! that do become a [`ConflictRegion`] for the caller to decide. Nothing here knows what
//! language it merges or why an option should win.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;

use serde::Serialize;

/// Identity of the merge algorithm. Replicas only agree on a tree if they share it, so it
/// changes together with `MERGE3_VERSION` in the TypeScript implementation.
pub const MERGE3_VERSION: &str = "text3/0.4.0";

/// Files with more lines than this are compared whole instead of merged.
pub(crate) const MAX_LINES: usize = 50_000;

/// Base lines `[start, end)` replaced by `lines`; `start == end` is a pure insertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hunk<'a> {
    /// First base line replaced.
    pub start: usize,
    /// One past the last base line replaced.
    pub end: usize,
    /// The replacement.
    pub lines: Vec<&'a str>,
}

/// One rendering of a contended span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegionOption {
    /// The variants that produced exactly this text.
    pub sides: Vec<usize>,
    /// The text.
    pub text: String,
}

/// A base span that variants changed incompatibly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictRegion {
    /// First base line of the span.
    pub base_start: usize,
    /// One past the last base line of the span.
    pub base_end: usize,
    /// The base text of the span.
    pub base: String,
    /// The distinct renderings, by lowest variant index.
    pub options: Vec<RegionOption>,
    /// Line offset of the span within the merged text.
    pub merged_start: usize,
}

/// What a merge produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Merged {
    /// The merged text. Undecided regions hold what [`OnConflict`] says.
    pub merged: String,
    /// The undecided regions; empty means the merge is clean.
    pub conflicts: Vec<ConflictRegion>,
    /// The content was binary or too large, so it was compared whole.
    pub atomic: bool,
}

/// What an undecided region emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConflict {
    /// The base text.
    Base,
    /// The option of the lowest variant.
    First,
}

/// Merge `variants`, each a whole file, over `base`.
///
/// The result depends on the order of `variants`, so they must be in canonical order.
/// `arbitrate` picks an option of a contended region; `None` leaves it a conflict.
pub fn merge3(
    base: &str,
    variants: &[&str],
    on_conflict: OnConflict,
    mut arbitrate: impl FnMut(&ConflictRegion) -> Option<usize>,
) -> Merged {
    let free = |_, _| Ok::<_, Infallible>(());
    match merge3_metered(base, variants, on_conflict, |r| Ok(arbitrate(r)), free) {
        Ok(merged) => merged,
        Err(never) => match never {},
    }
}

/// [`merge3`], calling `compare` with the line counts of two files before comparing them. An
/// error of either callback ends the merge.
pub(crate) fn merge3_metered<E>(
    base: &str,
    variants: &[&str],
    on_conflict: OnConflict,
    mut arbitrate: impl FnMut(&ConflictRegion) -> Result<Option<usize>, E>,
    mut compare: impl FnMut(usize, usize) -> Result<(), E>,
) -> Result<Merged, E> {
    let clean = |text: &str, atomic| Merged {
        merged: text.to_owned(),
        conflicts: Vec::new(),
        atomic,
    };
    let distinct = dedup_in_order(variants.iter().copied().filter(|v| *v != base));
    if distinct.is_empty() {
        return Ok(clean(base, false));
    }
    let unmergeable = |s: &str| s.contains('\0') || s.split('\n').nth(MAX_LINES).is_some();
    if unmergeable(base) || distinct.iter().any(|v| unmergeable(v)) {
        if let [only] = distinct[..] {
            return Ok(clean(only, true));
        }
        // Not arbitrated: these sides index the distinct contents, not the variants.
        return Ok(Merged {
            conflicts: vec![whole_file_region(base, 1, &distinct)],
            ..clean(base, true)
        });
    }

    let base_lines: Vec<&str> = base.split('\n').collect();
    let mut hunks: Vec<(Hunk, Vec<usize>)> = Vec::new();
    // Hunks that replace the same span with the same text are agreement. The key is joined
    // text, so replacing a span with nothing and with one empty line count as the same.
    let mut by_key: HashMap<(usize, usize, String), usize> = HashMap::new();
    for (side, v) in variants.iter().enumerate().filter(|(_, v)| **v != base) {
        let lines: Vec<&str> = v.split('\n').collect();
        compare(base_lines.len(), lines.len())?;
        for h in diff_hunks(&base_lines, &lines) {
            let at = *by_key
                .entry((h.start, h.end, h.lines.join("\n")))
                .or_insert(hunks.len());
            if at == hunks.len() {
                hunks.push((h, vec![side]));
            } else {
                hunks[at].1.push(side);
            }
        }
    }
    // Sides are pushed in ascending order, so the first is the lowest.
    hunks.sort_by_key(|(h, sides)| (h.start, h.end, sides[0]));

    struct Cluster<'h, 'a> {
        start: usize,
        end: usize,
        members: Vec<&'h (Hunk<'a>, Vec<usize>)>,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for m in &hunks {
        let h = &m.0;
        match clusters.last_mut() {
            // They intersect, or an insertion touches the end of the cluster.
            Some(c)
                if h.start < c.end
                    || (h.start == c.end && (h.start == h.end || c.start == c.end)) =>
            {
                c.end = c.end.max(h.end);
                c.members.push(m);
            }
            _ => clusters.push(Cluster {
                start: h.start,
                end: h.end,
                members: vec![m],
            }),
        }
    }

    let mut out: Vec<&str> = Vec::new();
    let mut conflicts = Vec::new();
    let mut cursor = 0;
    for c in &clusters {
        out.extend(&base_lines[cursor..c.start]);
        cursor = c.end;

        let mut sides: Vec<usize> = c.members.iter().flat_map(|m| m.1.iter().copied()).collect();
        sides.sort_unstable();
        sides.dedup();
        // Compared as lines: a deleted span and one empty line are different renderings.
        let mut renders: Vec<(Vec<&str>, Vec<usize>)> = Vec::new();
        for side in sides {
            let own = c
                .members
                .iter()
                .filter(|m| m.1.contains(&side))
                .map(|m| &m.0);
            let lines = render_span(&base_lines, c.start, c.end, own);
            match renders.iter_mut().find(|r| r.0 == lines) {
                Some(r) => r.1.push(side),
                None => renders.push((lines, vec![side])),
            }
        }
        if let [(lines, _)] = &renders[..] {
            out.extend(lines);
            continue;
        }
        let region = ConflictRegion {
            base_start: c.start,
            base_end: c.end,
            base: base_lines[c.start..c.end].join("\n"),
            merged_start: out.len(),
            options: renders
                .iter()
                .map(|(lines, sides)| RegionOption {
                    sides: sides.clone(),
                    text: lines.join("\n"),
                })
                .collect(),
        };
        if let Some((lines, _)) = arbitrate(&region)?.and_then(|i| renders.get(i)) {
            out.extend(lines);
            continue;
        }
        match on_conflict {
            OnConflict::First => out.extend(&renders[0].0),
            OnConflict::Base => out.extend(&base_lines[c.start..c.end]),
        }
        conflicts.push(region);
    }
    out.extend(&base_lines[cursor..]);
    Ok(Merged {
        merged: out.join("\n"),
        conflicts,
        atomic: false,
    })
}

/// The single region of a file that can only be compared whole.
pub(crate) fn whole_file_region(base: &str, base_end: usize, distinct: &[&str]) -> ConflictRegion {
    ConflictRegion {
        base_start: 0,
        base_end,
        base: base.to_owned(),
        merged_start: 0,
        options: distinct
            .iter()
            .enumerate()
            .map(|(i, text)| RegionOption {
                sides: vec![i],
                text: (*text).to_owned(),
            })
            .collect(),
    }
}

/// One variant's version of base span `[start, end)`. Its hunks are sorted and disjoint.
fn render_span<'a: 'h, 'h>(
    base: &[&'a str],
    start: usize,
    end: usize,
    hunks: impl Iterator<Item = &'h Hunk<'a>>,
) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut cur = start;
    for h in hunks {
        if cur < h.start {
            out.extend(&base[cur..h.start]);
        }
        out.extend(&h.lines);
        cur = cur.max(h.end);
    }
    out.extend(&base[cur..end]);
    out
}

/// The changed segments that turn `a` into `b`, by longest common subsequence.
///
/// Which of several equally long subsequences is chosen decides the hunks and so the merged
/// tree: this must keep taking a match when there is one, and prefer deleting on a tie.
pub fn diff_hunks<'b>(a: &[&str], b: &[&'b str]) -> Vec<Hunk<'b>> {
    // Skipping a common prefix cannot change the result, since matches are always taken.
    // Skipping a common suffix could.
    let skip = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[skip..], &b[skip..]);
    let (n, m) = (x.len(), y.len());

    // Lines as numbers, so that the inner loop compares integers.
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut numbers = Vec::with_capacity(n + m);
    for line in x.iter().chain(y) {
        let next = ids.len();
        numbers.push(*ids.entry(line).or_insert(next));
    }
    let (xi, yi) = numbers.split_at(n);

    // Two rows of lengths and one bit per cell for the way back. The full table of lengths
    // would take gigabytes at MAX_LINES.
    let stride = m.div_ceil(64);
    let mut delete_first = vec![0u64; n * stride];
    let mut below = vec![0u32; m + 1];
    let mut row = vec![0u32; m + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            let (del, ins) = (below[j], row[j + 1]);
            if del >= ins {
                delete_first[i * stride + j / 64] |= 1 << (j % 64);
            }
            row[j] = if xi[i] == yi[j] {
                below[j + 1] + 1
            } else {
                del.max(ins)
            };
        }
        std::mem::swap(&mut below, &mut row);
    }

    let mut hunks = Vec::new();
    let mut open: Option<Hunk<'b>> = None;
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && xi[i] == yi[j] {
            hunks.extend(open.take());
            i += 1;
            j += 1;
            continue;
        }
        let h = open.get_or_insert_with(|| Hunk {
            start: skip + i,
            end: skip + i,
            lines: Vec::new(),
        });
        let delete = j == m || (i < n && delete_first[i * stride + j / 64] >> (j % 64) & 1 == 1);
        if delete {
            i += 1;
            h.end = skip + i;
        } else {
            h.lines.push(y[j]);
            j += 1;
        }
    }
    hunks.extend(open);
    hunks
}

/// How many lines of `a` survive into `b`: the length of their longest common subsequence.
pub fn lcs_line_length(a: &[&str], b: &[&str]) -> usize {
    let consumed: usize = diff_hunks(a, b).iter().map(|h| h.end - h.start).sum();
    a.len() - consumed
}

/// Keep the first of each value, in order.
pub(crate) fn dedup_in_order<T: Eq + std::hash::Hash + Copy>(
    it: impl Iterator<Item = T>,
) -> Vec<T> {
    let mut seen = HashSet::new();
    it.filter(|x| seen.insert(*x)).collect()
}
