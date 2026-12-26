//! Which edits lose lines to others that were not built on them, for whoever has to know what a
//! reduction makes of some operations. It is told while the files are put together: what they hold in
//! the end does not tell whose lines are there.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use avcs_core::bytes::is_binary;
use avcs_objects::{Operation, OperationKind};

use crate::graph::{has, oid};
use crate::merge3::{MAX_LINES, diff_hunks};
use crate::reducer::{ReduceError, Run, path_or_target};

/// Something that an operation wrote and that is not in its file, because of an operation that was
/// not built on it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Loss {
    /// The operation.
    pub op: String,
    /// The lines that it changed, and the blob whose lines these are: all of them if it is not
    /// compared by line. `None` if it is too much work to find out whether it lost any.
    pub place: Option<(String, Range<usize>)>,
    /// The file.
    pub path: Arc<str>,
    /// Whether what it wrote there is certainly not in the file. Else it can be there after all.
    pub certain: bool,
}

/// How much work it is at most to find out: about so many steps.
pub(crate) const WORK: u64 = 2_000_000_000;
/// Changes that are kept before starting over, about 32 MB.
const KEPT: usize = 1 << 20;
const ALL: Range<usize> = 0..usize::MAX;

/// An operation, and the blob and the lines of it as in [`Loss::place`].
type Found<'a> = (usize, Option<(&'a str, usize, usize)>);

/// Lines that were replaced, and where what is there instead is in the other content.
#[derive(Clone)]
struct Change {
    old: Range<usize>,
    new: Range<usize>,
}

/// Whether two spans of the same lines have one in common, or are next to each other where one of
/// them is empty.
fn touch(a: &Range<usize>, b: &Range<usize>) -> bool {
    match a.is_empty() || b.is_empty() {
        true => a.start <= b.end && b.start <= a.end,
        false => a.start < b.end && b.start < a.end,
    }
}

/// Lines that both a file and an edit of it had changed.
pub(crate) struct Contest {
    pub lines: Range<usize>,
    /// Whether the file has those of the edit now.
    pub taken: bool,
}

/// An edit that is merged into a file.
pub(crate) struct Merging<'r, 'a> {
    pub op: usize,
    pub path: &'r str,
    pub base: Option<&'a str>,
    /// What the file held before.
    pub held: &'r [u8],
    /// The operations that this was made of.
    pub with: &'r [usize],
}

/// What to find out about.
#[derive(Clone)]
pub(crate) struct Lose<'r, 'a> {
    /// The operations that are of interest.
    pub of: &'a HashSet<String>,
    /// The operations that others, which were built on them, carry the effect of.
    pub superseded: Vec<usize>,
    /// How much work may still be done, for all files together.
    pub left: &'r Cell<u64>,
}

