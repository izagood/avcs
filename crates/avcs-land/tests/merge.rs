//! Changes are merged into the folders of a commit.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use avcs_core::Value;
use avcs_land::{
    Batch, Change, Checked, Commit, Conflict, ConflictKind, Fault, File, Folders, LONGEST_TARGET,
    LandError, MERGE_VERSION, MOST_CONTENT, MOST_DEPTH, MOST_FILES, MOST_LINES, MOST_LINK_NAMES,
    MOST_LINKS, MOST_MERGED_FOLDERS, MOST_PATH_BYTES, MOST_TEXT_BYTES, Outcome, Records, Region,
    Removed, Returned, Step, build_blob,
};
use avcs_objects::record::MOST_PARTS;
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

fn entry(name: &str, kind: EntryKind, of: &TreeRef) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind,
        oid: of.oid.clone(),
        mode: EntryMode::Normal,
        digest: of.digest.clone(),
    }
}

impl Store {
    fn build(&self, entries: Vec<TreeEntry>) -> TreeRef {
        let built = build_tree(entries).unwrap();
        self.add(built.records);
        built.root
    }

    /// A file whose blob has these parts, whatever it is then.
    fn in_parts(&self, parts: &[(&str, usize)], digest: String) -> File {
        let Value::Obj(mut blob) = build_blob(&vec![b'x'; 300_000])
            .unwrap()
            .records
            .pop()
            .unwrap()
            .1
        else {
            panic!("a record has fields");
        };
        let oids = parts
            .iter()
            .flat_map(|(oid, times)| vec![Value::Str((*oid).to_owned()); *times]);
        blob.insert("chunks".into(), Value::Arr(oids.collect()));
        let oid = avcs_core::compute_oid("blob", &blob).unwrap();
        self.add([(oid.clone(), Value::Obj(blob))]);
        File {
            kind: EntryKind::File,
            mode: EntryMode::Normal,
            oid,
            digest,
        }
    }
}

fn is_invalid(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Returned(Returned::InvalidTree(_)))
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
    let p = s.file("q");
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
    let head = [("b", s.file("q")), ("p", s.file("q"))];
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
fn deleting_a_line_and_leaving_it_empty_are_different_edits() {
    let s = Store::default();
    let cases = [
        ("a\nb\nc\n", "a\nc\n", "a\n\nc\n", [1, 2], [1, 1], [1, 2]),
        // The last line break.
        ("a\nb", "a", "a\n", [1, 2], [1, 1], [1, 2]),
        ("a\nb\nc\nd", "a\nd", "a\n\nd", [1, 3], [1, 1], [1, 2]),
    ];
    for (base, deleted, empty, in_base, in_deleted, in_empty) in cases {
        for (head, change, in_head, in_change) in [
            (deleted, empty, in_deleted, in_empty),
            (empty, deleted, in_empty, in_deleted),
        ] {
            let change = s.change(&[("f", s.file(base))], &[("f", s.file(change))], NONE);
            let (outcome, ..) = merge(&s, &[("f", s.file(head))], &[NONE], &change);
            let conflict = Conflict {
                path: "f".into(),
                kind: ConflictKind::Lines,
                regions: vec![Region {
                    base: in_base,
                    head: in_head,
                    change: in_change,
                }],
            };
            let expected = Outcome::Returned(Returned::Conflict(vec![conflict]));
            assert_eq!(outcome, expected, "{base:?} {head:?}");
        }
        // Both did the same.
        for both in [deleted, empty] {
            let change = [("f", s.file(format!("{both}\nz\nend")))];
            let base = [("f", s.file(format!("{base}\nz\nold")))];
            let change = s.change(&base, &change, NONE);
            let head = [("f", s.file(format!("{both}\nz\nold")))];
            let (outcome, ..) = merge(&s, &head, &[NONE], &change);
            assert_eq!(outcome, Outcome::Merged);
        }
    }
}

#[test]
fn a_folder_has_so_many_files_and_no_more() {
    let s = Store::default();
    let f = s.file("f");
    let of = TreeRef {
        oid: f.oid.clone(),
        digest: f.digest.clone(),
    };
    let files = |n: u64| -> Vec<TreeEntry> {
        let name = |n: u64| entry(&n.to_string(), EntryKind::File, &of);
        (0..n).map(name).collect()
    };
    let thousand = s.build(files(1000));
    let some = s.build(files(998));
    let all: Vec<TreeEntry> = (0..MOST_FILES / 1000 - 1)
        .map(|n| entry(&n.to_string(), EntryKind::Dir, &thousand))
        .chain([entry("some", EntryKind::Dir, &some)])
        .collect();
    // Two are missing.
    let with = |new: &[&str]| {
        let new = new.iter().map(|name| entry(name, EntryKind::File, &of));
        s.build(all.iter().cloned().chain(new).collect())
    };
    let folders = Folders::new(&s);
    let removed = Removed::default();
    let add = |head: &[&str], new: &[&str]| {
        let change = Change {
            base: with(&[]),
            result: with(new),
            step: NONE,
        };
        let mut batch = Batch::new(&folders, &with(head), &removed);
        batch.add(&change, &[NONE]).unwrap()
    };
    assert_eq!(add(&[], &["a", "b"]), Outcome::Merged);
    assert_eq!(add(&["a"], &["b"]), Outcome::Merged);
    assert!(is_invalid(&add(&[], &["a", "b", "c"])));
    // Each has few enough, but not both together.
    assert!(is_invalid(&add(&["a"], &["b", "c"])));
}

/// What comes of a change that adds these files, and of one that finds them in both of its folders.
fn add_and_keep(s: &Store, files: Files) -> [Outcome; 2] {
    let add = s.change(&[], files, NONE);
    let new = ("new", s.file("new"));
    let keep = s.change(files, &[files, &[new]].concat(), NONE);
    [
        merge(s, &[], &[], &add).0,
        merge(s, &[], &[step(&[], &[])], &keep).0,
    ]
}

#[track_caller]
fn assert_limit(s: &Store, within: Files, beyond: Files) {
    let merged = [Outcome::Merged, Outcome::Merged];
    assert_eq!(add_and_keep(s, within), merged);
    let refused = add_and_keep(s, beyond);
    assert!(refused.iter().all(is_invalid), "{refused:?}");
}

#[test]
fn a_path_is_so_deep_and_so_long_and_no_more() {
    let s = Store::default();
    let f = s.file("f");
    let deep = |folders: usize| "d/".repeat(folders) + "f";
    assert_limit(
        &s,
        &[(&deep(MOST_DEPTH), f.clone())],
        &[(&deep(MOST_DEPTH + 1), f.clone())],
    );
    let long = |bytes: usize| {
        format!(
            "{}{}",
            format!("{}/", "d".repeat(199)).repeat(5),
            "f".repeat(bytes - 1000)
        )
    };
    assert_eq!(long(MOST_PATH_BYTES).len(), MOST_PATH_BYTES);
    assert_limit(
        &s,
        &[(&long(MOST_PATH_BYTES), f.clone())],
        &[(&long(MOST_PATH_BYTES + 1), f)],
    );
}

