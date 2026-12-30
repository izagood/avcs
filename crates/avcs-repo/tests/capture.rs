//! What is taken for the work of whoever commits, and what is not.

mod common;

use std::fs;

use avcs_objects::{Actor, ActorKind};
use avcs_repo::{
    Capture, CaptureError, Captured, FoldOptions, Signer, WriteError, Writer, check_out,
    fold_checkpoint, fold_view,
};
use avcs_store::ObjectStore;
use serde_json::json;

struct Work {
    dir: common::Dir,
    store: ObjectStore,
}

impl Work {
    fn new() -> Self {
        let dir = common::Dir::new();
        let store = ObjectStore::new(&dir.0);
        store.init().unwrap();
        Self { dir, store }
    }

    fn write(&self, path: &str, text: impl AsRef<[u8]>) {
        let full = self.dir.0.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }

    fn remove(&self, path: &str) {
        fs::remove_file(self.dir.0.join(path)).unwrap();
    }

    fn fold(&self) -> avcs_repo::Fold {
        fold_view(&self.store, "main", &FoldOptions::default()).unwrap()
    }

    fn try_commit<'a>(
        &self,
        change: impl FnOnce(&mut Capture<'a>),
    ) -> Result<Captured, CaptureError> {
        let mut what = Capture {
            message: "m",
            actor: Actor::new(ActorKind::Human, "a"),
            line: None,
            workspace: None,
            intent: None,
            conversation: None,
            all_gone: false,
            without_evicted: false,
            ignored: &|_| false,
            stop: &|| false,
        };
        change(&mut what);
        let reduction = self.fold().reduction;
        Writer::new(&self.store).capture(&self.dir.0, &reduction, what)
    }

    fn commit(&self) -> Captured {
        self.try_commit(|_| ()).unwrap()
    }

    fn check_out(&self) -> avcs_repo::Written {
        check_out(&self.store, &self.dir.0, &self.fold().reduction, false).unwrap()
    }

    fn files(&self) -> Vec<String> {
        self.fold().reduction.tree.into_keys().collect()
    }

    fn operations(&self) -> usize {
        self.store.list_oids(Some("operation")).unwrap().len()
    }

    /// Store that `path` has `text`, as another implementation may.
    fn put_anywhere(&self, path: &str, text: &str) {
        let mut to = Writer::new(&self.store);
        let blob = to.blob(text.as_bytes()).unwrap();
        to.flush().unwrap();
        let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
            "actor": { "kind": "human", "id": "a" }, "declaredPurpose": "p", "lamport": 1,
            "target": { "entityKind": "file", "entityId": path }, "createdAt": "t",
            "body": { "kind": "put_file", "path": path, "blobOid": blob }, "causalDeps": [] });
        self.store.put(&op.into()).unwrap();
    }

    /// Evict `text` as an undo does.
    fn purge(&self, text: &str) {
        let blob = Writer::new(&self.store).blob(text.as_bytes()).unwrap();
        let stub = json!({ "type": "blob", "oid": blob, "data": "", "encoding": "base64",
            "redacted": true, "undoOid": "undo_1" });
        self.store.overwrite_at(&blob, &stub.into()).unwrap();
    }

    fn kind_of(&self, oid: &str) -> String {
        let op = self.store.get(oid).unwrap();
        op.get("body")
            .unwrap()
            .str_field("kind")
            .unwrap()
            .to_owned()
    }
}

/// Lines that are alike in most places.
fn long(last: &str) -> String {
    (0..20).map(|n| format!("line {n}\n")).collect::<String>() + last
}

#[test]
fn the_view_follows_the_directory() {
    let work = Work::new();
    work.write("a", "1");
    work.write("dir/b", long("x"));
    work.write("bin", b"\0\x01");
    let done = work.commit();
    assert_eq!(done.added, ["a", "bin", "dir/b"]);
    assert_eq!(work.commit(), Captured::default());

    work.write("a", "2");
    work.write("bin", b"\0\x02");
    work.remove("dir/b");
    work.write("moved", long("y"));
    let done = work.commit();
    assert_eq!(done.modified, ["a", "bin"]);
    assert_eq!(done.renamed, [("dir/b".into(), "moved".into())]);
    assert!(done.added.is_empty() && done.removed.is_empty());
    let kinds: Vec<_> = done.operations.iter().map(|o| work.kind_of(o)).collect();
    assert_eq!(kinds, ["rename_file", "edit_file", "edit_file", "put_file"]);

    work.remove("a");
    assert_eq!(work.commit().removed, ["a"]);
    assert_eq!(work.files(), ["bin", "moved"]);
    assert_eq!(work.commit(), Captured::default());
    // Everything in the directory is known now.
    assert_eq!(work.check_out().files, ["bin", "moved"]);
}

