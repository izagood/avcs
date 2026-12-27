//! What gets into a directory, and what stays as it is there.

mod common;

use std::fs;
use std::path::PathBuf;

use avcs_objects::{Actor, ActorKind, Operation, OperationKind};
use avcs_repo::{CheckoutError, FoldOptions, Writer, Written, check_out, export, fold_view};
use avcs_store::ObjectStore;
use serde_json::json;

/// A repository whose working directory is its own.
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

    fn operate(&self, kind: OperationKind, path: &str, text: Option<&str>) {
        let mut to = Writer::new(&self.store);
        let actor = Actor::new(ActorKind::Human, "a");
        let mut op = Operation::on_file("s", "i", actor, kind, path);
        op.body.blob_oid = text.map(|t| to.blob(t.as_bytes()).unwrap());
        op.causal_deps = self.store.list_oids(Some("operation")).unwrap().into();
        to.operation(op).unwrap();
        to.flush().unwrap();
    }

    fn put(&self, path: &str, text: &str) {
        self.operate(OperationKind::PutFile, path, Some(text));
    }

    fn delete(&self, path: &str) {
        self.operate(OperationKind::DeleteFile, path, None);
    }

    /// Store an operation that [`Writer`] refuses, as another implementation may have.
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

    fn check_out_with(&self, force: bool) -> Result<Written, CheckoutError> {
        let fold = fold_view(&self.store, "main", &FoldOptions::default()).unwrap();
        check_out(&self.store, &self.dir.0, &fold.reduction, force)
    }

    fn check_out(&self) -> Written {
        self.check_out_with(false).unwrap()
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.0.join(path)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.at(path)).unwrap()
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.at(path), text).unwrap();
    }
}

#[test]
fn the_directory_follows_the_view() {
    let work = Work::new();
    work.put("a", "1");
    work.put("dir/b", "1");
    work.write("own", "mine");
    assert_eq!(work.check_out().files, ["a", "dir/b"]);
    assert_eq!(
        (work.read("a"), work.read("dir/b")),
        ("1".into(), "1".into())
    );

    work.put("a", "2");
    work.delete("dir/b");
    // A file takes the place of a directory, and the other way round.
    work.put("dir", "file");
    work.check_out();
    assert_eq!(
        (work.read("a"), work.read("dir")),
        ("2".into(), "file".into())
    );
    work.delete("dir");
    work.put("dir/c", "3");
    work.check_out();
    assert_eq!(
        (work.read("dir/c"), work.read("own")),
        ("3".into(), "mine".into())
    );
    // Nothing of what was written on the way stays.
    assert_eq!(fs::read_dir(&work.dir.0).unwrap().count(), 4);
}

#[test]
fn an_edited_file_is_known_again() {
    let work = Work::new();
    work.put("a", "1");
    work.check_out();
    let mut to = Writer::new(&work.store);
    let actor = Actor::new(ActorKind::Human, "a");
    let mut op = Operation::on_file("s", "i", actor, OperationKind::EditFile, "a");
    op.body.base_blob_oid = Some(to.blob(b"1").unwrap());
    op.body.blob_oid = Some(to.blob(b"2").unwrap());
    op.causal_deps = work.store.list_oids(Some("operation")).unwrap().into();
    to.operation(op).unwrap();
    to.flush().unwrap();
    for _ in 0..2 {
        assert_eq!(work.check_out().files, ["a"]);
        assert_eq!(work.read("a"), "2");
    }
}

#[test]
fn a_file_that_is_not_stored_is_not_overwritten() {
    let work = Work::new();
    work.put("a", "1");
    work.put("b", "1");
    work.put("gone", "1");
    work.check_out();
    work.put("a", "2");
    work.put("b", "2");
    work.put("new", "2");
    work.delete("gone");
    work.write("b", "mine");
    work.write("new", "mine");
    work.write("gone", "mine");
    let refused = work.check_out_with(false);
    assert!(matches!(refused, Err(CheckoutError::Changed(p)) if p == ["b", "new"]));
    assert_eq!(work.read("a"), "1");

    // What was committed since is stored, although no checkout wrote it.
    work.write("b", "stored");
    work.put("b", "stored");
    work.put("b", "3");
    work.write("new", "2");
    let written = work.check_out();
    assert_eq!((work.read("a"), work.read("b")), ("2".into(), "3".into()));
    assert_eq!(
        (written.kept.as_slice(), work.read("gone")),
        (["gone".to_owned()].as_slice(), "mine".into())
    );

    work.write("b", "mine");
    work.check_out_with(true).unwrap();
    assert_eq!(work.read("b"), "3");
}

#[test]
fn a_checkout_that_was_cut_off_can_be_done_again() {
    let work = Work::new();
    work.put("a", "1");
    work.put("b", "1");
    work.check_out();
    let record = |files: serde_json::Value, before: serde_json::Value| {
        let record = json!({ "version": 1, "files": files, "before": before });
        work.store
            .write_aux("projection.json", record.to_string().as_bytes())
            .unwrap();
    };
    let old = work.store.read_aux("projection.json").unwrap().unwrap();
    let old: serde_json::Value = serde_json::from_slice(&old).unwrap();
    // Only the record of what was to come was written, and no file.
    record(json!({}), old["files"].clone());
    work.put("a", "2");
    work.delete("b");
    let written = work.check_out();
    assert_eq!((written.kept.len(), work.read("a")), (0, "2".into()));
    assert!(!work.at("b").exists());
}