#[test]
fn there_are_so_many_links_and_no_more() {
    let s = Store::default();
    let link = s.link("nowhere");
    // In more than one folder.
    let names: Vec<String> = (0..=MOST_LINKS)
        .map(|n| format!("{}/{n}", n % 11))
        .collect();
    let links = |n: usize| -> Vec<(&str, File)> {
        names[..n]
            .iter()
            .map(|name| (name.as_str(), link.clone()))
            .collect()
    };
    assert_limit(&s, &links(MOST_LINKS), &links(MOST_LINKS + 1));
    // In one.
    let flat: Vec<String> = (0..=MOST_LINKS).map(|n| n.to_string()).collect();
    let flat: Vec<_> = flat
        .iter()
        .map(|name| (name.as_str(), link.clone()))
        .collect();
    assert_limit(&s, &flat[..MOST_LINKS], &flat);
    // Only both together have too many.
    let few = links(MOST_LINKS);
    let change = s.change(&[], &few, NONE);
    let (outcome, ..) = merge(&s, &[("one", link.clone())], &[NONE], &change);
    assert!(is_invalid(&outcome), "{outcome:?}");
}

#[test]
fn so_many_links_are_followed_and_no_more() {
    let s = Store::default();
    let names: Vec<String> = (0..=41).map(|n| format!("l{n}")).collect();
    // The first leads through all the others to a file.
    let chain = |n: usize| -> Vec<(&str, File)> {
        let mut files: Vec<_> = (0..n)
            .map(|k| (names[k].as_str(), s.link(&names[k + 1])))
            .collect();
        files.push((&names[n], s.file("end")));
        files
    };
    assert_limit(&s, &chain(40), &chain(41));
}

#[test]
fn the_targets_of_links_have_so_many_names_and_no_more() {
    let s = Store::default();
    // Each kind of name counts: 1,000 in each target.
    let target = |names: usize| "a/..//./".repeat(names / 4 - 1) + "a/.././a";
    assert_eq!(target(1000).split('/').count(), 1000);
    let names: Vec<String> = (0..MOST_LINK_NAMES / 1000).map(|n| n.to_string()).collect();
    let links = |target: File| -> Vec<(&str, File)> {
        names.iter().map(|n| (n.as_str(), target.clone())).collect()
    };
    let within = links(s.link(&target(1000)));
    let beyond = [&within[..], &[("one", s.link("a"))]].concat();
    assert_limit(&s, &within, &beyond);

    // A link that others lead through counts each time: 1 + 498 * (1 + 2,000) + 1,502 = 1,000,000.
    let mut through = vec![("l", s.link(&("./".repeat(1999) + "a")))];
    through.extend(names[..498].iter().map(|n| (n.as_str(), s.link("l"))));
    let rest = MOST_LINK_NAMES - 2000 - 498 * 2001;
    let last = |names: usize| ("m", s.link(&("./".repeat(names - 1) + "a")));
    let within = [&through[..], &[last(rest)]].concat();
    let beyond = [&through[..], &[last(rest + 1)]].concat();
    assert_limit(&s, &within, &beyond);
}

#[test]
fn a_target_that_leads_outside_counts_where_a_change_begins() {
    let s = Store::default();
    // Out of the folder at once, with 1,000 names.
    let out = s.link(&("../".repeat(999) + "a"));
    let names: Vec<String> = (0..MOST_LINK_NAMES / 1000).map(|n| n.to_string()).collect();
    let within: Vec<_> = names.iter().map(|n| (n.as_str(), out.clone())).collect();
    let beyond = [&within[..], &[("one", s.link(".."))]].concat();
    let remove = |links: Files| {
        let kept = [("f", s.file("f"))];
        let paths: Vec<&str> = links.iter().map(|(path, _)| *path).collect();
        let change = s.change(&[links, &kept].concat(), &kept, step(&[], &paths));
        merge(&s, &[links, &kept].concat(), &[], &change).0
    };
    assert_eq!(remove(&within), Outcome::Merged);
    let refused = remove(&beyond);
    assert!(is_invalid(&refused), "{refused:?}");
}

#[test]
fn links_far_down_that_lead_through_each_other_are_counted_together() {
    let s = Store::default();
    let folder = "d/".repeat(100);
    let names: Vec<String> = (0..=MOST_LINKS).map(|n| format!("{folder}{n}")).collect();
    let links = |padding: usize| -> Vec<(&str, File)> {
        let mut files: Vec<_> = (0..MOST_LINKS)
            .map(|n| {
                // Every 40th leads to the file.
                let to = if n % 40 == 39 { MOST_LINKS } else { n + 1 };
                let target = "./".repeat(padding) + &to.to_string();
                (names[n].as_str(), s.link(&target))
            })
            .collect();
        files.push((&names[MOST_LINKS], s.file("end")));
        files
    };
    assert_limit(&s, &links(3), &links(2000));
}

#[test]
fn a_link_leads_on_from_where_the_last_one_did() {
    let s = Store::default();
    let f = s.file("f");
    let leads = |files: Files| {
        let change = s.change(&[], files, NONE);
        merge(&s, &[], &[], &change).0 == Outcome::Merged
    };
    // `up` is in x/y, so that what follows it begins in x.
    let with = |target: &str| {
        leads(&[
            ("x/y/f", f.clone()),
            ("x/y/up", s.link("..")),
            ("d", s.link("x/y")),
            ("a/b/c/l", s.link(target)),
        ])
    };
    assert!(with("../../../d/up/../a"));
    assert!(!with("../../../d/up/../../a"));
    // Below a file and below nothing there is nothing, but it can be left again.
    assert!(with("../../../x/y/f/no/../../up/.."));
    assert!(!with("../../../x/y/f/no/../../up/../.."));
    assert!(with("no/such/../../../../../d/.."));
    assert!(!with("no/such/../../../../../d/../.."));
    // The same target leads out of one folder and not of another.
    let up = s.link("../../f");
    assert!(leads(&[("a/b/l", up.clone()), ("c/d/l", up.clone())]));
    assert!(!leads(&[("a/b/l", up.clone()), ("c/l", up)]));
}

#[test]
fn a_link_is_so_long_and_in_one_blob() {
    let s = Store::default();
    let target = |bytes: usize| {
        "./".repeat((bytes - 1) / 2) + if bytes.is_multiple_of(2) { "aa" } else { "a" }
    };
    assert_eq!(target(LONGEST_TARGET).len(), LONGEST_TARGET);
    let (within, beyond) = (target(LONGEST_TARGET), target(LONGEST_TARGET + 1));
    assert_limit(&s, &[("l", s.link(&within))], &[("l", s.link(&beyond))]);

    // The same target, but in a part, whether that is there or not.
    let whole = s.link("a");
    let part = whole.oid.clone();
    let in_parts = |parts: &[(&str, usize)]| File {
        kind: EntryKind::Link,
        ..s.in_parts(parts, whole.digest.clone())
    };
    let gone = part.replace(|c: char| c.is_ascii_digit(), "0");
    for link in [
        in_parts(&[(&part, 1)]),
        in_parts(&[(&gone, 1)]),
        in_parts(&[]),
    ] {
        assert_limit(&s, &[("l", whole.clone())], &[("l", link.clone())]);
        // Through another one.
        let through = [("m", s.link("l")), ("l", link.clone())];
        assert_limit(&s, &[("m", s.link("l"))], &through);
        // Only in the folder that the change began with.
        let base = [("l", link.clone())];
        let change = s.change(&base, &[], step(&[], &["l"]));
        let (outcome, ..) = merge(&s, &base, &[NONE], &change);
        assert!(is_invalid(&outcome), "{outcome:?}");
        // Before anything is said of what is in the way.
        let change = s.change(&[], &[("l", link)], NONE);
        let (outcome, ..) = merge(&s, &[("l", s.file("other"))], &[NONE], &change);
        assert!(is_invalid(&outcome), "{outcome:?}");
    }
}

