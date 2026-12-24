//! Applying operations to the tree, and settling the lines that concurrent edits contend for.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::bytes::is_binary;
use avcs_core::sha256_hex;
use avcs_objects::{Operation, OperationKind, OperationStatus};
use serde::Serialize;

use crate::aliases::Aliases;
use crate::cmp_utf16;
use crate::graph::oid;
use crate::limits::{Limit, Meter};
use crate::merge3::{
    ConflictRegion, OnConflict, dedup_in_order, diff_hunks, merge3, merge3_metered,
    whole_file_region,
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

/// The content of a merged file.
pub(crate) struct Synth {
    pub content: Vec<u8>,
    /// How many times a merge put it in the tree and nothing replaced it since.
    holders: usize,
}

/// A tree under construction.
pub(crate) struct Projection<'a> {
    pub tree: BTreeMap<String, String>,
    /// Merged files, by oid: those in the tree, and those an operation names.
    pub synth: HashMap<String, Synth>,
    /// The size of `synth`.
    synth_bytes: u64,
    /// The oids that the projected operations name. Any of them may still be read.
    named: HashSet<&'a str>,
}

impl Projection<'_> {
    /// Set the content of `path`.
    fn put(&mut self, path: String, oid: String) {
        if let Some(old) = self.tree.insert(path, oid) {
            self.release(&old);
        }
    }

    /// Set the content of `path` to the result of a merge.
    fn put_merged(&mut self, path: String, content: Vec<u8>) {
        let oid = synth_oid(&content);
        let size = &mut self.synth_bytes;
        let new = || {
            *size += content.len() as u64;
            Synth {
                content,
                holders: 0,
            }
        };
        self.synth.entry(oid.clone()).or_insert_with(new).holders += 1;
        self.put(path, oid);
    }

    fn remove(&mut self, path: &str) {
        if let Some(old) = self.tree.remove(path) {
            self.release(&old);
        }
    }

    /// Forget a merged file that left a path, unless another path has it or an operation
    /// names it.
    fn release(&mut self, oid: &str) {
        if self.named.contains(oid) {
            return;
        }
        // Nothing names it, so only merges put it in the tree and `holders` is exact.
        if let Some(s) = self.synth.get_mut(oid) {
            s.holders -= 1;
            if s.holders == 0 {
                self.synth_bytes -= s.content.len() as u64;
                self.synth.remove(oid);
            }
        }
    }
}

/// Base lines `[start, end)` that an edit replaced.
type Spans = Rc<[(usize, usize)]>;

/// The spans between pairs of blobs, so that each pair is compared once.
#[derive(Default)]
struct SpanMemo<'a> {
    /// By base and edited blob; `None` is one without content, which can gain it later.
    spans: HashMap<[Option<&'a str>; 2], Spans>,
    size: usize,
}

impl<'a> SpanMemo<'a> {
    /// Spans kept before starting over, about 16 MB.
    const MAX_SIZE: usize = 1 << 20;

    fn get(
        &mut self,
        pair: [Option<&'a str>; 2],
        diff: impl FnOnce() -> Result<Spans, ReduceError>,
    ) -> Result<Spans, ReduceError> {
        if let Some(known) = self.spans.get(&pair) {
            return Ok(known.clone());
        }
        let spans = diff()?;
        // An entry without spans takes space too.
        let size = spans.len() + 8;
        if self.size + size > Self::MAX_SIZE {
            *self = Self::default();
        }
        self.size += size;
        self.spans.insert(pair, spans.clone());
        Ok(spans)
    }
}

fn synth_oid(content: &[u8]) -> String {
    format!("blob_{}", &sha256_hex(content)[..32])
}

/// Replay `projected` (ascending indices) into a tree.
pub(crate) fn project<'a>(
    run: &Run<'a>,
    projected: &[usize],
) -> Result<Projection<'a>, ReduceError> {
    let g = &run.g;
    let aliases = Aliases::new(g, projected);
    let names = |i: &usize| {
        let body = &g.ops[*i].body;
        [&body.blob_oid, &body.base_blob_oid]
    };
    let mut p = Projection {
        tree: BTreeMap::new(),
        synth: HashMap::new(),
        synth_bytes: 0,
        named: projected
            .iter()
            .flat_map(names)
            .filter_map(|o| o.as_deref())
            .collect(),
    };
    let mut memo = SpanMemo::default();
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
                    p.put(path.clone(), blob);
                    trail.insert(path, vec![i]);
                }
            }
            OperationKind::EditFile => {
                if let (Some(path), Some(blob)) = (path, blob) {
                    let path = at(&path);
                    edit(run, &mut p, &mut trail, &mut memo, i, path, &blob)?;
                }
            }
            OperationKind::DeleteFile => {
                let path = at(path_or_target(op, &body.path));
                p.remove(&path);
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
                // The blob only moves, so it is not released.
                if let Some(blob) = p.tree.remove(&from) {
                    p.put(to.clone(), blob);
                    if let Some(t) = trail.remove(&from) {
                        trail.insert(to, t);
                    }
                }
            }
            OperationKind::Note | OperationKind::Other(_) => {}
        }
    }
    Ok(p)
}

