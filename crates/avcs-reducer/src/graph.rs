//! Causality among a set of operations.

use std::collections::{BTreeSet, HashMap};

use avcs_objects::Operation;

use crate::cmp_utf16;
use crate::limits::Meter;
use crate::reducer::ReduceError;

/// The oid, or `""` for an operation that was never stored.
pub(crate) fn oid(op: &Operation) -> &str {
    op.oid.as_deref().unwrap_or_default()
}

/// Whether a set with one bit per operation has `op`.
pub(crate) fn has(bits: &[u64], op: usize) -> bool {
    bits[op / 64] >> (op % 64) & 1 == 1
}

/// After how many dependencies of one operation to ask again whether to go on.
const OFTEN: usize = 256;
/// Words in a [`Row`].
const WORDS: usize = 4;
/// One bit for each of some operations followed through the graph together.
type Row = [u64; WORDS];

/// Operations in canonical (lamport, oid) order, and who descends from whom. Operations are
/// referred to by their index in that order.
pub(crate) struct Graph<'a> {
    pub ops: Vec<&'a Operation>,
    /// The dependencies present in this set.
    deps: Vec<Vec<usize>>,
    /// How many operations and dependencies there are.
    edges: usize,
    /// One bit per operation, `stride` words per row: the transitive ancestors.
    ancestors: Vec<u64>,
    stride: usize,
    /// The place of each operation in an order that puts dependencies first.
    rank: Vec<usize>,
    /// The operations in that order.
    ranked: Vec<usize>,
}