#[test]
fn a_file_is_so_large_and_no_more() {
    let s = Store::default();
    let part = build_blob(&vec![b'x'; 256 * 1024])
        .unwrap()
        .records
        .remove(0);
    let one = build_blob(b"x").unwrap().records.remove(0);
    s.add([part.clone(), one.clone()]);
    let times = MOST_CONTENT / (256 * 1024);
    // No digest is right, so that it takes no time to tell what is read as a whole.
    let digest = s.file("x").digest;
    let within = s.in_parts(&[(&part.0, times)], digest.clone());
    let beyond = s.in_parts(&[(&part.0, times), (&one.0, 1)], digest);
    let folders = Folders::new(&s);
    assert!(matches!(folders.content(&within), Err(LandError::Damaged(oid)) if oid == within.oid));
    assert!(matches!(folders.content(&beyond), Err(LandError::TooLarge(oid)) if oid == beyond.oid));
    // New, or edited.
    let base = [("f", s.file("f"))];
    for change in [
        s.change(&[], &[("f", beyond.clone())], NONE),
        s.change(&base, &[("f", beyond.clone())], NONE),
    ] {
        let head = s.folder(&[("f", s.file("f"))]);
        let removed = Removed::default();
        let mut batch = Batch::new(&folders, &head, &removed);
        let outcome = batch.add(&change, &[NONE]).unwrap();
        assert!(is_invalid(&outcome), "{outcome:?}");
        assert_eq!(batch.root(), &head, "the batch is as it was");
    }
}

#[test]
fn a_file_has_so_many_parts_and_no_more() {
    let s = Store::default();
    let part = build_blob(b"x").unwrap().records.remove(0);
    s.add([part.clone()]);
    let digest = build_blob(&vec![b'x'; MOST_PARTS]).unwrap().digest;
    let gone = part.0.replace(|c: char| c.is_ascii_digit(), "0");
    assert_ne!(gone, part.0);
    let within = s.in_parts(&[(&part.0, MOST_PARTS)], digest.clone());
    let folders = Folders::new(&s);
    assert_eq!(folders.content(&within).unwrap().len(), MOST_PARTS);
    let base = [("f", s.file("f"))];
    let edit = s.change(&base, &[("f", within)], NONE);
    assert_eq!(merge(&s, &base, &[NONE], &edit).0, Outcome::Merged);
    // Whether the parts are there or not, as none is looked for.
    for oid in [&part.0, &gone] {
        let beyond = s.in_parts(&[(oid, MOST_PARTS + 1)], digest.clone());
        let found = folders.content(&beyond);
        assert!(matches!(found, Err(LandError::TooLarge(oid)) if oid == beyond.oid));
        // Nor may a commit have it that is there already, even if its parts were removed.
        let first = Commit {
            merge_version: MERGE_VERSION.into(),
            root: s.folder(&[("f", beyond.clone())]),
            step: NONE,
            merged: paths(&[]),
        };
        let mut removed = Removed::default();
        removed.blobs.insert(gone.clone());
        let found = folders.check_first_commit(&first, &removed).unwrap();
        assert!(matches!(found, Checked::Wrong(_)), "{found:?}");
        let edit = s.change(&base, &[("f", beyond)], NONE);
        let (outcome, ..) = merge(&s, &base, &[NONE], &edit);
        assert!(is_invalid(&outcome), "{outcome:?}");
    }
}

#[test]
fn a_text_is_so_large_and_no_more() {
    let s = Store::default();
    let line = "x".repeat(1023) + "\n";
    let middle = line.repeat(MOST_TEXT_BYTES / 1024 - 2);
    // The first and the last line have 1024 bytes together with their line breaks.
    let text = |first: &str, last: &str| {
        let fill = |text: &str| format!("{text}{}\n", "-".repeat(1023 - text.len()));
        fill(first) + &middle + &fill(last)
    };
    let base = text("a", "b");
    assert_eq!(base.len(), MOST_TEXT_BYTES);
    let merge_with = |base: &str, head: &str, change: &str| {
        let change = s.change(&[("f", s.file(base))], &[("f", s.file(change))], NONE);
        let (outcome, root, _) = merge(&s, &[("f", s.file(head))], &[NONE], &change);
        (outcome, root)
    };
    let (head, change) = (text("A", "b"), text("a", "B"));
    let both = s.folder(&[("f", s.file(text("A", "B")))]);
    assert_eq!(merge_with(&base, &head, &change), (Outcome::Merged, both));
    let more = |text: &str| format!("{text}+");
    for (base, head, change) in [
        (more(&base), head.clone(), change.clone()),
        (base.clone(), more(&head), change.clone()),
        (base, head, more(&change)),
    ] {
        let (outcome, _) = merge_with(&base, &head, &change);
        let Outcome::Returned(Returned::Conflict(found)) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(found[0].kind, ConflictKind::Binary);
    }
}

#[test]
fn lines_do_not_merge_into_a_content_that_was_removed() {
    let s = Store::default();
    let gone = s.file("A\nb\nC\n");
    let change = s.change(
        &[("f", s.file("a\nb\nc\n"))],
        &[("f", s.file("a\nb\nC\n"))],
        NONE,
    );
    let head = s.folder(&[("f", s.file("A\nb\nc\n"))]);
    let folders = Folders::new(&s);
    let by_blob = Removed {
        blobs: [gone.oid].into(),
        digests: BTreeSet::new(),
    };
    let by_digest = Removed {
        blobs: BTreeSet::new(),
        digests: [gone.digest].into(),
    };
    for removed in [by_blob, by_digest] {
        let mut batch = Batch::new(&folders, &head, &removed);
        let outcome = batch.add(&change, &[NONE]).unwrap();
        let paths = vec!["f".to_owned()];
        assert_eq!(outcome, Outcome::Returned(Returned::ContentRemoved(paths)));
        assert_eq!(batch.root(), &head);
    }
}

/// What a commit says into which `changes` were merged.
fn commit(s: &Store, before: Files, changes: &[Change]) -> Commit {
    let folders = Folders::new(s);
    let removed = Removed::default();
    let mut batch = Batch::new(&folders, &s.folder(before), &removed);
    for change in changes {
        assert_eq!(batch.add(change, &[]).unwrap(), Outcome::Merged);
    }
    s.add(folders.built(batch.root()));
    Commit {
        merge_version: MERGE_VERSION.into(),
        root: batch.root().clone(),
        step: batch.step().unwrap(),
        merged: batch.merged().clone(),
    }
}

