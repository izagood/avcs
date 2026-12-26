//! Applying operations to the tree, and settling the lines that concurrent edits contend for.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::bytes::is_binary;
use avcs_core::sha256_hex;
use avcs_objects::{Operation, OperationKind, OperationStatus};
use serde::Serialize;

use crate::aliases::Aliases;
use crate::cmp_utf16;
use crate::graph::oid;
use crate::limits::{Limit, Meter, TextShape};
use crate::losses::{Contest, Lose, Loss, Losses, Merging, WORK};
use crate::merge3::{
    ConflictRegion, MAX_LINES, OnConflict, RegionOption, dedup_in_order, diff_bytes, diff_hunks,
    merge3_metered, whole_file_region,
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
    chosen: usize,
    rejected: Vec<usize>,
    scores: Vec<OptionScore>,
}

/// The option that policy picks by `score` and `excluded`, or `None` to leave it to a person.
/// Equal scores are never decided, least of all by age.
fn pick(options: impl Iterator<Item = (f64, bool)> + Clone) -> Option<usize> {
    let live = options.enumerate().filter(|(_, (_, excluded))| !excluded);
    let top = live.clone().map(|(_, o)| o.0).max_by(f64::total_cmp)?;
    let mut winners = live.filter(|(_, o)| o.0 == top);
    match (winners.next(), winners.next()) {
        (Some((option, _)), None) => Some(option),
        _ => None,
    }
}

/// Decide a region by policy, or `None` to leave it to a person. `ops` are the edits that its
/// sides index.
///
/// An option is worth its strongest operation, and one operation that is blocked or reserved
/// for a person rules it out.
fn judge(run: &Run, region: &ConflictRegion, ops: &[usize]) -> Option<Verdict> {
    let mut options = Vec::new();
    for option in &region.options {
        let sides = option.sides.iter().filter_map(|&side| ops.get(side));
        let weighed = sides.map(|&i| (i, run.weigh(i)));
        let excluded = weighed.clone().any(|(_, w)| w.1);
        let (best, (score, _)) = weighed.min_by(|(a, x), (b, y)| {
            y.0.total_cmp(&x.0)
                .then_with(|| cmp_utf16(oid(run.g.ops[*a]), oid(run.g.ops[*b])))
        })?;
        options.push((best, score, excluded));
    }
    let option = pick(options.iter().map(|o| (o.1, o.2)))?;
    Some(Verdict {
        chosen: options[option].0,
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

/// The operations that the current content of a path is made of.
#[derive(Default)]
struct Trail<'a> {
    ops: Vec<usize>,
    /// The first of them as seen from an edit with this base, for the next one that has it too.
    seen: Option<(Option<&'a str>, Vec<Incumbent>)>,
}

impl Trail<'_> {
    fn of(op: usize) -> Self {
        Self {
            ops: vec![op],
            seen: None,
        }
    }
}

/// Looking up what an edit changed counts as looking at this many.
pub(crate) const LOOKUP: usize = 8;

/// An edit that is part of what a path holds, as seen from a later one.
struct Incumbent {
    /// The base lines it changed.
    spans: Spans,
    score: f64,
    excluded: bool,
}

impl Incumbent {
    /// Whether it changed base lines `[start, end)`, or inserted lines next to them.
    fn touches(&self, start: usize, end: usize) -> bool {
        // The spans are in order and apart.
        let from = self.spans.partition_point(|&(_, e)| e < start);
        let near = self.spans[from..].iter().take_while(|&&(s, _)| s <= end);
        near.into_iter()
            .any(|&(s, e)| s == e || (s < end && e > start))
    }
}

/// The content of a file that an edit left in the tree.
pub(crate) struct Synth<'a> {
    pub content: SynthContent<'a>,
    text: TextShape,
    /// How many times an edit put it in the tree and nothing replaced it since.
    holders: usize,
}

pub(crate) enum SynthContent<'a> {
    /// The result of a merge.
    Merged(Vec<u8>),
    /// What an edit says, as it is: the oid and the content of its blob.
    Edit(&'a str, &'a [u8]),
}