/// Notes what is lost.
pub(crate) struct Losses<'r, 'a> {
    /// Only these operations are of interest.
    of: &'a HashSet<String>,
    /// Those of them that are not merged themselves, as others that were built on them say all that
    /// they do, by path.
    carried: HashMap<String, Vec<usize>>,
    /// By file, and there by operation and place: whether that is certain.
    found: HashMap<Arc<str>, HashMap<Found<'a>, bool>>,
    changes: HashMap<[&'a str; 2], Rc<[Change]>>,
    kept: usize,
    left: &'r Cell<u64>,
}

impl<'r, 'a> Losses<'r, 'a> {
    /// `projected` are the operations that the files are made of, and `resolve` tells what one of
    /// them means by a path.
    pub fn new(
        run: &Run,
        projected: &[usize],
        lose: Lose<'r, 'a>,
        resolve: impl Fn(&str, usize) -> String,
    ) -> Self {
        let Lose {
            of,
            superseded,
            left,
        } = lose;
        let mut carried: HashMap<String, Vec<usize>> = HashMap::new();
        for i in superseded {
            let op = run.g.ops[i];
            let writes = [OperationKind::PutFile, OperationKind::EditFile].contains(&op.body.kind);
            if writes && of.contains(oid(op)) {
                let path = resolve(path_or_target(op, &op.body.path), i);
                carried.entry(path).or_default().push(i);
            }
        }
        let mut losses = Self {
            of,
            carried: HashMap::new(),
            found: HashMap::new(),
            changes: HashMap::new(),
            kept: 0,
            left,
        };
        // Whatever was built on them can have been left out.
        let writes = projected.iter().copied().filter(|i| {
            use OperationKind::{DeleteFile, EditFile, PutFile};
            matches!(run.g.ops[*i].body.kind, PutFile | EditFile | DeleteFile)
        });
        let mut by_path: HashMap<String, Vec<usize>> = HashMap::new();
        for i in writes.filter(|_| !carried.is_empty()) {
            let op = run.g.ops[i];
            let path = resolve(path_or_target(op, &op.body.path), i);
            by_path.entry(path).or_default().push(i);
        }
        for (path, ops) in &carried {
            let carriers = by_path.get(path).map_or(&[][..], |ops| ops);
            let covered = run.g.covered(carriers.iter().copied());
            for &op in ops.iter().filter(|op| !has(&covered, **op)) {
                losses.lose(path, op, Some((None, ALL)), true);
            }
        }
        losses.carried = carried;
        losses
    }

    pub fn into_found(self, run: &Run) -> Vec<Loss> {
        let found = self.found.into_iter().flat_map(|(path, found)| {
            found.into_iter().map(move |((op, place), certain)| Loss {
                op: run.oid(op),
                place: place.map(|(base, start, end)| (base.to_owned(), start..end)),
                path: path.clone(),
                certain,
            })
        });
        found.collect()
    }

    /// Whether there is that much work left, which is done then.
    fn spend(&self, work: u64) -> bool {
        let left = self.left.get().checked_sub(work);
        self.left.set(left.unwrap_or(0));
        left.is_some()
    }

    fn is_of(&self, run: &Run, op: usize) -> bool {
        self.of.contains(oid(run.g.ops[op]))
    }

