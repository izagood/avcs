//! Applying operations to the tree, and settling the lines that concurrent edits contend for.

use std::collections::{BTreeMap, HashMap, HashSet};

use avcs_core::bytes::is_binary;
use avcs_core::sha256_hex;
use avcs_objects::{OperationKind, OperationStatus};
use serde::Serialize;

use crate::aliases::Aliases;
use crate::cmp_utf16;
use crate::graph::oid;
use crate::merge3::{
    ConflictRegion, OnConflict, dedup_in_order, diff_hunks, merge3, whole_file_region,
};
use crate::reducer::{
    AutoDecision, Conflict, ConflictKind, ConflictOption, OptionScore, ReduceError, ReduceInput,
    Reduction, RegionSpan, Run, conflict_id_for, path_or_target,
};

/// A file whose concurrent edits overlap.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileConflict {
    /// Its path, after renames.
    pub file: String,
    /// The concurrent edits, in canonical order. `sides` of a region index this list.
    pub ops: Vec<String>,
    /// The contended lines.
    pub regions: Vec<ConflictRegion>,
    /// The file is binary: `sides` index the distinct contents instead of `ops`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub atomic: bool,
}

/// How a region was decided.
struct Verdict {
    option: usize,
    chosen: usize,
    rejected: Vec<usize>,
    scores: Vec<OptionScore>,
}

/// Decide a region by policy, or `None` to leave it to a person.
///
/// An option is worth its strongest operation, and one operation that is blocked or reserved
/// for a person rules it out. Equal scores are never decided, least of all by age.
fn judge(
    run: &Run,
    region: &ConflictRegion,
    ops_of: impl Fn(usize) -> Vec<usize>,
) -> Option<Verdict> {
    let mut options = Vec::new();
    for option in &region.options {
        let ops = dedup_in_order(option.sides.iter().flat_map(|&s| ops_of(s)));
        let weighed = ops
            .iter()
            .map(|&i| (i, run.evaluator.eval(&run.g, i, true)));
        let weighed: Vec<_> = weighed.collect();
        let excluded = weighed
            .iter()
            .any(|(_, e)| e.blocked.is_some() || e.requires_human);
        let (best, score) =
            weighed
                .iter()
                .map(|(i, e)| (*i, e.score))
                .min_by(|(a, x), (b, y)| {
                    y.total_cmp(x)
                        .then_with(|| cmp_utf16(oid(run.g.ops[*a]), oid(run.g.ops[*b])))
                })?;
        options.push((best, score, excluded));
    }
    let live = || options.iter().enumerate().filter(|(_, o)| !o.2);
    let top = live().map(|(_, o)| o.1).max_by(f64::total_cmp)?;
    let mut winners = live().filter(|(_, o)| o.1 == top);
    let (Some((option, win)), None) = (winners.next(), winners.next()) else {
        return None;
    };
    Some(Verdict {
        option,
        chosen: win.0,
        rejected: (0..options.len())
            .filter(|i| *i != option)
            .map(|i| options[i].0)
            .collect(),
        scores: options
            .iter()
            .map(|&(i, score, excluded)| OptionScore {
                op_oid: run.oid(i),
                score,
                excluded,
            })
            .collect(),
    })
}

/// A tree under construction.
pub(crate) struct Projection {
    pub tree: BTreeMap<String, String>,
    /// Content of merged files, by oid.
    pub synth: HashMap<String, Vec<u8>>,
}

fn synth_oid(content: &[u8]) -> String {
    format!("blob_{}", &sha256_hex(content)[..32])
}