impl SynthContent<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Merged(content) => content,
            Self::Edit(_, content) => content,
        }
    }

    /// The bytes it takes itself.
    fn held(&self) -> u64 {
        match self {
            Self::Merged(content) => content.len() as u64,
            Self::Edit(..) => 0,
        }
    }
}

/// A tree under construction.
pub(crate) struct Projection<'a> {
    pub tree: BTreeMap<String, String>,
    /// What edits left, by oid: what is in the tree, and what an operation names.
    pub synth: HashMap<String, Synth<'a>>,
    /// The size of what was merged in `synth`.
    synth_bytes: u64,
    /// The oids in `synth` of the blobs that edits left as they are, so that each is hashed once.
    edit_oids: HashMap<&'a str, String>,
    /// The oids that the projected operations name. Any of them may still be read.
    named: HashSet<&'a str>,
}

impl<'a> Projection<'a> {
    /// Set the content of `path`.
    fn put(&mut self, path: String, oid: String) {
        if let Some(old) = self.tree.insert(path, oid) {
            self.release(&old);
        }
    }

    /// Set the content of `path` to the result of a merge, which reads as `text`.
    fn put_merged(&mut self, path: String, content: Vec<u8>, text: TextShape) {
        let oid = synth_oid(&content);
        let size = &mut self.synth_bytes;
        let new = || {
            *size += content.len() as u64;
            Synth {
                content: SynthContent::Merged(content),
                text,
                holders: 0,
            }
        };
        self.synth.entry(oid.clone()).or_insert_with(new).holders += 1;
        self.put(path, oid);
    }

    /// Set the content of `path` to that of the blob `blob`, which reads as `text`. Gives the same
    /// tree as [`Self::put_merged`] with a copy of it.
    fn put_edit(&mut self, path: String, blob: &'a str, content: &'a [u8], text: TextShape) {
        let known = self.edit_oids.entry(blob);
        let oid = known.or_insert_with(|| synth_oid(content)).clone();
        let new = || Synth {
            content: SynthContent::Edit(blob, content),
            text,
            holders: 0,
        };
        let synth = self.synth.entry(oid.clone()).or_insert_with(new);
        synth.holders += 1;
        // The copy that a merge made of the same content is not needed any more.
        self.synth_bytes -= synth.content.held();
        if let SynthContent::Merged(_) = synth.content {
            synth.content = SynthContent::Edit(blob, content);
        }
        self.put(path, oid);
    }

