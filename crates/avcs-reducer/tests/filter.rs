//! Setting concurrent edits aside, file by file.

use std::collections::{HashMap, HashSet};

use avcs_core::Value;
use avcs_objects::{Decision, Oids, Operation, OperationStatus};
use avcs_reducer::policy::default_policy;
use avcs_reducer::{
    Cost, Failed, FileConflict, Filter, Filtered, Limit, Loss, ReduceError, ReduceInput, Reduction,
    materialize_filtered, materialize_filtered_losing, materialize_losing, materialize_within,
    settled_cost,
};
use serde_json::json;

#[derive(Clone, Default)]
struct Case {
    ops: Vec<Operation>,
    blobs: HashMap<String, Vec<u8>>,
    settled: HashSet<String>,
    people: HashMap<String, Vec<String>>,
    held: HashMap<String, Oids>,
    decisions: Vec<Decision>,
}

type Max<'a> = &'a dyn Fn(Limit) -> u64;
const USUAL: Max = &Limit::max;

impl Case {
    fn blob(&mut self, name: &str, content: &str) {
        self.blobs.insert(name.into(), content.into());
    }

    fn op(&mut self, by: &str, deps: &[&str], body: serde_json::Value) -> String {
        let n = self.ops.len();
        let oid = format!("o{n:05}");
        let op = json!({ "oid": oid, "sessionOid": "s", "intentOid": "i",
            "actor": { "kind": "ai_agent", "id": by },
            "target": { "entityKind": "file", "entityId": "f" }, "body": body,
            "causalDeps": deps, "declaredPurpose": "p", "lamport": n, "createdAt": "t" });
        self.ops.push(
            Value::from_json(&op.to_string())
                .unwrap()
                .to_typed()
                .unwrap(),
        );
        oid
    }

    /// `by` changes `path` from the content `base` to one of their own.
    fn edit(&mut self, by: &str, path: &str, base: &str, new: &str, deps: &[&str]) -> String {
        let blob = format!("{new:.40}/{}", self.ops.len());
        self.blob(&blob, new);
        let body = json!({ "kind": "edit_file", "path": path, "blobOid": blob,
            "baseBlobOid": base });
        self.op(by, deps, body)
    }

    fn rename(&mut self, by: &str, from: &str, to: &str, deps: &[&str]) -> String {
        let body = json!({ "kind": "rename_file", "fromPath": from, "path": to });
        self.op(by, deps, body)
    }

    fn settle(&mut self, op: &str) {
        self.settled.insert(op.into());
    }

    fn input<T>(&self, run: impl FnOnce(ReduceInput, Filter) -> T) -> T {
        let input = ReduceInput {
            ops: &self.ops,
            evidence: &[],
            decisions: &self.decisions,
            intents: &HashMap::new(),
            policy: &default_policy("t"),
            project: &[OperationStatus::Accepted],
            blobs: &self.blobs,
            reliability: &HashMap::new(),
            authority: &[],
            lifting: &[],
        };
        let filter = Filter {
            settled: &self.settled,
            people: &self.people,
            held: &self.held,
        };
        run(input, filter)
    }

    /// The result, which has to be the same in whatever order the operations come.
    fn filtered(&self, max: Max) -> Filtered {
        let run = |case: &Self| case.input(|i, f| materialize_filtered(i, f, max, &|| false));
        let r = run(self).unwrap();
        let mut other = self.clone();
        other.ops.reverse();
        assert_eq!(run(&other).unwrap(), r);
        let half = other.ops.len() / 2;
        other.ops.rotate_left(half);
        assert_eq!(run(&other).unwrap(), r);
        r
    }

    fn whole(&self, max: Max) -> Result<(Reduction, Vec<FileConflict>), ReduceError> {
        self.input(|i, _| materialize_within(i, max, &|| false))
    }

    /// What is lost of the settled operations, without the filter if there is no `max`.
    fn losses(&self, max: Option<Max>) -> (HashSet<Loss>, Filtered) {
        let of = Some(&self.settled);
        let r = self.input(|i, f| match max {
            Some(max) => materialize_filtered_losing(i, f, max, &|| false, of).unwrap(),
            None => {
                let (reduction, found, losses) =
                    materialize_losing(i, USUAL, &|| false, of).unwrap();
                Filtered {
                    losses,
                    ..Filtered::whole(reduction, found)
                }
            }
        });
        (r.losses.iter().cloned().collect(), r)
    }

    fn cost(&self, max: Max) -> Result<Cost, Failed> {
        self.input(|i, f| settled_cost(i, f, max, &|| false))
    }

    fn decide(&mut self, chosen: &[&str], rejected: &[&str]) {
        let n = self.decisions.len();
        let decision = json!({ "oid": format!("d{n}"), "conflictId": "c", "chosenOps": chosen,
            "rejectedOps": rejected, "reason": "r", "policyVersion": "t",
            "createdAt": format!("t{n}"), "decidedBy": { "kind": "human", "id": "h" } });
        let decision = Value::from_json(&decision.to_string()).unwrap();
        self.decisions.push(decision.to_typed().unwrap());
    }

    /// Only what is settled.
    fn alone(&self) -> Self {
        let mut alone = self.clone();
        let settled = |op: &Operation| self.settled.contains(op.oid.as_ref().unwrap());
        alone.ops.retain(settled);
        alone
    }

    fn text(&self, r: &Reduction, path: &str) -> String {
        let content = r.synth_blobs[&r.tree[path]].content(&self.blobs);
        String::from_utf8(content.to_vec()).unwrap()
    }
}