/// Look at `commit` with nothing known but what is stored.
fn check(
    s: &Store,
    before: Files,
    changes: &[Change],
    commit: &Commit,
    removed: &Removed,
) -> Result<Checked, LandError> {
    let changes: Vec<_> = changes.iter().map(|c| (c.clone(), vec![])).collect();
    Folders::new(s).check_commit(commit, &s.folder(before), &changes, removed)
}

fn right(unchecked: &[&str]) -> Checked {
    Checked::Right {
        unchecked: paths(unchecked),
    }
}

/// Take the contents of `files` away.
fn remove(s: &Store, files: &[&File]) -> Removed {
    for file in files {
        s.0.borrow_mut().remove(&file.oid);
    }
    Removed {
        blobs: files.iter().map(|file| file.oid.clone()).collect(),
        digests: BTreeSet::new(),
    }
}

#[test]
fn a_commit_is_what_comes_out_of_its_changes_and_nothing_else() {
    let s = Store::default();
    let (f, q) = (s.file(lines(&[])), s.file("q"));
    let before = [("f", f.clone()), ("m", q.clone()), ("d", q.clone())];
    let edit = |n: usize| s.file(lines(&[(n, "x")]));
    let changes = [
        s.change(&before, &[("f", edit(1)), ("n", q.clone())], {
            step(&[("m", "n")], &["d"])
        }),
        s.change(&[("f", f)], &[("f", edit(90)), ("new", q.clone())], NONE),
    ];
    let its = commit(&s, &before, &changes);
    assert_eq!(its.merged, paths(&["f"]));
    let none = Removed::default();
    let look = |its: &Commit| check(&s, &before, &changes, its, &none).unwrap();
    assert_eq!(look(&its), right(&[]));

    let both = s.file(lines(&[(1, "x"), (90, "x")]));
    let all = [("f", both), ("n", q.clone()), ("new", q)];
    assert_eq!(its.root, s.folder(&all));
    let mut others = vec![s.folder(&all[..2]), s.folder(&before)];
    for n in 0..3 {
        let mut other = all.clone();
        other[n].1 = s.file("other");
        others.push(s.folder(&other));
        other[n].1 = exec(&all[n].1);
        others.push(s.folder(&other));
    }
    let mut wrong: Vec<Commit> = Vec::new();
    wrong.extend(others.into_iter().map(|root| Commit {
        root,
        ..its.clone()
    }));
    for step in [NONE, step(&[("m", "n")], &[]), step(&[], &["d"])] {
        wrong.push(Commit {
            step,
            ..its.clone()
        });
    }
    for merged in [paths(&[]), paths(&["f", "n"])] {
        wrong.push(Commit {
            merged,
            ..its.clone()
        });
    }
    for its in &wrong {
        assert!(matches!(look(its), Checked::Wrong(_)), "{its:?}");
    }
    let one = check(&s, &before, &changes[..1], &its, &none).unwrap();
    assert!(matches!(one, Checked::Wrong(_)));
    // One that does not merge.
    let clash = s.change(&before[..1], &[("f", s.file("other"))], NONE);
    let twice = [changes[0].clone(), clash];
    let twice = check(&s, &before, &twice, &its, &none).unwrap();
    assert!(matches!(twice, Checked::Wrong(_)));

    // By other rules it may be right.
    let its = Commit {
        merge_version: "change4/1".into(),
        ..wrong.remove(0)
    };
    assert_eq!(look(&its), Checked::Newer("change4/1".into()));
}

#[test]
fn only_the_file_whose_lines_cannot_be_read_is_left_unchecked() {
    let s = Store::default();
    let f = s.file(lines(&[]));
    let edit = |n: usize| s.file(lines(&[(n, "x")]));
    let before = [("f", edit(1)), ("g", edit(1))];
    let old = [("f", f.clone()), ("g", f.clone())];
    let change = [s.change(&old, &[("f", edit(90)), ("g", edit(80))], NONE)];
    let its = commit(&s, &before, &change);
    let one = edit(90);
    let removed = remove(&s, &[&one]);
    let look = |its: &Commit, removed: &Removed| check(&s, &before, &change, its, removed);
    assert_eq!(look(&its, &removed).unwrap(), right(&["f"]));
    // It has not arrived.
    let found = look(&its, &Removed::default());
    assert!(matches!(found, Err(LandError::Missing(oid)) if oid == one.oid));

    let files = [
        ("f", s.file(lines(&[(1, "x"), (90, "x")]))),
        ("g", s.file(lines(&[(1, "x"), (80, "x")]))),
    ];
    assert_eq!(its.root, s.folder(&files));
    let with = |n: usize, file: File| {
        let mut files = files.clone();
        files[n].1 = file;
        let root = s.folder(&files);
        look(
            &Commit {
                root,
                ..its.clone()
            },
            &removed,
        )
        .unwrap()
    };
    // What is in it cannot be told, but all else can.
    assert_eq!(with(0, s.file("other")), right(&["f"]));
    assert!(matches!(with(0, exec(&files[0].1)), Checked::Wrong(_)));
    assert!(matches!(with(0, s.link("g")), Checked::Wrong(_)));
    assert!(matches!(with(1, s.file("other")), Checked::Wrong(_)));
    let root = s.folder(&files[1..]);
    let gone = look(
        &Commit {
            root,
            ..its.clone()
        },
        &removed,
    )
    .unwrap();
    assert!(matches!(gone, Checked::Wrong(_)));
}

#[test]
fn a_folder_that_nobody_touched_is_not_taken_for_one_that_cannot_be_read() {
    let s = Store::default();
    let f = s.file(lines(&[]));
    let edit = |n: usize| s.file(lines(&[(n, "x")]));
    let before = [("a/f", edit(1)), ("b/f", s.file("b"))];
    let change = [s.change(&[("a/f", f)], &[("a/f", edit(90))], NONE)];
    let its = commit(&s, &before, &change);
    let both = s.file(lines(&[(1, "x"), (90, "x")]));
    assert_eq!(
        its.root,
        s.folder(&[("a/f", both.clone()), before[1].clone()])
    );
    // Both folders are the same then, but only the first is what may have come out.
    let root = s.folder(&[("a/f", both.clone()), ("b/f", both)]);
    let other = Commit {
        root,
        ..its.clone()
    };
    let removed = remove(&s, &[&edit(90)]);
    let look = |its: &Commit| check(&s, &before, &change, its, &removed).unwrap();
    assert_eq!(look(&its), right(&["a/f"]));
    assert!(matches!(look(&other), Checked::Wrong(_)));
}

