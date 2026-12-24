//! Where a renamed file ended up.
//!
//! An operation names a file by the path its author saw. When somebody else moved the file
//! concurrently, the change belongs at the new path, whichever operation sorts first.

use std::collections::{BTreeMap, HashMap};

use avcs_objects::OperationKind;

use crate::graph::Graph;

/// The effect of every projected rename.
pub(crate) struct Aliases<'a> {
    /// Original path to final path. Paths without a single destination (concurrent moves to
    /// different places, or a cycle) are absent: a person has to settle those.
    to: HashMap<&'a str, &'a str>,
    /// Each source path, and the renames that moved it.
    moved_by: HashMap<&'a str, Vec<usize>>,
}

/// Whether concurrent moves take one path to different places. `place` numbers the
/// destinations, by operation.
fn contested(g: &Graph, hops: &[(&str, usize)], place: &[usize]) -> bool {
    if hops.iter().all(|h| h.0 == hops[0].0) {
        return false;
    }
    let mut seen = g.bits([]);
    // With ancestors first, what is seen and not an ancestor is concurrent.
    for i in g.by_rank(hops.iter().map(|h| h.1).collect()) {
        for (w, (s, a)) in seen.iter().zip(g.ancestors(i)).enumerate() {
            let mut rest = s & !a;
            while rest != 0 {
                let other = w * 64 + rest.trailing_zeros() as usize;
                if place[other] != place[i] && g.concurrent(other, i) {
                    return true;
                }
                rest &= rest - 1;
            }
        }
        seen[i / 64] |= 1 << (i % 64);
    }
    false
}

impl<'a> Aliases<'a> {
    /// `projected` holds indices into `g`, ascending.
    pub fn new(g: &Graph<'a>, projected: &[usize]) -> Self {
        let mut hops: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
        for &i in projected {
            let body = &g.ops[i].body;
            if body.kind != OperationKind::RenameFile {
                continue;
            }
            let from = body.from_path.as_deref().unwrap_or_default();
            let to = body.path.as_deref().unwrap_or_default();
            if !from.is_empty() && !to.is_empty() && from != to {
                hops.entry(from).or_default().push((to, i));
            }
        }

        let mut places: HashMap<&str, usize> = HashMap::new();
        let mut place = vec![0; g.ops.len()];
        for &(to, i) in hops.values().flatten() {
            let next = places.len();
            place[i] = *places.entry(to).or_insert(next);
        }
        let mut edge: HashMap<&str, &str> = HashMap::new();
        for (&from, hops) in &hops {
            if let Some((to, _)) = hops.last()
                && !contested(g, hops, &place)
            {
                // Causally ordered moves are a chain its author walked; the last one counts.
                edge.insert(from, to);
            }
        }

        // Where each path ends, or `None` if it runs into a cycle, which has no end.
        let mut ends: HashMap<&str, Option<&str>> = HashMap::new();
        for &start in edge.keys() {
            let mut walked = Vec::new();
            let mut cur = start;
            let end = loop {
                if let Some(&known) = ends.get(cur) {
                    break known;
                }
                let Some(&next) = edge.get(cur) else {
                    break Some(cur);
                };
                // Until its end is known, a path on the way counts as part of a cycle.
                ends.insert(cur, None);
                walked.push(cur);
                cur = next;
            };
            for path in walked {
                ends.insert(path, end);
            }
        }
        let to = ends
            .into_iter()
            .filter_map(|(from, end)| Some((from, end?)))
            .collect();
        let moved_by = hops
            .into_iter()
            .map(|(from, hops)| (from, hops.into_iter().map(|h| h.1).collect()))
            .collect();
        Aliases { to, moved_by }
    }

    /// Whether `path` has a single final path.
    pub fn moves(&self, path: &str) -> bool {
        self.to.contains_key(path)
    }

    /// The path `op` acts on when it names `path`. An author who had already seen the move
    /// means the path as named, for example a new file under the old name.
    pub fn resolve<'p>(&self, g: &Graph, path: &'p str, op: usize) -> &'p str
    where
        'a: 'p,
    {
        let Some(&to) = self.to.get(path) else {
            return path;
        };
        let moved = self.moved_by.get(path).into_iter().flatten();
        if moved.copied().any(|r| g.descends(op, r)) {
            return path;
        }
        to
    }
}