    fn lose(
        &mut self,
        path: &str,
        op: usize,
        place: Option<(Option<&'a str>, Range<usize>)>,
        certain: bool,
    ) {
        let place = place.filter(|_| self.spend(256));
        let certain = certain && place.is_some();
        let place = place.map(|(base, lines)| (base.unwrap_or_default(), lines.start, lines.end));
        if !self.found.contains_key(path) {
            self.found.insert(path.into(), HashMap::new());
        }
        let found = self.found.get_mut(path).expect("it was put there");
        *found.entry((op, place)).or_default() |= certain;
    }

    /// The operations of interest that are only in `path` as `op` was built on them, but not those
    /// that `other` was built on as well.
    fn carried_by(&self, run: &Run, path: &str, op: usize, other: usize) -> Vec<usize> {
        let Some(all) = self.carried.get(path) else {
            return Vec::new();
        };
        // Without work left they are all taken for lost, which is little work for each.
        self.spend(all.len() as u64);
        let known = |i: &usize| other == *i || run.g.descends(other, *i);
        let all = all.iter().copied();
        all.filter(|i| run.g.descends(op, *i) && !known(i))
            .collect()
    }

    /// There is no work left to find out what is lost of `op`, `with` and what they were built on.
    fn all_unknown(&mut self, run: &Run, path: &str, op: usize, with: &[usize]) {
        let carried = self.carried.get(path).cloned().unwrap_or_default();
        for op in with.iter().chain([&op]).copied().chain(carried) {
            if self.is_of(run, op) {
                self.lose(path, op, None, false);
            }
        }
    }

    /// The whole file `path` is what `op` says, whatever `with` had made of it.
    pub fn replaced(&mut self, run: &Run, op: usize, path: &str, with: &[usize]) {
        // What it was built on can be there again.
        let before = self.found.get(path).map_or(0, HashMap::len);
        let looked = self.spend(before as u64);
        for ((lost, _), certain) in self.found.get_mut(path).into_iter().flatten() {
            *certain &= looked && !run.g.descends(op, *lost);
        }
        for &loser in with.iter().filter(|i| !run.g.descends(op, **i)) {
            if self.is_of(run, loser) {
                self.lose(path, loser, Some((None, ALL)), true);
            }
            for below in self.carried_by(run, path, loser, op) {
                self.lose(path, below, Some((None, ALL)), true);
            }
        }
    }

    /// What `to` changed of `from`. `None` if they are not compared by line, or that is too much work.
    fn changes<'c>(
        &mut self,
        run: &Run,
        [from, to]: [Option<&'a str>; 2],
        content: &dyn Fn(&str) -> &'c [u8],
    ) -> Result<Option<Rc<[Change]>>, ReduceError> {
        let key = [from, to].map(Option::unwrap_or_default);
        if let Some(known) = self.changes.get(&key) {
            return Ok(Some(known.clone()));
        }
        let [from, to] = key.map(content);
        let Some(changes) = self.compare(run, [from, to])? else {
            return Ok(None);
        };
        // A content that is missing can still turn up, as the result of a merge.
        if !from.is_empty() && !to.is_empty() {
            let size = changes.len() + 8;
            if self.kept + size > KEPT {
                (self.changes, self.kept) = (HashMap::new(), 0);
            }
            self.kept += size;
            self.changes.insert(key, changes.clone());
        }
        Ok(Some(changes))
    }

    fn compare(
        &self,
        run: &Run,
        [from, to]: [&[u8]; 2],
    ) -> Result<Option<Rc<[Change]>>, ReduceError> {
        run.meter.go_on()?;
        // Counted before they are split.
        let lines = |content: &[u8]| 1 + content.iter().filter(|b| **b == b'\n').count();
        let (n, m) = (lines(from), lines(to));
        let work = (n as u64 * m as u64) / 64 + 8 * (n + m) as u64 + 1_000;
        if n > MAX_LINES || m > MAX_LINES || is_binary(from) || is_binary(to) || !self.spend(work) {
            return Ok(None);
        }
        let [from, to] = [from, to].map(String::from_utf8_lossy);
        let [from, to] = [&from, &to].map(|text| text.split('\n').collect::<Vec<_>>());
        let (mut at, mut then) = (0, 0);
        let changes = diff_hunks(&from, &to).into_iter().map(|h| {
            let start = at + (h.start - then);
            (at, then) = (start + h.lines.len(), h.end);
            Change {
                old: h.start..h.end,
                new: start..at,
            }
        });
        Ok(Some(changes.collect()))
    }

    /// `op` loses what it changed of the lines `at` of `base`. Returns whether it changed any.
    fn lose_at<'c>(
        &mut self,
        run: &Run<'a>,
        (path, op, certain): (&str, usize, bool),
        (base, at): (Option<&'a str>, &[Range<usize>]),
        content: &dyn Fn(&str) -> &'c [u8],
    ) -> Result<bool, ReduceError> {
        let Some(own) = self.changes(run, [base, blob_of(run, op)], content)? else {
            self.lose(path, op, None, false);
            return Ok(true);
        };
        let mut any = false;
        for change in own.iter() {
            if at.iter().any(|at| touch(at, &change.old)) {
                any = true;
                self.lose(path, op, Some((base, change.old.clone())), certain);
            }
        }
        Ok(any)
    }

    /// An edit was merged, where `contests` are the lines that others had changed as well. `None` if
    /// it was not merged by line, so that nothing of it was taken.
    pub fn merged<'c>(
        &mut self,
        run: &Run<'a>,
        edit: Merging<'_, 'a>,
        contests: Option<&[Contest]>,
        content: &dyn Fn(&str) -> &'c [u8],
    ) -> Result<(), ReduceError> {
        let Merging { op, path, base, .. } = edit;
        let others = edit.with.iter().copied();
        let others: Vec<usize> = others.filter(|i| !run.g.descends(op, *i)).collect();
        let Some(contests) = contests else {
            if self.is_of(run, op) {
                self.lose(path, op, Some((base, ALL)), true);
            }
            for other in others {
                for below in self.carried_by(run, path, op, other) {
                    self.lose(path, below, Some((base, ALL)), false);
                }
            }
            return Ok(());
        };
        let of = |taken: bool| {
            let these = contests.iter().filter(|c| c.taken == taken);
            these.map(|c| c.lines.clone()).collect::<Vec<_>>()
        };
        let (taken, refused) = (of(true), of(false));
        if !refused.is_empty() && self.is_of(run, op) {
            self.lose_at(run, (path, op, true), (base, &refused), content)?;
        }
        if !taken.is_empty() {
            for &other in &others {
                if self.left.get() == 0 {
                    self.all_unknown(run, path, op, edit.with);
                    return Ok(());
                }
                if self.is_of(run, other) {
                    let same = base_of(run, other) == base;
                    self.lose_at(run, (path, other, same), (base, &taken), content)?;
                }
                for below in self.carried_by(run, path, other, op) {
                    self.lose_at(run, (path, below, false), (base, &taken), content)?;
                }
            }
        }
        self.alike(run, &edit, &others, content)?;
        self.unseen(run, &edit, &taken, content)
    }