fn aside(r: &Filtered) -> Vec<&str> {
    for a in &r.set_aside {
        assert_eq!(r.reduction.statuses[&a.op], OperationStatus::NeedsDecision);
        assert!(!r.reduction.head_ops.contains(&a.op));
    }
    r.set_aside.iter().map(|a| a.op.as_str()).collect()
}

/// `n` lines, some of them changed.
fn lines(n: usize, changed: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = (0..n).map(|i| format!("line {i}")).collect();
    for (at, text) in changed {
        lines[*at] = (*text).to_owned();
    }
    lines.join("\n")
}

/// Everything is as without the filter.
fn assert_same(case: &Case, max: Max) -> Filtered {
    let (reduction, conflicts) = case.whole(USUAL).unwrap();
    let r = case.filtered(max);
    assert_eq!((aside(&r).len(), r.unmerged.len()), (0, 0));
    assert_eq!(r.reduction, reduction);
    assert_eq!(r.file_conflicts, conflicts);
    r
}

#[test]
fn nobody_loses_a_few_edits_whatever_others_do() {
    let mut case = Case::default();
    case.blob("base", &lines(40, &[]));
    let of = |case: &mut Case, by: &str, n: usize| -> Vec<String> {
        let one = |i: usize| {
            let text = format!("{by} {i}");
            case.edit(by, "f", "base", &lines(40, &[(i, &text)]), &[])
        };
        (0..n).map(one).collect()
    };
    let mine = of(&mut case, "a", 8);
    assert_same(&case, USUAL);
    let theirs = of(&mut case, "b", 12);
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), theirs[8..]);
    for op in &mine {
        assert_eq!(r.reduction.statuses[op], OperationStatus::Accepted);
    }
    assert_eq!(r.set_aside[0].limit, Limit::ConcurrentEdits);
    // More that somebody answers for together with another is not too much for both.
    case.people
        .insert(theirs[8].clone(), vec!["b".into(), "c".into()]);
    assert_eq!(aside(&case.filtered(USUAL)), theirs[9..]);
}

#[test]
fn what_is_settled_or_was_built_on_stays_before_what_came_first() {
    let mut case = Case::default();
    case.blob("base", "1\n2");
    let mut ops: Vec<String> = (0..12)
        .map(|i| case.edit("a", "f", "base", &format!("{i}\n2"), &[]))
        .collect();
    // Another builds on one, somewhere else. That the author does so too says nothing.
    case.edit("b", "g", "base", "b\n2", &[&ops[10]]);
    case.edit("a", "h", "base", "a\n2", &[&ops[9]]);
    case.settle(&ops[11].clone());
    let r = case.filtered(USUAL);
    let gone = ops.drain(6..10).collect::<Vec<_>>();
    assert_eq!(aside(&r), gone);
    // More that is settled counts, and nothing of it goes.
    for op in &ops {
        case.settle(&op.clone());
    }
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), gone);
    for op in &gone[..3] {
        case.settle(&op.clone());
    }
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), gone[3..]);
}

#[test]
fn what_an_edit_was_built_on_is_there_without_it() {
    let mut case = Case::default();
    case.blob("base", &lines(30, &[]));
    let under = case.edit("b", "f", "base", &lines(30, &[(20, "of b")]), &[]);
    let name = |case: &Case| case.ops.last().unwrap().body.blob_oid.clone().unwrap();
    let blob = name(&case);
    for i in 0..8 {
        let text = format!("a {i}");
        case.edit("a", "f", "base", &lines(30, &[(i, &text)]), &[]);
    }
    let over = lines(30, &[(20, "of b"), (25, "a on top")]);
    let last = case.edit("a", "f", &blob, &over, &[&under]);
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), [&last]);
    assert_eq!(r.reduction.statuses[&under], OperationStatus::Accepted);
    let text = case.text(&r.reduction, "f");
    assert!(text.contains("of b") && text.contains("a 7") && !text.contains("on top"));
}

#[test]
fn edits_that_one_wrote_on_top_of_each_other_go_together() {
    let mut case = Case::default();
    case.blob("base", &lines(30, &[]));
    let other = case.edit("b", "f", "base", &lines(30, &[(20, "of b")]), &[]);
    for i in 0..8 {
        let text = format!("a {i}");
        case.edit("a", "f", "base", &lines(30, &[(i, &text)]), &[]);
    }
    let mut chain: Vec<String> = Vec::new();
    let mut base = "base".to_owned();
    for i in 0..9 {
        let deps: Vec<&str> = chain.last().map(String::as_str).into_iter().collect();
        let text = format!("chain {i}");
        let op = case.edit("a", "f", &base, &lines(30, &[(25, &text)]), &deps);
        base = case.ops.last().unwrap().body.blob_oid.clone().unwrap();
        chain.push(op);
    }
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), chain);
    assert_eq!(r.unmerged, []);
    assert_eq!(r.reduction.statuses[&other], OperationStatus::Accepted);
    assert!(case.text(&r.reduction, "f").contains("of b"));

    // Each link is held by somebody else, so that they go one by one: all of the author's, at last.
    let mut case = Case::default();
    case.blob("base", &lines(30, &[]));
    let other = case.edit("b", "f", "base", &lines(30, &[(20, "of b")]), &[]);
    let mut last: Option<String> = None;
    for i in 0..20 {
        let on_top = last.as_deref().filter(|_| i > 8);
        let deps: Vec<&str> = on_top.into_iter().collect();
        let op = case.edit("a", "f", "base", &lines(30, &[(i, "a")]), &deps);
        case.edit("c", &format!("g{i}"), "base", "c", &[&op]);
        last = Some(op);
    }
    let r = case.filtered(USUAL);
    assert_eq!(r.unmerged, []);
    assert_eq!(r.reduction.statuses[&other], OperationStatus::Accepted);
    assert_eq!(aside(&r).len(), 20);
    assert_eq!(case.text(&r.reduction, "f"), lines(30, &[(20, "of b")]));
}