#[test]
fn a_file_that_is_like_two_others_is_a_new_one() {
    let work = Work::new();
    work.write("a", "same");
    work.write("b", "same");
    work.write("other", "x");
    work.commit();
    work.remove("a");
    work.remove("b");
    work.write("c", "same");
    let done = work.commit();
    assert_eq!((done.renamed.len(), done.removed.len()), (0, 2));
}

#[test]
fn an_evicted_content_is_not_committed_again() {
    let work = Work::new();
    let large = "secret".repeat(60_000);
    for (path, text) in [("a", "secret"), ("large", large.as_str()), ("b", "1")] {
        work.write(path, text);
    }
    work.commit();
    let before = work.operations();
    // One where it was, one elsewhere, and one of which a part was evicted.
    work.purge("secret");
    let refused = |path: &str| {
        let done = work.try_commit(|_| ());
        assert!(
            matches!(&done, Err(CaptureError::Evicted { path: p, by, .. }) if p == path && by == "undo_1"),
            "{done:?}"
        );
        assert_eq!(work.operations(), before);
    };
    refused("a");
    fs::rename(work.dir.0.join("a"), work.dir.0.join("c")).unwrap();
    refused("c");
    work.remove("c");
    work.purge(&large[..64 * 1024]);
    refused("large");
    // Another content can take its place, though what was there is not known.
    work.remove("large");
    work.write("a", "fixed");
    let done = work.commit();
    assert_eq!((done.modified.len(), done.removed.len()), (1, 1));
    assert_eq!(work.files(), ["a", "b"]);
}

#[test]
fn an_evicted_content_can_be_left_out() {
    let work = Work::new();
    for (path, text) in [("a", "secret"), ("b", "1"), ("gone", "1")] {
        work.write(path, text);
    }
    work.commit();
    work.purge("secret");
    // Where it was, at a new path, and in place of another content.
    for path in ["b", "new"] {
        work.write(path, "secret");
    }
    let commit = || work.try_commit(|what| what.without_evicted = true).unwrap();
    let done = commit();
    assert_eq!(done.evicted, ["a", "b", "new"]);
    assert!(done.operations.is_empty() && done.removed.is_empty());

    work.write("c", "2");
    work.remove("gone");
    let done = commit();
    assert_eq!(done.evicted, ["a", "b", "new"]);
    assert_eq!(
        (&done.added[..], &done.removed[..]),
        (&["c".into()][..], &["gone".into()][..])
    );
    assert_eq!((done.modified.len(), done.operations.len()), (0, 2));
    assert_eq!(work.files(), ["a", "b", "c"]);
}

#[test]
fn a_renamed_file_that_is_left_out_is_only_gone_from_its_old_path() {
    let work = Work::new();
    for (path, text) in [("a", "secret"), ("b", "1"), ("c", "2")] {
        work.write(path, text);
    }
    work.commit();
    work.purge("secret");
    work.remove("a");
    work.write("moved", "secret");
    let done = work.try_commit(|what| what.without_evicted = true).unwrap();
    assert_eq!(
        (&done.evicted[..], &done.removed[..]),
        (&["moved".into()][..], &["a".into()][..])
    );
    assert!(done.added.is_empty() && done.modified.is_empty() && done.renamed.is_empty());
    assert_eq!(done.operations.len(), 1);
    assert_eq!(work.files(), ["b", "c"]);
}

#[test]
fn a_redacted_content_is_not_committed_again() {
    let repo = common::Repo::new();
    let admin = repo.member("human:admin", "admin");
    let evicted = |store: &ObjectStore| avcs_repo::evicted(store, b"secret").unwrap();
    // The content has not arrived here, but it would be evicted if it did.
    let blob = {
        let other = Work::new();
        let mut to = Writer::new(&other.store);
        to.blob(b"secret").unwrap()
    };
    let redaction = json!({ "type": "redaction", "blobOid": blob, "reason": "r",
        "by": "human:admin", "createdAt": "t" });
    repo.put(redaction.clone(), None);
    assert_eq!(evicted(&repo.store), None);
    let by = repo.put(redaction, Some(&admin));
    assert_eq!(evicted(&repo.store), Some((blob, by)));
}