#[test]
fn no_file_gets_to_where_none_may_be() {
    let work = Work::new();
    let refused = [
        "../avcs-outside",
        "/out",
        "a/../../out",
        ".git/config",
        "a/.GIT/hooks/x",
        ".avcs/config.json",
        ".Avcs/x",
        "C:/x",
        "a/c:x",
        "a\\..\\x",
        "a\\b",
        ".git./x",
        ".git /x",
        "git~1/x",
        ".g\u{200c}it/x",
        ".git::$INDEX_ALLOCATION/x",
        ".avcs-workspace",
        ".avc\u{17f}/x",
        ".avcs-wor\u{212a}space",
    ];
    for path in refused {
        work.put_anywhere(path, "bad");
    }
    work.put_anywhere(&format!("long/{}", "x".repeat(300)), "bad");
    for fine in [".github/x", ".gitignore", "a b/.git-x", "한글"] {
        work.put(fine, "good");
    }
    let written = work.check_out();
    assert_eq!(written.files.len(), 4, "{written:?}");
    assert_eq!(written.unsafe_paths.len(), refused.len() + 1, "{written:?}");
    assert!(!work.at("../avcs-outside").exists() && !work.at(".git").exists());

    let out = common::Dir::new();
    let fold = fold_view(&work.store, "main", &FoldOptions::default()).unwrap();
    let written = export(&work.store, &out.0, &fold.reduction).unwrap();
    assert_eq!(
        (written.files.len(), written.unsafe_paths.len()),
        (4, refused.len() + 1)
    );
}

#[cfg(unix)]
#[test]
fn no_symbolic_link_is_followed() {
    use std::os::unix::fs::symlink;
    let (work, out) = (Work::new(), common::Dir::new());
    fs::write(out.0.join("f"), "outside").unwrap();
    work.put("dir/f", "1");
    work.put("f", "1");
    symlink(&out.0, work.at("dir")).unwrap();
    let refused = work.check_out_with(true);
    assert!(matches!(refused, Err(CheckoutError::Blocked(p)) if p == ["dir/f"]));

    fs::remove_file(work.at("dir")).unwrap();
    symlink(out.0.join("f"), work.at("f")).unwrap();
    let refused = work.check_out_with(false);
    assert!(matches!(refused, Err(CheckoutError::Changed(p)) if p == ["f"]));
    work.check_out_with(true).unwrap();
    assert_eq!(work.read("f"), "1");

    // Nor when something is removed.
    fs::remove_dir_all(work.at("dir")).unwrap();
    fs::write(out.0.join("f"), "1").unwrap();
    symlink(&out.0, work.at("dir")).unwrap();
    work.delete("dir/f");
    work.check_out();
    assert_eq!(fs::read_to_string(out.0.join("f")).unwrap(), "1");
}

#[cfg(unix)]
#[test]
fn a_file_stays_executable() {
    use std::os::unix::fs::PermissionsExt;
    let work = Work::new();
    work.put("run", "1");
    work.check_out();
    fs::set_permissions(work.at("run"), fs::Permissions::from_mode(0o755)).unwrap();
    work.put("run", "2");
    work.check_out();
    let mode = fs::metadata(work.at("run")).unwrap().permissions().mode();
    assert_eq!((work.read("run"), mode & 0o777), ("2".into(), 0o755));
}

#[test]
fn paths_that_are_one_here_do_not_overwrite_each_other() {
    let work = Work::new();
    work.write("Probe", "");
    let one = work.at("probe").exists();
    work.put("a", "lower");
    work.check_out();
    work.put("A", "upper");
    let written = work.check_out();
    assert_eq!(work.read("a"), "lower");
    assert_eq!(written.same_place, if one { vec!["A"] } else { vec![] });

    // One that only changes its case is not removed with its old name.
    work.delete("a");
    let written = work.check_out();
    assert_eq!(
        (work.read("A"), written.same_place.len()),
        ("upper".into(), 0)
    );

    // Neither is there before.
    work.put("x/B", "1");
    work.put("x/b", "2");
    let written = work.check_out();
    assert_eq!(work.read("x/B"), "1");
    assert_eq!(written.same_place, if one { vec!["x/b"] } else { vec![] });
}

#[test]
fn an_evicted_content_does_not_get_into_a_file() {
    let work = Work::new();
    work.put("a", "1");
    work.put("b", "secret");
    let mut to = Writer::new(&work.store);
    let blob = to.blob(b"secret").unwrap();
    let stub = json!({ "type": "blob", "oid": blob, "data": "", "encoding": "base64",
        "redacted": true, "undoOid": "undo_1" });
    work.store.overwrite_at(&blob, &stub.into()).unwrap();
    let refused = work.check_out_with(false);
    assert!(matches!(refused, Err(CheckoutError::Purged { path, .. }) if path == "b"));
    assert!(!work.at("a").exists());
}

#[test]
fn an_export_replaces_only_exports() {
    let (work, out) = (Work::new(), common::Dir::new());
    work.put("a", "1");
    let export = || {
        let fold = fold_view(&work.store, "main", &FoldOptions::default()).unwrap();
        export(&work.store, &out.0, &fold.reduction)
    };
    export().unwrap();
    work.delete("a");
    work.put("b", "1");
    export().unwrap();
    assert!(!out.0.join("a").exists() && out.0.join("b").exists());
    // It has become a repository since.
    fs::create_dir(out.0.join(".avcs")).unwrap();
    assert!(matches!(export(), Err(CheckoutError::NotExported(_))));
    fs::remove_dir(out.0.join(".avcs")).unwrap();
    fs::remove_file(out.0.join(".avcs-workspace")).unwrap();
    assert!(matches!(export(), Err(CheckoutError::NotExported(_))));
    assert!(out.0.join("b").exists());
}