    /// The blob that has the content of `oid`: contents of the same blob are the same.
    fn source<'s>(&'s self, oid: &'s str) -> &'s str {
        match self.synth.get(oid).map(|s| &s.content) {
            Some(SynthContent::Edit(blob, _)) => blob,
            _ => oid,
        }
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
                self.synth_bytes -= s.content.held();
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

/// How the text begins that the oid of a stored blob is the hash of.
const STORED_BLOB: &str = "blob {";

/// The oid of content that an edit or a merge left in the tree. It is made from the content alone
/// and is never the oid of a stored blob, so the two are kept apart wherever only an oid is
/// written down.
pub(crate) fn synth_oid(content: &[u8]) -> String {
    let mut hash = sha256_hex(content);
    if content.starts_with(STORED_BLOB.as_bytes()) {
        // JSON never goes on with a hex digit there.
        hash = sha256_hex(format!("{STORED_BLOB}{hash}"));
    }
    format!("blob_{}", &hash[..32])
}

/// Replay `projected` (ascending indices) into a tree. Also tells what is lost of the operations
/// `of`.
pub(crate) fn project<'a>(
    run: &Run<'a>,
    projected: &[usize],
    of: Option<&'a HashSet<String>>,
) -> Result<(Projection<'a>, Vec<Loss>), ReduceError> {
    let aliases = Aliases::new(&run.g, projected);
    let left = Cell::new(WORK);
    let lose = of.map(|of| Lose {
        of,
        superseded: run.with_status(&[OperationStatus::Superseded]),
        left: &left,
    });
    replay(run, &run.g.topological(projected), &aliases, lose)
}

/// [`project`] where `projected` are in the order in which they are replayed.
pub(crate) fn replay<'a>(
    run: &Run<'a>,
    projected: &[usize],
    aliases: &Aliases<'a>,
    lose: Option<Lose<'_, 'a>>,
) -> Result<(Projection<'a>, Vec<Loss>), ReduceError> {
    let g = &run.g;
    let names = |i: &usize| {
        let body = &g.ops[*i].body;
        [&body.blob_oid, &body.base_blob_oid]
    };
    let mut p = Projection {
        tree: BTreeMap::new(),
        synth: HashMap::new(),
        synth_bytes: 0,
        edit_oids: HashMap::new(),
        named: projected
            .iter()
            .flat_map(names)
            .filter_map(|o| o.as_deref())
            .collect(),
    };
    let mut memo = SpanMemo::default();
    let resolve = |path: &str, i| aliases.resolve(g, path, i).to_owned();
    let mut losses = lose.map(|lose| Losses::new(run, projected, lose, resolve));
    // Which operations the current content of each path is made of.
    let mut trails: HashMap<String, Trail> = HashMap::new();
    let filled = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());

    for &i in projected {
        run.meter.go_on()?;
        let (op, body) = (g.ops[i], &g.ops[i].body);
        let at = |path: &str| aliases.resolve(g, path, i).to_owned();
        let (path, blob) = (filled(&body.path), filled(&body.blob_oid));
        match body.kind {
            OperationKind::PutFile => {
                if let (Some(path), Some(blob)) = (path, blob) {
                    let path = at(&path);
                    p.put(path.clone(), blob);
                    let with = trails.insert(path.clone(), Trail::of(i));
                    if let (Some(losses), Some(with)) = (&mut losses, with) {
                        losses.replaced(run, i, &path, &with.ops);
                    }
                }
            }
            OperationKind::EditFile => {
                let blob = body.blob_oid.as_deref().filter(|b| !b.is_empty());
                if let (Some(path), Some(blob)) = (path, blob) {
                    let path = at(&path);
                    edit(
                        run,
                        &mut p,
                        &mut trails,
                        (&mut memo, &mut losses),
                        i,
                        path,
                        blob,
                    )?;
                }
            }
            OperationKind::DeleteFile => {
                let path = at(path_or_target(op, &body.path));
                p.remove(&path);
                trails.remove(&path);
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
                    if let Some(t) = trails.remove(&from) {
                        trails.insert(to, t);
                    }
                }
            }
            OperationKind::Note | OperationKind::Other(_) => {}
        }
    }
    Ok((p, losses.map_or_else(Vec::new, |l| l.into_found(run))))
}

