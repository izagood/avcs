//! Which copy of an intent or a session is kept. They count without a signature, too.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use avcs_core::identity::{Keypair, PublicKey, generate_keypair, sign_message};
use avcs_core::{Value, compute_oid, encode_cbor};
use avcs_store::ObjectStore;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-unsigned-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn keypair() -> Keypair {
    generate_keypair().unwrap()
}

fn text(s: &str) -> Value {
    Value::Str(s.into())
}

fn with(mut v: Value, field: &str, value: Value) -> Value {
    let Value::Obj(map) = &mut v else { panic!() };
    map.insert(field.into(), value);
    v
}

fn oid_of(v: &Value) -> String {
    compute_oid(v.str_field("type").unwrap(), v.as_obj().unwrap()).unwrap()
}

/// `v` signed with `key`, where the signature says that it is of `key_id`.
fn signed(v: &Value, key_id: &str, key: &Keypair) -> Value {
    let sig = sign_message(&key.private_key, &oid_of(v)).unwrap();
    with_sig(v, key_id, "ed25519", &sig)
}

fn with_sig(v: &Value, key_id: &str, alg: &str, sig: &str) -> Value {
    let mut of = Value::from_json("{}").unwrap();
    for (field, value) in [("keyId", key_id), ("alg", alg), ("sig", sig)] {
        of = with(of, field, text(value));
    }
    with(v.clone(), "sig", of)
}

/// An intent and a session. Neither names one of the members.
fn bodies() -> [Value; 2] {
    [
        r#"{"type":"intent","title":"t","owner":"human:x"}"#,
        r#"{"type":"session","actor":{"kind":"human","id":"human:x"}}"#,
    ]
    .map(|json| Value::from_json(json).unwrap())
}

/// A store with a trusted root and three members.
struct Governed {
    store: ObjectStore,
    root: Keypair,
    writer: Keypair,
    admin: Keypair,
    reader: Keypair,
    dir: Scratch,
}

impl Governed {
    fn new() -> Self {
        let [root, writer, admin, reader] = [(); 4].map(|()| keypair());
        let dir = Scratch::new();
        let trusted = PublicKey::from_pem(&root.public_key).unwrap();
        let store = ObjectStore::new(&dir.0).with_roots([trusted]);
        store.init().unwrap();
        let g = Self {
            store,
            root,
            writer,
            admin,
            reader,
            dir,
        };
        for (name, key, role) in [
            ("human:w", &g.writer, "proposer"),
            ("human:a", &g.admin, "admin"),
            ("human:r", &g.reader, "reader"),
        ] {
            g.store.put(&g.member(name, key, role)).unwrap();
        }
        g
    }

