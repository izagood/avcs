//! What becomes of the lines of some operations between two reductions, by how often each line is
//! there. It does not depend on which of several equal lines is taken for which, unlike what is told
//! while the files are put together.

use std::borrow::Cow;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::OnceLock;

use avcs_objects::{Operation, OperationKind, OperationStatus};

use crate::aliases::Aliases;
use crate::cmp_utf16;
use crate::graph::{Graph, oid};
use crate::limits::Meter;
use crate::reducer::{ReduceError, Reduction, SynthBlob, path_or_target};

/// What an operation that is part of a reduction did to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// The operation.
    pub op: String,
    /// The file, by the path that it has in the tree.
    pub path: String,
    /// Whether it named the file by another path.
    moved: bool,
    did: Did,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Did {
    /// It changed some lines: how many more there are of each, by [`hash`], or fewer.
    Change(Box<[(u64, i64)]>),
    /// It is about the whole file, which holds this now, if there is one.
    Whole(Option<String>),
}

/// What tells a line from others. Nobody can know beforehand which of them have the same.
fn hash(line: &[u8]) -> u64 {
    static BY: OnceLock<RandomState> = OnceLock::new();
    BY.get_or_init(RandomState::new).hash_one(line)
}

/// How often each line is there, by its [`hash`].
type Count = HashMap<u64, i64>;

/// Count the lines of `content`, each `times`.
fn count(content: &[u8], times: i64, into: &mut Count) {
    for line in content.split(|b| *b == b'\n') {
        *into.entry(hash(line)).or_default() += times;
    }
}

/// How many more there are of each line in `to` than in `from`. Without a content there is none.
fn change([from, to]: [Option<&[u8]>; 2]) -> Box<[(u64, i64)]> {
    let mut sides = [from, to];
    if let [Some(from), Some(to)] = sides {
        // Mostly little is different, so only the lines between what is the same are counted.
        let same = from.iter().zip(to).take_while(|(a, b)| a == b).count();
        let start = from[..same].iter().rposition(|b| *b == b'\n');
        let start = start.map_or(0, |at| at + 1);
        let [from, to] = [&from[start..], &to[start..]];
        let rest = from.iter().rev().zip(to.iter().rev());
        let same = rest.take_while(|(a, b)| a == b).count();
        let end = from[from.len() - same..].iter().position(|b| *b == b'\n');
        let end = end.map_or(0, |at| same - at);
        sides = [from, to].map(|side| Some(&side[..side.len() - end]));
    }
    let mut own = Count::new();
    for (side, times) in sides.into_iter().zip([-1, 1]) {
        if let Some(side) = side {
            count(side, times, &mut own);
        }
    }
    own.into_iter().filter(|(_, n)| *n != 0).collect()
}

/// The places of `ops` in an order where each comes after those that it was built on.
fn ordered(ops: &[Operation]) -> Vec<usize> {
    let mut all: Vec<usize> = (0..ops.len()).collect();
    all.sort_by(|a, b| {
        let [a, b] = [a, b].map(|i| &ops[*i]);
        let later = a.lamport.cmp(&b.lamport);
        later.then_with(|| cmp_utf16(oid(a), oid(b)))
    });
    let at: HashMap<&str, usize> = all.iter().map(|i| (oid(&ops[*i]), *i)).collect();
    let mut seen = vec![false; ops.len()];
    let mut order = Vec::with_capacity(ops.len());
    for start in all {
        // Each with how many of its dependencies were looked at.
        let mut stack = vec![(start, 0)];
        while let Some((i, next)) = stack.last_mut() {
            if *next == 0 && std::mem::replace(&mut seen[*i], true) {
                stack.pop();
                continue;
            }
            let dep = ops[*i].causal_deps.get(*next);
            *next += 1;
            match dep {
                Some(dep) => stack.extend(at.get(&dep[..]).map(|dep| (*dep, 0))),
                None => order.extend(stack.pop().map(|(i, _)| i)),
            }
        }
    }
    order
}