#[test]
fn small_files_are_merged_whatever_is_in_them() {
    let texts = [
        "",
        "1",
        "2",
        "1\n2",
        "2\n1",
        "0\n1\n2",
        "1\n0\n2",
        "longer\n2",
        "1\nlonger\n\n",
    ];
    let mut case = Case::default();
    for (n, text) in texts.iter().enumerate() {
        case.blob(&format!("t{n}"), text);
    }
    let n = texts.len();
    for at in 0..n.pow(4) {
        let [base, a, b, c] = [1, n, n * n, n * n * n].map(|d| format!("t{}", at / d % n));
        for (by, blob) in [("a", a), ("b", b), ("c", c)] {
            let body = json!({ "kind": "edit_file", "path": format!("f{at}"), "blobOid": blob,
                "baseBlobOid": base });
            case.op(by, &[], body);
        }
    }
    assert_same(&case, USUAL);
}

#[test]
fn small_files_are_merged_whatever_they_were_edited_from() {
    let texts = ["", "1", "2", "1\n2", "\0\n1\n2", "0\n1\n2", "2\n1\n0\n1"];
    let mut case = Case::default();
    for (n, text) in texts.iter().enumerate() {
        case.blob(&format!("t{n}"), text);
    }
    let n = texts.len();
    for at in 0..n.pow(4) {
        let [from, a, other, b] = [1, n, n * n, n * n * n].map(|d| format!("t{}", at / d % n));
        for (by, base, blob) in [("a", from, a), ("b", other, b)] {
            let body = json!({ "kind": "edit_file", "path": format!("f{at}"), "blobOid": blob,
                "baseBlobOid": base });
            case.op(by, &[], body);
        }
    }
    assert_same(&case, USUAL);
}

#[test]
fn an_edit_that_was_set_aside_is_not_written_over_unseen() {
    let mut case = Case::default();
    case.blob("base", "1\n2");
    let ops: Vec<String> = (0..9)
        .map(|i| case.edit("a", "f", "base", &format!("{i}\n2"), &[]))
        .collect();
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), [&ops[8]]);
    // Somebody goes on from what they see.
    let heads: Vec<&str> = r.reduction.head_ops.iter().map(String::as_str).collect();
    case.edit("b", "f", "base", "1\nnew", &heads);
    let r = case.filtered(USUAL);
    // Now there is room for it.
    assert_eq!(aside(&r), [""; 0]);
    assert_eq!(case.text(&r.reduction, "f"), "8\nnew");
}

#[test]
fn edits_of_one_file_are_counted_together_whatever_they_call_it() {
    let mut case = Case::default();
    case.blob("base", "1\n2");
    let mut ops = Vec::new();
    for i in 0..40 {
        ops.push(case.edit("a", &format!("f{i}"), "base", &format!("{i}\n2"), &[]));
    }
    // Somebody else moves them all to one place, one after the other.
    let mut last: Option<String> = None;
    for i in 0..40 {
        let deps: Vec<&str> = last.as_deref().into_iter().collect();
        last = Some(case.rename("b", &format!("f{i}"), "f", &deps));
    }
    let r = case.filtered(USUAL);
    assert_eq!(aside(&r), ops[8..]);
    assert_eq!(
        r.reduction.statuses[&last.unwrap()],
        OperationStatus::Accepted
    );
    assert_eq!(r.reduction.tree.keys().collect::<Vec<_>>(), ["f"]);
}

#[test]
fn an_edit_before_a_rename_counts_for_its_author() {
    let mut case = Case::default();
    case.blob("base", &lines(30, &[]));
    let before: Vec<String> = (0..8)
        .map(|i| case.edit("a", "f", "base", &lines(30, &[(i, "a")]), &[]))
        .collect();
    let deps: Vec<&str> = before.iter().map(String::as_str).collect();
    let moved = case.rename("b", "f", "g", &deps);
    let blob = case.ops[0].body.blob_oid.clone().unwrap();
    for i in 0..8 {
        case.edit("b", "g", &blob, &lines(30, &[(20 + i, "b")]), &[&moved]);
    }
    assert_eq!(aside(&case.filtered(USUAL)), [""; 0]);
}

#[test]
fn whoever_has_the_most_edits_of_a_file_loses_some_first() {
    let mut case = Case::default();
    case.blob("base", &lines(20, &[]));
    let single = case.edit("z", "f", "base", &lines(25, &[(20, "long")]), &[]);
    for by in ["a", "b", "c"] {
        for i in 0..8 {
            case.edit(by, "f", "base", &lines(20, &[(i, by)]), &[]);
        }
    }
    let max = |most: u64| {
        move |l| match l {
            Limit::ConcurrentEdits => most,
            l => l.max(),
        }
    };
    let count = |r: &Filtered, by: &str| {
        let gone = aside(r);
        let left =
            |op: &&Operation| op.actor.id == by && !gone.contains(&op.oid.as_deref().unwrap());
        case.ops.iter().filter(left).count()
    };
    for (most, each) in [(25, 8), (24, 7), (10, 3), (4, 1)] {
        let r = case.filtered(&max(most));
        assert_eq!(["a", "b", "c"].map(|by| count(&r, by)), [each; 3]);
        assert_eq!(r.reduction.statuses[&single], OperationStatus::Accepted);
        assert_eq!(r.unmerged, []);
    }
    // Not even one each: the file is not merged. Nothing of it is settled, so the first is shown.
    let r = case.filtered(&max(3));
    assert_eq!(r.unmerged, [("f".to_owned(), Limit::ConcurrentEdits)]);
    assert_eq!(aside(&r).len(), case.ops.len() - 1);
    assert!(case.text(&r.reduction, "f").contains("long"));
    // By lines too.
    let by_lines = |l| match l {
        Limit::LinesTimesEdits => 25 * 7,
        l => l.max(),
    };
    let r = case.filtered(&by_lines);
    assert_eq!(count(&r, "a"), 2);
    assert_eq!(r.reduction.statuses[&single], OperationStatus::Accepted);
}