#[test]
fn later_changes_of_a_file_that_cannot_be_read_are_merged_too() {
    let s = Store::default();
    let f = s.file(lines(&[]));
    let edit = |n: usize| s.file(lines(&[(n, "x")]));
    let old = [("f", f.clone())];
    let before = [("f", edit(1))];
    let first = s.change(&old, &[("f", edit(40))], NONE);
    let again = s.change(&old, &[("f", edit(90))], NONE);
    let moved = s.change(&old, &[("g", exec(&f))], step(&[("f", "g")], &[]));
    let merged = s.file(lines(&[(1, "x"), (40, "x")]));
    // These begin with what comes out of the first.
    let delete = s.change(&[("f", merged.clone())], &[], step(&[], &["f"]));
    let link = s.change(&[("f", merged.clone())], &[("f", s.link("x"))], NONE);
    // This one made the file anew, just as it is.
    let made = s.change(&[], &[("f", merged.clone())], NONE);
    let other = [first.clone(), s.change(&[], &[("f", exec(&merged))], NONE)];
    let sets = [
        (vec![first.clone(), again], ["f"]),
        (vec![first.clone(), moved], ["g"]),
        (vec![first.clone(), delete], ["f"]),
        (vec![first.clone(), made], ["f"]),
        (vec![first, link], ["f"]),
    ];
    let sets = sets.map(|(changes, path)| (commit(&s, &before, &changes), changes, path));
    let removed = remove(&s, &[&edit(40)]);
    s.0.borrow_mut()
        .remove(&removed.blobs.first().unwrap().clone());
    for (its, changes, path) in &sets {
        let found = check(&s, &before, changes, its, &removed).unwrap();
        assert_eq!(found, right(path));
    }
    let its = &sets[3].0;
    let found = check(&s, &before, &other, its, &removed).unwrap();
    assert!(matches!(found, Checked::Wrong(_)));
}

#[test]
fn a_change_goes_on_without_one_that_was_with_it() {
    let s = Store::default();
    let p = s.file("p");
    let a = s.change(&[], &[("p", p.clone()), ("bad", p.clone())], NONE);
    let b = s.change(&[], &[("p", p.clone())], NONE);
    let both = commit(&s, &[], &[a.clone(), b.clone()]);
    assert_eq!(both.root, s.folder(&[("bad", p.clone()), ("p", p.clone())]));
    // The tests failed with the first.
    let alone = commit(&s, &[], std::slice::from_ref(&b));
    assert_eq!(alone.root, s.folder(&[("p", p)]));
    assert_eq!((&alone.step, &alone.merged), (&NONE, &paths(&[])));
    let look = |changes: &[Change], its: &Commit| {
        check(&s, &[], changes, its, &Removed::default()).unwrap()
    };
    assert_eq!(look(std::slice::from_ref(&b), &alone), right(&[]));
    assert!(matches!(look(&[a, b], &alone), Checked::Wrong(_)));
}

#[test]
fn what_a_commit_brings_is_there_and_is_what_its_hash_says() {
    let s = Store::default();
    let (old, new) = (s.file("old"), s.file("new"));
    let before = [("a", old.clone())];
    let files = [("b", old.clone()), ("p", new.clone())];
    let change = [s.change(&before, &files, step(&[("a", "b")], &[]))];
    let its = commit(&s, &before, &change);
    let look = |removed: &Removed| check(&s, &before, &change, &its, removed);
    // What the commit before had is not read again, also if it is elsewhere.
    let mut removed = remove(&s, &[&old]);
    removed.blobs.clear();
    assert_eq!(look(&removed).unwrap(), right(&[]));

    let blob = s.0.borrow()[&new.oid].clone();
    s.0.borrow_mut().insert(new.oid.clone(), Value::Null);
    assert!(matches!(look(&removed), Err(LandError::Damaged(oid)) if oid == new.oid));
    let gone = remove(&s, &[&new]);
    assert!(matches!(look(&removed), Err(LandError::Missing(oid)) if oid == new.oid));
    // It was removed, but which file it is is still told by the folder.
    assert_eq!(look(&gone).unwrap(), right(&[]));
    s.add([(new.oid.clone(), blob)]);

    // The hash of the file is another.
    let digest = s.file("other").digest;
    let files = [(
        "p",
        File {
            digest,
            ..new.clone()
        },
    )];
    let change = [s.change(&[], &files, NONE)];
    let its = Commit {
        merge_version: MERGE_VERSION.into(),
        root: s.folder(&files),
        step: NONE,
        merged: paths(&[]),
    };
    let found = check(&s, &[], &change, &its, &removed);
    assert!(matches!(found, Err(LandError::Damaged(oid)) if oid == new.oid));
}

#[test]
fn a_commit_brings_files_that_are_so_large_and_no_more() {
    let s = Store::default();
    let part = build_blob(&vec![b'x'; 256 * 1024])
        .unwrap()
        .records
        .remove(0);
    let one = build_blob(b"x").unwrap().records.remove(0);
    s.add([part.clone(), one.clone()]);
    let times = MOST_CONTENT / (256 * 1024);
    // That of so many times `x`.
    let digest = "e99508f2bd8ee171c7e41eb0370907eeddf47dba62efbcf99dd25e48ee87c4c8".to_owned();
    let within = s.in_parts(&[(&part.0, times)], digest.clone());
    let beyond = s.in_parts(&[(&part.0, times), (&one.0, 1)], digest);
    let its = |file: &File| Commit {
        merge_version: MERGE_VERSION.into(),
        root: s.folder(&[("f", file.clone())]),
        step: NONE,
        merged: paths(&[]),
    };
    let first = |file: &File, removed: &Removed| {
        let folders = Folders::new(&s);
        folders.check_first_commit(&its(file), removed).unwrap()
    };
    let later = |file: &File, removed: &Removed| {
        let change = [s.change(&[], &[("f", file.clone())], NONE)];
        check(&s, &[], &change, &its(file), removed).unwrap()
    };
    let none = Removed::default();
    // Once, as it takes a while.
    assert_eq!(later(&within, &none), right(&[]));
    assert!(matches!(first(&beyond, &none), Checked::Wrong(_)));
    assert!(matches!(later(&beyond, &none), Checked::Wrong(_)));
    // How large it was cannot be told any more.
    let removed = remove(&s, &[&beyond]);
    assert_eq!(first(&beyond, &removed), right(&[]));
    assert_eq!(later(&beyond, &removed), right(&[]));
}

#[test]
fn the_first_commit_is_held_to_what_a_folder_may_be() {
    let s = Store::default();
    let f = s.file("f");
    let first = |files: Files| Commit {
        merge_version: MERGE_VERSION.into(),
        root: s.folder(files),
        step: NONE,
        merged: paths(&[]),
    };
    let none = Removed::default();
    let look = |its: &Commit| Folders::new(&s).check_first_commit(its, &none);
    let its = first(&[("a", f.clone()), ("d/l", s.link("../a"))]);
    assert_eq!(look(&its).unwrap(), right(&[]));
    assert_eq!(look(&first(&[])).unwrap(), right(&[]));
    let long = format!("{}/b", vec!["a"; MOST_DEPTH + 1].join("/"));
    let wrong = [
        first(&[("l", s.link("../a"))]),
        first(&[(&long, f.clone())]),
        Commit {
            step: step(&[], &["a"]),
            ..its.clone()
        },
        Commit {
            merged: paths(&["a"]),
            ..its.clone()
        },
    ];
    for its in &wrong {
        assert!(matches!(look(its).unwrap(), Checked::Wrong(_)), "{its:?}");
    }
    let newer = Commit {
        merge_version: "change3/2".into(),
        ..wrong[0].clone()
    };
    assert_eq!(look(&newer).unwrap(), Checked::Newer("change3/2".into()));
    remove(&s, &[&f]);
    assert!(matches!(look(&its), Err(LandError::Missing(oid)) if oid == f.oid));
}