/// What those of `ops` did that count, as they have such a status in `now`. `blobs` holds
/// the contents that they name. Whatever they were built
/// on comes before them.
pub fn written(
    ops: &[Operation],
    blobs: &HashMap<String, Vec<u8>>,
    now: &Reduction,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Written>, ReduceError> {
    let counts = |op: &Operation| {
        let status = op.oid.as_ref().and_then(|oid| now.statuses.get(oid));
        use OperationStatus::{Accepted, Superseded};
        matches!(status, Some(Accepted | Superseded))
    };
    let renames = |op: &Operation| op.body.kind == OperationKind::RenameFile;
    // Without any, each file is where the operation says.
    let moved = match ops.iter().any(|op| renames(op) && counts(op)) {
        true => {
            let g = Graph::new(ops, &Meter::new(&|_| u64::MAX, stop))?;
            let renames = (0..g.ops.len()).filter(|i| renames(g.ops[*i]) && counts(g.ops[*i]));
            let aliases = Aliases::new(&g, &renames.collect::<Vec<_>>());
            Some((g, aliases))
        }
        false => None,
    };
    let all: Vec<(usize, &Operation)> = match &moved {
        Some((g, _)) => {
            let all = g.by_rank((0..g.ops.len()).collect()).into_iter();
            all.map(|i| (i, g.ops[i])).collect()
        }
        None => ordered(ops).into_iter().map(|i| (i, &ops[i])).collect(),
    };
    let filled = |oid: &Option<String>| oid.clone().filter(|oid| !oid.is_empty());
    let mut written = Vec::new();
    for (i, op) in all.into_iter().filter(|(_, op)| counts(op)) {
        let body = &op.body;
        let (named, did) = match body.kind {
            OperationKind::PutFile => (&body.path, Did::Whole(filled(&body.blob_oid))),
            OperationKind::EditFile => {
                let sides = [&body.base_blob_oid, &body.blob_oid].map(|oid| {
                    let oid = oid.as_ref().filter(|oid| !oid.is_empty());
                    oid.and_then(|oid| blobs.get(oid))
                        .map(|content| &content[..])
                });
                (&body.path, Did::Change(change(sides)))
            }
            OperationKind::DeleteFile => (&body.path, Did::Whole(None)),
            OperationKind::RenameFile => (&body.from_path, Did::Whole(None)),
            OperationKind::Note | OperationKind::Other(_) => continue,
        };
        let named = path_or_target(op, named);
        let mut path = named;
        if let Some((g, aliases)) = &moved {
            // The file is still the same one.
            if renames(op) && aliases.moves(path) {
                continue;
            }
            path = aliases.resolve(g, path, i);
        }
        written.push(Written {
            op: op.oid.clone().unwrap_or_default(),
            path: path.to_owned(),
            moved: path != named,
            did,
        });
    }
    Ok(written)
}

/// Count the lines of the file `path` of `now`, each `times`.
fn count_file<E>(
    now: &Reduction,
    path: &str,
    times: i64,
    read: &mut dyn FnMut(&str) -> Result<Vec<u8>, E>,
    into: &mut Count,
) -> Result<(), E> {
    let Some(oid) = now.tree.get(path) else {
        return Ok(());
    };
    let content = match now.synth_blobs.get(oid) {
        Some(SynthBlob::Merged(content)) => Cow::Borrowed(&content[..]),
        Some(SynthBlob::Same(oid)) => Cow::Owned(read(oid)?),
        None => Cow::Owned(read(oid)?),
    };
    count(&content, times, into);
    Ok(())
}

/// Those of the operations `of` that wrote lines which a file of `before` has and one of `now` does
/// not, or took away lines which only that of `now` has, where the others of `now` did not do so
/// themselves. Each reduction comes with what was [`written`] in it. `read` gets a content. Not
/// those of a file where some of `known`, which are lost, wrote as well.
pub fn displaced<E>(
    [before, now]: [(&Reduction, &[Written]); 2],
    of: &HashSet<String>,
    known: &HashSet<String>,
    read: &mut dyn FnMut(&str) -> Result<Vec<u8>, E>,
) -> Result<HashSet<String>, E> {
    let mut moved: HashMap<&str, &str> = HashMap::new();
    let mut theirs: HashMap<&str, Vec<&Written>> = HashMap::new();
    for w in now.1 {
        match of.contains(&w.op) {
            true => _ = moved.insert(&w.op, &w.path),
            false => theirs.entry(&w.path).or_default().push(w),
        }
    }
    let mut ours: BTreeMap<[&str; 2], Vec<&Written>> = BTreeMap::new();
    for w in before.1.iter().filter(|w| of.contains(&w.op)) {
        let to = moved.get(&w.op[..]).copied().unwrap_or(&w.path);
        ours.entry([&w.path, to]).or_default().push(w);
    }

    let mut lost = HashSet::new();
    let ours_all = &ours;
    for (&[from, to], ours) in ours_all {
        let (was, is) = (before.0.tree.get(from), now.0.tree.get(to));
        let told = || ours.iter().any(|w| known.contains(&w.op));
        let moved = || from != to || ours.iter().any(|w| w.moved);
        if was.is_none() || was == is || (told() && !moved()) {
            continue;
        }
        let mut held = Count::new();
        count_file(before.0, from, 1, read, &mut held)?;
        // How many more there are now, or fewer.
        let mut more = Count::new();
        count_file(now.0, to, 1, read, &mut more)?;
        for (line, n) in &held {
            *more.entry(*line).or_default() -= n;
        }
        more.retain(|_, n| *n != 0);
        // Of a file that is one with another now, what was written in the other is new as well.
        let joined = ours_all
            .iter()
            .filter(|(pair, _)| pair[1] == to && pair[0] != from);
        let joined = joined.flat_map(|(_, ours)| ours);
        for w in theirs.get(to).into_iter().flatten().chain(joined) {
            if more.is_empty() {
                break;
            }
            let own = match &w.did {
                Did::Change(own) => own.iter().copied().collect(),
                Did::Whole(blob) => {
                    let mut own = Count::new();
                    if let Some(blob) = blob {
                        count(&read(blob)?, 1, &mut own);
                    }
                    for (line, n) in &held {
                        *own.entry(*line).or_default() -= n;
                    }
                    own
                }
            };
            more.retain(|line, n| {
                let own = own.get(line).copied().unwrap_or_default();
                // Only as far as it did the same.
                if own.signum() == n.signum() {
                    *n = n.signum() * (n.abs() - own.abs()).max(0);
                }
                *n != 0
            });
        }
        if more.is_empty() {
            continue;
        }
        // How often at most those before had the lines that there are more of.
        let mut most: Count = more
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(l, _)| (*l, 0))
            .collect();
        for w in ours {
            let own = match &w.did {
                Did::Change(own) => {
                    let own: Count = own.iter().copied().collect();
                    for (line, most) in &mut most {
                        *most += own.get(line).copied().unwrap_or_default().max(0);
                    }
                    own
                }
                Did::Whole(blob) => {
                    let mut own = Count::new();
                    if let Some(blob) = blob {
                        count(&read(blob)?, 1, &mut own);
                    }
                    // It took away what the file had and it does not have.
                    for (line, most) in &mut most {
                        let own = own.entry(*line).or_default();
                        (*most, *own) = ((*own).max(*most), (*own - *most).min(0));
                    }
                    own
                }
            };
            let undone = |(line, n): (&u64, &i64)| {
                let own = own.get(line).copied().unwrap_or_default();
                own != 0 && own.signum() == -n.signum()
            };
            if more.iter().any(undone) {
                lost.insert(w.op.clone());
            }
        }
    }
    Ok(lost)
}