/// Replay `projected` (ascending indices) into a tree.
pub(crate) fn project(run: &Run, projected: &[usize]) -> Projection {
    let g = &run.g;
    let aliases = Aliases::new(g, projected);
    let mut p = Projection {
        tree: BTreeMap::new(),
        synth: HashMap::new(),
    };
    // Which operations the current content of each path is made of.
    let mut trail: HashMap<String, Vec<usize>> = HashMap::new();
    let filled = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());

    for i in g.topological(projected) {
        let (op, body) = (g.ops[i], &g.ops[i].body);
        let at = |path: &str| aliases.resolve(g, path, i).to_owned();
        let (path, blob) = (filled(&body.path), filled(&body.blob_oid));
        match body.kind {
            OperationKind::PutFile => {
                if let (Some(path), Some(blob)) = (path, blob) {
                    let path = at(&path);
                    p.tree.insert(path.clone(), blob);
                    trail.insert(path, vec![i]);
                }
            }
            OperationKind::EditFile => {
                if let (Some(path), Some(blob)) = (path, blob) {
                    let path = at(&path);
                    edit(run, &mut p, &mut trail, i, path, &blob);
                }
            }
            OperationKind::DeleteFile => {
                let path = at(path_or_target(op, &body.path));
                p.tree.remove(&path);
                trail.remove(&path);
            }
            OperationKind::RenameFile => {
                let (Some(from), Some(to)) = (filled(&body.from_path), path) else {
                    continue;
                };
                // A move the aliases resolved is already done: everything written to the old
                // path went to the new one. Only a contested move that a person settled is
                // left to carry out.
                if aliases.moves(&from) {
                    continue;
                }
                if let Some(blob) = p.tree.remove(&from) {
                    p.tree.insert(to.clone(), blob);
                    if let Some(t) = trail.remove(&from) {
                        trail.insert(to, t);
                    }
                }
            }
            OperationKind::Note | OperationKind::Other(_) => {}
        }
    }
    p
}

/// Apply the change of operation `i` on top of what `path` already holds.
fn edit(
    run: &Run,
    p: &mut Projection,
    trail: &mut HashMap<String, Vec<usize>>,
    i: usize,
    path: String,
    blob: &str,
) {
    let content = |oid: &str| -> &[u8] {
        let stored = || run.input.blobs.get(oid);
        p.synth.get(oid).or_else(stored).map_or(&[], |b| b)
    };
    let base = content(
        run.g.ops[i]
            .body
            .base_blob_oid
            .as_deref()
            .unwrap_or_default(),
    );
    let new = content(blob);
    let held = p.tree.get(&path);
    let current = held.map_or(base, |oid| content(oid));

    let (merged, made_of) = if [base, new, current].into_iter().any(is_binary) {
        // Bytes cannot be merged by line. What is there stays.
        if held.is_some() {
            return;
        }
        (new.to_vec(), vec![i])
    } else {
        let base = String::from_utf8_lossy(base);
        let incumbents = trail.get(&path).cloned().unwrap_or_default();
        let base_lines: Vec<&str> = base.split('\n').collect();
        let mut spans: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        let arbitrate = |region: &ConflictRegion| {
            if incumbents.is_empty() {
                return None;
            }
            // Side 0 is everything applied so far. Only operations that themselves changed
            // the contended lines speak for it; otherwise a trusted edit elsewhere in the
            // file would defend an untrusted one here.
            let (start, end) = (region.base_start, region.base_end);
            let mut touches = |op: usize| {
                let spans = spans.entry(op).or_insert_with(|| {
                    let blob = run.g.ops[op].body.blob_oid.as_deref().unwrap_or_default();
                    let text = String::from_utf8_lossy(content(blob));
                    let lines: Vec<&str> = text.split('\n').collect();
                    let hunks = diff_hunks(&base_lines, &lines);
                    hunks.iter().map(|h| (h.start, h.end)).collect()
                });
                spans.iter().any(|&(s, e)| {
                    if s == e {
                        s >= start && s <= end
                    } else {
                        s < end && e > start
                    }
                })
            };
            let mut hit: Vec<usize> = incumbents.iter().copied().filter(|&o| touches(o)).collect();
            if hit.is_empty() {
                hit = incumbents.clone();
            }
            let ops_of = |side: usize| if side == 0 { hit.clone() } else { vec![i] };
            judge(run, region, ops_of).map(|v| v.option)
        };
        let sides = [
            String::from_utf8_lossy(current),
            String::from_utf8_lossy(new),
        ];
        let sides = [sides[0].as_ref(), sides[1].as_ref()];
        let m = merge3(&base, &sides, OnConflict::First, arbitrate);
        (m.merged.into_bytes(), [incumbents, vec![i]].concat())
    };
    let oid = synth_oid(&merged);
    p.synth.insert(oid.clone(), merged);
    p.tree.insert(path.clone(), oid);
    trail.insert(path, made_of);
}