#[test]
fn an_error_says_whose_fault_it_is() {
    let s = Store::default();
    let [f, g, h] = [1, 40, 90].map(|n| s.file(lines(&[(n, "x")])));
    let base = s.file(lines(&[]));
    let head = [("f", f.clone())];
    let change = s.change(&[("f", base.clone())], &[("f", g.clone())], NONE);
    let fault = |change: &Change| {
        let folders = Folders::new(&s);
        let (head, removed) = (s.folder(&head), Removed::default());
        let mut batch = Batch::new(&folders, &head, &removed);
        let fault = batch.add(change, &[]).unwrap_err().fault();
        assert_eq!(batch.root(), &head, "the batch is as it was");
        fault
    };
    let other = s.change(&[("f", base.clone())], &[], NONE);
    assert_eq!(fault(&other), Fault::Change);
    for (file, damaged) in [(&g, Fault::Change), (&f, Fault::Here), (&base, Fault::Here)] {
        let blob = s.0.borrow()[&file.oid].clone();
        s.0.borrow_mut().remove(&file.oid);
        assert_eq!(fault(&change), Fault::NotHere);
        s.0.borrow_mut().insert(file.oid.clone(), Value::Null);
        assert_eq!(fault(&change), damaged);
        s.add([(file.oid.clone(), blob)]);
    }
    let in_h = s.folder(&[("f", h)]);
    let to_h = Change {
        result: in_h.clone(),
        ..change.clone()
    };
    let tree = s.0.borrow_mut().remove(&in_h.oid).unwrap();
    assert_eq!(fault(&to_h), Fault::NotHere);
    s.0.borrow_mut().insert(in_h.oid.clone(), Value::Null);
    assert_eq!(fault(&to_h), Fault::Change);
    let from_h = Change {
        base: in_h.clone(),
        ..change
    };
    assert_eq!(fault(&from_h), Fault::Here);
    s.add([(in_h.oid, tree)]);
}

/// A store that tells how often each record was read.
struct Counted<'s>(&'s Store, RefCell<BTreeMap<String, usize>>);

impl Records for Counted<'_> {
    fn record(&self, oid: &str) -> Result<Option<Value>, LandError> {
        *self.1.borrow_mut().entry(oid.to_owned()).or_default() += 1;
        self.0.record(oid)
    }
}

impl<'s> Counted<'s> {
    fn new(store: &'s Store) -> Self {
        Self(store, RefCell::default())
    }

    fn reads(&self, file: &File) -> usize {
        self.1.borrow().get(&file.oid).copied().unwrap_or(0)
    }
}

#[test]
fn a_file_that_became_a_link_is_not_executable() {
    let s = Store::default();
    let (f, g, l) = (s.file("f"), s.file("g"), s.link("a"));
    let a = ("a", s.file("a"));
    let base = [a.clone(), ("l", f.clone())];
    let link = [a.clone(), ("l", l.clone())];
    let executable = [a.clone(), ("l", exec(&f))];
    // Whoever does which.
    let change = s.change(&base, &link, NONE);
    assert_merges(&s, &executable, &[NONE], &change, &link, NONE);
    let change = s.change(&base, &executable, NONE);
    assert_merges(&s, &link, &[NONE], &change, &link, NONE);
    let change = s.change(&executable, &link, NONE);
    assert_merges(&s, &base, &[NONE], &change, &link, NONE);
    // It moved as well, so that it is followed by itself.
    let its = step(&[("l", "m")], &[]);
    let result = [a.clone(), ("m", l.clone())];
    let change = s.change(&base, &result, its.clone());
    assert_merges(&s, &executable, &[NONE], &change, &result, its);

    // The content changed too.
    let edited = [a.clone(), ("l", exec(&g))];
    let change = s.change(&base, &link, NONE);
    assert_conflicts(&s, &edited, &[NONE], &change, &[("l", ConflictKind::Link)]);
    // The link is a new file, and the one that was there has ended.
    let change = s.change(&base, &link, step(&[], &["l"]));
    let ended = [("l", ConflictKind::EditDelete)];
    assert_conflicts(&s, &executable, &[NONE], &change, &ended);
}

#[test]
fn only_the_topmost_folder_may_be_empty() {
    let s = Store::default();
    let f = s.file("f");
    let empty = s.folder(&[]);
    let file = TreeRef {
        oid: f.oid.clone(),
        digest: f.digest.clone(),
    };
    let with_empty = s.build(vec![
        entry("d", EntryKind::Dir, &empty),
        entry("f", EntryKind::File, &file),
    ]);
    let deeper = s.build(vec![entry("e", EntryKind::Dir, &with_empty)]);
    let good = s.folder(&[("f", f)]);
    let removed = Removed::default();
    let add = |base: &TreeRef, result: &TreeRef, head: &TreeRef| {
        let change = Change {
            base: base.clone(),
            result: result.clone(),
            step: NONE,
        };
        let folders = Folders::new(&s);
        let mut batch = Batch::new(&folders, head, &removed);
        batch.add(&change, &[NONE]).unwrap()
    };
    assert_eq!(add(&empty, &good, &empty), Outcome::Merged);
    for bad in [&with_empty, &deeper] {
        assert!(is_invalid(&add(&empty, bad, &empty)));
        assert!(is_invalid(&add(bad, &good, &good)));
        assert!(is_invalid(&add(&empty, &good, bad)));
    }
}

#[test]
fn what_is_found_in_a_folder_is_told_wherever_the_folder_is() {
    let s = Store::default();
    let at = |file: &File| ["a/x/f", "b/x/f", "b/y/f"].map(|path| (path, file.clone()));
    let [base, ours, theirs] =
        [lines(&[]), lines(&[(1, "ours")]), lines(&[(90, "theirs")])].map(|text| s.file(text));
    let change = s.change(&at(&base), &at(&ours), NONE);
    let both = s.file(lines(&[(1, "ours"), (90, "theirs")]));
    let commit = commit(&s, &at(&theirs), std::slice::from_ref(&change));
    assert_eq!(commit.root, s.folder(&at(&both)));
    assert_eq!(commit.merged, paths(&["a/x/f", "b/x/f", "b/y/f"]));
    // Two of them can be looked at as one, but none is passed over.
    let gone = remove(&s, &[&ours]);
    let checked = check(
        &s,
        &at(&theirs),
        std::slice::from_ref(&change),
        &commit,
        &gone,
    );
    assert_eq!(checked.unwrap(), right(&["a/x/f", "b/x/f", "b/y/f"]));

    let s = Store::default();
    let [base, ours, theirs] = ["base", "ours", "theirs"].map(|text| s.file(text));
    let change = s.change(&at(&base), &at(&ours), NONE);
    let all = ["a/x/f", "b/x/f", "b/y/f"].map(|path| (path, ConflictKind::Lines));
    assert_conflicts(&s, &at(&theirs), &[NONE], &change, &all);
    let removed = Removed {
        blobs: paths(&[&ours.oid]),
        digests: BTreeSet::new(),
    };
    for head in [&base, &theirs] {
        let folders = Folders::new(&s);
        let mut batch = Batch::new(&folders, &s.folder(&at(head)), &removed);
        let all = ["a/x/f", "b/x/f", "b/y/f"].map(str::to_owned).to_vec();
        let expected = Outcome::Returned(Returned::ContentRemoved(all));
        assert_eq!(batch.add(&change, &[NONE]).unwrap(), expected);
    }
}