#[test]
fn what_a_person_chose_is_not_taken_back_edit_by_edit() {
    let mut case = Case::default();
    case.blob("base", "1\n2");
    let first = case.edit("b", "f", "base", "settled\n2", &[]);
    case.settle(&first);
    let ops: Vec<String> = (0..9)
        .map(|i| case.edit("a", "f", "base", &format!("{i}\n2"), &[]))
        .collect();
    let decision = json!({ "oid": "d", "conflictId": "c", "chosenOps": ops,
        "rejectedOps": [first], "reason": "r", "policyVersion": "t", "createdAt": "t",
        "decidedBy": { "kind": "human", "id": "h" } });
    let decision = Value::from_json(&decision.to_string()).unwrap();
    case.decisions = vec![decision.to_typed().unwrap()];
    let r = case.filtered(USUAL);
    assert_eq!(r.unmerged, [("f".to_owned(), Limit::ConcurrentEdits)]);
    assert_eq!(aside(&r), ops);
    assert_eq!(case.text(&r.reduction, "f"), "settled\n2");
}

#[test]
fn a_file_takes_the_same_and_gives_the_same_next_to_any_other() {
    let mut case = Case::default();
    case.blob("base", &lines(40, &[]));
    let texts = [lines(40, &[(3, "x")]), lines(40, &[(3, "y"), (9, "z")])];
    let bodies = |path: &str| {
        [0, 1].map(|n| {
            json!({ "kind": "edit_file", "path": path, "blobOid": format!("t{n}"),
                "baseBlobOid": "base" })
        })
    };
    for (n, text) in texts.iter().enumerate() {
        case.blob(&format!("t{n}"), text);
    }
    for (by, body) in ["a", "b"].iter().zip(bodies("f")) {
        case.op(by, &[], body);
    }
    let one = case.filtered(USUAL);
    // Another file with the very same contents.
    for (by, body) in ["a", "b"].iter().zip(bodies("g")) {
        case.op(by, &[], body);
    }
    let two = case.filtered(USUAL);
    assert_eq!(two.merged[0], one.merged[0]);
    assert_eq!(two.merged[1].2, one.merged[0].2);
    assert_eq!(two.reduction.tree["f"], one.reduction.tree["f"]);
    let twice = 2 * one.used.compared_lines;
    assert_eq!(two.used.compared_lines, twice);
    // With room for one, the first is merged. The other is not half merged.
    let max = |l| match l {
        Limit::ComparedLines => twice - 1,
        l => l.max(),
    };
    let r = case.filtered(&max);
    assert_eq!(r.unmerged, [("g".to_owned(), Limit::ComparedLines)]);
    assert_eq!(r.reduction.tree["f"], one.reduction.tree["f"]);
    assert_eq!(case.text(&r.reduction, "g"), texts[0]);
}

#[test]
fn what_was_settled_is_shown_where_there_is_no_room() {
    let mut case = Case::default();
    case.blob("base", &lines(20, &[]));
    for n in 0..6 {
        let path = format!("f{n}");
        let old = case.edit("a", &path, "base", &lines(20, &[(1, "old")]), &[]);
        let too = case.edit("b", &path, "base", &lines(20, &[(1, "too"), (5, "b")]), &[]);
        case.settle(&old);
        case.settle(&too);
        for (by, at) in [("a", 8), ("b", 9), ("c", 1)] {
            let long = lines(20 + n, &[(at, "new")]);
            case.edit(by, &path, "base", &long, &[]);
        }
    }
    let full = case.filtered(USUAL);
    assert_eq!(full.unmerged, []);
    let head = case.alone().filtered(USUAL);
    let floor = case.cost(USUAL).unwrap();
    let mut seen = HashSet::new();
    for limit in [
        Limit::ComparedLines,
        Limit::ReadBytes,
        Limit::ConflictBytes,
        Limit::SettledEdits,
        Limit::TotalLines,
        Limit::MergedBytes,
    ] {
        let of = |c: Cost| match limit {
            Limit::ComparedLines => c.compared_lines,
            Limit::ReadBytes => c.read_bytes,
            Limit::ConflictBytes => c.conflict_bytes,
            Limit::SettledEdits => c.settled_edits,
            Limit::TotalLines => c.total_lines,
            _ => c.held_bytes.max(c.merging_bytes),
        };
        // From just enough for what is settled to more than enough for all.
        let (low, high) = (of(floor), 40 * of(full.used));
        for step in 0..=20 {
            let most = low + (high - low) * step * step / 400;
            let max = |l: Limit| if l == limit { most } else { l.max() };
            let r = case.filtered(&max);
            assert!(of(r.used) <= most, "{limit:?}");
            seen.insert(r.unmerged.len());
            let out: Vec<&str> = r.unmerged.iter().map(|u| u.0.as_str()).collect();
            for n in 0..6 {
                let path = format!("f{n}");
                let same_as = if out.contains(&path.as_str()) {
                    &head
                } else {
                    &full
                };
                assert_eq!(r.reduction.tree[&path], same_as.reduction.tree[&path]);
            }
            assert!(aside(&r).iter().all(|op| !case.settled.contains(*op)));
        }
        // What is settled is never left out.
        let max = |l: Limit| if l == limit { low - 1 } else { l.max() };
        let refused = case.input(|i, f| materialize_filtered(i, f, &max, &|| false));
        let Err(Failed { source, shares }) = refused else {
            panic!("{limit:?}");
        };
        // By the limit there is, and not by what other files left of it.
        let ReduceError::LimitExceeded {
            limit: l,
            max: most,
            actual,
        } = source
        else {
            panic!("{source}");
        };
        assert_eq!((l, most), (limit, low - 1));
        assert!(actual > most);
        // Only whoever has something settled there.
        let mut whose: Vec<&str> = shares.iter().map(|s| s.0.as_str()).collect();
        whose.sort_unstable();
        assert_eq!(whose, ["a", "b"], "{limit:?}");
        assert!(case.cost(&max).is_err());
    }
    assert!(
        seen.contains(&0) && seen.contains(&6) && seen.len() > 3,
        "{seen:?}"
    );
}