    /// Lines that `edit` takes away can be those that somebody else wrote, if the two were built on
    /// different contents: by line, equal ones are not told apart. All that are equal are lost.
    fn alike<'c>(
        &mut self,
        run: &Run<'a>,
        edit: &Merging<'_, 'a>,
        others: &[usize],
        content: &dyn Fn(&str) -> &'c [u8],
    ) -> Result<(), ReduceError> {
        let base_of = |op: usize| base_of(run, op);
        let mut away: Option<HashSet<String>> = None;
        for &other in others.iter().filter(|i| base_of(**i) != edit.base) {
            if self.left.get() == 0 {
                self.all_unknown(run, edit.path, edit.op, edit.with);
                return Ok(());
            }
            let mut of = self.carried_by(run, edit.path, other, edit.op);
            of.extend(self.is_of(run, other).then_some(other));
            if of.is_empty() {
                continue;
            }
            if away.is_none() {
                let pair = [edit.base, blob_of(run, edit.op)];
                let Some(own) = self.changes(run, pair, content)? else {
                    self.all_unknown(run, edit.path, edit.op, edit.with);
                    return Ok(());
                };
                let lines = lines_of(edit.base.map_or(&[][..], content));
                let gone = own.iter().flat_map(|c| &lines[c.old.clone()]);
                away = Some(gone.cloned().collect());
            }
            let away = away.as_ref().filter(|away| !away.is_empty());
            let Some(away) = away else {
                return Ok(());
            };
            for op in of {
                let (base, blob) = (base_of(op), blob_of(run, op));
                let Some(own) = self.changes(run, [base, blob], content)? else {
                    self.lose(edit.path, op, None, false);
                    continue;
                };
                let text = blob.map_or(&[][..], content);
                if !self.spend(text.len() as u64) {
                    self.lose(edit.path, op, None, false);
                    continue;
                }
                let lines = lines_of(text);
                for change in own.iter() {
                    if lines[change.new.clone()].iter().any(|l| away.contains(l)) {
                        self.lose(edit.path, op, Some((base, change.old.clone())), false);
                    }
                }
            }
        }
        Ok(())
    }