/// Apply the change of operation `i` on top of what `path` already holds.
fn edit<'a>(
    run: &Run<'a>,
    p: &mut Projection,
    trail: &mut HashMap<String, Vec<usize>>,
    memo: &mut SpanMemo<'a>,
    i: usize,
    path: String,
    blob: &str,
) -> Result<(), ReduceError> {
    let find = |oid: &str| {
        let merged = p.synth.get(oid).map(|s| &s.content);
        merged.or_else(|| run.input.blobs.get(oid))
    };
    let content = |oid: &str| -> &[u8] { find(oid).map_or(&[], |b| b) };
    let present = |oid: &'a Option<String>| oid.as_deref().filter(|o| find(o).is_some());
    let op: &'a Operation = run.g.ops[i];
    let base_oid = present(&op.body.base_blob_oid);
    let base = base_oid.map_or(&[][..], content);
    let new = content(blob);
    let held = p.tree.get(&path);
    let current = held.map_or(base, |oid| content(oid));
    run.meter.read(base.len() + new.len() + current.len())?;

    let (merged, made_of) = if [base, new, current].into_iter().any(is_binary) {
        // Bytes cannot be merged by line. What is there stays.
        if held.is_some() {
            return Ok(());
        }
        (new.to_vec(), vec![i])
    } else {
        let base = text_of(base);
        let incumbents = trail.get(&path).cloned().unwrap_or_default();
        let base_lines: Vec<&str> = base.split('\n').collect();
        let mut spans: HashMap<usize, Spans> = HashMap::new();
        let arbitrate = |region: &ConflictRegion| {
            if incumbents.is_empty() {
                return Ok(None);
            }
            // Side 0 is everything applied so far. Only operations that themselves changed
            // the contended lines speak for it; otherwise a trusted edit elsewhere in the
            // file would defend an untrusted one here.
            let (start, end) = (region.base_start, region.base_end);
            let mut hit: Vec<usize> = Vec::new();
            for &incumbent in &incumbents {
                let spans = match spans.entry(incumbent) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => {
                        let op: &'a Operation = run.g.ops[incumbent];
                        let blob = present(&op.body.blob_oid);
                        new.insert(memo.get([base_oid, blob], || {
                            let blob = blob.map_or(&[][..], content);
                            run.meter.read(base.len() + blob.len())?;
                            let text = text_of(blob);
                            let lines: Vec<&str> = text.split('\n').collect();
                            run.meter.compare(base_lines.len(), lines.len())?;
                            let hunks = diff_hunks(&base_lines, &lines);
                            Ok(hunks.iter().map(|h| (h.start, h.end)).collect())
                        })?)
                    }
                };
                let touches = spans.iter().any(|&(s, e)| {
                    if s == e {
                        s >= start && s <= end
                    } else {
                        s < end && e > start
                    }
                });
                if touches {
                    hit.push(incumbent);
                }
            }
            if hit.is_empty() {
                hit = incumbents.clone();
            }
            let ops_of = |side: usize| if side == 0 { hit.clone() } else { vec![i] };
            Ok(judge(run, region, ops_of).map(|v| v.option))
        };
        let sides = [text_of(current), text_of(new)];
        let sides = [sides[0].as_ref(), sides[1].as_ref()];
        let compare = |a, b| run.meter.compare(a, b);
        let m = merge3_metered(&base, &sides, OnConflict::First, arbitrate, compare)?;
        (m.merged.into_bytes(), [incumbents, vec![i]].concat())
    };
    p.put_merged(path.clone(), merged);
    trail.insert(path, made_of);
    run.meter.check(Limit::MergedBytes, p.synth_bytes)
}

/// A file with concurrent edits that were all accepted.
pub(crate) struct Contended<'a> {
    file: String,
    ops: Vec<usize>,
    /// The base they are compared to.
    base: &'a Option<String>,
    /// The distinct contents they lead to, in order of their first edit.
    variants: Vec<Variant<'a>>,
}

/// A content that edits lead to. Many edits can name the same one, so everything about it is
/// found out once.
struct Variant<'a> {
    blob: &'a Option<String>,
    /// The edits, as ascending indices into [`Contended::ops`].
    sides: Vec<usize>,
}

