//! Changes are merged into the folders of a commit.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use avcs_core::Value;
use avcs_land::{
    Batch, Change, Conflict, ConflictKind, File, Folders, LandError, MOST_LINES, Outcome, Records,
    Region, Removed, Returned, Step, build_blob,
};
use avcs_objects::tree::{EntryKind, EntryMode, TreeEntry, TreeRef, build_tree};

#[derive(Default)]
struct Store(RefCell<HashMap<String, Value>>);

impl Records for Store {
    fn record(&self, oid: &str) -> Result<Option<Value>, LandError> {
        Ok(self.0.borrow().get(oid).cloned())
    }
}

type Files<'a> = &'a [(&'a str, File)];

impl Store {
    fn add(&self, records: impl IntoIterator<Item = (String, Value)>) {
        self.0.borrow_mut().extend(records);
    }

    fn file(&self, content: impl AsRef<[u8]>) -> File {
        let blob = build_blob(content.as_ref()).unwrap();
        self.add(blob.records);
        File {
            kind: EntryKind::File,
            mode: EntryMode::Normal,
            oid: blob.oid,
            digest: blob.digest,
        }
    }

    fn link(&self, target: &str) -> File {
        File {
            kind: EntryKind::Link,
            ..self.file(target)
        }
    }

    fn folder(&self, files: Files) -> TreeRef {
        let mut entries = Vec::new();
        let mut inner: BTreeMap<&str, Vec<(&str, File)>> = BTreeMap::new();
        for (path, file) in files {
            match path.split_once('/') {
                Some((name, rest)) => inner.entry(name).or_default().push((rest, file.clone())),
                None => entries.push(TreeEntry {
                    name: (*path).to_owned(),
                    kind: file.kind,
                    oid: file.oid.clone(),
                    mode: file.mode,
                    digest: file.digest.clone(),
                }),
            }
        }
        for (name, files) in inner {
            let folder = self.folder(&files);
            entries.push(TreeEntry {
                name: name.to_owned(),
                kind: EntryKind::Dir,
                oid: folder.oid,
                mode: EntryMode::Normal,
                digest: folder.digest,
            });
        }
        let built = build_tree(entries).unwrap();
        self.add(built.records);
        built.root
    }

    fn change(&self, base: Files, result: Files, step: Step) -> Change {
        Change {
            base: self.folder(base),
            result: self.folder(result),
            step,
        }
    }
}

fn exec(file: &File) -> File {
    File {
        mode: EntryMode::Exec,
        ..file.clone()
    }
}

fn step(moves: &[(&str, &str)], deletes: &[&str]) -> Step {
    let owned = |s: &&str| (*s).to_owned();
    Step {
        moves: moves.iter().map(|(a, b)| (owned(a), owned(b))).collect(),
        deletes: deletes.iter().map(owned).collect(),
    }
}

fn paths(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

/// Merge `change` into `head`, to which `since` leads.
fn merge(store: &Store, head: Files, since: &[Step], change: &Change) -> (Outcome, TreeRef, Step) {
    let folders = Folders::new(store);
    let removed = Removed::default();
    let mut batch = Batch::new(&folders, &store.folder(head), &removed);
    let outcome = batch.add(change, since).unwrap();
    store.add(folders.built(batch.root()));
    (outcome, batch.root().clone(), batch.step().unwrap())
}

#[track_caller]
fn assert_merges(
    store: &Store,
    head: Files,
    since: &[Step],
    change: &Change,
    result: Files,
    its: Step,
) {
    let merged = merge(store, head, since, change);
    assert_eq!(merged, (Outcome::Merged, store.folder(result), its));
}

#[track_caller]
fn assert_conflicts(
    store: &Store,
    head: Files,
    since: &[Step],
    change: &Change,
    conflicts: &[(&str, ConflictKind)],
) {
    let (outcome, root, _) = merge(store, head, since, change);
    let Outcome::Returned(Returned::Conflict(found)) = outcome else {
        panic!("{outcome:?}");
    };
    let found: Vec<_> = found.iter().map(|c| (c.path.as_str(), c.kind)).collect();
    assert_eq!(found, conflicts);
    assert_eq!(root, store.folder(head), "the batch is as it was");
}

fn lines(changed: &[(usize, &str)]) -> String {
    let mut all: Vec<String> = (0..100).map(|n| n.to_string()).collect();
    for (n, line) in changed {
        all[*n] = (*line).to_owned();
    }
    all.join("\n") + "\n"
}

const NONE: Step = Step {
    moves: BTreeMap::new(),
    deletes: BTreeSet::new(),
};

#[test]
fn edits_of_other_lines_all_stay_in_any_order_and_in_one_batch_or_many() {
    let s = Store::default();
    let base = s.file(lines(&[]));
    // The second edits the file twice in one change.
    let edits: [&[(usize, &str)]; 3] = [&[(1, "a")], &[(40, "b"), (60, "b")], &[(90, "c")]];
    let whole = lines(&edits.concat());
    let whole = s.folder(&[("f", s.file(whole))]);
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let changes = order.map(|n| {
            let file = s.file(lines(edits[n]));
            s.change(&[("f", base.clone())], &[("f", file)], NONE)
        });
        let folders = Folders::new(&s);
        let removed = Removed::default();
        let head = s.folder(&[("f", base.clone())]);
        let mut batch = Batch::new(&folders, &head, &removed);
        let mut since = Vec::new();
        let mut last = head.clone();
        for change in &changes {
            assert_eq!(batch.add(change, &[]).unwrap(), Outcome::Merged);
            let mut alone = Batch::new(&folders, &last, &removed);
            assert_eq!(alone.add(change, &since).unwrap(), Outcome::Merged);
            since.push(alone.step().unwrap());
            last = alone.root().clone();
        }
        assert_eq!((batch.root(), &last), (&whole, &whole));
        assert_eq!(batch.merged(), &paths(&["f"]));
        assert_eq!(batch.step().unwrap(), NONE);
    }
}

#[test]
fn edits_of_the_same_line_are_returned_with_where_it_is_in_each_file() {
    let s = Store::default();
    let base = s.file("a\nb\nc\n");
    let change = s.change(&[("f", base)], &[("f", s.file("a\nC\nc\n"))], NONE);
    let head = [("f", s.file("new\na\nH\nh\nc\n"))];
    let (outcome, ..) = merge(&s, &head, &[NONE], &change);
    let conflict = |path: &str, region| {
        Outcome::Returned(Returned::Conflict(vec![Conflict {
            path: path.to_owned(),
            kind: ConflictKind::Lines,
            regions: vec![region],
        }]))
    };
    let region = Region {
        base: [1, 2],
        head: [2, 4],
        change: [1, 2],
    };
    assert_eq!(outcome, conflict("f", region));

    // What follows the last line break is a line.
    let change = s.change(&[("f", s.file("a\nb"))], &[("f", s.file("a\nb\n"))], NONE);
    let (outcome, ..) = merge(&s, &[("f", s.file("a\nB"))], &[NONE], &change);
    let region = Region {
        base: [1, 2],
        head: [1, 2],
        change: [1, 3],
    };
    assert_eq!(outcome, conflict("f", region));

    // The path is the one that the file has now.
    let change = s.change(&[("f", s.file("a"))], &[("f", s.file("b"))], NONE);
    let (outcome, ..) = merge(
        &s,
        &[("g", s.file("c"))],
        &[step(&[("f", "g")], &[])],
        &change,
    );
    let all = [0, 1];
    let region = Region {
        base: all,
        head: all,
        change: all,
    };
    assert_eq!(outcome, conflict("g", region));
}

#[test]
fn an_edit_goes_to_where_the_file_was_moved() {
    let s = Store::default();
    let (old, new, other) = (s.file("old"), s.file("new"), s.file("other"));
    let change = s.change(&[("a", old.clone())], &[("a", new.clone())], NONE);
    let moved = [step(&[("a", "b")], &[]), step(&[("b", "c")], &[])];
    let result = [("c", new.clone())];
    assert_merges(&s, &[("c", old.clone())], &moved, &change, &result, NONE);
    // There is a new file where it was.
    let head = [("a", other.clone()), ("b", old.clone())];
    let result = [("a", other.clone()), ("b", new.clone())];
    assert_merges(&s, &head, &moved[..1], &change, &result, NONE);
    // There and back is not moved.
    let back = [moved[0].clone(), step(&[("b", "a")], &[])];
    assert_merges(
        &s,
        &[("a", old.clone())],
        &back,
        &change,
        &[("a", new.clone())],
        NONE,
    );

    // The other way round, and what is left there is new.
    let its = step(&[("a", "b")], &[]);
    let result = [("a", other.clone()), ("b", old.clone())];
    let change = s.change(&[("a", old)], &result, its.clone());
    let result = [("a", other), ("b", new.clone())];
    assert_merges(&s, &[("a", new)], &[NONE], &change, &result, its);
}

#[test]
fn an_edit_does_not_go_into_another_file_with_the_name() {
    let s = Store::default();
    let (old, new, other) = (s.file("old"), s.file("new"), s.file("other"));
    let change = s.change(&[("a", old.clone())], &[("a", new.clone())], NONE);
    let edit_delete = [("a", ConflictKind::EditDelete)];
    let gone = step(&[], &["a"]);
    for head in [other.clone(), new.clone()] {
        // Ended and made again in two commits or in one.
        for since in [vec![gone.clone(), NONE], vec![gone.clone()]] {
            assert_conflicts(&s, &[("a", head.clone())], &since, &change, &edit_delete);
        }
        let since = [step(&[("a", "b")], &[]), step(&[], &["b"])];
        assert_conflicts(&s, &[("b", head)], &since, &change, &edit_delete);
    }
    // The change made it again, and the old one was edited.
    let change = s.change(&[("a", old.clone())], &[("a", other.clone())], gone.clone());
    assert_conflicts(&s, &[("a", new)], &[NONE], &change, &edit_delete);
    // Nobody edited it.
    let result = [("a", other)];
    assert_merges(&s, &[("a", old)], &[NONE], &change, &result, gone);
}

#[test]
fn moves_and_deletions_that_disagree_are_returned() {
    let s = Store::default();
    let old = s.file("old");
    let base = [("a", old.clone())];
    let to = |path: &'static str| {
        let its = step(&[("a", path)], &[]);
        (s.change(&base, &[(path, old.clone())], its.clone()), its)
    };
    let deleted = step(&[], &["a"]);
    let delete = s.change(&base, &[], deleted.clone());
    let ((b, to_b), (_, to_c)) = (to("b"), to("c"));
    let move_delete = [("a", ConflictKind::MoveDelete)];
    let (in_b, in_c) = ([("b", old.clone())], [("c", old.clone())]);
    assert_conflicts(
        &s,
        &in_b,
        std::slice::from_ref(&to_b),
        &delete,
        &move_delete,
    );
    assert_conflicts(&s, &[], std::slice::from_ref(&deleted), &b, &move_delete);
    assert_conflicts(&s, &in_c, &[to_c], &b, &[("a", ConflictKind::MoveMove)]);
    // Those that agree.
    assert_merges(&s, &in_b, &[to_b], &b, &in_b, NONE);
    assert_merges(&s, &[], &[deleted], &delete, &[], NONE);
}

#[test]
fn a_new_file_that_both_made_is_the_same_only_if_all_of_it_is() {
    let s = Store::default();
    let p = s.file("p");
    let add = |file: File| s.change(&[], &[("p", file)], NONE);
    let result = [("p", p.clone())];
    assert_merges(&s, &result, &[NONE], &add(p.clone()), &result, NONE);

    let folders = Folders::new(&s);
    let removed = Removed::default();
    let mut batch = Batch::new(&folders, &s.folder(&[]), &removed);
    for _ in 0..2 {
        assert_eq!(batch.add(&add(p.clone()), &[]).unwrap(), Outcome::Merged);
    }
    assert_eq!(batch.root(), &s.folder(&result));
    assert!(batch.merged().is_empty());

    let add_add = [("p", ConflictKind::AddAdd)];
    let link = File {
        kind: EntryKind::Link,
        ..p.clone()
    };
    for other in [exec(&p), link, s.file("other")] {
        assert_conflicts(&s, &result, &[NONE], &add(other), &add_add);
    }

    // One of them was moved there.
    let (base, its) = ([("a", p.clone())], step(&[("a", "p")], &[]));
    let made = s.change(&base, &[("a", p.clone()), ("p", p.clone())], NONE);
    assert_conflicts(&s, &result, std::slice::from_ref(&its), &made, &add_add);
    let moved = s.change(&base, &result, its.clone());
    let head = [("a", p.clone()), ("p", p.clone())];
    assert_conflicts(&s, &head, &[NONE], &moved, &add_add);
    // Two files were.
    let base = [("a", p.clone()), ("b", p.clone())];
    let other = [("a", p.clone()), ("p", p)];
    let other = s.change(&base, &other, step(&[("b", "p")], &[]));
    let head = [("b", s.file("p")), ("p", s.file("p"))];
    assert_conflicts(&s, &head, &[its], &other, &add_add);
}

#[test]
fn a_file_that_both_made_again_ended_once() {
    let s = Store::default();
    let (old, new, third) = (
        s.file("a\nb\nc\n"),
        s.file("1\n2\n3\n4\n"),
        s.file("1\n2\n3\nx\n"),
    );
    let gone = step(&[], &["p"]);
    let again = s.change(&[("p", old.clone())], &[("p", new.clone())], gone.clone());
    let made = [("p", new.clone())];
    let first = merge(&s, &[("p", old)], &[], &again);
    assert_eq!(first, (Outcome::Merged, s.folder(&made), gone.clone()));
    assert_merges(&s, &made, std::slice::from_ref(&gone), &again, &made, NONE);
    // One that began between them.
    let edit = s.change(&made, &[("p", third.clone())], NONE);
    assert_merges(&s, &made, &[NONE], &edit, &[("p", third)], NONE);
}

#[test]
fn what_a_batch_did_is_told_as_of_the_last_commit() {
    let s = Store::default();
    let (a, b) = (s.file("a"), s.file("b"));
    let base = [("a", a.clone()), ("k", b.clone())];
    let folders = Folders::new(&s);
    let removed = Removed::default();
    let mut batch = Batch::new(&folders, &s.folder(&base), &removed);
    let k = ("k", b.clone());
    let steps = [
        (
            vec![("a", a.clone()), k.clone()],
            vec![("b", a.clone()), k.clone()],
            step(&[("a", "b")], &[]),
        ),
        (
            vec![("b", a.clone()), k.clone()],
            vec![("b", a.clone()), ("t", b.clone()), k.clone()],
            NONE,
        ),
        (
            vec![("b", a.clone()), ("t", b), k.clone()],
            vec![("b", a.clone()), k.clone()],
            step(&[], &["t"]),
        ),
        (
            vec![("b", a.clone()), k.clone()],
            vec![("c", a.clone()), k.clone()],
            step(&[("b", "c")], &[]),
        ),
        (vec![("c", a), k.clone()], vec![k], step(&[], &["c"])),
    ];
    let mut since = Vec::new();
    let mut seen = Vec::new();
    for (before, after, its) in &steps {
        // Each began with the state that the one before it left.
        let mut alone = Batch::new(&folders, &s.folder(before), &removed);
        let change = s.change(before, after, its.clone());
        assert_eq!(alone.add(&change, &[]).unwrap(), Outcome::Merged);
        assert_eq!(&alone.step().unwrap(), its);
        since.push(its.clone());
        let base = s.change(&base, after, whole(&since));
        let mut upto = Batch::new(
            &folders,
            &s.folder(&[("a", s.file("a")), ("k", s.file("b"))]),
            &removed,
        );
        assert_eq!(upto.add(&base, &[]).unwrap(), Outcome::Merged);
        seen.push(upto.step().unwrap());
    }
    let there = |to| step(&[("a", to)], &[]);
    let gone = step(&[], &["a"]);
    assert_eq!(seen, [there("b"), there("b"), there("b"), there("c"), gone]);

    // The same as changes of one batch: a file made and deleted in it is not told.
    let (x, y) = (s.file("x"), s.file("y"));
    let base = [("a", s.file("a")), ("k", s.file("b"))];
    let with = |more: (&'static str, File)| [&base[..], &[more]].concat();
    let first = s.change(&base, &with(("t", x)), NONE);
    assert_eq!(batch.add(&first, &[]).unwrap(), Outcome::Merged);
    let second = s.change(&base, &with(("u", y)), NONE);
    assert_eq!(batch.add(&second, &[]).unwrap(), Outcome::Merged);
    let third = s.change(&base, &base[1..], step(&[], &["a"]));
    assert_eq!(batch.add(&third, &[]).unwrap(), Outcome::Merged);
    assert_eq!(batch.step().unwrap(), step(&[], &["a"]));
}

/// The steps as one, for the file `a` only.
fn whole(steps: &[Step]) -> Step {
    let mut at = Some("a");
    for step in steps {
        at = at.and_then(|at| step.follow(at));
    }
    match at {
        None => step(&[], &["a"]),
        Some("a") => NONE,
        Some(to) => step(&[("a", to)], &[]),
    }
}

#[test]
fn a_change_that_changes_nothing_any_more_is_merged() {
    let s = Store::default();
    let change = s.change(&[("a", s.file("1"))], &[("a", s.file("2"))], NONE);
    let head = [("a", s.file("2"))];
    assert_merges(&s, &head, &[NONE], &change, &head, NONE);
}

#[test]
fn what_is_no_text_is_not_merged_by_lines() {
    let s = Store::default();
    let long = |first: &str, lines: usize| format!("{first}{}", "\n".repeat(lines - 1));
    let binary = |base: &[u8], head: &[u8], change: &[u8]| {
        let change = s.change(&[("f", s.file(base))], &[("f", s.file(change))], NONE);
        merge(&s, &[("f", s.file(head))], &[NONE], &change).0
    };
    let is_binary = |outcome| match outcome {
        Outcome::Returned(Returned::Conflict(c)) => c[0].kind == ConflictKind::Binary,
        _ => false,
    };
    assert!(is_binary(binary(b"a\0\nb\nc", b"A\0\nb\nc", b"a\0\nb\nC")));
    assert!(is_binary(binary(
        b"\xff\nb\nc",
        b"\xff\nb\nC",
        b"\xfe\nb\nc"
    )));
    let (base, head) = (long("a", MOST_LINES), long("b", MOST_LINES));
    let mut change = base.clone();
    change.pop();
    change.push_str("\nend");
    assert_eq!(
        binary(base.as_bytes(), head.as_bytes(), change.as_bytes()),
        Outcome::Merged
    );
    change.push('\n');
    assert!(is_binary(binary(
        base.as_bytes(),
        head.as_bytes(),
        change.as_bytes()
    )));
}

#[test]
fn the_results_of_these_rules_do_not_change() {
    let s = Store::default();
    let cases = [
        (
            "a\r\nb\r\nc\r\n",
            "A\r\nb\r\nc\r\n",
            "a\r\nb\r\nC\r\n",
            "A\r\nb\r\nC\r\n",
        ),
        ("\u{feff}a\nb\nc", "\u{feff}a\nb\nC", "a\nb\nc", "a\nb\nC"),
        ("a\nb\nc", "A\nb\nc", "a\nb\nc\n", "A\nb\nc\n"),
        ("a\nb\nc\n", "a\nb\nc", "A\nb\nc\n", "A\nb\nc"),
        (
            "a\nb\nc\nd\n",
            "a\nc\nd\n",
            "a\nb\nc\nx\nd\n",
            "a\nc\nx\nd\n",
        ),
    ];
    for (base, head, change, merged) in cases {
        let change = s.change(&[("f", s.file(base))], &[("f", s.file(change))], NONE);
        let (outcome, root, _) = merge(&s, &[("f", s.file(head))], &[NONE], &change);
        let result = s.folder(&[("f", s.file(merged))]);
        assert_eq!((outcome, root), (Outcome::Merged, result), "{base:?}");
    }
    // The records are what they are elsewhere, up to and beyond what is in one blob.
    for size in [0, 1, 256 * 1024, 256 * 1024 + 1, 400_000] {
        let content = vec![b'x'; size];
        let blob = build_blob(&content).unwrap();
        assert_eq!(blob.oid, avcs_repo::oid_of_content(&content).unwrap());
        let file = s.file(&content);
        assert_eq!(Folders::new(&s).content(&file).unwrap(), content);
    }
}

#[test]
fn modes_merge_apart_from_contents() {
    let s = Store::default();
    let (old, new) = (s.file("old"), s.file("new"));
    let change = s.change(&[("f", old.clone())], &[("f", exec(&old))], NONE);
    assert_merges(
        &s,
        &[("f", new.clone())],
        &[NONE],
        &change,
        &[("f", exec(&new))],
        NONE,
    );
    let change = s.change(&[("f", old.clone())], &[("f", new.clone())], NONE);
    assert_merges(
        &s,
        &[("f", exec(&old))],
        &[NONE],
        &change,
        &[("f", exec(&new))],
        NONE,
    );
}

#[test]
fn links_are_not_merged_by_lines_and_stay_inside() {
    let s = Store::default();
    let change = s.change(&[("l", s.link("a"))], &[("l", s.link("b"))], NONE);
    assert_conflicts(
        &s,
        &[("l", s.link("c"))],
        &[NONE],
        &change,
        &[("l", ConflictKind::Link)],
    );
    let same = [("l", s.link("b"))];
    assert_merges(&s, &same, &[NONE], &change, &same, NONE);

    let is_wrong = |head: Files, change: &Change| {
        let outcome = merge(&s, head, &[NONE], change).0;
        matches!(outcome, Outcome::Returned(Returned::InvalidTree(_)))
    };
    // Moved, it leads out.
    let (a, l) = (s.file("a"), s.link("../a"));
    let base = [("a", a.clone()), ("x/l", l.clone())];
    let its = step(&[("x/l", "l")], &[]);
    let change = s.change(&base, &[("a", a.clone()), ("l", l)], its);
    assert!(is_wrong(&base, &change));
    // Through another link that the change does not know of.
    let change = s.change(
        &[("a", a.clone())],
        &[("a", a.clone()), ("m", s.link("d/../../a"))],
        NONE,
    );
    let deep = [("a", a.clone()), ("x/y/f", a.clone()), ("d", s.link("x"))];
    assert!(is_wrong(&deep, &change));
    // In a circle.
    let circle = [("m", s.link("n")), ("n", s.link("m"))];
    assert!(is_wrong(&[], &s.change(&[], &circle, NONE)));
    let good = [
        ("a", a.clone()),
        ("d", s.link("x")),
        ("m", s.link("d/f")),
        ("x/f", a),
    ];
    assert_merges(&s, &[], &[], &s.change(&[], &good, NONE), &good, NONE);
}

#[test]
fn a_file_and_a_folder_with_one_name_are_returned() {
    let s = Store::default();
    let f = s.file("f");
    let change = s.change(&[], &[("d", f.clone())], NONE);
    let file_dir = [("d", ConflictKind::FileDir)];
    assert_conflicts(&s, &[("d/x", f.clone())], &[NONE], &change, &file_dir);
    let change = s.change(&[], &[("d/x", f.clone())], NONE);
    assert_conflicts(&s, &[("d", f.clone())], &[NONE], &change, &file_dir);
    // What does not merge anyway is told once.
    let base = [("d/x", f.clone())];
    let change = s.change(&base, &[("d", f)], step(&[], &["d/x"]));
    let edited = [("d/x", s.file("edited"))];
    assert_conflicts(
        &s,
        &edited,
        &[NONE],
        &change,
        &[("d/x", ConflictKind::EditDelete)],
    );
}

#[test]
fn conflicts_are_in_order_and_told_once() {
    let s = Store::default();
    let (f, g, h) = (s.file("f"), s.file("g"), s.file("h"));
    let base = [("a", f.clone()), ("z", f)];
    let result = [("a", g.clone()), ("n", g.clone()), ("z", g)];
    let head = [("a", h.clone()), ("n", h)];
    let change = s.change(&base, &result, NONE);
    let expected = [
        ("a", ConflictKind::Lines),
        ("n", ConflictKind::AddAdd),
        ("z", ConflictKind::EditDelete),
    ];
    assert_conflicts(&s, &head, &[step(&[], &["z"])], &change, &expected);
}

#[test]
fn a_content_that_was_removed_does_not_come_back() {
    let s = Store::default();
    let (p, q) = (s.file("p"), s.file("q"));
    let removed = Removed {
        blobs: [p.oid.clone()].into(),
        digests: [p.digest.clone()].into(),
    };
    let add = |head: Files, change: &Change, is_new: bool| {
        let folders = Folders::new(&s);
        let head = s.folder(head);
        let mut batch = match is_new {
            true => Batch::new(&folders, &head, &removed),
            false => Batch::again(&folders, &head, &removed),
        };
        let outcome = batch.add(change, &[NONE]).unwrap();
        (outcome, batch.root().clone())
    };
    let gone = |path: &str| Outcome::Returned(Returned::ContentRemoved(vec![path.to_owned()]));
    let (in_p, in_q) = ([("p", p.clone())], [("p", q.clone())]);
    // Under another oid, too.
    let other = File {
        oid: q.oid.clone(),
        ..p.clone()
    };
    for file in [p.clone(), exec(&p), other] {
        let new = s.change(&[], &[("p", file)], NONE);
        assert_eq!(add(&in_p, &new, true).0, gone("p"));
        assert_eq!(add(&[], &new, true).0, gone("p"));
    }
    let edit = s.change(&in_q, &in_p, NONE);
    assert_eq!(add(&in_p, &edit, true).0, gone("p"));
    // It comes before what is in the way.
    assert_eq!(add(&[("p", s.file("r"))], &edit, true).0, gone("p"));
    // Lines cannot be merged without it.
    let edit = s.change(&in_p, &in_q, NONE);
    assert_eq!(add(&[("p", s.file("r"))], &edit, true).0, gone("p"));
    // Replacing it, or leaving it alone.
    assert_eq!(add(&in_p, &edit, true).0, Outcome::Merged);
    let beside = s.change(&[], &[("b", q)], NONE);
    assert_eq!(add(&in_p, &beside, true).0, Outcome::Merged);

    // What is merged already comes out as it did, without reading it.
    s.0.borrow_mut().remove(&p.oid);
    let new = s.change(&[], &in_p, NONE);
    for head in [&in_p[..], &[]] {
        assert_eq!(add(head, &new, false), (Outcome::Merged, s.folder(&in_p)));
    }
}

#[test]
fn a_removed_part_counts_and_a_missing_one_is_an_error() {
    let s = Store::default();
    let blob = build_blob(&vec![b'x'; 300_000]).unwrap();
    let part = blob.records[0].0.clone();
    let file = s.file(vec![b'x'; 300_000]);
    let change = s.change(&[], &[("p", file)], NONE);
    let folders = Folders::new(&s);
    let head = s.folder(&[]);
    let removed = Removed {
        blobs: [part.clone()].into(),
        digests: BTreeSet::new(),
    };
    let outcome = Batch::new(&folders, &head, &removed)
        .add(&change, &[])
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Returned(Returned::ContentRemoved(vec!["p".into()]))
    );
    s.0.borrow_mut().remove(&part);
    let removed = Removed::default();
    let outcome = Batch::new(&folders, &head, &removed).add(&change, &[]);
    assert!(matches!(outcome, Err(LandError::Missing(oid)) if oid == part));
}

#[test]
fn a_folder_that_is_too_large_is_told_without_going_through_it() {
    let s = Store::default();
    let entry = |name: String, kind, of: &TreeRef| TreeEntry {
        name,
        kind,
        oid: of.oid.clone(),
        mode: EntryMode::Normal,
        digest: of.digest.clone(),
    };
    let build = |entries| {
        let built = build_tree(entries).unwrap();
        s.add(built.records);
        built.root
    };
    let f = s.file("f");
    let mut wide = TreeRef {
        oid: f.oid,
        digest: f.digest,
    };
    let mut deep = wide.clone();
    let mut kind = EntryKind::File;
    for _ in 0..20 {
        wide = build(
            (0..1000)
                .map(|n| entry(n.to_string(), kind, &wide))
                .collect(),
        );
        kind = EntryKind::Dir;
    }
    kind = EntryKind::File;
    for _ in 0..200 {
        deep = build(vec![entry("d".into(), kind, &deep)]);
        kind = EntryKind::Dir;
    }
    let empty = s.folder(&[]);
    for result in [wide, deep] {
        let change = Change {
            base: empty.clone(),
            result,
            step: NONE,
        };
        let (outcome, ..) = merge(&s, &[], &[], &change);
        assert!(
            matches!(outcome, Outcome::Returned(Returned::InvalidTree(_))),
            "{outcome:?}"
        );
    }
}

#[test]
fn a_folder_that_one_side_split_merges_name_by_name() {
    let s = Store::default();
    let f = s.file("f");
    let names: Vec<String> = (0..1100).map(|n| format!("n{n}")).collect();
    let some = |n: usize| -> Vec<(&str, File)> {
        names[..n]
            .iter()
            .map(|name| (name.as_str(), f.clone()))
            .collect()
    };
    let (base, large) = (some(995), some(1100));
    let mut result = base.clone();
    result[3].1 = s.file("new");
    result.push(("z", f.clone()));
    let change = s.change(&base, &result, NONE);
    let mut both = large.clone();
    both[3].1 = s.file("new");
    both.push(("z", f.clone()));
    assert_merges(&s, &large, &[NONE], &change, &both, NONE);
    // The other way round, and back to one record.
    let change = s.change(&base, &large, NONE);
    assert_merges(&s, &result, &[NONE], &change, &both, NONE);
    let gone: Vec<&str> = names[500..].iter().map(String::as_str).collect();
    let its = step(&[], &gone);
    let change = s.change(&large, &some(500), its.clone());
    assert_merges(&s, &large, &[NONE], &change, &some(500), its);
}

#[test]
fn a_change_has_to_say_what_it_did() {
    let s = Store::default();
    let f = s.file("f");
    let folders = Folders::new(&s);
    let removed = Removed::default();
    let base = [("a", f.clone()), ("b", f.clone())];
    let head = s.folder(&base);
    let add = |result: Files, its: Step| {
        let change = s.change(&base, result, its);
        Batch::new(&folders, &head, &removed).add(&change, &[])
    };
    let wrong = [
        add(&base[1..], NONE),
        add(&[("c", f.clone())], step(&[("a", "c"), ("b", "c")], &[])),
        add(&base[1..], step(&[("a", "c")], &[])),
        add(&base, step(&[], &["x"])),
        add(&base[1..], step(&[("a", "b")], &["a"])),
    ];
    for outcome in wrong {
        assert!(matches!(outcome, Err(LandError::Change(_))), "{outcome:?}");
    }
}

#[test]
fn a_content_that_grows_too_large_is_not_put_together() {
    let s = Store::default();
    let part = build_blob(&vec![b'x'; 256 * 1024]).unwrap().records[0].clone();
    let blob = build_blob(&vec![b'x'; 300_000]).unwrap();
    let Value::Obj(mut many) = blob.records.last().unwrap().1.clone() else {
        panic!("a record has fields");
    };
    many.insert(
        "chunks".into(),
        Value::Arr(vec![Value::Str(part.0.clone()); 5_000]),
    );
    let oid = avcs_core::compute_oid("blob", &many).unwrap();
    s.add([part, (oid.clone(), Value::Obj(many))]);
    let file = File {
        oid: oid.clone(),
        ..s.file("x")
    };
    let read = Folders::new(&s).content(&file);
    assert!(matches!(read, Err(LandError::TooLarge(of)) if of == oid));
}