/// Find the files whose accepted concurrent edits overlap, comparing all of them at once.
fn file_conflicts(run: &Run) -> Vec<(FileConflict, Vec<usize>)> {
    let accepted = run.with_status(&[OperationStatus::Accepted]);
    let aliases = Aliases::new(&run.g, &accepted);
    // By resolved path: two edits can reach one file under its old and its new name.
    let mut files: Vec<(&str, Vec<usize>)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for i in accepted {
        let op = run.g.ops[i];
        if op.body.kind != OperationKind::EditFile {
            continue;
        }
        let file = aliases.resolve(&run.g, path_or_target(op, &op.body.path), i);
        let at = *index.entry(file).or_insert(files.len());
        if at == files.len() {
            files.push((file, Vec::new()));
        }
        files[at].1.push(i);
    }

    let content = |oid: &Option<String>| {
        let blob = oid.as_ref().and_then(|o| run.input.blobs.get(o));
        blob.map_or(&[][..], |b| b)
    };
    let mut out = Vec::new();
    for (file, ops) in files {
        let ops = run.g.heads(&ops);
        if ops.len() < 2 {
            continue;
        }
        let body = |i: &usize| &run.g.ops[*i].body;
        let base = ops
            .iter()
            .map(|i| &body(i).base_blob_oid)
            .min_by(|a, b| {
                let text = |o: &Option<String>| o.clone().unwrap_or_default();
                cmp_utf16(&text(a), &text(b))
            })
            .map_or(&[][..], content);
        let variants: Vec<&[u8]> = ops.iter().map(|i| content(&body(i).blob_oid)).collect();
        let atomic = is_binary(base) || variants.iter().any(|v| is_binary(v));
        let base = String::from_utf8_lossy(base);
        let variants: Vec<_> = variants.into_iter().map(String::from_utf8_lossy).collect();
        let variants: Vec<&str> = variants.iter().map(|v| v.as_ref()).collect();
        let regions = if atomic {
            let distinct = dedup_in_order(variants.into_iter().filter(|v| *v != base));
            if distinct.len() < 2 {
                continue;
            }
            vec![whole_file_region(
                &base,
                base.split('\n').count(),
                &distinct,
            )]
        } else {
            merge3(&base, &variants, OnConflict::Base, |_| None).conflicts
        };
        if !regions.is_empty() {
            let conflict = FileConflict {
                file: file.to_owned(),
                ops: ops.iter().map(|&i| run.oid(i)).collect(),
                regions,
                atomic,
            };
            out.push((conflict, ops));
        }
    }
    out
}

/// Reduce operations to a tree and report every conflict, including edits that overlap.
///
/// Lines that policy can award are recorded as decisions. The rest are conflicts: the tree
/// holds a deterministic choice for them, and a person has to confirm or change it.
pub fn materialize(input: ReduceInput) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
    let mut run = Run::new(input)?;
    let mut open = Vec::new();
    for (mut fc, ops) in file_conflicts(&run) {
        let key = format!("file:{}", fc.file);
        let mut seen = HashSet::new();
        let mut undecided = Vec::new();
        for region in std::mem::take(&mut fc.regions) {
            let verdict = if fc.atomic {
                None
            } else {
                judge(&run, &region, |side| {
                    ops.get(side).copied().into_iter().collect()
                })
            };
            let Some(v) = verdict else {
                undecided.push(region);
                continue;
            };
            let span = RegionSpan {
                base_start: region.base_start,
                base_end: region.base_end,
            };
            if seen.insert((span.base_start, span.base_end, v.chosen)) {
                run.auto_decisions.push(AutoDecision {
                    key: key.clone(),
                    conflict_id: conflict_id_for(&key),
                    chosen_op: run.oid(v.chosen),
                    rejected_ops: v.rejected.iter().map(|&i| run.oid(i)).collect(),
                    reason: "region-arbitration".into(),
                    policy_version: input.policy.version.clone(),
                    region: Some(span),
                    option_scores: Some(v.scores),
                });
            }
        }
        if undecided.is_empty() {
            continue;
        }
        fc.regions = undecided;
        let option = |op: &String| ConflictOption {
            op_oid: op.clone(),
            actor: String::new(),
            purpose: "overlapping concurrent edit".into(),
            evidence: Vec::new(),
            score: 0.0,
            blocked: false,
            requires_human: true,
        };
        run.conflicts.push(Conflict {
            id: conflict_id_for(&key),
            key,
            kind: ConflictKind::NeedsHuman,
            options: fc.ops.iter().map(option).collect(),
            recommended_op: None,
            reason: format!(
                "concurrent edits to {} overlap on {} line range(s) — a human/policy must choose",
                fc.file,
                fc.regions.len()
            ),
            required_owners: Vec::new(),
        });
        open.push(fc);
    }
    Ok((run.finish()?, open))
}
