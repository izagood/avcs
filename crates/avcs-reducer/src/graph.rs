//! Causality among a set of operations.

use std::collections::{BTreeSet, HashMap};

use avcs_objects::Operation;

use crate::cmp_utf16;

/// The oid, or `""` for an operation that was never stored.
pub(crate) fn oid(op: &Operation) -> &str {
    op.oid.as_deref().unwrap_or_default()
}

/// Whether a set with one bit per operation has `op`.
pub(crate) fn has(bits: &[u64], op: usize) -> bool {
    bits[op / 64] >> (op % 64) & 1 == 1
}

/// Operations in canonical (lamport, oid) order, and who descends from whom. Operations are
/// referred to by their index in that order.
pub(crate) struct Graph<'a> {
    pub ops: Vec<&'a Operation>,
    /// The dependencies present in this set.
    deps: Vec<Vec<usize>>,
    /// One bit per operation, `stride` words per row: the transitive ancestors.
    ancestors: Vec<u64>,
    stride: usize,
    /// The place of each operation in an order that puts dependencies first.
    rank: Vec<usize>,
}

impl<'a> Graph<'a> {
    pub fn new(ops: &'a [Operation]) -> Self {
        let mut ops: Vec<&Operation> = ops.iter().collect();
        ops.sort_by(|a, b| {
            a.lamport
                .cmp(&b.lamport)
                .then_with(|| cmp_utf16(oid(a), oid(b)))
        });
        let by_oid: HashMap<&str, usize> =
            ops.iter().enumerate().map(|(i, o)| (oid(o), i)).collect();
        let deps: Vec<Vec<usize>> = ops
            .iter()
            .map(|o| {
                let present = o.causal_deps.iter().filter_map(|d| by_oid.get(d.as_str()));
                present.copied().collect()
            })
            .collect();
        let stride = ops.len().div_ceil(64);
        let mut g = Graph {
            ancestors: vec![0; stride * ops.len()],
            stride,
            rank: vec![0; ops.len()],
            ops,
            deps,
        };
        g.close();
        g
    }

    /// Fill in the ancestors, depth first. The stack is explicit because lamport numbers are
    /// a peer's claim: a long chain numbered backwards must not exhaust the real one.
    fn close(&mut self) {
        let mut visited = vec![false; self.ops.len()];
        let mut done = 0;
        for start in 0..self.ops.len() {
            if visited[start] {
                continue;
            }
            visited[start] = true;
            let mut stack = vec![(start, 0)];
            while let Some((op, next)) = stack.last_mut() {
                let op = *op;
                let Some(&dep) = self.deps[op].get(*next) else {
                    self.rank[op] = done;
                    done += 1;
                    stack.pop();
                    continue;
                };
                if !visited[dep] {
                    visited[dep] = true;
                    stack.push((dep, 0));
                    continue; // come back to this dependency once it is complete
                }
                *next += 1;
                for w in 0..self.stride {
                    self.ancestors[op * self.stride + w] |= self.ancestors[dep * self.stride + w];
                }
                self.ancestors[op * self.stride + dep / 64] |= 1 << (dep % 64);
            }
        }
    }

    /// The ancestors of `op`, one bit per operation.
    pub fn ancestors(&self, op: usize) -> &[u64] {
        &self.ancestors[op * self.stride..][..self.stride]
    }

    /// `set` with every operation after its ancestors.
    pub fn by_rank(&self, mut set: Vec<usize>) -> Vec<usize> {
        set.sort_unstable_by_key(|&op| self.rank[op]);
        set
    }

    /// A set with one bit per operation.
    pub fn bits(&self, set: impl IntoIterator<Item = usize>) -> Vec<u64> {
        let mut bits = vec![0; self.stride];
        for op in set {
            bits[op / 64] |= 1 << (op % 64);
        }
        bits
    }

    /// Everything that some member of `set` was built on, one bit per operation.
    pub fn covered(&self, set: impl IntoIterator<Item = usize>) -> Vec<u64> {
        let mut covered = vec![0; self.stride];
        for op in set {
            for (c, a) in covered.iter_mut().zip(self.ancestors(op)) {
                *c |= a;
            }
        }
        covered
    }

    /// Whether `op` was built on top of `ancestor`.
    pub fn descends(&self, op: usize, ancestor: usize) -> bool {
        has(self.ancestors(op), ancestor)
    }

    /// Whether neither operation knew of the other.
    pub fn concurrent(&self, a: usize, b: usize) -> bool {
        !self.descends(a, b) && !self.descends(b, a)
    }

    /// The members of `set` that no other member was built on.
    pub fn heads(&self, set: &[usize]) -> Vec<usize> {
        let covered = self.covered(set.iter().copied());
        let is_head = |op: &usize| !has(&covered, *op);
        set.iter().copied().filter(is_head).collect()
    }

    /// `set` (ascending) with every operation after its dependencies, otherwise canonical.
    pub fn topological(&self, set: &[usize]) -> Vec<usize> {
        let mut waiting = vec![0usize; self.ops.len()];
        let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
        let members: BTreeSet<usize> = set.iter().copied().collect();
        for &op in set {
            for &dep in self.deps[op].iter().filter(|d| members.contains(d)) {
                waiting[op] += 1;
                dependents.entry(dep).or_default().push(op);
            }
        }
        let mut ready: BTreeSet<usize> = members
            .iter()
            .copied()
            .filter(|o| waiting[*o] == 0)
            .collect();
        let mut order = Vec::with_capacity(set.len());
        while let Some(op) = ready.pop_first() {
            order.push(op);
            for &d in dependents.get(&op).into_iter().flatten() {
                waiting[d] -= 1;
                if waiting[d] == 0 {
                    ready.insert(d);
                }
            }
        }
        // Content addressing rules out cycles; if one is passed in anyway, keep its members.
        order.extend(members.into_iter().filter(|o| waiting[*o] > 0));
        order
    }
}