#[test]
fn what_could_not_be_checked_out_is_not_deleted() {
    let work = Work::new();
    work.write("Probe", "");
    let one = work.dir.0.join("probe").exists();
    work.remove("Probe");
    for path in [".git/x", "a\\b", "C:/x", ".avcs/y", "readme", "README"] {
        work.put_anywhere(path, path);
    }
    work.check_out();
    // Also if there is no record of the checkout, as after that of another implementation.
    let record = work.store.read_aux("projection.json").unwrap().unwrap();
    work.store.write_aux("projection.json", b"{}").unwrap();
    assert_eq!(work.commit().operations.len(), 0);
    work.store.write_aux("projection.json", &record).unwrap();
    work.write("new", "1");
    let done = work.commit();
    assert_eq!(
        (&done.added[..], done.removed.len()),
        (&["new".into()][..], 0)
    );
    assert_eq!(done.kept.len(), if one { 5 } else { 4 });
    // Also if the one that is there goes away.
    let there = fs::read_dir(&work.dir.0).unwrap();
    let there = there.map(|e| e.unwrap().file_name().into_string().unwrap());
    let there = there.filter(|n| n.eq_ignore_ascii_case("readme")).max();
    work.remove(&there.unwrap());
    assert_eq!(work.commit().removed.len(), 1);
}

#[test]
fn a_name_that_changes_only_its_case_is_a_new_name() {
    let work = Work::new();
    work.write("readme", "1");
    work.commit();
    fs::rename(work.dir.0.join("readme"), work.dir.0.join("README")).unwrap();
    assert_eq!(work.commit().renamed, [("readme".into(), "README".into())]);
    assert_eq!(work.files(), ["README"]);
}

#[test]
fn what_is_not_the_users_is_left_out() {
    let work = Work::new();
    for path in [
        ".git/config",
        "sub/.git/config",
        "sub/.avcs-tmp-1",
        "node/x",
        "x.log",
    ] {
        work.write(path, "no");
    }
    work.write("kept/deep/build/x", "no");
    work.write(".avcsignore", "# c\nnode/\n*.log\nbuild\n");
    work.write("sub/f", "1");
    work.write("out/f", "1");
    let done = work.try_commit(|what| what.ignored = &|path| path == "out");
    assert_eq!(done.unwrap().added, ["sub/f"]);
}

#[cfg(unix)]
#[test]
fn a_path_that_no_repository_can_have_is_told_about() {
    let work = Work::new();
    work.write("a\\b", "1");
    work.write("C:/x", "1");
    work.write("f", "1");
    let done = work.commit();
    assert_eq!(
        (&done.added[..], &done.left_out[..]),
        (&["f".into()][..], &["C:".to_owned(), "a\\b".into()][..])
    );
}

#[cfg(unix)]
#[test]
fn no_symbolic_link_is_followed() {
    use std::os::unix::fs::symlink;
    let (work, out) = (Work::new(), common::Dir::new());
    fs::write(out.0.join("f"), "outside").unwrap();
    symlink(&out.0, work.dir.0.join("dir")).unwrap();
    symlink(out.0.join("f"), work.dir.0.join("link")).unwrap();
    assert_eq!(work.commit(), Captured::default());
}

#[test]
fn what_a_cut_off_checkout_left_is_no_change() {
    let work = Work::new();
    for path in ["a", "b", "gone"] {
        work.write(path, "1");
    }
    work.commit();
    work.check_out();
    let old = work.store.read_aux("projection.json").unwrap().unwrap();
    let old: serde_json::Value = serde_json::from_slice(&old).unwrap();
    let record = json!({ "version": 1, "files": {}, "before": old["files"] });
    // Somebody else changed `a`, added `c` and deleted `gone`, and nothing of it was written yet.
    let elsewhere = common::Dir::new();
    for (path, text) in [("a", "2"), ("b", "1"), ("c", "2")] {
        fs::write(elsewhere.0.join(path), text).unwrap();
    }
    let what = Capture {
        message: "m",
        actor: Actor::new(ActorKind::Human, "o"),
        line: None,
        workspace: None,
        intent: None,
        conversation: None,
        all_gone: false,
        without_evicted: false,
        ignored: &|_| false,
        stop: &|| false,
    };
    let reduction = work.fold().reduction;
    Writer::new(&work.store)
        .capture(&elsewhere.0, &reduction, what)
        .unwrap();
    work.store
        .write_aux("projection.json", record.to_string().as_bytes())
        .unwrap();

    work.write("b", "mine");
    let done = work.commit();
    assert!(done.unfinished);
    assert_eq!(
        (&done.modified[..], done.operations.len()),
        (&["b".into()][..], 1)
    );
    assert_eq!(work.check_out().files, ["a", "b", "c"]);
    assert_eq!(fs::read_to_string(work.dir.0.join("a")).unwrap(), "2");
}

