//! Where a renamed file ended up.
//!
//! An operation names a file by the path its author saw. When somebody else moved the file
//! concurrently, the change belongs at the new path, whichever operation sorts first.

use std::collections::{BTreeMap, BTreeSet, HashMap};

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

        let mut contested: BTreeSet<&str> = BTreeSet::new();
        let mut edge: BTreeMap<&str, &str> = BTreeMap::new();
        for (&from, hops) in &hops {
            let contest = hops.iter().enumerate().any(|(n, a)| {
                let later = &hops[n + 1..];
                later.iter().any(|b| a.0 != b.0 && g.concurrent(a.1, b.1))
            });
            if contest {
                contested.insert(from);
            } else if let Some((to, _)) = hops.last() {
                // Causally ordered moves are a chain its author walked; the last one counts.
                edge.insert(from, to);
            }
        }

        let mut to = HashMap::new();
        for &start in edge.keys() {
            let mut seen = BTreeSet::from([start]);
            let mut cur = start;
            loop {
                match edge.get(cur) {
                    Some(&next) if seen.insert(next) => cur = next,
                    Some(_) => {
                        contested.append(&mut seen); // a cycle has no end
                        break;
                    }
                    None => {
                        to.insert(start, cur);
                        break;
                    }
                }
            }
        }
        to.retain(|from, _| !contested.contains(from));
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