#[test]
fn a_folder_is_merged_as_a_whole_next_to_files_that_moved() {
    let s = Store::default();
    let [f, g, h] = ["f", "g", "h"].map(|text| s.file(text));
    let base = [
        ("d/a", f.clone()),
        ("d/in/x", f.clone()),
        ("e/y", f.clone()),
    ];
    let result = [
        ("d/b", f.clone()),
        ("d/in/x", g.clone()),
        ("e/y", f.clone()),
    ];
    let its = step(&[("d/a", "d/b")], &[]);
    let change = s.change(&base, &result, its.clone());
    let head = [
        ("d/a", h.clone()),
        ("d/in/x", f.clone()),
        ("d/in/z", h.clone()),
        ("e/y", g.clone()),
    ];
    let merged = [
        ("d/b", h.clone()),
        ("d/in/x", g.clone()),
        ("d/in/z", h.clone()),
        ("e/y", g.clone()),
    ];
    assert_merges(&s, &head, &[NONE], &change, &merged, its.clone());
    // The file goes to where the folder is now.
    let result = [("d/in", f.clone()), ("e/y", f.clone())];
    let its = Step {
        deletes: paths(&["d/in/x"]),
        ..step(&[("d/a", "d/in")], &[])
    };
    let change = s.change(&base, &result, its);
    let file_dir = [("d/in", ConflictKind::FileDir)];
    assert_conflicts(&s, &head, &[NONE], &change, &file_dir);
}

#[test]
fn a_file_that_is_wrong_is_told_before_a_new_one_that_is_not_there() {
    let s = Store::default();
    let f = s.file("f");
    let missing = File {
        oid: format!("blob_{}", "0".repeat(32)),
        ..f.clone()
    };
    let removed = Removed::default();
    let add = |base: Files, result: Files, its: Step| {
        let folders = Folders::new(&s);
        let mut batch = Batch::new(&folders, &s.folder(base), &removed);
        let change = s.change(base, result, its);
        batch.add(&change, &[NONE]).unwrap_err().to_string()
    };
    let base = [("m", f.clone()), ("y/f", f.clone()), ("z/f", f.clone())];
    let gone = "not a change: \"y/f\" is gone, but not deleted";
    let new = [("b/f", missing.clone()), ("m", f.clone())];
    assert_eq!(add(&base, &new, NONE), gone);
    // The same where files are followed by themselves.
    let new = [("b/f", missing.clone()), ("n", f.clone())];
    assert_eq!(add(&base, &new, step(&[("m", "n")], &[])), gone);
    // Of two that are not there it is the first.
    let other = File {
        oid: format!("blob_{}", "1".repeat(32)),
        ..f.clone()
    };
    for (paths, its) in [
        (["a", "b/f"], step(&[("m", "n")], &[])),
        (["a/f", "b"], step(&[("m", "n")], &[])),
        (["a/f", "b/f"], NONE),
    ] {
        let m = if its == NONE { "m" } else { "n" };
        let new = [
            (paths[0], missing.clone()),
            (paths[1], other.clone()),
            (m, f.clone()),
        ];
        let first = format!("{} is not there", missing.oid);
        assert_eq!(add(&base[..1], &new, its), first);
    }
}

#[test]
fn what_was_prepared_is_not_read_again_unless_something_was_removed() {
    let s = Store::default();
    let counted = Counted::new(&s);
    let folders = Folders::new(&counted);
    let [f, g, h, x] = ["f", "g", "h", "x"].map(|text| s.file(text));
    let base = [("m", f.clone()), ("o/f", f.clone())];
    let result = [
        ("d/g", g.clone()),
        ("h", h.clone()),
        ("n", f.clone()),
        ("o/f", f.clone()),
    ];
    let its = step(&[("m", "n")], &[]);
    let change = s.change(&base, &result, its.clone());
    let none = Removed::default();
    assert_eq!(folders.prepare(&change, &none).unwrap(), Outcome::Merged);
    assert_eq!([&g, &h].map(|file| counted.reads(file)), [1, 1]);

    let head = [("m", f.clone()), ("o/f", x.clone())];
    let mut batch = Batch::new(&folders, &s.folder(&head), &none);
    assert_eq!(batch.add(&change, &[NONE]).unwrap(), Outcome::Merged);
    assert_eq!([&g, &h].map(|file| counted.reads(file)), [1, 1]);

    // In a folder as a whole and at a path of its own.
    for (file, path) in [(&g, "d/g"), (&h, "h")] {
        let removed = Removed {
            blobs: BTreeSet::new(),
            digests: paths(&[&file.digest]),
        };
        let returned = Returned::ContentRemoved(vec![path.to_owned()]);
        let returned = Outcome::Returned(returned);
        // Also if it was found before.
        for _ in 0..2 {
            let mut batch = Batch::new(&folders, &s.folder(&head), &removed);
            assert_eq!(batch.add(&change, &[NONE]).unwrap(), returned);
        }
    }
    // At the path that the file has in the change.
    let removed = Removed {
        blobs: BTreeSet::new(),
        digests: paths(&[&x.digest]),
    };
    let edited = s.change(&base[..1], &[("n", x)], step(&[("m", "n")], &[]));
    let outcome = folders.prepare(&edited, &removed).unwrap();
    let returned = Returned::ContentRemoved(vec!["n".into()]);
    assert_eq!(outcome, Outcome::Returned(returned));
    // Looking at a commit again asks for no content, so nothing is known from it.
    let folders = Folders::new(&counted);
    let missing = File {
        oid: format!("blob_{}", "0".repeat(32)),
        ..f.clone()
    };
    let change = s.change(&base, &[&base[..], &[("d/new", missing)]].concat(), NONE);
    let mut batch = Batch::again(&folders, &change.base, &none);
    assert_eq!(batch.add(&change, &[]).unwrap(), Outcome::Merged);
    let mut batch = Batch::new(&folders, &change.base, &none);
    assert_eq!(batch.add(&change, &[]).unwrap_err().fault(), Fault::NotHere);
}

#[test]
fn each_new_file_that_is_not_there_is_told_until_all_are() {
    let s = Store::default();
    let [f, g] = ["f", "g"].map(|text| s.file(text));
    let change = s.change(&[], &[("a/f", f.clone()), ("b/g", g.clone())], NONE);
    let take = |file: &File| s.0.borrow_mut().remove(&file.oid).unwrap();
    let records = [&f, &g].map(|file| (file.oid.clone(), take(file)));
    let folders = Folders::new(&s);
    let removed = Removed::default();
    let prepare = || folders.prepare(&change, &removed);
    for (oid, record) in records {
        let found = prepare();
        assert!(matches!(found, Err(LandError::Missing(is)) if is == oid));
        s.add([(oid, record)]);
    }
    assert_eq!(prepare().unwrap(), Outcome::Merged);
}