#[test]
fn deleting_everything_takes_a_word() {
    let work = Work::new();
    for n in 0..6 {
        work.write(&n.to_string(), n.to_string());
    }
    work.commit();
    for n in 0..6 {
        work.remove(&n.to_string());
    }
    let refused = work.try_commit(|_| ());
    assert!(matches!(
        refused,
        Err(CaptureError::AllGone { gone: 6, all: 6 })
    ));
    assert_eq!(work.operations(), 6);
    let done = work.try_commit(|what| what.all_gone = true).unwrap();
    assert_eq!(done.removed.len(), 6);
}

#[test]
fn it_belongs_to_an_intent_that_is_here() {
    let work = Work::new();
    work.write("a", "1");
    let done = work.commit();
    let op = work.store.get(&done.operations[0]).unwrap();
    let intent = op.str_field("intentOid").unwrap().to_owned();
    work.write("a", "2");
    for bad in [
        &done.operations[0][..],
        "intent_00000000000000000000000000000000",
    ] {
        let refused = work.try_commit(|what| what.intent = Some(bad));
        assert!(matches!(refused, Err(CaptureError::Intent(i)) if i == bad));
    }
    let done = work.try_commit(|what| what.intent = Some(&intent)).unwrap();
    let op = work.store.get(&done.operations[0]).unwrap();
    assert_eq!(op.str_field("intentOid"), Some(&intent[..]));
}

#[test]
fn what_would_not_count_is_not_written() {
    let repo = common::Repo::new();
    let key = repo.member("human:h", "proposer");
    let dir = common::Dir::new();
    fs::write(dir.0.join("a"), "1").unwrap();
    let commit = |to: Writer| {
        let mut to = to;
        let fold = fold_view(&repo.store, "main", &FoldOptions::default()).unwrap();
        let what = Capture {
            message: "m",
            actor: Actor::new(ActorKind::Human, "human:h"),
            line: None,
            workspace: None,
            intent: None,
            conversation: None,
            all_gone: false,
            without_evicted: false,
            ignored: &|_| false,
            stop: &|| false,
        };
        to.capture(&dir.0, &fold.reduction, what)
    };
    let refused = commit(Writer::new(&repo.store));
    assert!(matches!(
        refused,
        Err(CaptureError::Write(WriteError::Role { .. }))
    ));
    assert!(repo.store.list_oids(Some("operation")).unwrap().is_empty());
    let signer = Signer {
        key_id: "human:h".into(),
        private_key: key.private_key,
    };
    commit(Writer::new(&repo.store).signed_by(signer)).unwrap();
    let fold = fold_view(&repo.store, "main", &FoldOptions::default()).unwrap();
    assert!(fold.reduction.tree.contains_key("a"));
}

#[test]
fn a_checkpoint_gives_the_files_it_was_made_of() {
    let work = Work::new();
    work.write("a", "1");
    work.commit();
    let mut to = Writer::new(&work.store);
    let old = to.checkpoint("main", "s", None).unwrap();
    let tree = work.fold().reduction.tree;
    work.write("a", "2");
    work.write("b", "2");
    work.try_commit(|what| what.workspace = Some("w")).unwrap();
    let topic = to.checkpoint("main", "s", Some("w")).unwrap();
    work.commit();

    let (view, fold) = fold_checkpoint(&work.store, &old, "x").unwrap().unwrap();
    assert_eq!((&view[..], fold.reduction.tree), ("main", tree));
    let (_, fold) = fold_checkpoint(&work.store, &topic, "x").unwrap().unwrap();
    assert_eq!(fold.reduction.tree.len(), 2);

    // Not those of another tree.
    let mut other = work.store.get(&old).unwrap();
    let avcs_core::Value::Obj(fields) = &mut other else {
        panic!()
    };
    fields.remove("oid");
    fields.insert("treeHash".into(), "tree_1".into());
    let other = work.store.put(&other).unwrap();
    assert!(
        fold_checkpoint(&work.store, &other, "main")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_line_does_not_take_the_name_of_a_view() {
    let work = Work::new();
    let mut to = Writer::new(&work.store);
    let query = fold_query();
    to.view("mine", query, None).unwrap();
    to.flush().unwrap();
    for name in ["mine", "main"] {
        let refused = to.line(name, "main", None);
        assert!(matches!(refused, Err(WriteError::ViewExists(n)) if n == name));
    }
    let view = avcs_repo::get_view(&work.store, "mine").unwrap();
    assert_eq!(view.query.line, None);
}

fn fold_query() -> avcs_objects::ViewQuery {
    let work = Work::new();
    avcs_repo::get_view(&work.store, "main").unwrap().query
}