#[test]
fn what_settled_operations_take_is_measured() {
    let mut case = Case::default();
    for n in 0..8 {
        case.blob(&format!("base{n}"), &lines(200, &[(n, "base")]));
    }
    for i in 0..40 {
        let by = format!("p{}", i % 10);
        let text = lines(200, &[(100 + i % 7, &by), (150, &i.to_string())]);
        let op = case.edit(&by, "f", &format!("base{}", i % 8), &text, &[]);
        case.settle(&op);
    }
    case.edit("x", "f", "base0", &lines(200, &[(3, "open")]), &[]);
    let cost = case.cost(USUAL).unwrap();
    let alone = case.alone();
    let used = alone.filtered(USUAL).used;
    assert_eq!(
        Cost {
            held_bytes: used.held_bytes,
            ..cost
        },
        used
    );
    assert_eq!(cost.concurrent_edits, 40);
    // Exactly as much is needed without the filter.
    let limits: [(Limit, u64); 5] = [
        (Limit::ComparedLines, cost.compared_lines),
        (Limit::ReadBytes, cost.read_bytes),
        (Limit::TotalLines, cost.total_lines),
        (Limit::SettledEdits, cost.settled_edits),
        (Limit::ConflictBytes, cost.conflict_bytes),
    ];
    for (limit, most) in limits {
        let max = |l, most| if l == limit { most } else { u64::MAX };
        assert!(alone.whole(&|l| max(l, most)).is_ok(), "{limit:?}");
        assert!(alone.whole(&|l| max(l, most - 1)).is_err(), "{limit:?}");
    }
}

#[test]
fn many_files_edited_from_an_old_base_are_all_merged() {
    let mut case = Case::default();
    case.blob("base", &lines(300, &[]));
    for n in 0..1_000 {
        let path = format!("f{n}");
        let old = case.edit("a", &path, "base", &lines(300, &[(9, "old")]), &[]);
        case.settle(&old);
        case.edit(
            "b",
            &path,
            "base",
            &lines(300, &[(9, "new"), (99, "b")]),
            &[],
        );
    }
    let r = assert_same(&case, USUAL);
    // What was used counts, not what was expected. In a smaller space that decides.
    let expected: u64 = r.merged.iter().map(|m| m.1.conflict_bytes).sum();
    let max = |l| match l {
        Limit::ConflictBytes => expected / 3,
        l => l.max(),
    };
    assert!(r.used.conflict_bytes < expected / 4);
    assert_eq!(case.filtered(&max).unmerged, []);
}

#[test]
fn long_files_are_merged_by_line() {
    // Two edits of a file, and one person's own edits of a very long one.
    let mut case = Case::default();
    for (path, n) in [("f", 5_000), ("g", 20_000)] {
        case.blob(path, &lines(n, &[]));
        case.edit("a", path, path, &lines(n, &[(9, "a")]), &[]);
        case.edit("b", path, path, &lines(n, &[(n - 9, "b")]), &[]);
    }
    case.blob("h", &lines(30_000, &[]));
    for i in 0..2 {
        let text = i.to_string();
        case.edit("a", "h", "h", &lines(30_000, &[(9 + i, &text)]), &[]);
    }
    let r = assert_same(&case, USUAL);
    // It is more than one alone may take before others, but there was room.
    let (path, expected, _) = r.merged.last().unwrap();
    assert_eq!(path, "h");
    assert!(expected.compared_lines > Limit::ComparedLines.max() / 8);
}

#[test]
fn the_many_files_of_one_do_not_keep_out_those_of_others() {
    let mut case = Case::default();
    case.blob("base", &lines(20, &[]));
    case.blob("long", &lines(60, &[]));
    for n in 0..1_900 {
        let path = format!("f{n:04}");
        // Next to what is settled, or among themselves.
        let old = case.edit("c", &path, "base", &lines(20, &[(1, "old")]), &[]);
        case.settle(&old);
        case.edit("a", &path, "base", &lines(20, &[(1, "new")]), &[]);
    }
    let ours = [("b", 5), ("c", 50)];
    let ours = ours.map(|(by, at)| case.edit(by, "z", "long", &lines(60, &[(at, by)]), &[]));
    let all = case.filtered(USUAL);
    assert_eq!(all.unmerged, []);
    let max = |l| match l {
        Limit::ComparedLines => all.used.compared_lines / 2,
        l => l.max(),
    };
    let r = case.filtered(&max);
    assert!(r.unmerged.len() > 100);
    assert!(r.unmerged.iter().all(|u| u.0 != "z"));
    for op in &ours {
        assert_eq!(r.reduction.statuses[op], OperationStatus::Accepted);
    }
    // They had what was left all the same, and not only their share.
    let theirs = r.merged.iter().filter(|m| m.0 != "z");
    let theirs: u64 = theirs.map(|m| m.2.compared_lines).sum();
    assert!(theirs > max(Limit::ComparedLines) / 8);
}