    /// What `edit` was built on can have lines that the file never had, as it only holds what others
    /// made of an older one: they are lost, except for the lines `taken` from the edit.
    fn unseen<'c>(
        &mut self,
        run: &Run<'a>,
        edit: &Merging<'_, 'a>,
        taken: &[Range<usize>],
        content: &dyn Fn(&str) -> &'c [u8],
    ) -> Result<(), ReduceError> {
        let base = edit.base;
        let mut held: Option<Vec<Range<usize>>> = None;
        for &other in edit.with {
            if self.left.get() == 0 {
                self.all_unknown(run, edit.path, edit.op, edit.with);
                return Ok(());
            }
            let body = &run.g.ops[other].body;
            // What the edit was built on can be newer than all that the file is made of.
            let from = match run.g.descends(edit.op, other) {
                true => &body.blob_oid,
                false => &body.base_blob_oid,
            };
            let from = from.as_deref().filter(|from| !from.is_empty());
            if from == base {
                continue;
            }
            let carried = self.carried_by(run, edit.path, edit.op, other);
            if carried.is_empty() {
                continue;
            }
            if held.is_none() {
                let was = base.map_or(&[][..], content);
                let Some(changes) = self.compare(run, [was, edit.held])? else {
                    for below in carried {
                        self.lose(edit.path, below, None, false);
                    }
                    continue;
                };
                let changes = changes.iter().map(|c| c.old.clone());
                held = Some(
                    changes
                        .filter(|c| !taken.iter().any(|t| touch(t, c)))
                        .collect(),
                );
            }
            let held = held.as_deref().unwrap_or_default();
            let theirs = self.changes(run, [base, blob_of(run, other)], content)?;
            let new = self.changes(run, [from, base], content)?;
            let (Some(theirs), Some(new)) = (theirs, new) else {
                for below in carried {
                    self.lose(edit.path, below, None, false);
                }
                continue;
            };
            let gone = held
                .iter()
                .filter(|h| theirs.iter().any(|t| touch(&t.old, h)));
            let gone: Vec<&Range<usize>> = gone.collect();
            let new = new.iter().filter(|c| gone.iter().any(|g| touch(g, &c.new)));
            let new: Vec<Range<usize>> = new.map(|c| c.old.clone()).collect();
            if new.is_empty() {
                continue;
            }
            for below in carried {
                self.lose_at(run, (edit.path, below, false), (from, &new), content)?;
            }
        }
        Ok(())
    }
}

fn base_of<'a>(run: &Run<'a>, op: usize) -> Option<&'a str> {
    let op: &'a Operation = run.g.ops[op];
    let base = op.body.base_blob_oid.as_deref();
    base.filter(|base| !base.is_empty())
}

fn blob_of<'a>(run: &Run<'a>, op: usize) -> Option<&'a str> {
    let op: &'a Operation = run.g.ops[op];
    op.body.blob_oid.as_deref()
}