pub(crate) fn contended_files<'a>(run: &Run<'a>) -> Vec<Contended<'a>> {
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
    let mut out = Vec::new();
    for (file, ops) in files {
        let ops = run.g.heads(&ops);
        if ops.len() < 2 {
            continue;
        }
        let bases = ops.iter().map(|&i| &run.g.ops[i].body.base_blob_oid);
        let text = |o: &'a Option<String>| o.as_deref().unwrap_or_default();
        if let Some(base) = bases.min_by(|a, b| cmp_utf16(text(a), text(b))) {
            let mut variants: Vec<Variant> = Vec::new();
            let mut index: HashMap<&Option<String>, usize> = HashMap::new();
            for (side, &i) in ops.iter().enumerate() {
                let blob = &run.g.ops[i].body.blob_oid;
                let at = *index.entry(blob).or_insert(variants.len());
                if at == variants.len() {
                    variants.push(Variant {
                        blob,
                        sides: Vec::new(),
                    });
                }
                variants[at].sides.push(side);
            }
            out.push(Contended {
                file: file.to_owned(),
                ops,
                base,
                variants,
            });
        }
    }
    out
}

/// Account for everything [`file_conflicts`] will do, before any of it.
pub(crate) fn check_contended(run: &Run, files: &[Contended]) -> Result<(), ReduceError> {
    let mut bytes = 0;
    for f in files {
        // A conflict quotes each distinct content at most once.
        let base = content(run, f.base);
        let quoted = f.variants.iter().map(|v| text_len(content(run, v.blob)));
        bytes += text_len(base) + quoted.sum::<u64>();
        run.meter.check(Limit::ConflictBytes, bytes)?;

        let shape = |b| run.shapes.get(b);
        let changed: Vec<&Variant> = f
            .variants
            .iter()
            .filter(|v| v.blob != f.base && content(run, v.blob) != base)
            .collect();
        if shape(f.base).mergeable && changed.iter().all(|v| shape(v.blob).mergeable) {
            for v in changed {
                // Counted for every edit: equal contents are compared once, but the regions
                // still list each edit.
                for _ in &v.sides {
                    run.meter
                        .compare(shape(f.base).lines, shape(v.blob).lines)?;
                }
            }
        }
    }
    Ok(())
}

/// `content` as text, where whatever is not UTF-8 is replaced. Same as
/// [`String::from_utf8_lossy`], but takes no more memory than the text needs.
fn text_of(content: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(content) {
        return text.into();
    }
    let mut text = String::with_capacity(text_len(content) as usize);
    for chunk in content.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text.into()
}

/// How many bytes `content` has as text, where whatever is not UTF-8 is replaced.
fn text_len(content: &[u8]) -> u64 {
    let replacement = char::REPLACEMENT_CHARACTER.len_utf8();
    let len = |c: std::str::Utf8Chunk| {
        c.valid().len()
            + if c.invalid().is_empty() {
                0
            } else {
                replacement
            }
    };
    content.utf8_chunks().map(|c| len(c) as u64).sum()
}

/// A content by oid; a missing one reads as empty.
fn content<'a>(run: &Run<'a>, oid: &Option<String>) -> &'a [u8] {
    let blob = oid.as_ref().and_then(|o| run.input.blobs.get(o));
    blob.map_or(&[], |b| b)
}

/// Find the files whose accepted concurrent edits overlap, comparing all of them at once.
/// [`check_contended`] must have allowed it.
fn file_conflicts(run: &Run, files: Vec<Contended>) -> Vec<(FileConflict, Vec<usize>)> {
    let mut out = Vec::new();
    for Contended {
        file,
        ops,
        base,
        variants,
    } in files
    {
        let base = content(run, base);
        let atomic = is_binary(base) || variants.iter().any(|v| is_binary(content(run, v.blob)));
        let base = text_of(base);
        let texts: Vec<_> = variants
            .iter()
            .map(|v| text_of(content(run, v.blob)))
            .collect();
        let texts: Vec<&str> = texts.iter().map(|t| t.as_ref()).collect();
        let regions = if atomic {
            let distinct = dedup_in_order(texts.into_iter().filter(|t| *t != base));
            if distinct.len() < 2 {
                continue;
            }
            vec![whole_file_region(
                &base,
                base.split('\n').count(),
                &distinct,
            )]
        } else {
            let mut merged = merge3(&base, &texts, OnConflict::Base, |_| None);
            // Merged by line, the sides are variants. The conflict is between their edits.
            // Compared whole, they index the distinct texts and stay as they are.
            if !merged.atomic {
                for option in merged.conflicts.iter_mut().flat_map(|c| &mut c.options) {
                    let edits = option.sides.iter().flat_map(|&v| &variants[v].sides);
                    option.sides = edits.copied().collect();
                    option.sides.sort_unstable();
                }
            }
            merged.conflicts
        };
        if !regions.is_empty() {
            let conflict = FileConflict {
                file,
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
    materialize_within(input, &Limit::max)
}

pub(crate) fn materialize_within(
    input: ReduceInput,
    max: &dyn Fn(Limit) -> u64,
) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
    let mut run = Run::new(input, Meter::new(max))?;
    let mut open = Vec::new();
    let files = contended_files(&run);
    check_contended(&run, &files)?;
    for (mut fc, ops) in file_conflicts(&run, files) {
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
