//! What is removed because nothing names it, and what stays.

mod common;

use std::time::Duration;

use avcs_objects::{Actor, ActorKind, Operation, OperationKind};
use avcs_repo::{FoldOptions, Writer, fold_view, landed_workspaces, remove_unused};
use avcs_store::ObjectStore;
use serde_json::json;

const NOW: Duration = Duration::ZERO;

#[test]
fn only_what_nothing_names_is_removed() {
    let dir = common::Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    let mut to = Writer::new(&store);
    let mut blob = |text: &[u8]| {
        let oid = to.blob(text).unwrap();
        to.flush().unwrap();
        oid
    };
    let long = |n: u8| -> Vec<u8> { (0..300_000u32).map(|i| (i / 1000) as u8 ^ n).collect() };
    let (base, content) = (blob(b"base"), blob(&long(1)));
    let (by_redaction, by_unknown, by_ref) = (blob(b"redaction"), blob(b"unknown"), blob(b"ref"));
    let evicted = blob(b"evicted");
    let (orphan, long_orphan) = (blob(b"orphan"), blob(&long(2)));

    let actor = Actor::new(ActorKind::Human, "a");
    let mut op = Operation::on_file("s", "i", actor, OperationKind::EditFile, "a");
    op.body.blob_oid = Some(content);
    op.body.base_blob_oid = Some(base.clone());
    op.workspace = Some("w".into());
    to.operation(op).unwrap();
    to.flush().unwrap();
    assert!(to.land("w").unwrap());
    for object in [
        json!({ "type": "redaction", "blobOid": by_redaction }),
        json!({ "type": "novelty", "deep": [{ "er": { (by_unknown.as_str()): 1 } }] }),
    ] {
        store.put(&object.into()).unwrap();
    }
    store.set_ref("mine", &by_ref).unwrap();
    let stub = json!({ "type": "blob", "oid": evicted, "data": "", "encoding": "base64",
        "redacted": true, "undoOid": "undo_1" });
    store.overwrite_at(&evicted, &stub.into()).unwrap();

    let all = store.list_oids(None).unwrap().len();
    let hour = Duration::from_secs(3600);
    let recent = remove_unused(&store, hour, false).unwrap();
    assert!(recent.blobs.is_empty() && recent.recent > 2);
    let found = remove_unused(&store, NOW, true).unwrap();
    assert_eq!(store.list_oids(None).unwrap().len(), all);
    let gone = remove_unused(&store, NOW, false).unwrap();
    assert_eq!(gone, found);
    assert_eq!(store.list_oids(None).unwrap().len(), all - gone.blobs.len());
    // The parts of a long content go with it.
    assert!(gone.blobs.len() > 3);
    for oid in [&orphan, &long_orphan] {
        assert!(gone.blobs.contains(oid) && !store.has(oid).unwrap());
    }
    for oid in [&base, &by_redaction, &by_unknown, &by_ref, &evicted] {
        assert!(store.has(oid).unwrap());
    }
    assert!(landed_workspaces(&store).unwrap().contains("w"));
    let fold = fold_view(&store, "main", &FoldOptions::default()).unwrap();
    let out = common::Dir::new();
    avcs_repo::project(&store, &out.0, &fold.reduction, false).unwrap();
    assert_eq!(std::fs::read(out.0.join("a")).unwrap(), long(1));
    assert!(remove_unused(&store, NOW, false).unwrap().blobs.is_empty());
}

#[test]
fn an_old_content_that_is_written_again_counts_as_new() {
    let dir = common::Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    let long = vec![7; Writer::CHUNK_THRESHOLD + 1];
    let write = |contents: &[&[u8]]| -> Vec<String> {
        let mut to = Writer::new(&store);
        let oids = contents.iter().map(|c| to.blob(c).unwrap()).collect();
        to.flush().unwrap();
        oids
    };
    let oids = write(&[b"again", &long, b"left"]);
    let hour = Duration::from_secs(3600);
    for oid in store.list_oids(None).unwrap() {
        let path = store.root().join("objects").join(&oid[5..7]);
        let path = path.join(format!("{oid}.json"));
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - 2 * hour)
            .unwrap();
    }
    let all = store.list_oids(None).unwrap().len();
    assert_eq!(remove_unused(&store, hour, true).unwrap().blobs.len(), all);
    assert_eq!(write(&[b"again", &long]), oids[..2]);
    let gone = remove_unused(&store, hour, false).unwrap();
    assert_eq!((gone.blobs, gone.recent), (vec![oids[2].clone()], all - 1));
    // The parts of the long one are there, too.
    assert_eq!(store.list_oids(None).unwrap().len(), all - 1);
}

#[test]
fn nothing_is_removed_if_an_object_cannot_be_read() {
    let dir = common::Dir::new();
    let store = ObjectStore::new(&dir.0);
    store.init().unwrap();
    let mut to = Writer::new(&store);
    let orphan = to.blob(b"orphan").unwrap();
    to.flush().unwrap();
    let oid = store.put(&json!({ "type": "novelty" }).into()).unwrap();
    let path = store.root().join("objects").join(&oid[8..10]);
    std::fs::write(path.join(format!("{oid}.json")), b"\xff").unwrap();
    assert!(remove_unused(&store, NOW, false).is_err());
    assert!(store.has(&orphan).unwrap());
}