#[test]
fn a_part_that_was_removed_is_found_in_a_file_that_was_read_before() {
    let s = Store::default();
    let large = s.file(vec![b'x'; 300_000]);
    let parts = s.0.borrow()[&large.oid].get("chunks").cloned();
    let Some(Value::Arr(parts)) = parts else {
        panic!("it is in parts");
    };
    let folders = Folders::new(&s);
    let change = s.change(&[], &[("f", large)], NONE);
    let none = Removed::default();
    assert_eq!(folders.prepare(&change, &none).unwrap(), Outcome::Merged);
    let removed = Removed {
        blobs: paths(&[parts[0].as_str().unwrap()]),
        digests: BTreeSet::new(),
    };
    let returned = Returned::ContentRemoved(vec!["f".into()]);
    let outcome = folders.prepare(&change, &removed).unwrap();
    assert_eq!(outcome, Outcome::Returned(returned));
}

#[test]
fn the_target_of_a_link_is_read_once() {
    let s = Store::default();
    let counted = Counted::new(&s);
    let folders = Folders::new(&counted);
    let (f, g, l) = (s.file("f"), s.file("g"), s.link("f"));
    let base = [("f", f.clone()), ("l", l.clone())];
    let result = [("f", g.clone()), ("l", l.clone())];
    let change = s.change(&base, &result, NONE);
    let removed = Removed::default();
    let head = [&base[..], &[("x/y", f)]].concat();
    let mut batch = Batch::new(&folders, &s.folder(&head), &removed);
    assert_eq!(batch.add(&change, &[NONE]).unwrap(), Outcome::Merged);
    assert_eq!(counted.reads(&l), 1);
}

/// A change with `count` different folders to merge, each with up to a thousand others in one, and
/// those in the topmost one. There the change has `more` as well.
///
/// With it comes what is in the head to merge it into.
fn many_folders(
    s: &Store,
    count: usize,
    its: Step,
    more: Vec<TreeEntry>,
) -> (Change, Vec<TreeEntry>) {
    let f = s.file("f");
    // Any two of these are another three with no folder in the base.
    let some = |side: &str| -> Vec<TreeRef> {
        let one = |n| s.folder(&[(&format!("{side}{n}"), f.clone())]);
        (0..320).map(one).collect()
    };
    let (ours, theirs) = (some("o"), some("t"));
    let file = TreeRef {
        oid: f.oid.clone(),
        digest: f.digest.clone(),
    };
    let root = |count: usize, folder: &dyn Fn(usize) -> TreeRef, name: &str| {
        let all: Vec<TreeEntry> = (0..count)
            .map(|n| entry(&n.to_string(), EntryKind::Dir, &folder(n)))
            .collect();
        let groups: Vec<TreeRef> = all
            .chunks(1000)
            .map(|some| s.build(some.to_vec()))
            .collect();
        // The same three again are not counted.
        let groups = groups.iter().chain([&groups[0]]).enumerate();
        let groups = groups.map(|(n, group)| entry(&format!("g{n}"), EntryKind::Dir, group));
        let all = groups.chain([entry(name, EntryKind::File, &file)]);
        all.collect::<Vec<TreeEntry>>()
    };
    // If a file is moved there, the topmost folder is gone through file by file.
    let name = if its == NONE { "m" } else { "n" };
    // What only the change has is not merged with anything, nor what both have.
    let mut result = root(count, &|n| ours[n % 320].clone(), name);
    let only = s.build(vec![result[0].clone()]);
    let same = entry("same", EntryKind::Dir, &ours[0]);
    result.extend([entry("only", EntryKind::Dir, &only), same.clone()]);
    result.extend(more);
    let change = Change {
        base: s.folder(&[("m", f.clone())]),
        result: s.build(result),
        step: its,
    };
    let mut head = root(count, &|n| theirs[n / 320].clone(), "m");
    head.push(same);
    (change, head)
}

fn merge_folders(count: usize, its: Step) -> Outcome {
    let s = Store::default();
    let (change, head) = many_folders(&s, count, its, Vec::new());
    let head = s.build(head);
    let folders = Folders::new(&s);
    let removed = Removed::default();
    let mut batch = Batch::new(&folders, &head, &removed);
    batch.add(&change, &[NONE]).unwrap()
}

/// So many are left for the innermost folders.
const MOST_INNERMOST: usize = MOST_MERGED_FOLDERS - 1 - MOST_MERGED_FOLDERS / 1000;

#[test]
fn so_many_folders_are_merged() {
    assert_eq!(merge_folders(MOST_INNERMOST, NONE), Outcome::Merged);
}

#[test]
fn no_more_folders_are_merged_and_one_with_a_moved_file_counts() {
    let moved = step(&[("m", "n")], &[]);
    assert!(is_invalid(&merge_folders(MOST_INNERMOST + 1, moved)));
}

/// Look at a commit of two changes again, when a content was removed whose lines the first merged.
/// The second has `count` folders to merge, as in [`many_folders`], and two that are the same if
/// their files can be read.
///
/// With it comes what is expected, by what came of merging them the first time.
fn check_many_folders(count: usize) -> (Checked, Checked) {
    let s = Store::default();
    let f = s.file(lines(&[]));
    let edit = |n: usize| s.file(lines(&[(n, "x")]));
    let at = |a: File, b: File| s.folder(&[("a/in/f", a), ("b/in/f", b)]);
    // What comes out is the same, but not where it comes from.
    let first = Change {
        base: at(f.clone(), f.clone()),
        result: at(edit(90), edit(1)),
        step: NONE,
    };
    let [a, b] = [edit(1), edit(90)].map(|file| s.folder(&[("in/f", file)]));
    let new = s.folder(&[("new", f)]);
    let new = ["a", "b"].map(|name| entry(name, EntryKind::Dir, &new));
    let (second, mut before) = many_folders(&s, count, NONE, new.to_vec());
    before.extend([("a", a), ("b", b)].map(|(name, of)| entry(name, EntryKind::Dir, &of)));
    let before = s.build(before);

    let folders = Folders::new(&s);
    let none = Removed::default();
    let mut batch = Batch::new(&folders, &before, &none);
    assert_eq!(batch.add(&first, &[]).unwrap(), Outcome::Merged);
    let outcome = batch.add(&second, &[]).unwrap();
    s.add(folders.built(batch.root()));
    let commit = Commit {
        merge_version: MERGE_VERSION.into(),
        root: batch.root().clone(),
        step: batch.step().unwrap(),
        merged: batch.merged().clone(),
    };
    let expected = match outcome {
        Outcome::Merged => right(&["a/in/f", "b/in/f"]),
        Outcome::Returned(why) => Checked::Wrong(format!("its change 1 does not merge: {why:?}")),
    };
    let removed = remove(&s, &[&edit(90)]);
    let changes = [first, second].map(|change| (change, Vec::new()));
    let checked = Folders::new(&s).check_commit(&commit, &before, &changes, &removed);
    (checked.unwrap(), expected)
}

#[test]
fn so_many_folders_are_right_when_a_content_was_removed() {
    // One is that of the two.
    let (checked, expected) = check_many_folders(MOST_INNERMOST - 1);
    assert_eq!(checked, right(&["a/in/f", "b/in/f"]));
    assert_eq!(checked, expected);
}

#[test]
fn more_folders_are_wrong_when_a_content_was_removed() {
    // Without the topmost one and the two, which have files in them that cannot be read.
    let (checked, expected) = check_many_folders(MOST_INNERMOST + 2);
    assert!(matches!(checked, Checked::Wrong(_)));
    assert_eq!(checked, expected);
}