impl<'a> Graph<'a> {
    pub fn new(ops: &'a [Operation], meter: &Meter) -> Result<Self, ReduceError> {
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
            ranked: Vec::with_capacity(ops.len()),
            edges: ops.len() + deps.iter().map(Vec::len).sum::<usize>(),
            ops,
            deps,
        };
        g.close(meter)?;
        Ok(g)
    }

    /// Fill in the ancestors, depth first. The stack is explicit because lamport numbers are
    /// a peer's claim: a long chain numbered backwards must not exhaust the real one.
    fn close(&mut self, meter: &Meter) -> Result<(), ReduceError> {
        let mut visited = vec![false; self.ops.len()];
        for start in 0..self.ops.len() {
            if visited[start] {
                continue;
            }
            visited[start] = true;
            let mut stack = vec![(start, 0)];
            while let Some((op, next)) = stack.last_mut() {
                let op = *op;
                if *next % OFTEN == 0 {
                    meter.go_on()?;
                }
                let Some(&dep) = self.deps[op].get(*next) else {
                    self.rank[op] = self.ranked.len();
                    self.ranked.push(op);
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
        Ok(())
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

    /// For each of `from`, whether some member of `to` was built on it without having been built
    /// on a member of `between` that was itself built on it.
    pub fn reached_directly(
        &self,
        from: &[usize],
        between: &[usize],
        to: &[usize],
        meter: &Meter,
    ) -> Result<Vec<bool>, ReduceError> {
        // Looked up in the ancestors, or followed along the dependencies: whichever is less work.
        let steps = [
            (from.len(), between.len() + to.len()),
            (between.len() * (1 + from.len() / 64), to.len()),
        ];
        let lookups = steps.iter().map(|(a, b)| a.saturating_mul(*b));
        let passes = from.len().div_ceil(64 * WORDS);
        if lookups.fold(0, usize::saturating_add) <= passes.saturating_mul(self.edges) {
            return self.reached_among(from, between, to, meter);
        }
        let mut out = Vec::with_capacity(from.len());
        for part in from.chunks(64 * WORDS) {
            meter.go_on()?;
            let reached = self.reached_from(part, between, to);
            out.extend((0..part.len()).map(|n| has(&reached, n)));
        }
        Ok(out)
    }

    /// [`reached_directly`](Self::reached_directly) by looking at pairs only.
    fn reached_among(
        &self,
        from: &[usize],
        between: &[usize],
        to: &[usize],
        meter: &Meter,
    ) -> Result<Vec<bool>, ReduceError> {
        // One bit for each of `from` that `op` was built on.
        let below = |op: usize| {
            let mut bits = vec![0; from.len().div_ceil(64)];
            for (n, &a) in from.iter().enumerate() {
                bits[n / 64] |= u64::from(self.descends(op, a)) << (n % 64);
            }
            bits
        };
        let indirect = |&z: &usize| meter.go_on().map(|()| (z, below(z)));
        let between = between
            .iter()
            .map(indirect)
            .collect::<Result<Vec<_>, _>>()?;
        let mut reached = vec![0; from.len().div_ceil(64)];
        for &b in to {
            meter.go_on()?;
            let mut direct: Vec<u64> = below(b);
            for (_, indirect) in between.iter().filter(|(z, _)| self.descends(b, *z)) {
                for (d, i) in direct.iter_mut().zip(indirect) {
                    *d &= !i;
                }
            }
            for (r, d) in reached.iter_mut().zip(direct) {
                *r |= d;
            }
        }
        Ok((0..from.len()).map(|n| has(&reached, n)).collect())
    }

    /// [`reached_directly`](Self::reached_directly) for as many of `from` as a [`Row`] has bits,
    /// in one pass over the dependencies.
    fn reached_from(&self, from: &[usize], between: &[usize], to: &[usize]) -> Row {
        let mut reached = [0; WORDS];
        let places = |set: &[usize]| {
            let ranks = set.iter().map(|&op| self.rank[op]);
            ranks.clone().min().zip(ranks.max())
        };
        let (Some((first, _)), Some((_, last))) = (places(from), places(to)) else {
            return reached;
        };
        if last < first {
            return reached;
        }
        // By rank, counted from `first`; nothing before it was built on any of `from`.
        let mut own: Vec<Row> = vec![[0; WORDS]; last - first + 1];
        for (n, &op) in from.iter().enumerate() {
            if let Some(own) = own.get_mut(self.rank[op] - first) {
                own[n / 64] |= 1 << (n % 64);
            }
        }
        let (between, to) = (
            self.bits(between.iter().copied()),
            self.bits(to.iter().copied()),
        );
        // Which of `from` each operation was built on, and which of those by way of `between`.
        let mut on: Vec<[Row; 2]> = vec![[[0; WORDS]; 2]; own.len()];
        for (at, &op) in self.ranked[first..=last].iter().enumerate() {
            let [mut any, mut indirect] = [[0; WORDS]; 2];
            for &dep in &self.deps[op] {
                let Some(dep_at) = self.rank[dep].checked_sub(first).filter(|d| *d < at) else {
                    continue;
                };
                let [dep_any, dep_indirect] = &on[dep_at];
                let passes = if has(&between, dep) { u64::MAX } else { 0 };
                for w in 0..WORDS {
                    any[w] |= dep_any[w] | own[dep_at][w];
                    indirect[w] |= dep_indirect[w] | (dep_any[w] & passes);
                }
            }
            if has(&to, op) {
                for w in 0..WORDS {
                    reached[w] |= any[w] & !indirect[w];
                }
            }
            on[at] = [any, indirect];
        }
        reached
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use avcs_core::Value;

    use super::*;

    fn note(i: usize, lamport: usize, deps: &[usize]) -> Operation {
        let deps: Vec<String> = deps.iter().map(|d| format!("\"o{d:04}\"")).collect();
        let json = format!(
            r#"{{"oid":"o{i:04}","sessionOid":"s","intentOid":"i","actor":{{"kind":"ai_agent","id":"a"}},
                "target":{{"entityKind":"file","entityId":"f"}},"causalDeps":[{}],"declaredPurpose":"p",
                "body":{{"kind":"note"}},"lamport":{lamport},"createdAt":"t"}}"#,
            deps.join(",")
        );
        Value::from_json(&json).unwrap().to_typed().unwrap()
    }

    #[test]
    fn what_is_reached_directly_follows_from_who_was_built_on_whom() {
        let mut seed = 1u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % below
        };
        let meter = Meter::new(&|_| u64::MAX, &|| false);
        let stop = Meter::new(&|_| u64::MAX, &|| true);
        for round in 0..150 {
            // Some with more than one row of `from`.
            let n = if round % 10 == 0 { 700 } else { 60 };
            let near = 1 + random(12);
            let ops: Vec<Operation> = (0..n)
                .map(|i| {
                    let deps: Vec<usize> = (0..random(4).min(i))
                        .map(|_| i - 1 - random(near.min(i)))
                        .collect();
                    // Half of the time numbered against the order of the dependencies.
                    note(i, if round % 2 == 0 { i } else { n - i }, &deps)
                })
                .collect();
            let g = Graph::new(&ops, &meter).unwrap();
            let mut sets = [vec![], vec![], vec![]];
            for i in 0..n {
                match random(8) {
                    0..4 => sets[0].push(i),
                    4 => sets[1].push(i),
                    5..7 => sets[2].push(i),
                    _ => {}
                }
            }
            let [from, between, to] = &sets;
            let expected: Vec<bool> = from
                .iter()
                .map(|&a| {
                    let after: Vec<usize> = between
                        .iter()
                        .copied()
                        .filter(|&z| g.descends(z, a))
                        .collect();
                    to.iter()
                        .any(|&b| g.descends(b, a) && !after.iter().any(|&z| g.descends(b, z)))
                })
                .collect();
            let directly = g.reached_directly(from, between, to, &meter);
            assert_eq!(directly.unwrap(), expected);
            // Either way. It asks whether to go on before each that it looks at.
            let asked = Cell::new(0);
            let count = || asked.replace(asked.get() + 1) == usize::MAX;
            let counting = Meter::new(&|_| u64::MAX, &count);
            let among = g.reached_among(from, between, to, &counting);
            assert_eq!(among.unwrap(), expected);
            assert_eq!(asked.get(), between.len() + to.len());
            if !from.is_empty() && !to.is_empty() {
                let stopped = Err(ReduceError::Stopped);
                assert_eq!(g.reached_directly(from, between, to, &stop), stopped);
                assert_eq!(g.reached_among(from, between, to, &stop), stopped);
            }
            let rows = from
                .chunks(64 * WORDS)
                .map(|part| (part.len(), g.reached_from(part, between, to)));
            let along: Vec<bool> = rows
                .flat_map(|(n, row)| (0..n).map(move |i| has(&row, i)))
                .collect();
            assert_eq!(along, expected);
        }
    }
}