    fn member(&self, name: &str, key: &Keypair, role: &str) -> Value {
        let mut m = Value::from_json(r#"{"type":"membership","createdAt":"t"}"#).unwrap();
        for (field, value) in [
            ("actorId", name),
            ("publicKey", &key.public_key),
            ("role", role),
        ] {
            m = with(m, field, text(value));
        }
        signed(&m, "r", &self.root)
    }

    fn sig(&self, v: &Value) -> Option<Value> {
        self.store.get(&oid_of(v)).unwrap().get("sig").cloned()
    }

    /// Copies that do not count for more than one without a signature.
    fn others(&self, body: &Value) -> Vec<Value> {
        let unknown = keypair();
        let (key, pem) = (&self.writer, &self.writer.public_key);
        let right = sign_message(&key.private_key, &oid_of(body)).unwrap();
        vec![
            body.clone(),
            with_sig(body, pem, "ed25519", "AAAA"),
            // Another key than the one that it says.
            signed(body, pem, &unknown),
            signed(body, "human:w", &unknown),
            signed(body, "human:a", key),
            signed(body, "human:nobody", key),
            signed(body, &unknown.public_key, &unknown),
            // Not written in the one way.
            with_sig(body, pem, "ed25519", &format!("{right}\n")),
            with_sig(body, "human:w", "ed25519", &format!("{right}\n")),
            with_sig(body, pem, "other", &right),
            signed(body, &pem.replace('\n', "\r\n"), key),
            // This member may only read.
            signed(body, &self.reader.public_key, &self.reader),
            signed(body, "human:r", &self.reader),
        ]
    }
}

type Write = fn(&ObjectStore, &[Value]);
const WRITERS: [Write; 3] = [
    |s, copies| {
        for copy in copies {
            s.put(copy).unwrap();
        }
    },
    |s, copies| _ = s.put_many(copies).unwrap(),
    |s, copies| {
        let mut batch = s.batch();
        for copy in copies {
            batch.put(copy).unwrap();
        }
        batch.commit().unwrap();
    },
];

#[test]
fn the_copy_that_a_member_who_may_write_signed_is_kept() {
    let g = Governed::new();
    let mut n = 0;
    for body in bodies() {
        for key_id in [g.writer.public_key.as_str(), "human:w"] {
            for at in 0..g.others(&body).len() {
                for (right_first, pack) in
                    [(false, false), (false, true), (true, false), (true, true)]
                {
                    // Each time another object, in the same store.
                    n += 1;
                    let body = with(body.clone(), "n", Value::from_serialize(&n).unwrap());
                    let other = g.others(&body).swap_remove(at);
                    let right = signed(&body, key_id, &g.writer);
                    let write = WRITERS[n as usize % WRITERS.len()];
                    let (first, second) = match right_first {
                        true => (&right, &other),
                        false => (&other, &right),
                    };
                    write(&g.store, std::slice::from_ref(first));
                    if pack {
                        g.store.pack().unwrap();
                    }
                    write(&g.store, std::slice::from_ref(second));
                    let case = format!("{body:?} {key_id} {at} {right_first} {pack}");
                    assert_eq!(g.sig(&body).as_ref(), right.get("sig"), "{case}");
                    // Both at once.
                    let body = with(body, "both", Value::Bool(true));
                    let right = signed(&body, key_id, &g.writer);
                    let mut both = [g.others(&body).swap_remove(at), right.clone()];
                    if right_first {
                        both.reverse();
                    }
                    write(&g.store, &both);
                    assert_eq!(g.sig(&body).as_ref(), right.get("sig"), "{case}");
                }
            }
        }
    }
    g.store.pack().unwrap();
    assert!(g.store.fsck(false).unwrap().ok());
}

#[test]
fn an_intent_that_says_who_put_it_in_is_checked_with_that_key() {
    let g = Governed::new();
    let [intent, session] = bodies();
    let pem = &g.writer.public_key;
    let by_writer = with(intent.clone(), "by", text(pem));
    // The key id does not matter then.
    let right = signed(&by_writer, "any", &g.writer);
    g.store.put(&signed(&by_writer, pem, &g.admin)).unwrap();
    g.store.put(&right).unwrap();
    assert_eq!(g.sig(&by_writer).as_ref(), right.get("sig"));

    // One that cannot be the key is not as if there was none.
    for by in [
        Value::Null,
        text("human:w"),
        Value::from_serialize(&1).unwrap(),
    ] {
        let body = with(intent.clone(), "by", by);
        let first = signed(&body, "x", &keypair());
        g.store.put(&first).unwrap();
        g.store.put(&signed(&body, pem, &g.writer)).unwrap();
        assert_eq!(g.sig(&body).as_ref(), first.get("sig"));
    }
    // For a session it is a field like any other.
    let body = with(session, "by", text("human:a"));
    let right = signed(&body, pem, &g.writer);
    g.store.put(&signed(&body, "x", &keypair())).unwrap();
    g.store.put(&right).unwrap();
    assert_eq!(g.sig(&body).as_ref(), right.get("sig"));
}

#[test]
fn of_two_right_copies_the_first_stays() {
    let g = Governed::new();
    for body in bodies() {
        let first = signed(&body, &g.writer.public_key, &g.writer);
        g.store.put(&first).unwrap();
        for second in [
            signed(&body, "human:w", &g.writer),
            signed(&body, "human:a", &g.admin),
            signed(&body, &g.admin.public_key, &g.admin),
        ] {
            assert!(!g.store.put_one(&second).unwrap().replaced);
            assert_eq!(g.sig(&body).as_ref(), first.get("sig"));
        }
    }
}

#[test]
fn a_copy_of_who_becomes_a_member_with_it_is_kept() {
    for write in &WRITERS[1..] {
        for body in bodies() {
            let g = Governed::new();
            let new = keypair();
            let right = signed(&body, &new.public_key, &new);
            let unknown = keypair();
            let other = signed(&body, &unknown.public_key, &unknown);
            let member = g.member("human:n", &new, "proposer");
            write(&g.store, &[other, right.clone(), member]);
            assert_eq!(g.sig(&body).as_ref(), right.get("sig"));
        }
    }
}

#[test]
fn without_members_the_key_in_the_copy_tells_whether_it_is_right() {
    for body in bodies() {
        let dir = Scratch::new();
        let store = ObjectStore::new(&dir.0);
        store.init().unwrap();
        let key = keypair();
        let sig = || store.get(&oid_of(&body)).unwrap().get("sig").cloned();
        let wrong = signed(&body, &key.public_key, &keypair());
        let right = signed(&body, &key.public_key, &key);
        // Stored as before while there is no other.
        assert!(!store.put_one(&body).unwrap().existed);
        assert_eq!(sig(), None);
        for (copy, kept) in [
            (&wrong, &wrong),
            (&body, &wrong),
            (&right, &right),
            (&wrong, &right),
            (&body, &right),
        ] {
            store.put(copy).unwrap();
            assert_eq!(sig().as_ref(), kept.get("sig"));
        }
    }
}

#[test]
fn a_copy_with_a_name_stays_until_it_can_be_checked() {
    for body in bodies() {
        let g = Governed::new();
        let rootless = ObjectStore::new(&g.dir.0);
        let right = signed(&body, "human:w", &g.writer);
        let unknown = keypair();
        let other = signed(&body, &unknown.public_key, &unknown);
        rootless.put(&body).unwrap();
        for copy in [&right, &other, &body] {
            rootless.put(copy).unwrap();
            assert_eq!(g.sig(&body).as_ref(), right.get("sig"));
        }
        // With the members, a wrong one gives way.
        let body = with(body, "n", Value::Null);
        let wrong = signed(&body, "human:w", &unknown);
        rootless.put(&wrong).unwrap();
        let right = signed(&body, "human:w", &g.writer);
        g.store.put(&right).unwrap();
        assert_eq!(g.sig(&body).as_ref(), right.get("sig"));
    }
}

#[test]
fn one_without_a_signature_is_as_good_as_before() {
    let g = Governed::new();
    for body in bodies() {
        let oid = oid_of(&body);
        let put = g.store.put_one(&body).unwrap();
        assert!(!put.existed && !put.replaced && !put.unreadable);
        let again = g.store.put_one(&body).unwrap();
        assert!(again.existed && !again.replaced);
        // A copy that is damaged is written again, though nobody signed the new one.
        let hex = oid.split_once('_').unwrap().1;
        let shard = g.dir.0.join(".avcs/objects").join(&hex[..2]);
        let file = shard.join(format!("{oid}.json"));
        fs::write(&file, [0xff]).unwrap();
        assert!(g.store.put_one(&body).unwrap().replaced);
        assert_eq!(g.sig(&body), None);
        // And the one in a pack is good enough for the store to be used.
        g.store.pack().unwrap();
        fs::write(&file, [0xff]).unwrap();
        let done = g.store.compare_copies().unwrap();
        assert!(done.lost.is_empty() && done.undecided.is_empty());
        assert_eq!(done.replaced, 1);
        assert_eq!(g.sig(&body), None);
        _ = g.store.remove_leftovers(Duration::ZERO).unwrap();
        assert!(g.store.fsck(false).unwrap().ok());
    }
}

#[test]
fn a_copy_signed_with_a_revoked_key_gives_way_only_to_that_of_a_member() {
    // Whether the member has another key by now.
    for (has_new, by_name) in [(false, false), (false, true), (true, false), (true, true)] {
        for body in bodies() {
            let g = Governed::new();
            let key_id = match by_name {
                true => "human:w",
                false => g.writer.public_key.as_str(),
            };
            let old = signed(&body, key_id, &g.writer);
            g.store.put(&old).unwrap();
            let revoked = g.member("human:w", &g.writer, "proposer");
            let Value::Obj(mut revoked) = with(revoked, "revokedAt", text("t")) else {
                panic!()
            };
            revoked.remove("sig");
            let revoked = signed(&Value::Obj(revoked), "r", &g.root);
            g.store.put(&revoked).unwrap();
            let new = keypair();
            if has_new {
                let member = g.member("human:w", &new, "proposer");
                g.store.put(&member).unwrap();
            }
            let unknown = keypair();
            for pack in [false, true] {
                for other in [
                    body.clone(),
                    signed(&body, &unknown.public_key, &unknown),
                    signed(&body, "human:nobody", &unknown),
                    signed(&body, "human:w", &unknown),
                ] {
                    assert!(!g.store.put_one(&other).unwrap().replaced);
                    let case = format!("{has_new} {by_name} {pack}");
                    assert_eq!(g.sig(&body).as_ref(), old.get("sig"), "{case}");
                }
                g.store.pack().unwrap();
            }
            let right = match has_new {
                true => signed(&body, "human:w", &new),
                false => signed(&body, "human:a", &g.admin),
            };
            assert!(g.store.put_one(&right).unwrap().replaced);
            assert_eq!(g.sig(&body).as_ref(), right.get("sig"));
        }
    }
}

#[test]
fn a_revoked_key_that_could_only_read_is_as_good_as_a_wrong_one() {
    let g = Governed::new();
    for body in bodies() {
        let old = signed(&body, "human:r", &g.reader);
        g.store.put(&old).unwrap();
    }
    let Value::Obj(mut revoked) = g.member("human:r", &g.reader, "reader") else {
        panic!()
    };
    revoked.remove("sig");
    revoked.insert("revokedAt".into(), text("t"));
    g.store
        .put(&signed(&Value::Obj(revoked), "r", &g.root))
        .unwrap();
    g.store
        .put(&g.member("human:r", &keypair(), "reader"))
        .unwrap();
    for body in bodies() {
        let unknown = keypair();
        let other = signed(&body, &unknown.public_key, &unknown);
        assert!(g.store.put_one(&other).unwrap().replaced);
    }
}

/// How an object is stored.
fn as_stored(v: &Value) -> (String, Vec<u8>) {
    let oid = oid_of(v);
    let raw = encode_cbor(&with(v.clone(), "oid", text(&oid))).unwrap();
    (oid, raw)
}

/// The bytes of an object that can still be read, but are not what they were.
fn spoiled(raw: &[u8]) -> Vec<u8> {
    let mut raw = raw.to_vec();
    let at = raw.windows(5).position(|w| w == b"\x64type").unwrap();
    raw[at + 1] ^= 1;
    raw
}

/// Write a pack with these objects and its index, and give their path without the extension.
fn write_pack(store: &ObjectStore, n: usize, objects: &[(String, Vec<u8>)]) -> PathBuf {
    let (mut index, mut data) = (String::new(), Vec::new());
    for (oid, raw) in objects {
        index.push_str(&format!("{oid} {} {}\n", data.len(), raw.len()));
        data.extend(raw);
    }
    let base = store.root().join(format!("packs/pack-{n}"));
    fs::create_dir_all(base.parent().unwrap()).unwrap();
    fs::write(base.with_extension("pack"), data).unwrap();
    fs::write(base.with_extension("idx"), index).unwrap();
    base
}

fn note(n: i64) -> Value {
    let note = Value::from_json(r#"{"type":"note"}"#).unwrap();
    with(note, "n", Value::from_serialize(&n).unwrap())
}

fn loose_file(store: &ObjectStore, oid: &str) -> PathBuf {
    let hex = oid.rsplit_once('_').unwrap().1;
    let shard = store.root().join("objects").join(&hex[..2]);
    fs::create_dir_all(&shard).unwrap();
    shard.join(format!("{oid}.json"))
}

impl Governed {
    /// The same store, read anew: with the root, and without it.
    fn opened(&self) -> [ObjectStore; 2] {
        let trusted = PublicKey::from_pem(&self.root.public_key).unwrap();
        [
            ObjectStore::new(&self.dir.0).with_roots([trusted]),
            ObjectStore::new(&self.dir.0),
        ]
    }
}

#[test]
fn what_a_pack_with_a_damaged_index_has_counts_without_a_signature() {
    for body in bodies() {
        for rooted in [true, false] {
            let g = Governed::new();
            let unknown = keypair();
            let copy = signed(&body, &unknown.public_key, &unknown);
            write_pack(&g.store, 0, &[as_stored(&body)]);
            // The first object is not what it was, and the index does not name the last.
            let (first, last) = (as_stored(&note(1)), as_stored(&note(2)));
            let of_first = (first.0, spoiled(&first.1));
            let base = write_pack(&g.store, 1, &[of_first, as_stored(&copy), last]);
            let index = fs::read_to_string(base.with_extension("idx")).unwrap();
            let end = index[..index.len() - 1].rfind('\n').unwrap() + 1;
            fs::write(base.with_extension("idx"), &index[end..]).unwrap();
            let store = &g.opened()[usize::from(!rooted)];
            let found = store.get(&oid_of(&body)).unwrap();
            assert_eq!(found.get("sig"), copy.get("sig"), "{rooted}");
        }
    }
}

#[test]
fn a_store_without_roots_can_be_used_though_a_copy_is_damaged() {
    for body in bodies() {
        let g = Governed::new();
        let (oid, raw) = as_stored(&body);
        write_pack(&g.store, 0, &[(oid.clone(), raw.clone())]);
        // The bytes of the copy in this pack are gone, and only the index names it.
        let base = write_pack(&g.store, 1, &[as_stored(&note(1)), (oid.clone(), raw)]);
        let file = base.with_extension("pack");
        let data = fs::read(&file).unwrap();
        fs::write(&file, &data[..as_stored(&note(1)).1.len()]).unwrap();
        for store in g.opened() {
            let done = store.compare_copies().unwrap();
            assert!(
                done.lost.is_empty() && done.undecided.is_empty(),
                "{done:?}"
            );
            assert_eq!(store.get(&oid).unwrap().get("sig"), None);
        }
    }
}

#[test]
fn what_is_left_of_a_damaged_pack_is_taken_without_a_signature() {
    for body in bodies() {
        // Whether the index is sound, and whether the copy is not in the pack any more.
        for (sound, is_elsewhere) in [(true, false), (true, true), (false, false)] {
            let g = Governed::new();
            let (oid, raw) = as_stored(&body);
            let first = as_stored(&note(1));
            let start = first.1.len();
            let base = write_pack(&g.store, 0, &[first, (oid.clone(), raw.clone())]);
            let file = base.with_extension("pack");
            let mut data = fs::read(&file).unwrap();
            if is_elsewhere {
                // It is gone from the pack, and there is another copy without a signature.
                data[start..].fill(0xff);
                fs::write(loose_file(&g.store, &oid), &raw).unwrap();
            } else {
                // What comes before it cannot be read, so only the index tells where it is.
                data[..start].fill(0xff);
                let (first, raw) = as_stored(&note(1));
                fs::write(loose_file(&g.store, &first), raw).unwrap();
            }
            fs::write(&file, &data).unwrap();
            let mut give_up = Vec::new();
            if !sound {
                let file = base.with_extension("idx");
                let index = fs::read_to_string(&file).unwrap();
                fs::write(&file, index + "x").unwrap();
                give_up.push("pack-0.idx".to_owned());
            }
            let [store, rootless] = g.opened();
            for store in [&store, &rootless] {
                assert_eq!(store.get(&oid).unwrap().get("sig"), None);
            }
            let done = store.salvage(&give_up).unwrap();
            assert!(done.is_complete(), "{sound} {is_elsewhere} {done:?}");
            assert_eq!(done.set_aside.len(), 2);
            for store in g.opened() {
                assert_eq!(store.get(&oid).unwrap().get("sig"), None);
                assert!(!store.fsck(false).unwrap().is_damaged());
            }
        }
    }
}

#[test]
fn a_pack_without_an_index_is_set_aside_if_the_store_has_as_good_a_copy() {
    for body in bodies() {
        let unknown = keypair();
        let copy = signed(&body, &unknown.public_key, &unknown);
        let (oid, raw) = as_stored(&body);
        // What is in the pack, and what the store has: a damaged copy, and one that is no better.
        for (packed, here) in [(spoiled(&raw), &body), (raw, &copy)] {
            let g = Governed::new();
            g.store.put(here).unwrap();
            let base = write_pack(&g.store, 0, &[(oid.clone(), packed)]);
            fs::remove_file(base.with_extension("idx")).unwrap();
            let [store, _] = g.opened();
            assert!(store.fsck(false).unwrap().ok());
            let done = store.remove_leftovers(Duration::ZERO).unwrap();
            assert_eq!((done.removed, done.undecided), (1, 0));
            assert_eq!(g.sig(&body).as_ref(), here.get("sig"));
        }
        // One that may be better is not.
        let g = Governed::new();
        g.store.put(&body).unwrap();
        let base = write_pack(&g.store, 0, &[as_stored(&copy)]);
        fs::remove_file(base.with_extension("idx")).unwrap();
        let [store, _] = g.opened();
        assert!(!store.fsck(false).unwrap().ok());
        assert_eq!(store.remove_leftovers(Duration::ZERO).unwrap().removed, 0);
    }
}

#[test]
fn a_damaged_copy_gives_way_to_one_in_a_pack_that_nobody_can_confirm() {
    for body in bodies() {
        let g = Governed::new();
        let unknown = keypair();
        let copy = signed(&body, &unknown.public_key, &unknown);
        g.store.put(&copy).unwrap();
        g.store.pack().unwrap();
        let (oid, raw) = as_stored(&body);
        let file = loose_file(&g.store, &oid);
        fs::write(&file, spoiled(&raw)).unwrap();
        let [store, _] = g.opened();
        _ = store.remove_leftovers(Duration::ZERO).unwrap();
        assert!(!file.exists());
        assert_eq!(store.get(&oid).unwrap().get("sig"), copy.get("sig"));
        assert!(store.fsck(false).unwrap().ok());
    }
}
