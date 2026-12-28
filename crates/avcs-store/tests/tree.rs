//! Folders in the store.

use std::fs;

use avcs_core::{Value, sha256_hex};
use avcs_objects::tree::{
    BuiltTree, CheckedTrees, EntryKind, EntryMode, TreeEntry, TreeError, build_tree, check_tree,
};
use avcs_store::{ObjectStore, StoreError};

fn file(n: usize, content: &str) -> TreeEntry {
    let digest = sha256_hex(content);
    TreeEntry {
        name: format!("f{n}"),
        kind: EntryKind::File,
        oid: format!("blob_{}", &digest[..32]),
        mode: EntryMode::Normal,
        digest,
    }
}

/// Store the records and return how many are new.
fn put(store: &ObjectStore, tree: &BuiltTree) -> usize {
    let (oids, records): (Vec<&String>, Vec<Value>) =
        tree.records.iter().map(|(oid, v)| (oid, v.clone())).unzip();
    let puts = store.put_many(&records).unwrap();
    assert!(puts.iter().map(|put| &put.oid).eq(oids));
    puts.iter().filter(|put| !put.existed).count()
}

#[test]
fn a_change_in_a_large_folder_stores_three_records() {
    let dir = std::env::temp_dir().join(format!("avcs-tree-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let store = ObjectStore::new(&dir).without_fsync();
    store.init().unwrap();
    let mut entries: Vec<TreeEntry> = (0..50_000).map(|n| file(n, "a")).collect();
    let before = build_tree(entries.clone()).unwrap();
    assert_eq!(put(&store, &before), 273);
    entries[7] = file(7, "b");
    let after = build_tree(entries).unwrap();
    assert_eq!(put(&store, &after), 3);
    let mut checked = CheckedTrees::default();
    for packed in [false, true] {
        for tree in [&before, &after] {
            check_tree(&tree.root, &mut checked, |oid| match store.get(oid) {
                Ok(record) => Ok(Some(record)),
                Err(StoreError::NotFound(_)) => Ok(None),
                Err(e) => Err(TreeError::Invalid(e.to_string())),
            })
            .unwrap();
        }
        checked = CheckedTrees::default();
        assert!(store.fsck(false).unwrap().ok());
        assert_eq!(store.pack().unwrap(), if packed { 0 } else { 276 });
    }
    fs::remove_dir_all(&dir).unwrap();
}