/// Apply the change of operation `i` on top of what `path` already holds.
fn edit<'a>(
    run: &Run<'a>,
    p: &mut Projection<'a>,
    trails: &mut HashMap<String, Trail<'a>>,
    (memo, losses): (&mut SpanMemo<'a>, &mut Option<Losses<'_, 'a>>),
    i: usize,
    path: String,
    blob: &'a str,
) -> Result<(), ReduceError> {
    let find = |oid: &str| -> Option<&[u8]> {
        let left = p.synth.get(oid).map(|s| s.content.bytes());
        left.or_else(|| run.input.blobs.get(oid).map(|b| &b[..]))
    };
    let content = |oid: &str| find(oid).unwrap_or_default();
    let shape = |oid: &str| {
        let merged = p.synth.get(oid).map(|s| s.text);
        merged.unwrap_or_else(|| run.shapes.get(Some(oid)).text)
    };
    let present = |oid: &'a Option<String>| oid.as_deref().filter(|o| find(o).is_some());
    let op: &'a Operation = run.g.ops[i];
    let base_oid = present(&op.body.base_blob_oid);
    let base = base_oid.map_or(&[][..], content);
    let new = content(blob);
    let held = p.tree.get(&path);
    let current = held.map_or(base, |oid| content(oid));
    let base_shape = base_oid.map_or(TextShape::EMPTY, shape);
    let new_shape = shape(blob);
    let current_shape = held.map_or(base_shape, |oid| shape(oid));
    let binary = [base, new, current].into_iter().any(is_binary);
    // Nobody else changed the file, so there is nothing to merge: the result is what the edit says.
    let same_blob = held.is_none_or(|h| base_oid.map(|b| p.source(b)) == Some(p.source(h)));
    let as_it_is = !binary && new_shape.utf8;
    if !(as_it_is && same_blob) {
        run.meter
            .read(base_shape.bytes + new_shape.bytes + current_shape.bytes)?;
    }
    if as_it_is && (same_blob || base == current) {
        let trail = trails.entry(path.clone()).or_default();
        trail.seen.take_if(|(base, _)| *base != base_oid);
        trail.ops.push(i);
        // Reading what another edit left, it is there under this oid already.
        if let Some(synth) = p.synth.get_mut(blob) {
            synth.holders += 1;
            p.put(path, blob.to_owned());
        } else if let Some(content) = run.input.blobs.get(blob) {
            p.put_edit(path, blob, content, new_shape);
        } else {
            p.put_merged(path, Vec::new(), TextShape::EMPTY);
        }
        return Ok(());
    }

    let merging = |with| Merging {
        op: i,
        path: &path,
        base: base_oid,
        held: current,
        with,
    };
    let (merged, merged_shape) = if binary {
        // Bytes cannot be merged by line. What is there stays.
        if held.is_some() {
            if let Some(losses) = losses {
                let with = trails.get(&path).map_or(&[][..], |t| &t.ops);
                losses.merged(run, merging(with), None, &content)?;
            }
            return Ok(());
        }
        // Counted before it is copied. What it takes the place of may go, so by itself.
        run.meter.merge(new.len() as u64)?;
        trails.insert(path.clone(), Trail::default());
        (new.to_vec(), new_shape)
    } else {
        let named = [base_oid, Some(blob), held.map(|h| p.source(h))];
        for oid in named.into_iter().flatten() {
            run.meter.split(&run.shapes, oid)?;
        }
        // Merging holds each of them as text, and the result next to them.
        let texts = base_shape.bytes + new_shape.bytes + current_shape.bytes;
        run.meter.merge(texts)?;
        let base = text_of(base, base_shape);
        let trail = trails.entry(path.clone()).or_default();
        let applied = &trail.ops[..];
        // Only for a file that is merged by line; others can have far too many.
        let base_lines = OnceCell::new();
        let mut look = |incumbent: usize| {
            let op: &'a Operation = run.g.ops[incumbent];
            let blob = present(&op.body.blob_oid);
            let spans = memo.get([base_oid, blob], || {
                let blob_shape = blob.map_or(TextShape::EMPTY, shape);
                run.meter.read(base_shape.bytes + blob_shape.bytes)?;
                let text = text_of(blob.map_or(&[][..], content), blob_shape);
                let base_lines: &Vec<&str> = base_lines.get_or_init(|| base.split('\n').collect());
                let count = text.split('\n').count();
                run.meter.compare(base_lines.len(), count)?;
                // The size is checked before comparing.
                if count > MAX_LINES {
                    let held = texts + blob_shape.bytes + diff_bytes(base_lines.len(), count);
                    run.meter.merge(held)?;
                }
                let mut lines: Vec<&str> = Vec::with_capacity(count);
                lines.extend(text.split('\n'));
                let hunks = diff_hunks(base_lines, &lines);
                Ok(hunks.iter().map(|h| (h.start, h.end)).collect())
            })?;
            let (score, excluded) = run.weigh(incumbent);
            Ok::<_, ReduceError>(Incumbent {
                spans,
                score,
                excluded,
            })
        };
        let seen = trail.seen.take().filter(|(base, _)| *base == base_oid);
        let mut incumbents = seen.map_or_else(Vec::new, |s| s.1);
        // A content that is missing can still turn up, as the result of a merge.
        let mut keep = true;
        let mut contests = Vec::new();
        let mut arbitrate = |region: &ConflictRegion| {
            if applied.is_empty() {
                return Ok::<_, ReduceError>(None);
            }
            run.meter.settle(applied.len())?;
            let missing = &applied[incumbents.len()..];
            run.meter.settle(missing.len().saturating_mul(LOOKUP))?;
            for &i in missing {
                keep &= present(&run.g.ops[i].body.blob_oid).is_some();
                incumbents.push(look(i)?);
            }
            // Side 0 is everything applied so far. Only operations that themselves changed
            // the contended lines speak for it; otherwise a trusted edit elsewhere in the
            // file would defend an untrusted one here.
            let strongest = |a: Option<(f64, bool)>, b: &Incumbent| {
                let (score, excluded) = a.unwrap_or((b.score, false));
                let score = if b.score > score { b.score } else { score };
                Some((score, excluded || b.excluded))
            };
            let (start, end) = (region.base_start, region.base_end);
            let hit = incumbents.iter().filter(|i| i.touches(start, end));
            let there = hit.fold(None, strongest);
            let there = there.or_else(|| incumbents.iter().fold(None, strongest));
            // Two sides that differ make two options, each with one of them.
            let weight = |side: usize| match side {
                0 => there.unwrap_or_default(),
                _ => run.weigh(i),
            };
            Ok(pick(region.options.iter().map(|o| weight(o.sides[0]))))
        };
        let sides = [text_of(current, current_shape), text_of(new, new_shape)];
        let sides = [sides[0].as_ref(), sides[1].as_ref()];
        let compare = |a, b| run.meter.compare(a, b);
        let arbitrate = |region: &ConflictRegion| {
            let chosen = arbitrate(region)?;
            contests.push(Contest {
                lines: region.base_start..region.base_end,
                taken: chosen.is_some_and(|option| region.options[option].sides[0] > 0),
            });
            Ok(chosen)
        };
        let mut same = Vec::new();
        let alike = |lines| same.push(lines);
        let m = merge3_metered(&base, &sides, OnConflict::First, arbitrate, compare, alike)?;
        contests.extend(same.into_iter().map(|lines| Contest {
            lines,
            taken: false,
        }));
        if let Some(losses) = losses {
            let contests = (!m.atomic || m.conflicts.is_empty()).then_some(&contests[..]);
            losses.merged(run, merging(applied), contests, &content)?;
        }
        if keep {
            trail.seen = Some((base_oid, incumbents));
        }
        let merged_shape = TextShape::utf8(m.merged.len() as u64);
        (m.merged.into_bytes(), merged_shape)
    };
    p.put_merged(path.clone(), merged, merged_shape);
    trails.entry(path).or_default().ops.push(i);
    run.meter.hold(p.synth_bytes)
}