fn lines_of(content: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(content);
    text.split('\n').map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use avcs_core::Value;
    use avcs_objects::{Decision, OperationStatus};

    use super::*;
    use crate::policy::default_policy;
    use crate::{ReduceInput, SynthBlob, materialize_losing};

    fn typed<T: serde::de::DeserializeOwned>(json: &str) -> T {
        Value::from_json(json).unwrap().to_typed().unwrap()
    }

    /// An edit `oid` that was built on `deps`: what it made of which lines.
    fn edit(oid: &str, deps: &[&str], lamport: i64, [from, to]: [&str; 2]) -> Operation {
        let body = format!(r#""kind":"edit_file","baseBlobOid":"{from}","blobOid":"{to}""#);
        written(oid, deps, lamport, &body)
    }

    fn written(oid: &str, deps: &[&str], lamport: i64, body: &str) -> Operation {
        at("f", oid, deps, lamport, body)
    }

    fn at(path: &str, oid: &str, deps: &[&str], lamport: i64, body: &str) -> Operation {
        typed(&format!(
            r#"{{"oid":"{oid}","sessionOid":"s","intentOid":"i","declaredPurpose":"p",
            "actor":{{"kind":"ai_agent","id":"ai:a"}},"causalDeps":{deps:?},
            "target":{{"entityKind":"file","entityId":"f"}},"body":{{{body},"path":"{path}"}},
            "lamport":{lamport},"createdAt":"t"}}"#
        ))
    }

    /// What the file holds after `first` wrote it and `edits` of it, but not those that are
    /// `rejected`, and which of the edits but the last lose lines, with `?` if that is not certain.
    fn lost(
        first: &str,
        edits: Vec<Operation>,
        rejected: &[&str],
    ) -> (Option<String>, Vec<String>) {
        let body = format!(r#""kind":"put_file","blobOid":"{first}""#);
        let mut ops = vec![written("first", &[], 1, &body)];
        ops.extend(edits);
        lost_of(ops, rejected)
    }

    fn lost_of(ops: Vec<Operation>, rejected: &[&str]) -> (Option<String>, Vec<String>) {
        let blobs = ops.iter().flat_map(|op| {
            let body = &op.body;
            [&body.blob_oid, &body.base_blob_oid].into_iter().flatten()
        });
        let blobs = blobs.map(|text| (text.clone(), text.replace(' ', "\n").into_bytes()));
        let blobs: HashMap<String, Vec<u8>> = blobs.collect();
        let decision: Decision = typed(&format!(
            r#"{{"conflictId":"c","chosenOps":[],"rejectedOps":{rejected:?},"reason":"r",
            "decidedBy":{{"kind":"human","id":"human:r"}},"createdAt":"t"}}"#
        ));
        let input = ReduceInput {
            ops: &ops,
            evidence: &[],
            decisions: &[decision],
            intents: &HashMap::new(),
            policy: &default_policy("t"),
            project: &[OperationStatus::Accepted],
            blobs: &blobs,
            reliability: &HashMap::new(),
            authority: &[0],
            lifting: &[],
        };
        let of = ops[1..ops.len() - 1].iter().filter_map(|op| op.oid.clone());
        let of: HashSet<String> = of.collect();
        let (now, _, found) =
            materialize_losing(input, &|_| u64::MAX, &|| false, Some(&of)).unwrap();
        let held = now.tree.get("f").map(|oid| match now.synth_blobs.get(oid) {
            Some(SynthBlob::Merged(content)) => content.clone(),
            Some(SynthBlob::Same(oid)) => blobs[oid].clone(),
            None => blobs[oid].clone(),
        });
        let held = held.map(|text| String::from_utf8(text).unwrap().replace('\n', " "));
        let mut found: Vec<String> = found
            .into_iter()
            .map(|loss| loss.op + if loss.certain { "" } else { "?" })
            .collect();
        found.sort();
        found.dedup();
        (held, found)
    }

    #[test]
    fn edits_that_are_all_there_lose_nothing() {
        let edits = vec![
            edit("a", &["first"], 2, ["1 2 3 4 5", "1 a 3 4 5"]),
            edit("b", &["first"], 2, ["1 2 3 4 5", "1 2 3 b 5"]),
        ];
        let expected = (Some("1 a 3 b 5".to_owned()), vec![]);
        assert_eq!(lost("1 2 3 4 5", edits, &[]), expected);
    }

    #[test]
    fn an_edit_is_lost_with_the_last_that_was_built_on_it() {
        let edits = || {
            vec![
                edit("a", &["first"], 2, ["1 2 3 4 5", "1 a 3 4 5"]),
                edit("b", &["a"], 3, ["1 a 3 4 5", "1 a 3 b 5"]),
                edit("c", &["first"], 4, ["1 2 3 4 5", "1 2 3 4 c"]),
            ]
        };
        let (held, found) = lost("1 2 3 4 5", edits(), &[]);
        assert_eq!((held.as_deref(), found), (Some("1 a 3 b c"), vec![]));
        let (held, found) = lost("1 2 3 4 5", edits(), &["b"]);
        assert_eq!(held.as_deref(), Some("1 2 3 4 c"));
        assert_eq!(found, ["a"]);
    }

    #[test]
    fn what_an_edit_was_built_on_is_lost_where_the_file_has_older_lines() {
        let edits = vec![
            edit("a", &["first"], 2, ["1 2 3 4 5", "1 a 3 4 5"]),
            edit("b", &["first"], 3, ["1 2 3 4 5", "b 2 3 4 5"]),
            edit("c", &["a"], 4, ["1 a 3 4 5", "1 a 3 4 c"]),
        ];
        let (held, found) = lost("1 2 3 4 5", edits, &[]);
        assert_eq!(held.as_deref(), Some("b 2 3 4 c"));
        assert_eq!(found, ["a?"]);
    }

    #[test]
    fn lines_that_are_alike_are_lost_whoever_wrote_them() {
        let edits = vec![
            edit("a", &["first"], 2, ["1 2 3 4 5", "1 x 2 3 4 5"]),
            edit("b", &["first"], 3, ["1 2 3 4 5", "1 2 3 4 b"]),
            edit("c", &["first"], 4, ["1 x 2 3 4 5", "1 2 3 4 5"]),
        ];
        let (held, found) = lost("1 2 3 4 5", edits, &[]);
        assert_eq!(held.as_deref(), Some("1 2 3 4 b"));
        assert_eq!(found, ["a?"]);
    }

    #[test]
    fn what_counts_as_the_same_is_told_apart() {
        for [one, two] in [["1 3 4", "1  3 4"], ["1  3 4", "1 3 4"]] {
            for (order, expected) in [(2, vec!["a"]), (4, vec![])] {
                let edits = vec![
                    edit("a", &["first"], 3, ["1 2 3 4", one]),
                    edit("b", &["first"], order, ["1 2 3 4", two]),
                ];
                let (held, found) = lost("1 2 3 4", edits, &[]);
                let first = if order == 2 { two } else { one };
                assert_eq!(held.as_deref(), Some(first));
                assert_eq!(found, expected);
            }
        }
    }

    #[test]
    fn what_can_still_be_there_is_not_certainly_lost() {
        // What was written before a file was moved is part of it by itself.
        let moved = |deps: &[&str], more: Vec<Operation>| {
            let first = r#""kind":"put_file","blobOid":"1 2 3 4 5""#;
            let rename = r#""kind":"rename_file","fromPath":"e""#;
            let edit = |oid, lamport, to| {
                let body = r#""kind":"edit_file","baseBlobOid":"1 2 3 4 5","blobOid":"#;
                at("e", oid, &["first"], lamport, &format!(r#"{body}"{to}""#))
            };
            let mut ops = vec![at("e", "first", &[], 1, first)];
            if deps.len() > 1 {
                ops.extend([edit("a", 2, "1 a 3 4 5"), edit("b", 3, "1 b 3 4 5")]);
            }
            ops.push(written("rename", deps, 4, rename));
            ops.extend(more);
            lost_of(ops, &[])
        };
        let edits = vec![
            edit("a", &["rename"], 5, ["1 2 3 4 5", "1 2 3 4 a 5"]),
            edit("b", &["a"], 7, ["1 2 3 4 a 5", "1 2 b b a 5"]),
            edit("c", &["a"], 6, ["1 2 3 4 a 5", "1 2 c 3 4 a 5"]),
            edit("d", &["a"], 8, ["1 2 3 4 a 5", "d 2 3 4 a 5"]),
        ];
        let (held, found) = moved(&["first"], edits);
        assert_eq!(held.as_deref(), Some("d 2 c 3 4 5"));
        assert_eq!(found, ["a?", "b"]);

        // Whoever writes the whole file can bring back what it was built on.
        let whole = |to: &str| format!(r#""kind":"put_file","blobOid":"{to}""#);
        let both = &["first", "a", "b"];
        let last = || at("z", "d", &["rename"], 6, &whole("1"));
        let (held, found) = moved(both, vec![last()]);
        assert_eq!(
            (held.as_deref(), &found[..]),
            (Some("1 a 3 4 5"), &["b".to_owned()][..])
        );
        let puts = vec![written("c", &["rename"], 5, &whole("1 b 3 4 5")), last()];
        let (held, found) = moved(both, puts);
        assert_eq!(
            (held.as_deref(), &found[..]),
            (Some("1 b 3 4 5"), &["b?".to_owned()][..])
        );
    }
}