#[test]
fn files_that_a_chosen_rename_connects_are_merged_together() {
    let mut case = Case::default();
    case.blob("base", &lines(20, &[]));
    let first = case.op(
        "a",
        &[],
        json!({ "kind": "put_file", "path": "f", "blobOid": "base" }),
    );
    let one = case.rename("a", "f", "g", &[&first]);
    let two = case.rename("b", "f", "h", &[&first]);
    case.edit("c", "f", "base", &lines(20, &[(3, "c")]), &[&first]);
    case.edit("d", "g", "base", &lines(20, &[(3, "d"), (9, "d")]), &[&one]);
    case.edit("e", "g", "base", &lines(20, &[(3, "e")]), &[&one]);
    let decision = json!({ "oid": "d", "conflictId": "c", "chosenOps": [one, two],
        "rejectedOps": [], "reason": "r", "policyVersion": "t", "createdAt": "t",
        "decidedBy": { "kind": "human", "id": "h" } });
    let decision = Value::from_json(&decision.to_string()).unwrap();
    case.decisions = vec![decision.to_typed().unwrap()];
    assert_same(&case, USUAL);
    // If there is no room they are all shown as they were settled, the renames too.
    case.settle(&first);
    let none = |l: Limit| if l == Limit::ReadBytes { 0 } else { l.max() };
    let r = case.filtered(&none);
    let paths: Vec<&String> = r.reduction.tree.keys().collect();
    assert_eq!(r.unmerged.len(), 1);
    assert_eq!(paths, ["f"]);
    assert!(
        [&one, &two]
            .iter()
            .all(|op| aside(&r).contains(&op.as_str()))
    );
}

#[test]
fn what_follows_by_way_of_what_is_held_back_counts_once() {
    let mut case = Case::default();
    case.blob("base", "1\n2");
    let mut last: Vec<String> = Vec::new();
    for i in 0..12 {
        let deps: Vec<&str> = last.iter().map(String::as_str).collect();
        let op = case.edit("a", "f", "base", &format!("{i}\n2"), &deps);
        // Two in a row are held back.
        case.held.insert(format!("h{i}"), vec![op].into());
        let next = vec![format!("h{i}")];
        case.held.insert(format!("k{i}"), next.into());
        last = vec![format!("k{i}")];
    }
    assert_same(&case, USUAL);
    case.held.clear();
    assert_eq!(aside(&case.filtered(USUAL)).len(), 4);
}

#[test]
fn rounds_are_counted_for_each_person() {
    // One goes on from what others wrote, link by link, and each link is held by somebody else.
    let mut case = Case::default();
    case.blob("base", &lines(60, &[]));
    let others: Vec<String> = (0..9)
        .map(|i| case.edit("b", "f", "base", &lines(60, &[(i, "b")]), &[]))
        .collect();
    for i in 0..8 {
        let op = case.edit("a", "f", "base", &lines(60, &[(45 + i, "a")]), &[]);
        case.edit("c", &format!("h{i}"), "base", "c", &[&op]);
    }
    let mut last: Vec<String> = others.clone();
    for i in 0..20 {
        let deps: Vec<&str> = last.iter().map(String::as_str).collect();
        let op = case.edit("a", "f", "base", &lines(60, &[(20 + i, "a")]), &deps);
        case.edit("c", &format!("g{i}"), "base", "c", &[&op]);
        last = vec![op];
    }
    let r = case.filtered(USUAL);
    assert_eq!(r.unmerged, []);
    // Of the others only what is too much of theirs.
    let gone = aside(&r);
    let theirs: Vec<&String> = others
        .iter()
        .filter(|o| gone.contains(&o.as_str()))
        .collect();
    assert_eq!(theirs, [&others[8]]);
    let text = case.text(&r.reduction, "f");
    assert_eq!(text.lines().filter(|l| *l == "b").count(), 8);
}

#[test]
fn what_a_person_chose_stays_before_the_rest() {
    let mut case = Case::default();
    case.blob("base", &lines(30, &[]));
    let first = case.op(
        "z",
        &[],
        json!({ "kind": "put_file", "path": "f", "blobOid": "base" }),
    );
    let moved = case.rename("z", "f", "g", &[&first]);
    // The other name comes first, and others use what is there.
    let mut rest = Vec::new();
    for i in 0..8 {
        let op = case.edit("a", "f", "base", &lines(30, &[(i, "a")]), &[&first]);
        case.edit("c", &format!("h{i}"), "base", "c", &[&op]);
        rest.push(op);
    }
    let chosen = case.edit("a", "g", "base", &lines(30, &[(20, "chosen")]), &[&moved]);
    case.decide(&[&chosen], &[]);
    let r = case.filtered(USUAL);
    assert_eq!(r.unmerged, []);
    assert_eq!(aside(&r), [&rest[7]]);
    assert!(case.text(&r.reduction, "g").contains("chosen"));
}

/// Settled edits `a` and `b` of a file, and one of `c` that is not. No room for more than what is
/// settled.
fn decided(decide: impl Fn(&mut Case, [&str; 3])) -> (Case, Filtered, [String; 3]) {
    let mut case = Case::default();
    case.blob("base", &lines(20, &[]));
    let ops = [("a", 1), ("b", 5), ("c", 9)]
        .map(|(by, at)| case.edit(by, "f", "base", &lines(20, &[(at, by)]), &[]));
    case.settle(&ops[0]);
    case.settle(&ops[1]);
    decide(&mut case, [&ops[0], &ops[1], &ops[2]]);
    let most = case.cost(USUAL).unwrap().compared_lines;
    let max = |l| match l {
        Limit::ComparedLines => most,
        l => l.max(),
    };
    let r = case.filtered(&max);
    (case, r, ops)
}