/// A file with concurrent edits that were all accepted.
struct Contended<'a> {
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

/// The files that some of `accepted` (ascending) edit concurrently.
fn contended_files<'a>(
    run: &Run<'a>,
    accepted: &[usize],
    aliases: &Aliases<'a>,
) -> Result<Vec<Contended<'a>>, ReduceError> {
    // By resolved path: two edits can reach one file under its old and its new name.
    let mut files: Vec<(&str, Vec<usize>)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for &i in accepted {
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
        run.meter.go_on()?;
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
    Ok(out)
}

/// Account for what comparing the contents of `files` takes, before any of it.
fn check_contended(run: &Run, files: &[Contended]) -> Result<(), ReduceError> {
    for f in files {
        run.meter.check_file(&run.shapes, &run.g, &f.ops)?;
        let named = f.variants.iter().map(|v| v.blob);
        for oid in named.chain([f.base]).flatten() {
            run.meter.split(&run.shapes, oid)?;
        }
        // A conflict quotes each distinct content at most once.
        let base = content(run, f.base);
        let shape = |b: &Option<String>| run.shapes.get(b.as_deref());
        let quoted = f.variants.iter().map(|v| shape(v.blob).text.bytes);
        run.meter
            .quote(shape(f.base).text.bytes + quoted.sum::<u64>())?;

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
/// [`String::from_utf8_lossy`], but goes over a content of the given `shape` only once, and
/// takes no more memory than the text.
fn text_of(content: &[u8], shape: TextShape) -> Cow<'_, str> {
    debug_assert_eq!(shape, TextShape::of(content));
    if shape.utf8 {
        return String::from_utf8_lossy(content);
    }
    let mut text = String::with_capacity(shape.bytes as usize);
    for chunk in content.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text.into()
}

/// A content by oid; a missing one reads as empty.
fn content<'a>(run: &Run<'a>, oid: &Option<String>) -> &'a [u8] {
    let blob = oid.as_ref().and_then(|o| run.input.blobs.get(o));
    blob.map_or(&[], |b| b)
}

