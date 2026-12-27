//! What a process does that ends while its threads still work. It gets no lock afterwards, so this is
//! a program of its own.

use std::fs;

use avcs_store::lock::{LockOptions, acquire, release_and_end};

#[test]
fn a_process_that_ends_gives_up_just_its_own_lock() {
    let dir = std::env::temp_dir().join(format!("avcs-rs-ending-{}", std::process::id()));
    let (here, there) = (dir.join("here"), dir.join("there"));
    let opts = LockOptions::default();
    let mine = acquire(&here, "a", &opts).unwrap();
    let another = acquire(&here, "b", &opts).unwrap();
    // This one changed hands.
    let lost = acquire(&there, "a", &opts).unwrap();
    fs::write(there.join("a.lock/owner"), "1:1:1").unwrap();

    release_and_end("a");
    assert!(!here.join("a.lock").exists());
    assert!(another.is_held());
    assert!(there.join("a.lock/owner").exists());

    // Somebody else takes it, and the thread that had it does not know.
    fs::create_dir(here.join("a.lock")).unwrap();
    fs::write(here.join("a.lock/owner"), "2:2:2").unwrap();
    drop((mine, another, lost));
    assert!(here.join("a.lock/owner").exists());
    fs::remove_dir_all(dir).unwrap();
}