#[test]
fn a_file_is_shown_as_it_was_decided_without_what_was_chosen_since() {
    let shows = |case: &Case, r: &Filtered| {
        assert_eq!(r.unmerged, [("f".to_owned(), Limit::ComparedLines)]);
        let text = case.text(&r.reduction, "f");
        ["a", "b", "c"].map(|by| text.lines().any(|l| l == by))
    };
    // What one decision turned down stays so, whatever another one chose. The third edit makes sure
    // that there is something to merge.
    let more = |case: &mut Case| {
        let ops = [("x", 12), ("y", 15)]
            .map(|(by, at)| case.edit(by, "f", "base", &lines(20, &[(at, by)]), &[]));
        ops.iter().for_each(|op| case.decide(&[op], &[]));
    };
    let (case, r, ops) = decided(|case, [_, b, c]| {
        case.decide(&[], &[b]);
        case.decide(&[c], &[]);
        more(case);
    });
    assert_eq!(shows(&case, &r), [true, false, false]);
    assert_eq!(r.reduction.statuses[&ops[1]], OperationStatus::Rejected);
    // One that chose both counts for neither.
    let (case, r, ops) = decided(|case, [a, b, c]| {
        case.decide(&[a, c], &[b]);
        more(case);
    });
    assert_eq!(shows(&case, &r), [true, true, false]);
    assert_eq!(r.reduction.statuses[&ops[1]], OperationStatus::Accepted);
    assert!(aside(&r).contains(&ops[2].as_str()));
}

#[test]
fn a_file_that_takes_more_than_expected_is_shown_as_it_was_settled() {
    let mut case = Case::default();
    let text = |at: &[(usize, &str)]| {
        let mut all: Vec<(usize, &str)> = (0..6_000).step_by(2).map(|i| (i, "")).collect();
        all.extend(at);
        lines(6_000, &all)
    };
    for n in 0..8 {
        case.blob(&format!("base{n}"), &lines(6_000, &[(n, "base")]));
    }
    case.blob("base", &lines(20, &[]));
    let old = case.edit("a", "f", "base0", &lines(6_000, &[(9, "old")]), &[]);
    case.settle(&old);
    let mut open = Vec::new();
    for i in 0..80 {
        let by = format!("p{}", i % 10);
        let new = text(&[(101 + 2 * i, &by)]);
        open.push(case.edit(&by, "f", &format!("base{}", i % 8), &new, &[]));
    }
    for (by, at) in [("a", 3), ("b", 9)] {
        case.edit(by, "g", "base", &lines(20, &[(at, by)]), &[]);
    }
    let r = case.filtered(&|l| match l {
        Limit::ComparedLines | Limit::SettledEdits => u64::MAX,
        l => l.max(),
    });
    let [(path, limit)] = &r.unmerged[..] else {
        panic!("{:?}", r.unmerged);
    };
    assert_eq!((path.as_str(), *limit), ("f", Limit::ComparedLines));
    // It was begun.
    assert!(r.used.compared_lines > 1_000_000);
    assert_eq!(aside(&r), open);
    assert_eq!(case.text(&r.reduction, "f"), lines(6_000, &[(9, "old")]));
    assert_eq!(
        case.text(&r.reduction, "g"),
        lines(20, &[(3, "a"), (9, "b")])
    );
}

#[test]
fn what_was_not_merged_in_the_end_counts_for_whoever_it_was_for() {
    let mut case = Case::default();
    for n in 0..8 {
        case.blob(&format!("base{n}"), &lines(6_000, &[(n, "base")]));
    }
    for n in 0..4 {
        case.blob(&format!("long{n}"), &lines(150_000, &[(n, "base")]));
    }
    for i in 0..80 {
        let by = format!("p{}", i % 10);
        let mut new: Vec<(usize, &str)> = (0..6_000).step_by(2).map(|i| (i, "")).collect();
        new.push((101 + 2 * i, &by));
        let new = lines(6_000, &new);
        let op = case.edit(&by, "f", &format!("base{}", i % 8), &new, &[]);
        case.people.insert(op, vec![by, "a".into()]);
    }
    for n in 0..4 {
        let base = format!("long{n}");
        for (by, path) in [("a", "g"), ("b", "h")] {
            let new = lines(150_000, &[(90 + 9 * n, by)]);
            case.edit(by, path, &base, &new, &[]);
        }
    }
    let r = case.filtered(&|l| match l {
        Limit::TotalLines => 8 * 1_400_000,
        Limit::MergedBytes => l.max(),
        _ => u64::MAX,
    });
    assert_eq!(r.unmerged, [("f".into(), Limit::ComparedLines)]);
    // What is somebody else's comes first after that.
    let merged: Vec<&str> = r.merged.iter().map(|m| m.0.as_str()).collect();
    assert_eq!(merged, ["h", "g"]);
}

#[test]
fn what_is_settled_is_merged_once() {
    let mut case = Case::default();
    case.blob("base", &lines(50, &[]));
    for i in 0..60 {
        let by = format!("p{i}");
        let op = case.edit(&by, "f", "base", &lines(50, &[(i % 50, &by)]), &[]);
        case.settle(&op);
    }
    let steps = |case: &Case, max: Max| {
        let n = std::cell::Cell::new(0);
        let stop = || {
            n.set(n.get() + 1);
            false
        };
        let r = case.input(|i, f| materialize_filtered(i, f, max, &stop));
        (r.unwrap(), n.get())
    };
    let (alone, once) = steps(&case, USUAL);
    let open = case.edit("x", "f", "base", &lines(50, &[(7, "x")]), &[]);
    let max = |l| match l {
        Limit::ComparedLines => alone.used.compared_lines,
        l => l.max(),
    };
    let (r, steps) = steps(&case, &max);
    assert_eq!(aside(&r), [&open]);
    assert_eq!(r.reduction.tree, alone.reduction.tree);
    assert_eq!(r.used, alone.used);
    assert!(steps < once + once / 4, "{steps} {once}");
}