/// The bytes that `region` takes besides the text it quotes, about: its options, who is behind
/// them, and how they were weighed.
fn listed(region: &ConflictRegion) -> u64 {
    let option = |o: &RegionOption| 256 + 8 * o.sides.len() as u64;
    128 + region.options.iter().map(option).sum::<u64>()
}

/// Compare all accepted concurrent edits of a file at once, and tell where they overlap.
/// [`check_contended`] must have allowed it.
fn file_conflict(
    run: &Run,
    f: Contended,
) -> Result<Option<(FileConflict, Vec<usize>)>, ReduceError> {
    let base = content(run, f.base);
    let atomic = is_binary(base) || f.variants.iter().any(|v| is_binary(content(run, v.blob)));
    let text = |oid: &Option<String>| {
        let shape = run.shapes.get(oid.as_deref()).text;
        text_of(content(run, oid), shape)
    };
    let base = text(f.base);
    let texts: Vec<_> = f.variants.iter().map(|v| text(v.blob)).collect();
    let texts: Vec<&str> = texts.iter().map(|t| t.as_ref()).collect();
    let regions = if atomic {
        let distinct = dedup_in_order(texts.into_iter().filter(|t| *t != base));
        if distinct.len() < 2 {
            return Ok(None);
        }
        let lines = base.split('\n').count();
        vec![whole_file_region(&base, lines, &distinct)]
    } else {
        // What it takes was counted before.
        let go_on = |_, _| run.meter.go_on();
        let mut merged =
            merge3_metered(&base, &texts, OnConflict::Base, |_| Ok(None), go_on, |_| ())?;
        // Merged by line, the sides are variants. The conflict is between their edits.
        // Compared whole, they index the distinct texts and stay as they are.
        if !merged.atomic {
            for option in merged.conflicts.iter_mut().flat_map(|c| &mut c.options) {
                let edits = option.sides.iter().flat_map(|&v| &f.variants[v].sides);
                option.sides = edits.copied().collect();
                option.sides.sort_unstable();
            }
        }
        merged.conflicts
    };
    if regions.is_empty() {
        return Ok(None);
    }
    run.meter.quote(regions.iter().map(listed).sum())?;
    let conflict = FileConflict {
        file: f.file,
        ops: f.ops.iter().map(|&i| run.oid(i)).collect(),
        regions,
        atomic,
    };
    Ok(Some((conflict, f.ops)))
}

/// Find the files whose accepted concurrent edits overlap, and hand each to `found`.
pub(crate) fn file_conflicts(
    run: &Run,
    found: impl FnMut(FileConflict, Vec<usize>),
) -> Result<(), ReduceError> {
    let accepted = run.with_status(&[OperationStatus::Accepted]);
    let aliases = Aliases::new(&run.g, &accepted);
    file_conflicts_of(run, &accepted, &aliases, found)
}

/// [`file_conflicts`] among `accepted` (ascending).
pub(crate) fn file_conflicts_of<'a>(
    run: &Run<'a>,
    accepted: &[usize],
    aliases: &Aliases<'a>,
    mut found: impl FnMut(FileConflict, Vec<usize>),
) -> Result<(), ReduceError> {
    let files = contended_files(run, accepted, aliases)?;
    check_contended(run, &files)?;
    for f in files {
        if let Some((conflict, ops)) = file_conflict(run, f)? {
            found(conflict, ops);
        }
    }
    Ok(())
}

/// Reduce operations to a tree and report every conflict, including edits that overlap.
///
/// Lines that policy can award are recorded as decisions. The rest are conflicts: the tree
/// holds a deterministic choice for them, and a person has to confirm or change it.
pub fn materialize(input: ReduceInput) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
    materialize_until(input, &|| false)
}

/// [`materialize`], which gives up with [`ReduceError::Stopped`] soon after `stop` returns true.
///
/// It is asked again and again, so it has to be quick, and must not change its mind.
pub fn materialize_until(
    input: ReduceInput,
    stop: &dyn Fn() -> bool,
) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
    materialize_within(input, &Limit::max, stop)
}