#[cfg(test)]
mod tests {
    use avcs_core::Value;

    use super::*;

    fn reduction(tree: &[(&str, &str)], ops: &[Operation], out: &[&str]) -> Reduction {
        let statuses = ops.iter().filter_map(|op| op.oid.clone());
        Reduction {
            tree: tree
                .iter()
                .map(|(p, b)| ((*p).into(), (*b).into()))
                .collect(),
            tree_hash: String::new(),
            synth_blobs: BTreeMap::new(),
            head_ops: Vec::new(),
            statuses: statuses
                .map(|oid| match out.contains(&&oid[..]) {
                    true => (oid, OperationStatus::Rejected),
                    false => (oid, OperationStatus::Accepted),
                })
                .collect(),
            conflicts: Vec::new(),
            auto_decisions: Vec::new(),
            blocked_reasons: Default::default(),
        }
    }

    fn op(oid: &str, deps: &[&str], lamport: i64, body: &str) -> Operation {
        let json = format!(
            r#"{{"oid":"{oid}","sessionOid":"s","intentOid":"i","declaredPurpose":"p",
            "actor":{{"kind":"ai_agent","id":"ai:a"}},"causalDeps":{deps:?},
            "target":{{"entityKind":"file","entityId":"f"}},"body":{{{body}}},
            "lamport":{lamport},"createdAt":"t"}}"#
        );
        Value::from_json(&json).unwrap().to_typed().unwrap()
    }

    fn edit(oid: &str, path: &str, [from, to]: [&str; 2]) -> Operation {
        let body = r#""kind":"edit_file","path":"#;
        let body = format!(r#"{body}"{path}","baseBlobOid":"{from}","blobOid":"{to}""#);
        op(oid, &["first"], 2, &body)
    }

    fn put(oid: &str, deps: &[&str], lamport: i64, to: &str) -> Operation {
        let body = format!(r#""kind":"put_file","path":"f","blobOid":"{to}""#);
        op(oid, deps, lamport, &body)
    }

    /// Whose lines are lost of all `ops` but the last, which is new.
    fn lost(ops: &[Operation], was: &[(&str, &str)], is: &[(&str, &str)]) -> Vec<String> {
        let (last, head) = ops.split_last().unwrap();
        let last = last.oid.as_deref().unwrap();
        let of: HashSet<String> = head.iter().filter_map(|op| op.oid.clone()).collect();
        let text = |oid: &str| oid.replace(' ', "\n").into_bytes();
        let named = ops
            .iter()
            .flat_map(|op| [&op.body.blob_oid, &op.body.base_blob_oid]);
        let blobs = named
            .flatten()
            .map(|oid| (oid.clone(), text(oid)))
            .collect();
        let [before, now] = [(was, &[last][..]), (is, &[])].map(|(tree, out)| {
            let r = reduction(tree, ops, out);
            let w = written(ops, &blobs, &r, &|| false).unwrap();
            (r, w)
        });
        let sides = [&before, &now].map(|(r, w)| (r, &w[..]));
        let read = &mut |oid: &str| Ok::<_, ()>(text(oid));
        let known = HashSet::new();
        let mut lost: Vec<String> = displaced(sides, &of, &known, read)
            .unwrap()
            .into_iter()
            .collect();
        lost.sort();
        lost
    }

    #[test]
    fn only_lines_that_are_different_are_counted() {
        let texts = [
            "", "x", "\n", "x\n", "\nx", "x\nx", "x\ny", "y\nx\nx", "xx\nx", "x\n\nx",
        ];
        for (from, to) in texts.iter().flat_map(|a| texts.iter().map(move |b| (a, b))) {
            let [from, to] = [from, to].map(|text| text.as_bytes());
            let mut expected = Count::new();
            count(from, -1, &mut expected);
            count(to, 1, &mut expected);
            expected.retain(|_, n| *n != 0);
            let found: Count = change([Some(from), Some(to)]).into_iter().collect();
            assert_eq!(found, expected, "{from:?} {to:?}");
        }
    }

    #[test]
    fn only_what_the_others_did_not_say_is_lost() {
        let new = |to| edit("new", "f", ["1 2 3", to]);
        let ops = |to| {
            let old = edit("old", "f", ["1 2 3", "1 x x 3"]);
            [put("first", &[], 1, "1 2 3"), old, new(to)]
        };
        let was = [("f", "1 x x 3")];
        for (is, to, expected) in [
            ("1 x x 3 4", "1 2 3 4", &[][..]),
            ("x x 3", "2 3", &[]),
            ("1 x 3 4", "1 2 3 4", &["old"]),
            ("1 2 x x 3 4", "1 2 3 4", &["old"]),
            ("1 2 x x 3", "1 2 2 3", &[]),
        ] {
            assert_eq!(lost(&ops(to), &was, &[("f", is)]), expected, "{is}");
        }
        assert_eq!(lost(&ops("1 2 3"), &was, &was), [""; 0]);
    }

    #[test]
    fn whoever_wrote_the_whole_file_took_away_what_was_there() {
        let new = || edit("new", "f", ["1 2 3", "0 1 2 3"]);
        // By its number it can come before what it was built on.
        for (deps, lamport) in [(&["first"], 2), (&["first"], 0)] {
            let whole = put("whole", deps, lamport, "1 3");
            let ops = [put("first", &[], 1, "1 2 3"), whole, new()];
            let is = [("f", "0 1 2 3")];
            assert_eq!(lost(&ops, &[("f", "1 3")], &is), ["whole"]);
        }
        let ops = [
            put("first", &[], 1, "1 2 3"),
            edit("old", "f", ["1 2 3", "1 x 3"]),
            put("whole", &["old"], 4, "7"),
        ];
        assert_eq!(lost(&ops, &[("f", "1 x 3")], &[("f", "7")]), [""; 0]);
    }

    #[test]
    fn a_file_is_the_same_wherever_it_moves() {
        let rename = r#""kind":"rename_file","fromPath":"f","path":"g""#;
        let rename = op("new", &["first"], 3, rename);
        let old = edit("old", "f", ["1 2 3", "1 x 3"]);
        let ops = [put("first", &[], 1, "1 2 3"), old, rename];
        let was = [("f", "1 x 3")];
        assert_eq!(lost(&ops, &was, &[("g", "1 x 3")]), [""; 0]);
        assert_eq!(lost(&ops, &was, &[("g", "1 3")]), ["old"]);
        // What was in the other file before is not lost by that.
        let other = edit("other", "g", ["1 2 3", "1 2"]);
        let [first, old, rename] = ops;
        let ops = [first, old, other, rename];
        let was = [("f", "1 x 3"), ("g", "1 2")];
        assert_eq!(lost(&ops, &was[..1], &[("g", "1 x")]), [""; 0]);
    }
}