#[test]
fn an_estimate_counts_each_comparison_once() {
    // Two bases in turn. What was compared with one of them before is not compared again.
    let mut case = Case::default();
    for n in 0..2 {
        case.blob(&format!("base{n}"), &lines(100, &[(n, "base")]));
    }
    for i in 0..60 {
        let by = format!("p{i}");
        let new = lines(100, &[(50, &by)]);
        case.edit(&by, "f", &format!("base{}", i % 2), &new, &[]);
    }
    let r = assert_same(&case, USUAL);
    let (_, expected, used) = &r.merged[0];
    for limit in [
        |c: &Cost| c.compared_lines,
        |c: &Cost| c.read_bytes,
        |c: &Cost| c.settled_edits,
    ] {
        assert!(limit(expected) >= limit(used));
    }
    assert!(
        expected.compared_lines < 3 * used.compared_lines,
        "{expected:?} {used:?}"
    );
    assert!(
        expected.read_bytes < 6 * used.read_bytes,
        "{expected:?} {used:?}"
    );
}

#[test]
fn what_is_lost_is_told_as_if_there_were_only_what_is_left() {
    let mut state = 1_u64;
    let mut below = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) as usize % n
    };
    // How often everything is there, some is set aside, or a file is not merged; and how often
    // something is lost then.
    let mut seen = [[0; 2]; 3];
    for _ in 0..1_500 {
        let mut case = Case::default();
        let mut texts: Vec<(String, &str, String)> = Vec::new();
        for path in ["f", "g"] {
            let blob = format!("base {path}");
            case.blob(&blob, &lines(6, &[]));
            let body = json!({ "kind": "put_file", "path": path, "blobOid": blob });
            let first = case.op("a", &[], body);
            case.settle(&first);
            texts.push((first, path, blob));
        }
        let settled = 1 + below(4);
        for n in 0..settled + 1 + below(7) {
            // Mostly built on the first of a file, else on any that may be.
            let known = if n < settled {
                texts.len()
            } else {
                texts.len() - below(2)
            };
            let from = if below(3) > 0 { below(2) } else { below(known) };
            let (on, path, base) = texts[from].clone();
            let text = String::from_utf8(case.blobs[&base].clone()).unwrap();
            let mut text: Vec<String> = text.split('\n').map(str::to_owned).collect();
            let at = below(text.len());
            match below(4) {
                0 => text.insert(at, format!("new {n}")),
                1 if text.len() > 1 => drop(text.remove(at)),
                _ => text[at] = format!("own {n}"),
            }
            let by = ["a", "b", "c"][below(3)];
            let op = case.edit(by, path, &base, &text.join("\n"), &[&on]);
            if n < settled {
                case.settle(&op);
            }
            let blob = case.ops.last().unwrap().body.blob_oid.clone().unwrap();
            texts.push((op, path, blob));
        }
        for _ in 0..below(4) {
            let (op, ..) = &texts[2 + below(texts.len() - 2)];
            case.decide(&[], &[op]);
        }
        let (edits, compared) = (2 + below(3) as u64, 60 + below(300) as u64);
        let tight = below(3);
        let max = |l: Limit| match l {
            Limit::ConcurrentEdits if tight == 1 => edits,
            Limit::ComparedLines if tight == 2 => compared,
            l => l.max(),
        };
        if case.cost(&max).is_err() {
            continue;
        }

        let (losses, r) = case.losses(Some(&max));
        assert_eq!(r.reduction, case.filtered(&max).reduction);
        // What is set aside does nothing to a file, like a note.
        let mut rest = case.clone();
        let aside: HashSet<&str> = aside(&r).into_iter().collect();
        for op in &mut rest.ops {
            if aside.contains(op.oid.as_deref().unwrap()) {
                let note = Value::from_json(r#"{"kind":"note"}"#).unwrap();
                op.body = note.to_typed().unwrap();
            }
        }
        let shown_settled = |path: &str| r.unmerged.iter().any(|(file, _)| file == path);
        let mut expected = rest.losses(None).0;
        expected.retain(|loss| !shown_settled(&loss.path));
        let alone = case.alone().losses(None).0.into_iter();
        expected.extend(alone.filter(|loss| shown_settled(&loss.path)));
        assert_eq!(losses, expected);
        let kind = match (aside.is_empty(), r.unmerged.is_empty()) {
            (_, false) => 2,
            (false, _) => 1,
            _ => 0,
        };
        seen[kind][usize::from(!losses.is_empty())] += 1;
    }
    assert!(seen.iter().flatten().all(|n| *n > 15), "{seen:?}");
}

#[test]
fn what_is_lost_of_edits_that_are_not_merged_is_unknown() {
    let mut case = Case::default();
    case.blob("base", &lines(4, &[]));
    let edits = ["a", "b"].map(|by| case.edit(by, "f", "base", &lines(4, &[(1, by)]), &[]));
    let max = |l| match l {
        Limit::ComparedLines => 1,
        l => l.max(),
    };
    let of: HashSet<String> = edits.into_iter().collect();
    let r = case.input(|i, f| materialize_filtered_losing(i, f, &max, &|| false, Some(&of)));
    let r = r.unwrap();
    assert_eq!(r.unmerged.len(), 1);
    assert!(r.losses.iter().all(|l| l.place.is_none() && !l.certain));
    let lost: HashSet<String> = r.losses.into_iter().map(|l| l.op).collect();
    assert_eq!(lost, of);
}