/// [`materialize_until`] with other limits, for tests: whoever has others does not agree with the
/// rest on what can be reduced.
#[doc(hidden)]
pub fn materialize_within(
    input: ReduceInput,
    max: &dyn Fn(Limit) -> u64,
    stop: &dyn Fn() -> bool,
) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
    let (reduction, conflicts, _) = materialize_losing(input, max, stop, None)?;
    Ok((reduction, conflicts))
}

/// [`materialize_within`], which also tells what is lost of the operations `of`.
#[doc(hidden)]
pub fn materialize_losing<'a>(
    input: ReduceInput<'a>,
    max: &'a dyn Fn(Limit) -> u64,
    stop: &'a dyn Fn() -> bool,
    of: Option<&'a HashSet<String>>,
) -> Result<(Reduction, Vec<FileConflict>, Vec<Loss>), ReduceError> {
    let mut run = Run::new(input, Meter::new(max, stop), true)?;
    let mut found = Vec::new();
    file_conflicts(&run, |fc, ops| found.push((fc, ops)))?;
    let open = settle(&mut run, found)?;
    let (reduction, losses) = run.finish_losing(of)?;
    Ok((reduction, open, losses))
}

/// Record what policy decides about the overlaps in `found`, and what it leaves to a person, which
/// is returned.
pub(crate) fn settle(
    run: &mut Run,
    found: Vec<(FileConflict, Vec<usize>)>,
) -> Result<Vec<FileConflict>, ReduceError> {
    let mut open = Vec::new();
    for (mut fc, ops) in found {
        let key = format!("file:{}", fc.file);
        let mut seen = HashSet::new();
        let mut undecided = Vec::new();
        for region in std::mem::take(&mut fc.regions) {
            run.meter.go_on()?;
            let verdict = if fc.atomic {
                None
            } else {
                judge(run, &region, &ops)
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
                    policy_version: run.input.policy.version.clone(),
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
    Ok(open)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_the_same_as_when_it_is_replaced_by_the_standard_library() {
        let parts: [&[u8]; 8] = [
            b"",
            b"a",
            "\u{e9}".as_bytes(),
            "\u{ac00}".as_bytes(),
            "\u{1f600}".as_bytes(),
            b"\xff",
            b"\xe2\x82",
            // Its replacement is as long as itself.
            b"\xf0\x9f\x98",
        ];
        let mut same_size = 0;
        for a in parts {
            for b in parts {
                for c in parts {
                    let content = [a, b, c].concat();
                    let shape = TextShape::of(&content);
                    let expected = String::from_utf8_lossy(&content);
                    assert_eq!(text_of(&content, shape), expected, "{content:?}");
                    assert_eq!(shape.bytes, expected.len() as u64, "{content:?}");
                    let utf8 = std::str::from_utf8(&content).is_ok();
                    assert_eq!(shape.utf8, utf8, "{content:?}");
                    same_size += u32::from(!utf8 && expected.len() == content.len());
                }
            }
        }
        assert!(same_size > 0);
    }

    #[test]
    fn an_edit_touches_the_lines_it_changed_and_those_it_inserted_next_to() {
        // Every set of spans within five lines, in order and apart: a line is changed or not,
        // and something is inserted before it or not.
        let lines = 5;
        for bits in 0..1u32 << (2 * lines + 1) {
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for at in 0..=lines {
                let inserted = bits >> (2 * at) & 1 == 1;
                let changed = at < lines && bits >> (2 * at + 1) & 1 == 1;
                match spans.last_mut() {
                    Some(last) if last.1 == at => last.1 += usize::from(changed),
                    _ if changed => spans.push((at, at + 1)),
                    _ if inserted => spans.push((at, at)),
                    _ => {}
                }
            }
            let edit = Incumbent {
                spans: spans.iter().copied().collect(),
                score: 0.0,
                excluded: false,
            };
            for start in 0..=lines {
                for end in start..=lines {
                    let touches = |&(s, e): &(usize, usize)| match s == e {
                        true => s >= start && s <= end,
                        false => s < end && e > start,
                    };
                    let expected = spans.iter().any(touches);
                    assert_eq!(
                        edit.touches(start, end),
                        expected,
                        "{spans:?} {start}..{end}"
                    );
                }
            }
        }
    }
}
