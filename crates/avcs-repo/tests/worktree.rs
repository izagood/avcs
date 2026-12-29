//! What gets into a directory, and what stays as it is there.

mod common;

use std::fs;
use std::path::PathBuf;

use avcs_core::Value;
use avcs_objects::{Actor, ActorKind, AnyObject, Operation, OperationKind};
use avcs_repo::{
    CheckoutError, FoldOptions, Writer, Written, check_out, export, fold_view, project,
};
use avcs_store::ObjectStore;
use avcs_store::redaction::redacted_stub;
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

    /// The blob of `text`, and of its parts.
    fn blobs(&self, text: &str) -> Vec<String> {
        let mut to = Writer::new(&self.store);
        let blob = to.blob(text.as_bytes()).unwrap();
        to.flush().unwrap();
        let parts = self.store.get(&blob).unwrap();
        let parts = parts.get("chunks").and_then(|c| match c {
            Value::Arr(all) => Some(all),
            _ => None,
        });
        let parts = parts.into_iter().flatten().map(|p| p.as_str().unwrap());
        let parts: Vec<String> = parts.map(str::to_owned).collect();
        [vec![blob], parts].concat()
    }

    /// Leave of `blob` what a redaction does.
    fn redact(&self, blob: &str) {
        let redaction = json!({ "type": "redaction", "blobOid": blob, "reason": "leak",
            "by": "human:d", "createdAt": "t" });
        let by = self.store.put(&redaction.into()).unwrap();
        let stub = AnyObject::from(redacted_stub("leak", &by));
        let stub = stub.to_value().unwrap();
        self.store.overwrite_at(blob, &stub).unwrap();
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

const MARK: &str = "[REDACTED: leak]";

#[test]
fn a_redacted_content_is_replaced_if_told_to() {
    // Whether the record of the last checkout is there makes no difference.
    for has_record in [true, false] {
        let work = Work::new();
        work.put("a", "1");
        work.put("b", "secret");
        work.check_out();
        work.redact(&work.blobs("secret")[0]);
        if !has_record {
            work.store.write_aux("projection.json", b"{}").unwrap();
        }
        for _ in 0..2 {
            let written = work.check_out();
            assert_eq!(
                (written.files, written.redacted),
                (vec!["a".into()], vec!["b".into()])
            );
            assert_eq!(work.read("b"), "secret");
        }
        for _ in 0..2 {
            let written = work.check_out_with(true).unwrap();
            assert_eq!(written.files, ["a", "b"]);
            assert_eq!(written.redacted, [""; 0]);
            assert_eq!(work.read("b"), MARK);
        }
        // Now it is what the view has.
        let written = work.check_out();
        assert_eq!((written.files.len(), written.redacted.len()), (2, 0));
    }
}

#[test]
fn a_file_that_was_left_with_a_redacted_content_is_still_known() {
    let work = Work::new();
    work.put("b", "secret");
    work.check_out();
    work.redact(&work.blobs("secret")[0]);
    assert_eq!(work.check_out().redacted, ["b"]);
    work.delete("b");
    let written = work.check_out();
    assert_eq!(written.kept, [""; 0]);
    assert!(!work.at("b").exists());
}

#[test]
fn a_change_of_a_redacted_content_is_a_change() {
    for text in ["secret and more", "other"] {
        let work = Work::new();
        work.put("b", "secret");
        work.check_out();
        work.redact(&work.blobs("secret")[0]);
        work.write("b", text);
        let refused = work.check_out_with(false);
        assert!(matches!(refused, Err(CheckoutError::Changed(paths)) if paths == ["b"]));
        assert_eq!(work.read("b"), text);
        assert_eq!(work.check_out_with(true).unwrap().files, ["b"]);
        assert_eq!(work.read("b"), MARK);
    }
}

#[test]
fn a_missing_file_gets_the_mark_of_a_redaction() {
    for force in [false, true] {
        let work = Work::new();
        work.put("b", "secret");
        work.redact(&work.blobs("secret")[0]);
        for _ in 0..2 {
            assert_eq!(work.check_out_with(force).unwrap().files, ["b"]);
            assert_eq!(work.read("b"), MARK);
            fs::remove_file(work.at("b")).unwrap();
        }
    }
}

#[test]
fn an_earlier_content_that_was_redacted_is_a_change() {
    let work = Work::new();
    work.put("b", "secret");
    work.put("b", "2");
    work.check_out();
    work.write("b", "secret");
    work.redact(&work.blobs("secret")[0]);
    let refused = work.check_out_with(false);
    assert!(matches!(refused, Err(CheckoutError::Changed(_))));
    assert_eq!(work.read("b"), "secret");
    assert_eq!(work.check_out_with(true).unwrap().files, ["b"]);
    assert_eq!(work.read("b"), "2");
}

#[test]
fn a_redacted_part_of_a_long_content_counts() {
    let text: String = (0..100_000).map(|n| format!("{n}\n")).collect();
    let parts = Work::new().blobs(&text).len() - 1;
    assert!(parts > 1);
    // All of it, as `redact` does, or a single part.
    for which in [0..=parts, 1..=1, parts..=parts] {
        let work = Work::new();
        work.put("long", &text);
        work.check_out();
        let blobs = work.blobs(&text);
        for blob in &blobs[which] {
            work.redact(blob);
        }
        assert_eq!(work.check_out().redacted, ["long"]);
        assert_eq!(work.read("long"), text);
        assert_eq!(work.check_out_with(true).unwrap().files, ["long"]);
        assert!(work.read("long").contains(MARK));
        assert!(work.read("long").len() < text.len());
    }
}

#[test]
fn a_file_stays_if_the_store_lost_its_content_otherwise() {
    let stub = |undo: Option<&str>| {
        let mut stub = json!({ "type": "blob", "data": "", "encoding": "base64" });
        if let Some(undo) = undo {
            stub["redacted"] = json!(true);
            stub["undoOid"] = json!(undo);
        }
        stub
    };
    // Damaged, evicted by an undo, and one that says it is redacted without a redaction.
    let mut claims = stub(None);
    claims["redacted"] = json!(true);
    claims["redactionOid"] = json!("redaction_00000000000000000000000000000000");
    for there in [stub(None), stub(Some("undo_1")), claims] {
        // A redaction of it that was not applied makes no difference.
        for is_named in [false, true] {
            let work = Work::new();
            work.put("b", "secret");
            work.check_out();
            let blob = work.blobs("secret").remove(0);
            if is_named {
                let redaction = json!({ "type": "redaction", "blobOid": blob, "reason": "leak",
                    "by": "human:d", "createdAt": "t" });
                work.store.put(&redaction.into()).unwrap();
                assert_eq!(work.check_out_with(true).unwrap().files, ["b"]);
                assert_eq!(work.read("b"), "secret");
            }
            let mut there = there.clone();
            there["oid"] = json!(blob);
            work.store.overwrite_at(&blob, &there.into()).unwrap();
            for force in [false, true] {
                let written = work.check_out_with(force).unwrap();
                assert_eq!(
                    (written.files, written.redacted),
                    (vec!["b".into()], vec![])
                );
                assert_eq!(work.read("b"), "secret");
            }
        }
    }
}

#[test]
fn a_merge_with_a_redacted_content_is_written_from_what_is_left() {
    let work = Work::new();
    let base = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
    let (one, two) = (
        base.replace("1\n", "secret\n"),
        base.replace("9\n", "nine\n"),
    );
    work.put("m", base);
    let before = work.store.list_oids(Some("operation")).unwrap();
    for text in [&one, &two] {
        let mut to = Writer::new(&work.store);
        let actor = Actor::new(ActorKind::Human, "a");
        let mut op = Operation::on_file("s", "i", actor, OperationKind::EditFile, "m");
        op.body.base_blob_oid = Some(to.blob(base.as_bytes()).unwrap());
        op.body.blob_oid = Some(to.blob(text.as_bytes()).unwrap());
        op.causal_deps = before.clone().into();
        to.operation(op).unwrap();
        to.flush().unwrap();
    }
    work.check_out();
    let merged = one.replace("9\n", "nine\n");
    assert_eq!(work.read("m"), merged);
    work.redact(&work.blobs(&one)[0]);
    // The view has another content now, and the file is as the last checkout left it.
    assert_eq!(work.check_out().files, ["m"]);
    assert_eq!(work.read("m"), MARK);
    // Without that it may be anything.
    work.write("m", &merged);
    work.store.write_aux("projection.json", b"{}").unwrap();
    assert!(work.check_out_with(false).is_err());
    assert_eq!(work.read("m"), merged);
    work.check_out_with(true).unwrap();
    assert_eq!(work.read("m"), MARK);
}

#[test]
fn a_workspace_keeps_a_redacted_content_until_told_otherwise() {
    let (work, out) = (Work::new(), common::Dir::new());
    work.put("b", "secret");
    let project_with = |force| {
        let fold = fold_view(&work.store, "main", &FoldOptions::default()).unwrap();
        project(&work.store, &out.0, &fold.reduction, force).unwrap()
    };
    project_with(false);
    work.redact(&work.blobs("secret")[0]);
    let read = || fs::read_to_string(out.0.join("b")).unwrap();
    let written = project_with(false);
    assert_eq!(
        (written.files, written.redacted),
        (vec![], vec!["b".into()])
    );
    assert_eq!(read(), "secret");
    assert_eq!(project_with(true).files, ["b"]);
    assert_eq!(read(), MARK);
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

#[test]
fn a_workspace_is_written_next_to_what_is_there() {
    let work = Work::new();
    work.put("a.txt", "one\n");
    work.put("d/b.txt", "one\n");
    work.put_anywhere("../out.txt", "out\n");
    let other = common::Dir::new();
    let dir = other.0.join("new");
    let project_with = |force| {
        let fold = fold_view(&work.store, "main", &FoldOptions::default()).unwrap();
        project(&work.store, &dir, &fold.reduction, force)
    };
    let written = project_with(false).unwrap();
    assert_eq!(written.files, ["a.txt", "d/b.txt"]);
    assert_eq!(written.unsafe_paths, ["../out.txt"]);
    assert!(!other.0.join("out.txt").exists());

    // It is not the checkout of the repository.
    assert!(work.store.read_aux("projection.json").unwrap().is_none());
    // What an operation has put there can go, and nothing else.
    work.put("a.txt", "two\n");
    fs::write(dir.join("built"), "mine\n").unwrap();
    project_with(false).unwrap();
    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
    work.put("a.txt", "three\n");
    fs::write(dir.join("a.txt"), "mine\n").unwrap();
    fs::write(dir.join("d/b.txt"), "one\n").unwrap();
    let refused = project_with(false);
    assert!(matches!(refused, Err(CheckoutError::Changed(paths)) if paths == ["a.txt"]));
    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "mine\n");
    project_with(true).unwrap();
    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "three\n");
    assert_eq!(fs::read_to_string(dir.join("built")).unwrap(), "mine\n");

    #[cfg(unix)]
    {
        fs::remove_dir_all(dir.join("d")).unwrap();
        fs::create_dir(other.0.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(other.0.join("elsewhere"), dir.join("d")).unwrap();
        for force in [false, true] {
            assert!(matches!(
                project_with(force),
                Err(CheckoutError::Blocked(_))
            ));
        }
        assert!(!other.0.join("elsewhere/b.txt").exists());
    }
}

#[cfg(unix)]
mod shared {
    use super::*;
    use avcs_repo::{Instead, SharedMode, SharedPath, share, unshare};
    use std::os::unix::fs::{PermissionsExt, symlink};

    impl Work {
        fn share(&self, path: &str, key_from: &[&str], mode: SharedMode) {
            let key_from = key_from.iter().map(|&p| p.to_owned()).collect();
            share(&self.store, SharedPath::new(path, key_from, mode).unwrap()).unwrap();
        }
    }

    fn there(path: PathBuf) -> bool {
        fs::symlink_metadata(path).is_ok()
    }

    #[test]
    fn a_shared_path_leads_to_the_cache_for_the_files_of_the_view() {
        let work = Work::new();
        work.put("lock", "1");
        work.share("in/deps", &["lock", "none"], SharedMode::Symlink);
        let first = work.check_out().shared.remove(0);
        assert_eq!((first.populated, &first.instead), (false, &None));
        assert_eq!(first.missing, ["none"]);
        work.write("in/deps/lib", "x");
        assert_eq!(fs::read(first.cache.join("lib")).unwrap(), b"x");
        let again = work.check_out().shared.remove(0);
        assert_eq!((again.populated, &again.cache), (true, &first.cache));

        // Other files, another cache. The first one stays, and is found again.
        work.put("lock", "2");
        let second = work.check_out().shared.remove(0);
        assert_eq!((second.populated, second.instead), (false, None));
        assert!(second.cache != first.cache && !there(work.at("in/deps/lib")));
        work.put("lock", "1");
        work.check_out();
        assert_eq!(work.read("in/deps/lib"), "x");

        // Also if the cache that the link led to is gone.
        fs::remove_dir_all(first.cache.parent().unwrap()).unwrap();
        work.put("lock", "2");
        assert_eq!(work.check_out().shared[0].instead, None);
        assert_eq!(
            fs::canonicalize(work.at("in/deps")).unwrap(),
            fs::canonicalize(&second.cache).unwrap()
        );
    }

    #[test]
    fn what_somebody_put_in_place_of_a_shared_path_stays() {
        let work = Work::new();
        let outside = common::Dir::new();
        work.put("a", "1");
        work.share("dir", &[], SharedMode::Symlink);
        work.share("link", &[], SharedMode::Symlink);
        work.share("up/deps", &[], SharedMode::Copy);
        fs::create_dir(work.at("dir")).unwrap();
        work.write("dir/own", "mine");
        symlink(&outside.0, work.at("link")).unwrap();
        symlink(&outside.0, work.at("up")).unwrap();
        let instead: Vec<_> = work.check_out().shared;
        let instead: Vec<_> = instead.into_iter().map(|one| one.instead).collect();
        let to = Instead::Link(outside.0.clone());
        assert_eq!(
            instead,
            [Some(Instead::Other), Some(to), Some(Instead::Other)]
        );
        assert_eq!(work.read("dir/own"), "mine");
        assert_eq!(fs::read_link(work.at("link")).unwrap(), outside.0);
        assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 0);
    }

    #[test]
    fn a_copy_of_a_cache_is_like_it_and_stays_as_it_was_changed() {
        let work = Work::new();
        work.share("deps", &[], SharedMode::Copy);
        let cache = work.store.root().join("shared/unkeyed/deps");
        fs::create_dir_all(cache.join("bin")).unwrap();
        fs::write(cache.join("tool"), "t").unwrap();
        fs::set_permissions(cache.join("tool"), PermissionsExt::from_mode(0o755)).unwrap();
        symlink("../tool", cache.join("bin/tool")).unwrap();
        fs::set_permissions(cache.join("bin"), PermissionsExt::from_mode(0o700)).unwrap();
        assert_eq!(work.check_out().shared[0].instead, None);
        let link = fs::read_link(work.at("deps/bin/tool")).unwrap();
        assert_eq!(link, PathBuf::from("../tool"));
        let mode = fs::metadata(work.at("deps/tool")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        let mode = fs::metadata(work.at("deps/bin")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
        work.write("deps/tool", "changed");
        assert_eq!(work.check_out().shared[0].instead, None);
        assert_eq!(work.read("deps/tool"), "changed");
        assert_eq!(fs::read(cache.join("tool")).unwrap(), b"t");

        // One that could not be copied is not taken for a whole one.
        fs::remove_dir_all(work.at("deps")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(cache.join("z")).unwrap();
        assert!(work.check_out_with(false).is_err());
        assert_eq!(fs::read_dir(&work.dir.0).unwrap().count(), 1);
    }

    #[test]
    fn a_pipe_in_a_cache_is_not_read() {
        let work = Work::new();
        work.share("deps", &[], SharedMode::Copy);
        let cache = work.store.root().join("shared/unkeyed/deps");
        fs::create_dir_all(&cache).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(cache.join("pipe"))
            .status();
        assert!(made.unwrap().success());
        // Reading it would never end.
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work.check_out_with(false).is_err()));
        let wait = std::time::Duration::from_secs(30);
        assert_eq!(ended.recv_timeout(wait), Ok(true));
    }

    #[test]
    fn a_file_of_the_view_in_a_shared_path_is_neither_written_nor_removed() {
        let work = Work::new();
        work.put("deps/a", "1");
        work.put("deps/b", "1");
        work.put("depstore", "1");
        work.check_out();
        work.share("deps", &[], SharedMode::Symlink);
        work.put("deps/a", "2");
        work.delete("deps/b");
        let written = work.check_out();
        assert_eq!(work.read("deps/b"), "1");
        assert_eq!(written.in_shared, ["deps/a"]);
        assert_eq!(written.files, ["depstore"]);
        assert_eq!(written.shared[0].instead, Some(Instead::Other));
        work.delete("deps/a");
        assert!(work.check_out().kept.is_empty());
        assert_eq!(work.read("deps/a"), "1");

        // Nor does it get into the cache.
        fs::remove_dir_all(work.at("deps")).unwrap();
        work.put("deps/a", "3");
        let written = work.check_out();
        assert_eq!(written.in_shared, ["deps/a"]);
        assert_eq!(fs::read_dir(&written.shared[0].cache).unwrap().count(), 0);

        // It is written once the path is not shared any more.
        assert!(unshare(&work.store, "deps").unwrap());
        assert!(matches!(
            work.check_out_with(false),
            Err(CheckoutError::Blocked(_))
        ));
        fs::remove_file(work.at("deps")).unwrap();
        work.check_out();
        assert_eq!(work.read("deps/a"), "3");
    }

    #[test]
    fn nothing_is_written_if_the_shared_paths_are_not_known() {
        let work = Work::new();
        work.put("a", "1");
        let bad = br#"{"version":1,"shared":[{"path":"../x"}]}"#;
        for config in [&b"{"[..], bad] {
            work.store.write_aux("shared-paths.json", config).unwrap();
            assert!(work.check_out_with(false).is_err());
            assert!(!there(work.at("a")));
        }
    }

    #[test]
    fn a_shared_path_is_one_that_a_working_directory_can_have() {
        let new = |path: &str| SharedPath::new(path, Vec::new(), SharedMode::Symlink);
        for path in [
            "", "/", "/a", "../a", "a/../b", ".git/a", ".avcs", ".avcs2", " a", "a ",
        ] {
            assert!(new(path).is_err(), "{path:?}");
        }
        assert_eq!(new("a\\b/").unwrap().path, "a/b");

        // Some systems take this for `.git`.
        let work = Work::new();
        work.share("git~1/hooks", &[], SharedMode::Symlink);
        assert_eq!(work.check_out().shared[0].instead, Some(Instead::Other));
        assert!(!there(work.at("git~1")));
    }

    #[test]
    fn two_at_once_do_not_lose_what_the_other_shared() {
        let work = Work::new();
        let names: Vec<String> = (0..8).map(|n| format!("d{n}")).collect();
        std::thread::scope(|s| {
            for name in &names {
                let new = SharedPath::new(name, Vec::new(), SharedMode::Symlink).unwrap();
                s.spawn(|| share(&work.store, new).unwrap());
            }
        });
        let shared = avcs_repo::shared_paths(&work.store).unwrap();
        let mut shared: Vec<String> = shared.into_iter().map(|one| one.path).collect();
        shared.sort();
        assert_eq!(shared, names);

        // What changes nothing is not written.
        let file = work.store.root().join("shared-paths.json");
        let text = fs::read_to_string(&file).unwrap() + " ";
        fs::write(&file, &text).unwrap();
        assert!(!unshare(&work.store, "none").unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn the_order_and_number_of_the_files_does_not_change_the_cache() {
        let work = Work::new();
        work.put("\u{1f600}", "1");
        work.put("\u{ff21}", "2");
        work.share("a", &["\u{1f600}", "\u{ff21}"], SharedMode::Symlink);
        work.share(
            "b",
            &["\u{ff21}", "\u{1f600}", "\u{ff21}"],
            SharedMode::Symlink,
        );
        let shared = work.check_out().shared;
        assert_eq!(shared[0].cache.parent(), shared[1].cache.parent());
    }
}
