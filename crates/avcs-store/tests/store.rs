//! The store on its own; agreement with the TypeScript store is tested in `test/cross`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use avcs_core::identity::{Keypair, PublicKey};
use avcs_core::{Value, base64, compute_oid, identity};
use avcs_objects::AnyObject;
use avcs_store::keystore::{KeyFile, Keystore};
use avcs_store::lock::{LockOptions, acquire};
use avcs_store::membership::{Admins, Governance, Roster};
use avcs_store::redaction::{Redactions, apply_redactions, redacted_stub};
use avcs_store::{
    Leftovers, Listed, ObjectStore, PackLimit, Put, StoreError, find_repo_root, resolve_store_dir,
};

/// A scratch directory removed at the end of the test.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-rs-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn store(&self) -> ObjectStore {
        let s = ObjectStore::new(&self.0);
        s.init().unwrap();
        s
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn obj(json: &str) -> Value {
    Value::from_json(json).unwrap()
}

fn op(n: u32) -> Value {
    obj(&format!(r#"{{"type":"operation","lamport":{n}}}"#))
}

fn files_under(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| if p.is_dir() { files_under(&p) } else { 1 })
        .sum()
}

#[test]
fn put_is_idempotent_and_ignores_a_forged_oid() {
    let t = Scratch::new();
    let s = t.store();
    let oid = s.put(&op(1)).unwrap();
    let forged = obj(r#"{"type":"operation","lamport":1,"oid":"operation_forged"}"#);
    assert_eq!(s.put(&forged).unwrap(), oid);
    assert_eq!(s.read_obj_log().unwrap(), std::slice::from_ref(&oid));
    assert_eq!(s.get(&oid).unwrap().str_field("oid"), Some(oid.as_str()));
    assert!(matches!(
        s.get("operation_00"),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn a_store_that_does_not_wait_for_the_disk_stores_the_same() {
    let written = [false, true].map(|without| {
        let t = Scratch::new();
        let s = match without {
            true => t.store().without_fsync(),
            false => t.store(),
        };
        let many: Vec<Value> = (0..200).map(op).collect();
        s.put_many(&many).unwrap();
        let oid = s.put(&op(200)).unwrap();
        s.set_ref("main", &oid).unwrap();
        // Read as anybody else would.
        let s = ObjectStore::new(&t.0);
        let log = s.read_obj_log().unwrap();
        let objects: Vec<Value> = log.iter().map(|oid| s.get(oid).unwrap()).collect();
        assert_eq!(objects.len(), 201);
        (log, objects, s.get_ref("main").unwrap())
    });
    assert_eq!(written[0], written[1]);
}

#[test]
fn the_gate_leaves_nothing_behind() {
    let t = Scratch::new();
    let s = t.store();
    let bad = obj(r#"{"type":"note","n":1.5}"#);
    assert!(s.put(&bad).is_err());
    assert!(s.put_many(&[op(1), bad]).is_err());
    assert!(s.put(&obj(r#"{"no":"type"}"#)).is_err());
    assert_eq!(files_under(&s.root().join("objects")), 0);
}

#[test]
fn oids_and_types_cannot_escape_the_store() {
    let t = Scratch::new();
    let s = t.store();
    for bad in [
        "../x",
        "blob_../../x",
        "a/b",
        "a\\b",
        "",
        ".",
        "blob_..",
        "x_a\0b",
    ] {
        let stub = obj(r#"{"type":"blob"}"#);
        assert!(
            matches!(s.overwrite_at(bad, &stub), Err(StoreError::InvalidOid(_))),
            "{bad:?}"
        );
        assert!(s.get(bad).is_err(), "{bad:?}");
        assert!(s.delete_object(bad).is_err(), "{bad:?}");
    }
    assert!(s.put(&obj(r#"{"type":"../../../x"}"#)).is_err());
    assert!(s.write_aux("../x", b"").is_err());
    assert!(s.write_aux("/x", b"").is_err());
    s.write_aux("cache/snap", b"1").unwrap();
    assert_eq!(s.read_aux("cache/snap").unwrap().unwrap(), b"1");
}

const BAD_TYPES: [&str; 20] = [
    "",
    " ",
    "a b",
    " a",
    "a ",
    "A",
    "a.b",
    ".",
    "..",
    "../a",
    "../../a",
    "a/b",
    "/a",
    "a\\b",
    "a:b",
    "a\nb",
    "a\rb",
    "a\tb",
    "a\0b",
    "a\u{2028}b",
];

/// Every file under `dir` with its content.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => {
                out.push((path.clone(), Vec::new()));
                out.extend(snapshot(&path));
            }
            false => out.push((path.clone(), fs::read(&path).unwrap())),
        }
    }
    out.sort();
    out
}

#[test]
fn an_object_type_has_a_fixed_form_however_it_is_stored() {
    let t = Scratch::new();
    let stores = ["one", "two"].map(|name| {
        let s = ObjectStore::new(t.0.join(name));
        s.init().unwrap();
        s.put(&op(1)).unwrap();
        s
    });
    let s = &stores[0];
    let long = "a".repeat(65);
    let before = snapshot(&t.0);
    for kind in BAD_TYPES.into_iter().chain([long.as_str()]) {
        let mut bad = op(7);
        let Value::Obj(m) = &mut bad else { panic!() };
        m.insert("type".into(), kind.into());
        let refused = |r: Result<(), StoreError>| matches!(r, Err(StoreError::Invalid(_)));
        assert!(refused(s.put(&bad).map(drop)), "{kind:?}");
        assert!(refused(s.put_one(&bad).map(drop)), "{kind:?}");
        assert!(
            refused(s.put_many(&[op(8), bad.clone()]).map(drop)),
            "{kind:?}"
        );
        let mut batch = s.batch();
        batch.put(&op(8)).unwrap();
        assert!(refused(batch.put(&bad).map(drop)), "{kind:?}");
    }
    assert_eq!(snapshot(&t.0), before);

    for kind in avcs_objects::ObjectType::KNOWN {
        let v = obj(&format!(r#"{{"type":"{}","n":1}}"#, kind.as_str()));
        let oid = s.put(&v).unwrap();
        assert!(s.list_oids(Some(kind.as_str())).unwrap().contains(&oid));
    }
    // One type is not another one that it starts with.
    let other = s.put(&obj(r#"{"type":"operation_x-1"}"#)).unwrap();
    assert!(!s.list_oids(Some("operation")).unwrap().contains(&other));
    assert_eq!(s.list_oids(Some("operation_x-1")).unwrap(), [other]);
    assert!(s.fsck(false).unwrap().ok());
}

#[test]
fn nothing_outside_the_store_is_read_or_changed_by_oid() {
    let t = Scratch::new();
    let s = t.store();
    let oid = s.put(&op(1)).unwrap();
    let bytes = fs::read(object_file(&s, &oid)).unwrap();
    // Where a path made of these names would lead.
    let hex = oid.split_once('_').unwrap().1;
    for dir in ["", "objects", "objects/a", "objects/..", "x"] {
        fs::create_dir_all(s.root().join(dir)).unwrap();
        for name in ["x", "a_x", &format!("a_{hex}")] {
            fs::write(s.root().join(dir).join(format!("{name}.json")), &bytes).unwrap();
        }
    }
    let before = snapshot(&t.0);
    let up = [
        "../x",
        "../../x",
        "a_../../x",
        "a_../x",
        "../x/x",
        "..\\x",
        "C:x",
    ]
    .map(str::to_owned);
    let mut names = up.to_vec();
    names.push(s.root().join("x").to_str().unwrap().to_owned());
    names.extend(BAD_TYPES.map(|kind| format!("{kind}/../../a_{hex}")));
    names.extend(BAD_TYPES[1..].iter().map(|kind| format!("{kind}_{hex}")));
    names.push("a".repeat(5000));
    for bad in &names {
        let refused = |r: Result<(), StoreError>| matches!(r, Err(StoreError::InvalidOid(_)));
        assert!(refused(s.get(bad).map(drop)), "{bad:?}");
        assert!(refused(s.has(bad).map(drop)), "{bad:?}");
        assert!(refused(s.batch().get(bad).map(drop)), "{bad:?}");
        assert!(refused(s.batch().has(bad).map(drop)), "{bad:?}");
        assert!(refused(s.delete_object(bad)), "{bad:?}");
        assert!(refused(s.overwrite_at(bad, &op(1))), "{bad:?}");
        assert!(refused(s.append_entity_index("k", bad)), "{bad:?}");
        let mut named = op(1);
        let Value::Obj(m) = &mut named else { panic!() };
        m.insert("oid".into(), bad.as_str().into());
        assert!(
            refused(s.append_op_log_records(&[named]).map(drop)),
            "{bad:?}"
        );
        let mut batch = s.batch();
        batch.put(&op(2)).unwrap();
        batch.append_entity_index("k", bad);
        assert!(refused(batch.commit().map(drop)), "{bad:?}");
    }
    assert_eq!(snapshot(&t.0), before);
}

#[test]
fn files_that_are_not_objects_do_not_get_in_the_way() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &admin, REVOKED, Some(&g.root));
    let kept = s.put(&op(1)).unwrap();
    let mut oids = s.list_oids(None).unwrap();
    let hex = "0123456789abcdef0123456789abcdef";
    let strays = [
        format!("01/a b_{hex}"),
        format!("01/a\nb_{hex}"),
        format!("01/A_{hex}"),
        "01/a_1".to_owned(),
        // Not where an object of this name belongs.
        format!("02/membership_{hex}"),
        format!("02/operation_{hex}"),
        format!("redaction_{hex}"),
        format!("01/a/b_{hex}"),
    ];
    for stray in &strays {
        let file = s.objects_file(stray);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, br#"{"type":"a"}"#).unwrap();
    }
    fs::remove_file(s.root().join("objlog")).unwrap();
    for packed in [false, true] {
        let r = s.fsck(true).unwrap();
        // What is named by an oid but holds no such record may be what is left of an object.
        assert_eq!((r.corrupt.len(), r.foreign.count), (5, strays.len() - 5));
        let found = r.corrupt.into_iter().chain(r.foreign.first);
        let mut found: Vec<String> = found.map(|c| c.oid).collect();
        found.sort();
        let mut expected = strays.to_vec();
        expected.sort();
        assert_eq!(found, expected);
        assert!(r.ops_missing_from_log.is_empty() && r.objects_missing_from_log.is_empty());
        let mut now = s.list_oids(None).unwrap();
        now.sort();
        oids.sort();
        assert_eq!(now, oids);
        let mut logged = s.read_obj_log().unwrap();
        logged.sort();
        assert_eq!(logged, oids);
        assert!(s.list(None).unwrap().all(|v| v.is_ok()));
        assert!(s.get(&kept).is_ok() && s.get(&revoked).is_ok());
        let r = g.apply();
        assert!(r.admins.is_empty() && r.admins.unverified.is_empty());
        _ = s.remove_leftovers(Duration::ZERO).unwrap();
        if !packed {
            assert_eq!(s.pack().unwrap(), oids.len() - 1, "all but the blob");
        }
    }
}

/// Records that another implementation may store and this one does not, with what they are stored as.
fn foreign_records() -> Vec<(String, Vec<u8>)> {
    let encoded = |kind: &str, mut m: avcs_core::value::Map| {
        let oid = compute_oid(kind, &m).unwrap();
        m.insert("oid".into(), oid.as_str().into());
        (oid, avcs_core::encode_cbor(&Value::Obj(m)).unwrap())
    };
    let map = |json: &str| obj(json).as_obj().unwrap().clone();
    let mut records = vec![encoded("A", map(r#"{"type":"A"}"#))];
    for kind in ["membership", "operation"] {
        records.push(encoded(kind, map(&format!(r#"{{"type":["{kind}"]}}"#))));
        // One field more than was hashed, which nests deeper than anything can that is decoded.
        let (oid, mut raw) = encoded(kind, map(&format!(r#"{{"type":"{kind}"}}"#)));
        assert_eq!(raw[0], 0xa2);
        raw[0] += 1;
        raw.extend([0x61, b'z']);
        raw.extend([0x81; 300]);
        raw.push(1);
        records.push((oid, raw));
    }
    records
}

#[test]
fn an_object_can_be_stored_if_it_can_be_read() {
    let t = Scratch::new();
    let s = t.store();
    // Each of these maps weighs 752 bytes, and the rest of the object less than 2000.
    let most = (avcs_core::MAX_WEIGHT - 2000) / 752;
    let of = |n: usize| {
        let mut v = op(1);
        let Value::Obj(m) = &mut v else { panic!() };
        m.insert("n".into(), Value::Arr(vec![obj(r#"{"":0}"#); n]));
        v
    };
    let oid = s.put(&of(most)).unwrap();
    assert!(s.get(&oid).is_ok());
    s.pack().unwrap();
    assert!(s.get(&oid).is_ok() && s.fsck(false).unwrap().ok());
    let refused = s.put(&of(most + 3));
    let too_large = StoreError::Core(avcs_core::CoreError::TooLarge);
    assert_eq!(refused.unwrap_err().to_string(), too_large.to_string());
    assert_eq!(s.list_oids(None).unwrap(), [oid]);
    // However long, a text is no reason to refuse.
    let mut long = op(2);
    let Value::Obj(m) = &mut long else { panic!() };
    m.insert("s".into(), "x".repeat(avcs_core::MAX_WEIGHT + 1).into());
    assert!(s.get(&s.put(&long).unwrap()).is_ok());
}

/// The object `body` as it is stored, with more in it than is read, in either form. `signer` signs
/// it, and `in_sig` tells whether the rest is next to that.
fn heavy_records(body: &str, signer: Option<&Keypair>, in_sig: bool) -> [(String, Vec<u8>); 2] {
    // Each of these maps weighs 752 bytes.
    let heavy = Value::Arr(vec![obj(r#"{"":0}"#); avcs_core::MAX_WEIGHT / 752]);
    let mut v = obj(body);
    let kind = v.str_field("type").unwrap().to_owned();
    let Value::Obj(m) = &mut v else { panic!() };
    if !in_sig {
        m.insert("n".into(), heavy.clone());
    }
    let oid = compute_oid(&kind, m).unwrap();
    m.insert("oid".into(), oid.as_str().into());
    if let Some(key) = signer {
        let sig = identity::sign_message(&key.private_key, &oid).unwrap();
        let mut sig = obj(&format!(r#"{{"keyId":"k","alg":"ed25519","sig":"{sig}"}}"#));
        if let (Value::Obj(sig), true) = (&mut sig, in_sig) {
            sig.insert("a".into(), heavy);
        }
        m.insert("sig".into(), sig);
    }
    let cbor = avcs_core::encode_cbor(&v).unwrap();
    [(oid.clone(), cbor), (oid, serde_json::to_vec(&v).unwrap())]
}

#[test]
fn what_is_too_heavy_to_read_is_told_and_stops_only_if_a_root_signed_it() {
    let other = keypair();
    // By whom, whether that is next to the signature, whether the store may be used.
    let cases = [
        (None, false, true),
        (Some(false), false, true),
        (Some(false), true, true),
        (Some(true), true, true),
        (Some(true), false, false),
    ];
    let other = &other;
    let check =
        &|(by_root, in_sig, usable): (Option<bool>, bool, bool), form: usize, packed: bool| {
            let case = format!("{by_root:?} {in_sig} {form} {packed}");
            let g = Governed::new();
            g.member("human:a", &keypair(), ADMIN, Some(&g.root));
            let signer = by_root.map(|by_root| if by_root { &g.root } else { other });
            let records = ["membership", "operation"].map(|kind| {
                let body = format!(r#"{{"type":"{kind}","actorId":"human:x","role":"admin"}}"#);
                heavy_records(&body, signer, in_sig)[form].clone()
            });
            for (oid, raw) in &records {
                let file = object_file(&g.store, oid);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, raw).unwrap();
            }
            if packed {
                g.store.pack().unwrap();
            }
            let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
            let s = ObjectStore::new(&g._dir.0).with_roots([trusted]);
            assert!(s.compare_copies().unwrap().lost.is_empty(), "{case}");
            assert_eq!(Admins::load(&s).is_ok(), usable, "{case}");
            let r = s.fsck(true).unwrap();
            assert_eq!(r.is_damaged(), !usable, "{case}: {r:?}");
            let told: Vec<_> = r.corrupt.iter().chain(&r.foreign.first).collect();
            for (oid, _) in &records {
                let told = told.iter().find(|c| c.oid == *oid);
                assert_eq!(s.get(oid).is_ok(), in_sig, "{case}");
                assert_eq!(told.is_none(), in_sig, "{case}");
                assert_eq!(s.unread(oid).unwrap().is_none(), in_sig, "{case}");
                let reason = told.map(|c| c.reason.as_str());
                assert!(reason.is_none_or(|r| r == "takes too much memory to read"));
            }
        };
    std::thread::scope(|scope| {
        for case in cases {
            for (form, packed) in [(0, false), (0, true), (1, false), (1, true)] {
                scope.spawn(move || check(case, form, packed));
            }
        }
    });
}

/// `v`, a signed object, as it is stored in either form, with more in its signature than is read.
/// The part `name` leaves so much room, not counting the other parts.
fn with_heavy_signature(v: &Value, name: &str, spare: usize) -> [Vec<u8>; 2] {
    let Value::Obj(mut m) = v.clone() else {
        panic!()
    };
    let kind = v.str_field("type").unwrap();
    m.insert("oid".into(), compute_oid(kind, &m).unwrap().into());
    let Some(Value::Obj(mut sig)) = m.insert("sig".into(), obj(&format!(r#"{{"{name}":0}}"#)))
    else {
        panic!()
    };
    // Each of these maps weighs 752 bytes, and each number 32.
    let room = avcs_core::MAX_WEIGHT - Value::Obj(m.clone()).weight() - spare;
    let mut heavy = vec![obj(r#"{"":0}"#); room / 752];
    heavy.resize(heavy.len() + room % 752 / 32, Value::Num(0.0));
    sig.insert(name.into(), Value::Arr(heavy));
    sig.insert("z".into(), Value::Arr(vec![Value::Num(0.0); 100]));
    m.insert("sig".into(), Value::Obj(sig));
    let v = Value::Obj(m);
    [
        avcs_core::encode_cbor(&v).unwrap(),
        serde_json::to_vec(&v).unwrap(),
    ]
}

#[test]
fn a_signature_counts_however_much_is_in_its_other_parts() {
    let (admin, gone) = (keypair(), keypair());
    let g = Governed::new();
    let revoked = g.member("human:b", &gone, REVOKED, Some(&g.root));
    let revocation = g.store.get(&revoked).unwrap();
    let first = g.member("human:a", &admin, ADMIN, Some(&g.root));
    let second = g.member("human:b", &gone, ADMIN, Some(&g.root));
    let members = [first, second].map(|oid| g.store.get(&oid).unwrap());
    let blob = obj(r#"{"type":"blob","data":""}"#);
    let red = signed(
        &format!(
            r#"{{"type":"redaction","blobOid":"{}","reason":"r","by":"human:a"}}"#,
            oid_of(&blob)
        ),
        Some(&admin),
    );
    // With little room next to it, a signature has to be read first.
    for (name, spare) in [("alg", 0), ("keyId", 64), ("alg", 700), ("a", 0)] {
        let records =
            [&revocation, &red].map(|v| (oid_of(v), with_heavy_signature(v, name, spare)));
        for (form, packed) in [(0, false), (0, true), (1, false), (1, true)] {
            let case = format!("{name} {spare} {form} {packed}");
            let t = Scratch::new();
            let root = PublicKey::from_pem(&g.root.public_key).unwrap();
            let s = t.store().with_roots([root]);
            s.put_many(&members).unwrap();
            s.put(&blob).unwrap();
            for (oid, raws) in &records {
                let file = object_file(&s, oid);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, &raws[form]).unwrap();
            }
            if packed {
                s.pack().unwrap();
            }
            assert!(s.compare_copies().unwrap().lost.is_empty(), "{case}");
            let r = s.fsck(true).unwrap();
            assert!(!r.is_damaged() && r.foreign.count == 0, "{case}: {r:?}");
            let admins = Admins::load(&s).unwrap();
            for (actor, key, counts) in [("human:a", &admin, true), ("human:b", &gone, false)] {
                let sig = identity::sign_message(&key.private_key, "m").unwrap();
                assert_eq!(admins.role_of(actor, "m", &sig).is_some(), counts, "{case}");
            }
            let r = apply_redactions(&s).unwrap();
            assert_eq!((r.applied, r.refused.len()), (1, 0), "{case}");
        }
    }
}

#[test]
fn the_check_tells_what_is_foreign_from_what_is_damaged() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let records = foreign_records();
    let trusted = || [PublicKey::from_pem(&g.root.public_key).unwrap()];
    for (oid, raw) in &records {
        let file = object_file(&g.store, oid);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, raw).unwrap();
    }
    // Loose, in one pack, in several, and in one without the name that is not an oid.
    for packs in [&records[..0], &records, &records, &records[1..]] {
        if !packs.is_empty() {
            let n = names_in(&g.store, "packs");
            write_pack(&g.store, n as u32, packs);
        }
        for s in [
            ObjectStore::new(&g._dir.0),
            ObjectStore::new(&g._dir.0).with_roots(trusted()),
        ] {
            _ = s.fsck(true).unwrap();
            assert!(Admins::load(&s).is_ok());
            let done = s.compare_copies().unwrap();
            assert!(done.lost.is_empty() && done.replaced == 0);
            let r = s.fsck(false).unwrap();
            assert!(r.ok() && !r.is_damaged(), "{r:?}");
            assert!(r.foreign.count >= records.len(), "{r:?}");
            assert_eq!(r.foreign.count, r.foreign.first.len());
        }
        let s = ObjectStore::new(&g._dir.0).with_roots(trusted());
        let admins = Admins::load(&s).unwrap();
        assert!(!admins.is_empty());
        assert_eq!(admins.unverified.len(), 2);
    }

    // Next to them damage is still damage.
    let t = Scratch::new();
    let s = t.store();
    let (oid, _) = raw_object("note", "a");
    let mut changed = raw_object("note", "b").1;
    changed.truncate(changed.len() - 1);
    changed.push(2);
    let mut m = avcs_core::decode_cbor(&changed)
        .unwrap()
        .as_obj()
        .unwrap()
        .clone();
    m.insert("oid".into(), oid.as_str().into());
    let changed = avcs_core::encode_cbor(&Value::Obj(m)).unwrap();
    write_pack(&s, 0, &[records[0].clone(), (oid.clone(), changed)]);
    assert!(matches!(s.get(&oid), Err(StoreError::Corrupt { .. })));
    let r = s.fsck(false).unwrap();
    assert!(r.corrupt.len() == 1 && r.corrupt[0].oid == oid && r.foreign.count == 1);

    // An object in the wrong place counts for nothing there.
    let oid = g.store.put(&op(7)).unwrap();
    assert!(g.store.fsck(false).unwrap().ok());
    let file = object_file(&g.store, &oid);
    let elsewhere = g.store.root().join(format!("objects/{oid}.json"));
    fs::copy(&file, &elsewhere).unwrap();
    // Whether or not there is another copy in the right one.
    for _ in 0..2 {
        let r = g.store.fsck(false).unwrap();
        assert!(r.is_damaged() && r.corrupt.len() == 1 && r.corrupt[0].oid == oid);
        _ = fs::remove_file(&file);
    }
}

#[test]
fn an_index_may_name_a_record_as_its_file_was_named() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
    let raw = fs::read(object_file(&g.store, &revoked)).unwrap();
    fs::remove_file(object_file(&g.store, &revoked)).unwrap();
    let (other, _) = raw_object("operation", "a");
    let mark = |named: &str| {
        let mark =
            format!(r#"{{"type":"blob","redacted":true,"oid":"{named}"}}"#).replace('\n', "\\n");
        avcs_core::encode_cbor(&obj(&mark)).unwrap()
    };
    let upper = other.to_uppercase();
    let last = raw_object("note", "b");
    // A name with a text in it that is like where the record is.
    let named = |len: usize| format!("a 0 {len}\n_1");
    let len = (1..).find(|len| mark(&named(*len)).len() == *len);
    let lines = named(len.unwrap());
    for (name, record) in [
        (&other, mark(&upper)),
        (&upper, mark(&other)),
        (&upper, mark(&other.replacen('o', "O", 1))),
        (&"\u{e9}_1".to_owned(), mark("e\u{301}_1")),
        (&lines, mark(&lines.replacen('a', "A", 1))),
        (&revoked.to_uppercase(), raw.clone()),
    ] {
        let objects = [
            (name.clone(), record),
            (revoked.clone(), raw.clone()),
            last.clone(),
        ];
        write_pack(&g.store, 0, &objects);
        let (s, r) = reopened(&g);
        assert!(!r.is_damaged() && !r.foreign.is_empty(), "{r:?}");
        assert!(Admins::load(&s).unwrap().is_empty());
        assert!(s.get(&revoked).is_ok() && s.get(&last.0).is_ok());

        if !name.is_ascii() {
            fs::remove_dir_all(g.store.root().join("packs")).unwrap();
            continue; // which names are the same is up to the file system
        }
        // Any other name does not fit.
        for wrong in [&format!("{name}0"), &format!("a 0 1\n{name}")] {
            let mut objects = objects.clone();
            objects[0].0 = wrong.clone();
            write_pack(&g.store, 0, &objects);
            let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
            let s = ObjectStore::new(&g._dir.0).with_roots([trusted]);
            assert!(s.fsck(false).unwrap().is_damaged(), "{wrong:?}");
        }
        fs::remove_dir_all(g.store.root().join("packs")).unwrap();
    }
}

/// Whether the file system of `dir` takes names for the same that differ in case.
fn folds_case(dir: &Path) -> bool {
    fs::write(dir.join("case"), "").unwrap();
    dir.join("CASE").exists()
}

/// A store with a revoked admin and an operation, both in directories that have letters in their
/// names, and the oids of the revocation and the operation.
fn lettered() -> (Governed, [String; 2]) {
    let lettered = |oid: &str| {
        let shard = &oid.rsplit_once('_').unwrap().1[..2];
        shard != shard.to_uppercase()
    };
    let g = Governed::new();
    let op = (1..).map(op).find(|op| lettered(&oid_of(op))).unwrap();
    let op = g.store.put(&op).unwrap();
    let revoked = loop {
        let key = keypair();
        let body = membership("human:a", &key.public_key, REVOKED);
        if lettered(&oid_of(&obj(&body))) {
            g.member("human:a", &key, ADMIN, Some(&g.root));
            break g.put(&body, Some(&g.root));
        }
    };
    (g, [revoked, op])
}

/// Open the store of `g` as a server does.
fn reopened(g: &Governed) -> (ObjectStore, avcs_store::FsckReport) {
    let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
    let s = ObjectStore::new(&g._dir.0).with_roots([trusted]);
    _ = s.remove_leftovers(Duration::ZERO).unwrap();
    assert!(s.compare_copies().unwrap().lost.is_empty());
    let report = s.fsck(true).unwrap();
    (s, report)
}

/// The directory of an object, and the same with another name.
fn shard_names(s: &ObjectStore, oid: &str) -> [PathBuf; 2] {
    let dir = object_file(s, oid).parent().unwrap().to_owned();
    let upper = dir.file_name().unwrap().to_str().unwrap().to_uppercase();
    [dir.with_file_name(upper), dir]
}

/// Give the directories of `oids` other names under which the objects are still found; `false` if
/// that cannot be done here.
fn rename_shards<'a>(s: &ObjectStore, oids: impl IntoIterator<Item = &'a String>) -> bool {
    let folds = folds_case(s.root().parent().unwrap());
    for oid in oids {
        let [upper, dir] = shard_names(s, oid);
        if folds || !upper.exists() {
            fs::rename(&dir, &upper).unwrap();
        }
        // Elsewhere a link makes both names lead to the same directory.
        #[cfg(unix)]
        if !folds && !dir.exists() {
            std::os::unix::fs::symlink(&upper, &dir).unwrap();
        }
    }
    cfg!(unix) || folds
}

#[test]
fn an_object_is_in_its_place_where_it_is_found() {
    for packed in [false, true] {
        let (g, oids) = lettered();
        let folds = folds_case(&g._dir.0);
        for oid in &oids {
            let [upper, dir] = shard_names(&g.store, oid);
            if folds || !upper.exists() {
                fs::rename(&dir, &upper).unwrap();
            }
            // Elsewhere a link makes both names lead to the same directory.
            #[cfg(unix)]
            if !folds && !dir.exists() {
                std::os::unix::fs::symlink(&upper, &dir).unwrap();
            }
        }
        if cfg!(not(unix)) && !folds {
            return;
        }
        for _ in 0..2 {
            let (s, r) = reopened(&g);
            assert!(r.ok() && r.foreign.is_empty(), "{r:?}");
            assert!(Admins::load(&s).unwrap().is_empty());
            let mut all = s.list_oids(None).unwrap();
            assert!(oids.iter().all(|oid| all.contains(oid)));
            all.sort();
            all.dedup();
            assert_eq!(all.len(), 4);
            if packed {
                s.pack().unwrap();
            }
        }
    }
}

#[test]
fn an_object_where_it_is_not_found_is_damage() {
    let (g, oids) = lettered();
    if folds_case(&g._dir.0) {
        return; // it is found
    }
    for both in [true, false] {
        for oid in &oids {
            let [upper, dir] = shard_names(&g.store, oid);
            fs::create_dir_all(&upper).unwrap();
            let name = format!("{oid}.json");
            fs::copy(dir.join(&name), upper.join(&name)).unwrap();
            if !both {
                fs::remove_file(dir.join(&name)).unwrap();
            }
        }
        let r = g.store.fsck(false).unwrap();
        assert!(r.is_damaged() && r.corrupt.len() == 2, "{r:?}");
    }
}

#[test]
fn an_object_counts_whatever_its_file_was_named_first() {
    let (g, [oid, op]) = lettered();
    if !folds_case(&g._dir.0) {
        return;
    }
    for name in [oid.to_uppercase(), oid.replacen('s', "\u{17f}", 1)] {
        let path = object_file(&g.store, &oid);
        fs::rename(&path, path.with_file_name(format!("{name}.json"))).unwrap();
        let (s, r) = reopened(&g);
        assert!(r.ok() && r.foreign.is_empty(), "{r:?}");
        assert!(Admins::load(&s).unwrap().is_empty());
        assert!(s.list_oids(None).unwrap().contains(&oid));
    }
    // Packing takes the file away and leaves the object.
    g.store.pack().unwrap();
    assert!(!object_file(&g.store, &oid).exists());
    assert!(reopened(&g).1.ok());
    let raw = avcs_core::encode_cbor(&g.store.get(&op).unwrap()).unwrap();
    let alias = object_file(&g.store, &op).with_file_name(format!("{}.json", op.to_uppercase()));
    // A record that was stored under either name is just foreign.
    for named in [&op, &op.to_uppercase()] {
        let mark = format!(r#"{{"type":"blob","redacted":true,"oid":"{named}"}}"#);
        fs::write(&alias, avcs_core::encode_cbor(&obj(&mark)).unwrap()).unwrap();
        let r = g.store.fsck(false).unwrap();
        assert!(!r.is_damaged() && !r.foreign.is_empty(), "{r:?}");
    }
    // What is left of an object is damage under any name.
    fs::write(alias, &raw[1..]).unwrap();
    assert!(g.store.fsck(false).unwrap().is_damaged());
}

fn names_in(s: &ObjectStore, dir: &str) -> usize {
    fs::read_dir(s.root().join(dir)).map_or(0, |files| files.count() / 2)
}

/// Paths into the objects directory.
trait ObjectsFile {
    fn objects_file(&self, name: &str) -> PathBuf;
}

impl ObjectsFile for ObjectStore {
    fn objects_file(&self, name: &str) -> PathBuf {
        self.root().join(format!("objects/{name}.json"))
    }
}

/// Put `objects`, as the file names and contents they have, into a pack of their own.
fn write_pack(s: &ObjectStore, n: u32, objects: &[(String, Vec<u8>)]) {
    let (mut index, mut data) = (String::new(), Vec::new());
    for (name, raw) in objects {
        index.push_str(&format!("{name} {} {}\n", data.len(), raw.len()));
        data.extend(raw);
    }
    fs::create_dir_all(s.root().join("packs")).unwrap();
    fs::write(s.root().join(format!("packs/pack-{n}.pack")), data).unwrap();
    fs::write(s.root().join(format!("packs/pack-{n}.idx")), index).unwrap();
}

/// An object of any type, as a file.
fn raw_object(kind: &str, note: &str) -> (String, Vec<u8>) {
    let mut v = obj(r#"{"type":"","n":1}"#);
    let Value::Obj(m) = &mut v else { panic!() };
    m.insert("type".into(), kind.into());
    m.insert("note".into(), note.into());
    (oid_of(&v), avcs_core::encode_cbor(&v).unwrap())
}

#[test]
fn an_index_line_that_does_not_fit_hides_nothing() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &admin, REVOKED, Some(&g.root));
    let kept = s.put(&op(1)).unwrap();
    let want = [&revoked, &kept].map(|oid| s.get(oid).unwrap());
    s.pack().unwrap();
    let objects = ["a", "b", "c"].map(|note| raw_object("note", note));
    let first = objects[0].1.len();
    for oid in [&revoked, &kept] {
        for line in [
            format!("{oid} 0 {first}"),
            format!("{oid} {first} 5"),
            format!("{oid} {first} 0"),
            format!("{oid} 99999 5"),
            format!("{oid} 0 {first} 0"),
            format!("{oid} 0"),
            format!(" {oid} 0 {first}"),
        ] {
            for at in 0..=objects.len() {
                write_pack(s, 1, &objects);
                let index = s.root().join("packs/pack-1.idx");
                let text = fs::read_to_string(&index).unwrap();
                let mut lines: Vec<&str> = text.lines().collect();
                lines.insert(at, &line);
                fs::write(&index, lines.join("\n") + "\n").unwrap();

                let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
                let s = ObjectStore::new(&g._dir.0).with_roots([trusted]);
                assert_eq!(s.get(&revoked).unwrap(), want[0], "{line:?} at {at}");
                assert_eq!(s.get(&kept).unwrap(), want[1], "{line:?} at {at}");
                for (oid, _) in &objects {
                    assert!(s.get(oid).is_ok(), "{line:?} at {at}");
                }
                assert!(apply_redactions(&s).unwrap().admins.is_empty());
                let r = s.fsck(false).unwrap();
                let found: Vec<&str> = r.corrupt.iter().map(|c| c.oid.as_str()).collect();
                assert_eq!(found, ["pack-1.idx"], "{line:?} at {at}");
            }
        }
    }
    // Packing goes on, and what it writes is in order.
    let more = s.put(&op(3)).unwrap();
    assert_eq!(s.pack().unwrap(), 1);
    assert!(s.get(&more).is_ok() && s.get(&revoked).unwrap() == want[0]);
    assert_eq!(s.fsck(false).unwrap().corrupt.len(), 1);
}

#[test]
fn an_index_that_was_cut_short_loses_nothing() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    let mut oids = vec![
        g.member("human:a", &admin, ADMIN, Some(&g.root)),
        g.member("human:a", &admin, REVOKED, Some(&g.root)),
        s.put(&op(1)).unwrap(),
        s.put(&op(2)).unwrap(),
    ];
    // Older stores hold JSON.
    let json = s.put(&obj(r#"{"type":"note","text":"{\"}["}"#)).unwrap();
    let text = avcs_core::canonicalize(&s.get(&json).unwrap()).unwrap();
    fs::write(object_file(s, &json), text + "\n").unwrap();
    oids.push(json);
    let want: Vec<Value> = oids.iter().map(|oid| s.get(oid).unwrap()).collect();
    assert_eq!(s.pack().unwrap(), oids.len());
    let index = s.root().join("packs/pack-0.idx");
    let text = fs::read_to_string(&index).unwrap();
    let open = || {
        let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
        ObjectStore::new(&g._dir.0).with_roots([trusted])
    };
    assert!(open().fsck(false).unwrap().ok());

    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut damaged: Vec<String> = (0..lines.len()).map(|n| lines[..n].concat()).collect();
    damaged.extend((0..lines.len()).map(|n| [&lines[..n], &lines[n + 1..]].concat().concat()));
    damaged.push(text[..text.len() - 1].to_owned());
    damaged.push(text[..text.len() - 40].to_owned());
    for text in damaged {
        fs::write(&index, &text).unwrap();
        let s = open();
        for (oid, want) in oids.iter().zip(&want) {
            assert_eq!(s.get(oid).unwrap(), *want, "{text:?}");
        }
        assert_eq!(s.list_oids(None).unwrap().len(), oids.len() + 1);
        assert!(apply_redactions(&s).unwrap().admins.is_empty());
        let found = s.fsck(false).unwrap().corrupt;
        assert!(
            found.len() == 1 && found[0].oid == "pack-0.idx",
            "{found:?}"
        );
    }
}

#[test]
fn a_signature_is_confirmed_before_a_damaged_pack_is_trusted() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    let body = r#"{"type":"operation","actor":{"id":"human:a"}}"#;
    let oids = [
        g.member("human:a", &admin, ADMIN, Some(&g.root)),
        g.put(body, Some(&admin)),
    ];
    let unconfirmed = [
        g.member("human:b", &admin, ADMIN, Some(&admin)),
        g.put(&body.replace(":a", ":b"), Some(&admin)),
    ];
    let mut objects = vec![(raw_object("note", "a").0, vec![0xff; 9])];
    let mut loose = Vec::new();
    for oid in oids.iter().chain(&unconfirmed) {
        let raw = fs::read(object_file(s, oid)).unwrap();
        fs::remove_file(object_file(s, oid)).unwrap();
        loose.push((object_file(s, oid), raw.clone()));
        objects.push((oid.clone(), raw));
    }
    let changed = raw_object("note", "b").0;
    objects.push((changed.clone(), raw_object("note", "c").1));
    objects.push((raw_object("note", "d").0, Vec::new()));
    write_pack(s, 0, &objects);

    let damaged = |r: Result<Value, StoreError>| matches!(r, Err(StoreError::Corrupt { .. }));
    // One that cannot be confirmed among the memberships leaves open who is a member.
    assert!(s.get(&oids[0]).is_ok() && damaged(s.get(&changed)));
    assert!(unconfirmed.iter().all(|oid| damaged(s.get(oid))));
    assert!(damaged(s.get(&oids[1])));
    fs::write(&loose[2].0, &loose[2].1).unwrap();
    // The one in the pack may have been another copy.
    assert!(s.get(&unconfirmed[0]).is_ok() && damaged(s.get(&oids[1])));
    let without_roots = ObjectStore::new(&g._dir.0);
    assert!(oids.iter().all(|oid| damaged(without_roots.get(oid))));

    // Good copies that come later are packed as usual.
    for (path, raw) in &loose {
        fs::write(path, raw).unwrap();
    }
    _ = s.remove_leftovers(Duration::ZERO).unwrap();
    assert_eq!(s.pack().unwrap(), loose.len());
    let all = || oids.iter().chain(&unconfirmed);
    assert!(all().all(|oid| s.get(oid).is_ok() && !object_file(s, oid).exists()));
}

#[test]
fn what_is_damaged_in_a_pack_is_not_passed_over_in_silence() {
    let t = Scratch::new();
    let s = t.store();
    let objects: Vec<_> = ["a", "b", "c"].map(|n| raw_object("note", n)).to_vec();
    // An index with a line too many is not taken at its word.
    let add_line = |n: usize| {
        let index = s.root().join(format!("packs/pack-{n}.idx"));
        let text = fs::read_to_string(&index).unwrap();
        fs::write(index, text + "\n").unwrap();
    };
    let damaged: [&[u8]; 3] = [b"", b"\xff\xff", br#"{"type":"note","n":2}"#];
    for (n, bytes) in damaged.into_iter().enumerate() {
        let mut packed = objects.clone();
        packed[1].1 = bytes.to_vec();
        write_pack(&s, n as u32, &packed);
        add_line(n);
        let s = ObjectStore::new(&t.0);
        assert!(s.get(&objects[0].0).is_ok() && s.get(&objects[2].0).is_ok());
        assert!(s.has(&objects[1].0).unwrap());
        assert!(matches!(
            s.get(&objects[1].0),
            Err(StoreError::Corrupt { .. })
        ));
        let r = s.fsck(false).unwrap();
        assert!(r.corrupt.iter().any(|c| c.oid == objects[1].0));
    }
    // A good copy in any pack is the one to read.
    write_pack(&s, 3, &objects);
    write_pack(&s, 4, &[(objects[1].0.clone(), vec![0xff])]);
    add_line(4);
    assert!(ObjectStore::new(&t.0).get(&objects[1].0).is_ok());
}

#[test]
fn a_redaction_whose_target_is_not_a_blob_oid_is_skipped_and_the_rest_apply() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let victim = s.put(&op(1)).unwrap();
    let blob = g.blob.clone();
    let hex = "0123456789abcdef0123456789abcdef";
    let targets = [
        "blob_../../../escaped".to_owned(),
        victim,
        "a".repeat(300),
        format!("blob_{}", "a".repeat(300)),
        format!("blob_{}", &hex[1..]),
        format!("blob_{hex}0"),
        format!("blob_{}", hex.to_uppercase()),
        format!("blob_{}g", &hex[1..]),
        format!("blob_{hex}\\n"),
        format!(" blob_{hex}"),
        "blob_".to_owned(),
        String::new(),
        blob.clone(),
    ];
    for target in &targets {
        g.put(
            &format!(r#"{{"type":"redaction","blobOid":"{target}","reason":"r","by":"human:a"}}"#),
            Some(&admin),
        );
    }
    let before = files_under(&g._dir.0);
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (1, 0));
    assert_eq!(r.invalid.count, targets.len() - 1);
    assert!(r.damaged.is_empty() && r.foreign.is_empty());
    assert_eq!(
        files_under(&g._dir.0),
        before,
        "nothing but the blob is written"
    );
    let kept = s.get(&blob).unwrap();
    assert_eq!(kept.get("redacted").and_then(Value::as_bool), Some(true));
    assert!(s.fsck(false).unwrap().ok());
}

/// How a record is written to disk.
const FORMS: [fn(&Value) -> Vec<u8>; 2] = [
    |v| avcs_core::encode_cbor(v).unwrap(),
    |v| serde_json::to_vec(v).unwrap(),
];

/// `raw` with so many arrays, one in the other, in place of the text "deep".
fn nest(raw: &[u8], levels: usize) -> Vec<u8> {
    let (mark, nested): (&[u8], _) = match raw[0] {
        b'{' => (
            b"\"deep\"",
            format!("{}{}", "[".repeat(levels), "]".repeat(levels)).into_bytes(),
        ),
        _ => (b"\x64deep", [vec![0x81; levels - 1], vec![0x80]].concat()),
    };
    let at = raw.windows(mark.len()).position(|w| w == mark).unwrap();
    [&raw[..at], &nested, &raw[at + mark.len()..]].concat()
}

/// Where the result of applying redactions should mention one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Applied,
    Refused,
    Damaged,
    Foreign,
    Invalid,
}

/// Redactions of every kind as they are stored, with their oids. Of each kind there is one before,
/// one between and one after all others, by oid. The blobs of those to apply are in `blobs`.
fn mixed_redactions(
    form: fn(&Value) -> Vec<u8>,
    admin: &Keypair,
    blobs: &mut dyn FnMut() -> String,
) -> Vec<(String, Vec<u8>, Fate)> {
    let other = keypair();
    // No two are the same but for the signature.
    let mut numbers = 0..;
    let mut by = |signer, blob: &str, rest: &str, first: char| {
        let mut bodies = numbers.by_ref().map(|n| {
            format!(r#"{{"type":"redaction","blobOid":"{blob}","by":"human:a","n":{n}{rest}}}"#)
        });
        let start = format!("redaction_{first}");
        let body = bodies.find(|body| oid_of(&obj(body)).starts_with(&start));
        let v = signed(&body.unwrap(), signer);
        let oid = oid_of(&v);
        let Value::Obj(mut m) = v else {
            panic!("an object");
        };
        m.insert("oid".into(), oid.as_str().into());
        (oid, m)
    };
    let write = |m: &avcs_core::value::Map| form(&Value::Obj(m.clone()));
    let why = r#","reason":"r""#;
    let mut out = Vec::new();
    for first in ['0', '7', 'f'] {
        // To apply: as it was made, and with more next to the signature.
        for levels in [0, 1, 126, 127, 128, 1000] {
            let (oid, mut m) = by(Some(admin), &blobs(), why, first);
            let mut raw = write(&m);
            if levels > 0 {
                let Some(Value::Obj(sig)) = m.get_mut("sig") else {
                    panic!("a signature");
                };
                sig.insert("x".into(), "deep".into());
                raw = nest(&write(&m), levels);
            }
            out.push((oid, raw, Fate::Applied));
        }
        let blob = blobs();
        for signer in [None, Some(&other)] {
            for rest in [why, ""] {
                let (oid, m) = by(signer, &blob, rest, first);
                out.push((oid, write(&m), Fate::Refused));
            }
        }
        for (target, rest) in [
            (blob.as_str(), ""),
            (&blob, r#","reason":1"#),
            ("blob_1", why),
            ("../x", why),
            (&oid_of(&op(1)), why),
        ] {
            let (oid, m) = by(Some(admin), target, rest, first);
            out.push((oid, write(&m), Fate::Invalid));
        }
        for levels in [130, 1000] {
            // The oid was made with something else there.
            let rest = format!(r#"{why},"x":"deep""#);
            for (signer, fate) in [(None, Fate::Foreign), (Some(admin), Fate::Damaged)] {
                let (oid, m) = by(signer, &blob, &rest, first);
                out.push((oid, nest(&write(&m), levels), fate));
            }
            // As it was signed.
            for (signer, target, rest, fate) in [
                (Some(admin), &blobs(), why, Fate::Applied),
                (Some(admin), &blob, "", Fate::Invalid),
                (Some(&other), &blob, why, Fate::Foreign),
            ] {
                let mut bodies = (0..).map(|n| {
                    let body = format!(
                        r#"{{"type":"redaction","blobOid":"{target}","by":"human:a","n":{n}{rest}}}"#
                    );
                    nested_redaction(&body, levels, signer)
                });
                let start = format!("redaction_{first}");
                let (oid, v) = bodies.find(|(oid, _)| oid.starts_with(&start)).unwrap();
                out.push((oid, form(&v), fate));
            }
        }
        let (oid, mut m) = by(Some(admin), &blob, why, first);
        m.insert("reason".into(), "changed".into());
        out.push((oid, write(&m), Fate::Damaged));
        // Another one that counts, but here it is not in its place.
        let (oid, _) = by(Some(admin), &blobs(), why, first);
        let (_, m) = by(Some(admin), &blob, why, first);
        out.push((oid, write(&m), Fate::Damaged));
        let (oid, m) = by(Some(admin), &blobs(), why, first);
        let raw = write(&m);
        out.push((oid, raw[..raw.len() - 1].to_vec(), Fate::Damaged));
        let (oid, _) = by(Some(admin), &blobs(), why, first);
        out.push((oid, vec![0xff], Fate::Damaged));
    }
    out
}

#[test]
fn a_redaction_that_is_too_heavy_to_read_applies_if_an_admin_signed_it() {
    let (admin, other) = (keypair(), keypair());
    let mut n = 0;
    // The body of a redaction and the blob it is for. No two are the same.
    let mut next = || {
        n += 1;
        let blob = obj(&format!(r#"{{"type":"blob","data":"","n":{n}}}"#));
        let red = format!(
            r#"{{"type":"redaction","blobOid":"{}","reason":"r","by":"human:a"}}"#,
            oid_of(&blob)
        );
        (red, blob)
    };
    let usual = |body: &str| {
        let mut v = signed(body, Some(&admin));
        let oid = oid_of(&v);
        let Value::Obj(m) = &mut v else { panic!() };
        m.insert("oid".into(), oid.as_str().into());
        (oid, FORMS.map(|form| form(&v)))
    };
    // Each in either form. The blob of the last one cannot be read either.
    let mut blobs = Vec::new();
    let mut records = Vec::new();
    for (signer, in_sig, fate) in [
        (Some(&admin), false, Fate::Applied),
        (Some(&other), false, Fate::Foreign),
        (None, false, Fate::Foreign),
        (Some(&admin), true, Fate::Applied),
        (Some(&other), true, Fate::Refused),
    ] {
        let (body, blob) = next();
        let [(oid, cbor), (_, json)] = heavy_records(&body, signer, in_sig);
        records.push((oid, [cbor, json], oid_of(&blob), fate));
        blobs.push(blob);
    }
    // By oid, one that is as usual comes before all of them and one after.
    let oids = || records.iter().map(|(oid, ..)| oid.clone());
    let (first, last) = (oids().min().unwrap(), oids().max().unwrap());
    for before in [true, false] {
        let (oid, raws, blob) = std::iter::repeat_with(&mut next)
            .find_map(|(body, blob)| {
                let (oid, raws) = usual(&body);
                let there = if before { oid < first } else { oid > last };
                there.then_some((oid, raws, blob))
            })
            .unwrap();
        records.push((oid, raws, oid_of(&blob), Fate::Applied));
        blobs.push(blob);
    }
    let [(blob, cbor), (_, json)] = heavy_records(r#"{"type":"blob","data":""}"#, None, false);
    let red = format!(r#"{{"type":"redaction","blobOid":"{blob}","reason":"r","by":"human:a"}}"#);
    let (oid, raws) = usual(&red);
    records.push((oid, raws, blob.clone(), Fate::Applied));
    let heavy_blob = (blob, [cbor, json]);

    for (form, packed) in [(0, false), (0, true), (1, false), (1, true)] {
        let g = Governed::new();
        let s = &g.store;
        g.member("human:a", &admin, ADMIN, Some(&g.root));
        s.put_many(&blobs).unwrap();
        let files = records.iter().map(|(oid, raws, ..)| (oid, raws));
        for (oid, raws) in files.chain([(&heavy_blob.0, &heavy_blob.1)]) {
            let file = object_file(s, oid);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, &raws[form]).unwrap();
        }
        if packed {
            s.pack().unwrap();
            assert!(
                records
                    .iter()
                    .all(|(oid, ..)| !object_file(s, oid).exists())
            );
        }
        // A store that is opened anew, and the same again.
        for applied in [5, 0] {
            let root = PublicKey::from_pem(&g.root.public_key).unwrap();
            let s = g._dir.store().with_roots([root]);
            let r = apply_redactions(&s).unwrap();
            assert_eq!(r.applied, applied, "{form} {packed}");
            for fate in [Fate::Refused, Fate::Damaged, Fate::Foreign, Fate::Invalid] {
                let of = records.iter().filter(|(.., f)| *f == fate);
                let mut oids: Vec<_> = of.map(|(oid, ..)| oid.clone()).collect();
                oids.sort();
                assert_eq!(left_out(&r, fate), oids, "{fate:?} {form} {packed}");
            }
            let mut reasons = r.foreign.first.iter().map(|c| c.reason.as_str());
            assert!(reasons.all(|r| r == "takes too much memory to read"));
            for (oid, _, blob, fate) in &records {
                let blob = s.get(blob).unwrap();
                let by = (*fate == Fate::Applied).then_some(oid.as_str());
                assert_eq!(blob.str_field("redactionOid"), by, "{fate:?}");
            }
        }
    }
}

/// The redactions that `r` says were left out for this reason.
fn left_out(r: &Redactions, fate: Fate) -> Vec<String> {
    let list = match fate {
        Fate::Applied => return Vec::new(),
        Fate::Refused => return r.refused.clone(),
        Fate::Damaged => &r.damaged,
        Fate::Foreign => &r.foreign,
        Fate::Invalid => &r.invalid,
    };
    assert_eq!(list.count, list.first.len());
    assert!(list.first.iter().all(|c| !c.reason.is_empty()));
    list.first.iter().map(|c| c.oid.clone()).collect()
}

#[test]
fn every_redaction_is_applied_or_listed_whatever_else_is_there() {
    const LISTS: [Fate; 4] = [Fate::Refused, Fate::Damaged, Fate::Foreign, Fate::Invalid];
    for form in FORMS {
        for (packed, governed, renamed) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (true, false, false),
            (false, true, true),
            (true, true, true),
        ] {
            let g = Governed::new();
            let (s, admin) = (&g.store, keypair());
            if governed {
                g.member("human:a", &admin, ADMIN, Some(&g.root));
            }
            let mut blobs = Vec::new();
            let mut blob = || {
                let n = blobs.len();
                let blob = obj(&format!(r#"{{"type":"blob","data":"","n":{n}}}"#));
                blobs.push(s.put(&blob).unwrap());
                blobs[n].clone()
            };
            let mut objects = mixed_redactions(form, &admin, &mut blob);
            for (oid, raw, fate) in &mut objects {
                let file = object_file(s, oid);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, &*raw).unwrap();
                // Nobody is an admin, so whatever can be read is refused.
                if !governed && matches!(fate, Fate::Applied | Fate::Invalid) {
                    *fate = Fate::Refused;
                }
                if !governed && (raw.ends_with(b"]}") || raw.ends_with(&[0x80])) {
                    // Without an admin there is nothing to tell more by.
                    *fate = Fate::Foreign;
                }
            }
            if renamed && !rename_shards(s, objects.iter().map(|(oid, ..)| oid)) {
                continue;
            }
            if packed {
                s.pack().unwrap();
                for (oid, _, fate) in &objects {
                    let loose = object_file(s, oid).exists();
                    assert!(
                        !loose || *fate == Fate::Damaged,
                        "only what is damaged stays"
                    );
                }
            }
            let of = |fate| {
                let oids = objects.iter().filter(|(.., f)| *f == fate);
                let mut oids: Vec<_> = oids.map(|(oid, ..)| oid.clone()).collect();
                oids.sort();
                oids
            };
            let to_apply = of(Fate::Applied);
            assert_eq!(to_apply.len(), if governed { 24 } else { 0 });
            // A store that is opened anew, and the same again.
            for applied in [to_apply.len(), 0] {
                let root = PublicKey::from_pem(&g.root.public_key).unwrap();
                let r = apply_redactions(&g._dir.store().with_roots([root])).unwrap();
                for fate in LISTS {
                    assert_eq!(
                        left_out(&r, fate),
                        of(fate),
                        "{fate:?} {packed} {governed} {renamed}"
                    );
                }
                assert_eq!(r.applied, applied);
                let mut marks = Vec::new();
                for blob in &blobs {
                    let blob = s.get(blob).unwrap();
                    marks.extend(blob.str_field("redactionOid").map(str::to_owned));
                }
                marks.sort();
                assert_eq!(marks, to_apply, "each at its own blob, and no others");
            }
        }
    }
}

#[test]
fn a_redaction_applies_whatever_its_directory_or_file_was_named_first() {
    for (file_too, packed) in [(false, false), (false, true), (true, false), (true, true)] {
        let g = Governed::new();
        let admin = keypair();
        g.member("human:a", &admin, ADMIN, Some(&g.root));
        let named = |n: &u32| {
            let oid = g.redaction(&n.to_string(), "human:a", Some(&admin));
            let [upper, dir] = shard_names(&g.store, &oid);
            (upper != dir).then_some(oid)
        };
        let oid = (0..).find_map(|n| named(&n)).unwrap();
        if file_too && !folds_case(&g._dir.0) || !rename_shards(&g.store, [&oid]) {
            continue;
        }
        if file_too {
            let path = object_file(&g.store, &oid);
            let name = format!("{}.json", oid.to_uppercase());
            fs::rename(&path, path.with_file_name(name)).unwrap();
        }
        if packed {
            g.store.pack().unwrap();
        }
        let (s, report) = reopened(&g);
        assert!(report.ok(), "{report:?}");
        for applied in [1, 0] {
            let r = apply_redactions(&s).unwrap();
            assert_eq!((r.applied, r.refused.len()), (applied, 0));
            assert!(g.content().starts_with(b"[REDACTED: "));
        }
    }
}

#[test]
fn a_damaged_redaction_is_applied_once_it_came_again() {
    let g = Governed::new();
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let oid = g.redaction("leak", "human:a", Some(&admin));
    fs::write(object_file(&g.store, &oid), [0xff]).unwrap();
    let r = g.apply();
    assert_eq!((r.applied, r.damaged.count), (0, 1));
    assert_eq!(g.content(), b"secret");
    g.redaction("leak", "human:a", Some(&admin));
    let r = g.apply();
    assert_eq!((r.applied, r.damaged.count), (1, 0));
    assert_eq!(g.content(), b"[REDACTED: leak]");
}

#[test]
fn redactions_in_a_damaged_pack_are_told_from_those_that_can_be_applied() {
    for cut in [false, true] {
        for bad in 0..3 {
            let g = Governed::new();
            let (s, admin) = (&g.store, keypair());
            g.member("human:a", &admin, ADMIN, Some(&g.root));
            let mut packed = Vec::new();
            for n in 0..3 {
                let blob = obj(&format!(r#"{{"type":"blob","data":"","n":{n}}}"#));
                let blob = s.put(&blob).unwrap();
                let red = format!(
                    r#"{{"type":"redaction","blobOid":"{blob}","reason":"r","by":"human:a"}}"#
                );
                let oid = g.put(&red, Some(&admin));
                let file = object_file(s, &oid);
                packed.push((oid, fs::read(&file).unwrap()));
                fs::remove_file(file).unwrap();
            }
            packed.sort();
            let damaged = packed[bad].0.clone();
            if cut {
                // The last one in the file, whatever its place in the order.
                packed.swap(bad, 2);
            } else {
                packed[bad].1 = vec![0xff, 0xff];
            }
            write_pack(s, 0, &packed);
            if cut {
                let pack = s.root().join("packs/pack-0.pack");
                let raw = fs::read(&pack).unwrap();
                fs::write(pack, &raw[..raw.len() - 1]).unwrap();
            } else {
                // An index with a line too many is not taken at its word.
                s.append_aux("packs/pack-0.idx", "\n").unwrap();
            }
            for applied in [2, 0] {
                let r = g.apply();
                assert_eq!(r.applied, applied, "{cut} {bad}");
                assert_eq!(left_out(&r, Fate::Damaged), std::slice::from_ref(&damaged));
                assert!(r.refused.is_empty() && r.foreign.is_empty() && r.invalid.is_empty());
            }
        }
    }
}

#[test]
fn of_several_redactions_of_a_blob_the_same_one_is_applied_every_time() {
    let g = Governed::new();
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let mut oids = ["a", "b", "c", "d"].map(|r| g.redaction(r, "human:a", Some(&admin)));
    oids.sort();
    for applied in [1, 0] {
        assert_eq!(g.apply().applied, applied);
        let blob = g.store.get(&g.blob).unwrap();
        assert_eq!(blob.str_field("redactionOid"), Some(&oids[3][..]));
        g.store.pack().unwrap();
    }
}

/// A redaction with so many arrays, one in the other, next to what it says, and its oid.
fn nested_redaction(body: &str, levels: usize, signer: Option<&Keypair>) -> (String, Value) {
    let nested = (1..levels).fold(Value::Arr(Vec::new()), |v, _| Value::Arr(vec![v]));
    let Value::Obj(mut m) = obj(body) else {
        panic!("an object");
    };
    m.insert("x".into(), nested);
    let oid = compute_oid("redaction", &m).unwrap();
    if let Some(key) = signer {
        let sig = identity::sign_message(&key.private_key, &oid).unwrap();
        m.insert(
            "sig".into(),
            obj(&format!(r#"{{"keyId":"k","sig":"{sig}"}}"#)),
        );
    }
    m.insert("oid".into(), oid.as_str().into());
    (oid, Value::Obj(m))
}

/// What a redaction of `blob` says, by "human:a".
fn redaction_of(blob: &str, reason: &str) -> String {
    format!(r#"{{"type":"redaction","blobOid":"{blob}","reason":"{reason}","by":"human:a"}}"#)
}

/// Write `raw` as the file of `oid`.
fn write_object(s: &ObjectStore, oid: &str, raw: &[u8]) {
    let file = object_file(s, oid);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, raw).unwrap();
}

/// A store in which "human:a" is an admin, and the key.
fn with_admin() -> (Governed, Keypair) {
    let (g, admin) = (Governed::new(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    (g, admin)
}

#[test]
fn a_redaction_of_an_admin_applies_among_any_number_of_others() {
    const OTHERS: usize = Listed::<String>::MAX + 101;
    for packed in [false, true] {
        let (g, admin) = with_admin();
        let mut objects = Vec::new();
        for n in 0..=OTHERS {
            let signer = (n == OTHERS).then_some(&admin);
            let reason = if n == OTHERS { "leak" } else { "other" };
            let body = redaction_of(&g.blob, reason).replace('}', &format!(r#","n":{n}}}"#));
            let (oid, v) = nested_redaction(&body, 200, signer);
            objects.push((oid, FORMS[0](&v)));
        }
        match packed {
            true => write_pack(&g.store, 0, &objects),
            false => objects
                .iter()
                .for_each(|(oid, raw)| write_object(&g.store, oid, raw)),
        }
        for applied in [1, 0] {
            let r = g.apply();
            assert_eq!((r.applied, r.foreign.count), (applied, OTHERS));
            assert!(r.refused.is_empty() && r.damaged.is_empty() && r.invalid.is_empty());
            assert_eq!(g.content(), b"[REDACTED: leak]");
        }
        assert!(!g.store.fsck(false).unwrap().is_damaged());
    }
}

/// Where a file of a redaction may be found other than in its place.
fn other_places(s: &ObjectStore, oid: &str) -> Vec<PathBuf> {
    let place = object_file(s, oid);
    let file = place.file_name().unwrap();
    vec![
        place.with_file_name(format!("{}.json", oid.to_uppercase())),
        s.root().join("objects/zz").join(file),
        s.root().join("objects").join(file),
        s.root().join("objects/a/b").join(file),
        s.objects_file("zz/copy"),
    ]
}

#[test]
fn only_a_redaction_that_an_admin_signed_applies_wherever_it_is() {
    for form in FORMS {
        for place in 0..=5 {
            let (g, admin) = with_admin();
            let [reviewer, revoked, other] = [(); 3].map(|()| keypair());
            g.member("human:a", &reviewer, r#""role":"reviewer""#, Some(&g.root));
            g.member("human:a", &revoked, ADMIN, Some(&g.root));
            g.member("human:a", &revoked, REVOKED, Some(&g.root));
            let write = |signer, reason: &str| {
                let (oid, v) = nested_redaction(&redaction_of(&g.blob, reason), 200, signer);
                let file = match place {
                    0 => object_file(&g.store, &oid),
                    n => other_places(&g.store, &oid).remove(n - 1),
                };
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, form(&v)).unwrap();
            };
            for signer in [None, Some(&other), Some(&reviewer), Some(&revoked)] {
                write(signer, "no");
                let r = g.apply();
                assert_eq!(r.applied, 0);
                assert_eq!(r.foreign.count, usize::from(place == 0));
                assert!(r.refused.is_empty() && r.damaged.is_empty() && r.invalid.is_empty());
                assert_eq!(g.content(), b"secret");
                assert!(!g.store.fsck(false).unwrap().is_damaged());
            }
            write(Some(&admin), "leak");
            for applied in [1, 0] {
                let r = g.apply();
                assert_eq!((r.applied, r.damaged.count), (applied, 0), "{place}");
                assert_eq!(g.content(), b"[REDACTED: leak]");
            }
            assert!(!g.store.fsck(false).unwrap().is_damaged());
        }
    }
}

#[test]
fn a_redaction_out_of_its_place_is_known_by_its_file_name_too() {
    for place in 1..=4 {
        let (g, admin) = with_admin();
        let (oid, v) = nested_redaction(&redaction_of(&g.blob, "leak"), 200, Some(&admin));
        let Value::Obj(mut m) = v else { panic!() };
        m.remove("oid");
        let file = other_places(&g.store, &oid).remove(place - 1);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, FORMS[0](&Value::Obj(m))).unwrap();
        let r = g.apply();
        assert_eq!((r.applied, r.damaged.count), (1, 0), "{place}");
        assert_eq!(g.content(), b"[REDACTED: leak]");
    }
}

#[test]
fn an_admin_signs_for_nobody_else_wherever_the_redaction_is() {
    for place in 0..=5 {
        let (g, admin) = with_admin();
        g.member("human:b", &keypair(), ADMIN, Some(&g.root));
        let body = redaction_of(&g.blob, "no").replace("human:a", "human:b");
        let (oid, v) = nested_redaction(&body, 200, Some(&admin));
        let file = match place {
            0 => object_file(&g.store, &oid),
            n => other_places(&g.store, &oid).remove(n - 1),
        };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, FORMS[0](&v)).unwrap();
        let r = g.apply();
        assert_eq!((r.applied, r.refused.len()), (0, usize::from(place == 0)));
        assert!(r.foreign.is_empty() && r.damaged.is_empty() && r.invalid.is_empty());
        assert_eq!(g.content(), b"secret");
    }
}

#[test]
fn a_redaction_that_is_not_what_the_admin_signed_is_damage() {
    for form in FORMS {
        for place in 0..=5 {
            let (g, admin) = with_admin();
            let another = g.store.put(&obj(r#"{"type":"blob","data":""}"#)).unwrap();
            let (oid, v) = nested_redaction(&redaction_of(&g.blob, "leak"), 200, Some(&admin));
            let Value::Obj(mut m) = v else { panic!() };
            m.insert("blobOid".into(), another.as_str().into());
            let file = match place {
                0 => object_file(&g.store, &oid),
                n => other_places(&g.store, &oid).remove(n - 1),
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, form(&Value::Obj(m.clone()))).unwrap();
            let r = g.apply();
            assert_eq!((r.applied, r.damaged.count, r.foreign.count), (0, 1, 0));
            let report = g.store.fsck(false).unwrap();
            assert!(report.is_damaged() && report.corrupt.len() == 1, "{place}");
            assert_eq!(report.corrupt[0].oid, r.damaged.first[0].oid);
            assert!(g.store.get(&another).unwrap().get("redacted").is_none());

            // Another one does what this one was to do, but this one stays until it is removed.
            g.redaction("again", "human:a", Some(&admin));
            let r = g.apply();
            assert_eq!((r.applied, r.damaged.count), (1, 1));
            assert_eq!(g.content(), b"[REDACTED: again]");
            fs::remove_file(&file).unwrap();
            assert!(g.apply().damaged.is_empty());
            assert!(!g.store.fsck(false).unwrap().is_damaged());

            // Without the signature nobody is known to have said anything.
            m.remove("sig");
            fs::write(&file, form(&Value::Obj(m))).unwrap();
            assert!(g.apply().damaged.is_empty());
            assert!(!g.store.fsck(false).unwrap().is_damaged());
        }
    }
}

#[test]
fn any_copy_of_a_redaction_may_be_the_one_an_admin_signed() {
    for signed_one in 0..3 {
        let (g, admin) = with_admin();
        let body = redaction_of(&g.blob, "leak");
        for n in 0..3 {
            let signer = (n == signed_one).then_some(&admin);
            let (oid, v) = nested_redaction(&body, 200, signer);
            let raw = FORMS[0](&v);
            match n {
                2 => write_object(&g.store, &oid, &raw),
                _ => write_pack(&g.store, n, &[(oid, raw)]),
            }
        }
        for applied in [1, 0] {
            let r = g.apply();
            assert_eq!((r.applied, r.foreign.count), (applied, 0), "{signed_one}");
            assert_eq!(g.content(), b"[REDACTED: leak]");
        }
    }
}

#[test]
fn a_redaction_made_anew_and_the_one_before_it_settle_on_the_same_mark() {
    let (g, admin) = with_admin();
    let (old, v) = nested_redaction(&redaction_of(&g.blob, "old"), 200, Some(&admin));
    write_object(&g.store, &old, &FORMS[0](&v));
    let new = g.redaction("new", "human:a", Some(&admin));
    for applied in [1, 0] {
        assert_eq!(g.apply().applied, applied);
        let blob = g.store.get(&g.blob).unwrap();
        assert_eq!(
            blob.str_field("redactionOid"),
            Some(&old.clone().max(new.clone())[..])
        );
    }
}

#[cfg(unix)]
#[test]
fn a_redaction_that_the_disk_does_not_give_is_an_error() {
    let g = Governed::new();
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let file = object_file(&g.store, &g.redaction("leak", "human:a", Some(&admin)));
    let raw = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    // Reading a directory fails, whoever does it.
    std::os::unix::fs::symlink(&g._dir.0, &file).unwrap();
    let r = apply_redactions(&g.store);
    assert!(matches!(r, Err(StoreError::Io { path, .. }) if path == file));
    fs::remove_file(&file).unwrap();
    fs::write(&file, raw).unwrap();
    assert_eq!(g.apply().applied, 1);
}

/// A store with one blob, and the means to sign memberships and redactions of that blob.
struct Governed {
    store: ObjectStore,
    blob: String,
    root: Keypair,
    _dir: Scratch,
}

impl Governed {
    fn new() -> Self {
        let dir = Scratch::new();
        let root = keypair();
        let trusted = PublicKey::from_pem(&root.public_key).unwrap();
        let store = dir.store().with_roots([trusted]);
        let blob = store
            .put(&obj(
                r#"{"type":"blob","data":"c2VjcmV0","encoding":"base64"}"#,
            ))
            .unwrap();
        Self {
            store,
            blob,
            root,
            _dir: dir,
        }
    }

    /// Store `body`, signed by `signer` if there is one; returns its oid.
    fn put(&self, body: &str, signer: Option<&Keypair>) -> String {
        self.store.put(&signed(body, signer)).unwrap()
    }

    /// Store a membership of `actor`; `rest` holds its role and any further fields.
    fn member(&self, actor: &str, key: &Keypair, rest: &str, signer: Option<&Keypair>) -> String {
        self.put(&membership(actor, &key.public_key, rest), signer)
    }

    fn redaction(&self, reason: &str, by: &str, signer: Option<&Keypair>) -> String {
        let blob = &self.blob;
        self.put(
            &format!(
                r#"{{"type":"redaction","blobOid":"{blob}","reason":"{reason}","by":"{by}"}}"#
            ),
            signer,
        )
    }

    fn apply(&self) -> Redactions {
        apply_redactions(&self.store).unwrap()
    }

    fn content(&self) -> Vec<u8> {
        let blob = self.store.get(&self.blob).unwrap();
        base64::decode_lenient(blob.str_field("data").unwrap())
    }
}

/// `body` as an object, signed by `signer` if there is one.
fn signed(body: &str, signer: Option<&Keypair>) -> Value {
    let mut v = obj(body);
    if let (Some(k), Value::Obj(m)) = (signer, &mut v) {
        let kind = m["type"].as_str().unwrap().to_owned();
        let sig = identity::sign_message(&k.private_key, &compute_oid(&kind, m).unwrap());
        let sig = format!(
            r#"{{"keyId":"k","alg":"ed25519","sig":"{}"}}"#,
            sig.unwrap()
        );
        m.insert("sig".into(), obj(&sig));
    }
    v
}

fn oid_of(v: &Value) -> String {
    compute_oid(v.str_field("type").unwrap(), v.as_obj().unwrap()).unwrap()
}

/// The body of a membership; `rest` holds its role and any further fields.
fn membership(actor: &str, pem: &str, rest: &str) -> String {
    let pem = pem.replace('\n', "\\n");
    format!(
        r#"{{"type":"membership","actorId":"{actor}","publicKey":"{pem}","issuedBy":"r",{rest}}}"#
    )
}

fn keypair() -> Keypair {
    identity::generate_keypair().unwrap()
}

const ADMIN: &str = r#""role":"admin","createdAt":"2026-01-02""#;
const REVOKED: &str = r#""role":"admin","createdAt":"2026-01-02","revokedAt":"2026-01-03""#;

#[test]
fn an_admin_vouched_for_by_the_root_can_redact() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let refused = [
        g.redaction("unsigned", "human:a", None),
        g.redaction("wrong key", "human:a", Some(&other)),
        g.redaction("wrong name", "human:b", Some(&admin)),
        g.redaction("root is no admin", "r", Some(&g.root)),
    ];
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, refused.len()));
    assert!(refused.iter().all(|o| r.refused.contains(o)));
    assert_eq!(g.content(), b"secret");

    g.redaction("leak", "human:a", Some(&admin));
    let r = g.apply();
    assert_eq!(r.applied, 1);
    assert_eq!(r.admins.governance, Governance::Rooted);
    assert!(!r.admins.is_empty() && r.admins.unverified.is_empty());
    assert_eq!(g.apply().applied, 0, "idempotent");
    assert_eq!(g.content(), b"[REDACTED: leak]");
    assert!(g.store.fsck(false).unwrap().ok());
}

#[test]
fn a_membership_the_root_did_not_sign_makes_no_admin() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let mut unverified = vec![
        g.member("human:b", &other, ADMIN, None),
        g.member("human:c", &other, ADMIN, Some(&other)),
        g.member("human:d", &other, ADMIN, Some(&admin)),
        // Claims the name of a real admin.
        g.member("human:a", &other, ADMIN, Some(&other)),
    ];
    // Signed by the root, but not as an admin.
    g.member("human:e", &other, r#""role":"maintainer""#, Some(&g.root));
    for by in ["human:a", "human:b", "human:c", "human:d", "human:e"] {
        g.redaction("forged", by, Some(&other));
    }
    let mut r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, 5));
    unverified.sort();
    r.admins.unverified.sort();
    assert_eq!(r.admins.unverified, unverified);

    g.redaction("leak", "human:a", Some(&admin));
    assert_eq!(g.apply().applied, 1, "the real admin still counts");
}

#[test]
fn a_membership_changed_after_signing_makes_no_admin() {
    let g = Governed::new();
    let member = keypair();
    let oid = g.member("human:a", &member, r#""role":"reader""#, Some(&g.root));
    let Value::Obj(mut m) = g.store.get(&oid).unwrap() else {
        panic!("an object");
    };
    m.insert("role".into(), "admin".into());
    g.store.overwrite_at(&oid, &Value::Obj(m)).unwrap();
    g.redaction("leak", "human:a", Some(&member));
    // It may have been a revocation, so nobody can tell who is an admin.
    let r = apply_redactions(&g.store);
    assert!(matches!(r, Err(StoreError::Corrupt { oid: at, .. }) if at == oid));
}

#[test]
fn a_revoked_key_stays_revoked() {
    let g = Governed::new();
    let (old, new) = (keypair(), keypair());
    g.member("human:a", &old, ADMIN, Some(&g.root));
    g.member("human:a", &old, REVOKED, Some(&g.root));
    // Neither a later date nor another name brings the key back.
    let later = r#""role":"admin","createdAt":"2099-01-01""#;
    g.member("human:a", &old, later, Some(&g.root));
    g.member("human:b", &old, ADMIN, Some(&g.root));
    g.redaction("a", "human:a", Some(&old));
    g.redaction("b", "human:b", Some(&old));
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (0, 2));
    assert!(r.admins.is_empty());
    assert_eq!(r.admins.governance, Governance::Rooted);

    g.member("human:a", &new, ADMIN, Some(&g.root));
    g.redaction("leak", "human:a", Some(&new));
    assert_eq!(g.apply().applied, 1, "a new key can be appointed");
    assert_eq!(g.content(), b"[REDACTED: leak]");
}

#[test]
fn a_revocation_needs_the_root_signature_too() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.member("human:b", &other, ADMIN, Some(&g.root));
    let unsigned = g.member("human:a", &admin, REVOKED, None);
    let by_admin = r#""role":"admin","revokedAt":"2026-01-04""#;
    let by_admin = g.member("human:a", &admin, by_admin, Some(&other));
    let no_key = r#"{"type":"membership","actorId":"human:a","publicKey":"?","revokedAt":"t"}"#;
    let no_key = g.put(no_key, Some(&g.root));
    g.redaction("leak", "human:a", Some(&admin));
    let r = g.apply();
    assert_eq!(r.applied, 1);
    assert_eq!(r.admins.unverified.len(), 3);
    assert!(
        [unsigned, by_admin, no_key]
            .iter()
            .all(|o| r.admins.unverified.contains(o))
    );
}

/// The ways an object can enter the store, each given both copies in order.
const WRITERS: [fn(&ObjectStore, &[Value]); 3] = [
    |s, copies| {
        for c in copies {
            s.put(c).unwrap();
        }
    },
    |s, copies| {
        s.put_many(copies).unwrap();
    },
    |s, copies| {
        let mut b = s.batch();
        for c in copies {
            b.put(c).unwrap();
        }
        b.commit().unwrap();
    },
];

#[test]
fn the_copy_of_a_membership_the_root_signed_is_the_one_kept() {
    for record in [ADMIN, REVOKED] {
        for write in WRITERS {
            for root_first in [true, false] {
                for (pack_between, pack_after) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    let g = Governed::new();
                    let (admin, other) = (keypair(), keypair());
                    if record == REVOKED {
                        g.member("human:a", &admin, ADMIN, Some(&g.root));
                    }
                    let body = membership("human:a", &admin.public_key, record);
                    let kept = signed(&body, Some(&g.root));
                    let mut unread = obj(&body);
                    if let Value::Obj(m) = &mut unread {
                        m.insert("sig".into(), obj(r#"{"sig":"AAAA"}"#));
                    }
                    let others = [signed(&body, None), signed(&body, Some(&other)), unread];
                    let (first, second) = if root_first {
                        (vec![kept.clone()], others.to_vec())
                    } else {
                        (others.to_vec(), vec![kept.clone()])
                    };
                    if pack_between {
                        write(&g.store, &first);
                        g.store.pack().unwrap();
                        write(&g.store, &second);
                    } else {
                        write(&g.store, &[first, second].concat());
                    }
                    if pack_after {
                        g.store.pack().unwrap();
                    }

                    let oid = oid_of(&kept);
                    let stored = g.store.get(&oid).unwrap();
                    assert_eq!(stored.get("sig"), kept.get("sig"));
                    let logged = g.store.read_obj_log().unwrap();
                    assert_eq!(logged.iter().filter(|o| **o == oid).count(), 1);
                    g.redaction("leak", "human:a", Some(&admin));
                    let r = g.apply();
                    assert_eq!(r.applied, usize::from(record == ADMIN));
                    assert!(r.admins.unverified.is_empty());
                    assert!(g.store.fsck(false).unwrap().ok());
                }
            }
        }
    }
}

#[test]
fn the_newest_pack_wins_however_many_there_are() {
    let g = Governed::new();
    let admin = keypair();
    let body = membership("human:a", &admin.public_key, ADMIN);
    for n in 0..10 {
        g.store.put(&op(n)).unwrap();
        if n == 2 {
            g.put(&body, None);
        }
        g.store.pack().unwrap();
    }
    g.put(&body, Some(&g.root));
    assert_eq!(g.store.pack().unwrap(), 1);
    for store in [&g.store, &ObjectStore::new(&g._dir.0)] {
        let oid = oid_of(&obj(&body));
        assert!(store.get(&oid).unwrap().get("sig").is_some());
    }
}

#[test]
fn a_copy_signed_by_a_preferred_root_replaces_another() {
    let t = Scratch::new();
    let (new, old, admin) = (keypair(), keypair(), keypair());
    let key = |k: &Keypair| PublicKey::from_pem(&k.public_key).unwrap();
    let s = t.store().with_roots([key(&new), key(&old)]);
    let body = membership("human:a", &admin.public_key, REVOKED);
    let (by_new, by_old) = (signed(&body, Some(&new)), signed(&body, Some(&old)));
    let oid = s.put(&by_old).unwrap();
    for copy in [&by_new, &by_old] {
        s.put(copy).unwrap();
        assert_eq!(s.get(&oid).unwrap().get("sig"), by_new.get("sig"));
    }
}

#[test]
fn other_objects_are_not_written_again_once_packed() {
    let t = Scratch::new();
    let s = t.store();
    let oid = s.put(&op(1)).unwrap();
    s.pack().unwrap();
    let again = s.put_many(&[op(1)]).unwrap();
    assert_eq!((&again[0].oid, again[0].existed), (&oid, true));
    assert_eq!(files_under(&s.root().join("objects")), 0);
}

#[test]
fn an_appointed_key_must_be_a_usable_public_key() {
    let g = Governed::new();
    let admin = keypair();
    let mut der = base64::decode_lenient("MCowBQYDK2VwAyEA");
    der.extend([1].into_iter().chain([0; 31]));
    let weak = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        base64::encode(&der)
    );
    let mut unusable: Vec<String> = [&weak, &admin.private_key]
        .map(|pem| g.put(&membership("human:a", pem, ADMIN), Some(&g.root)))
        .into();
    g.redaction("leak", "human:a", Some(&admin));
    let mut r = g.apply();
    assert_eq!(r.applied, 0);
    assert!(r.admins.is_empty());
    unusable.sort();
    r.admins.unverified.sort();
    assert_eq!(r.admins.unverified, unusable);

    // A revocation is read leniently: it still ends the key it names.
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.put(
        &membership("human:a", &admin.private_key, REVOKED),
        Some(&g.root),
    );
    let r = g.apply();
    assert_eq!(r.applied, 0);
    assert_eq!(r.admins.unverified.len(), 2);
}

#[test]
fn redactions_go_by_the_list_of_members_that_was_read() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.member("human:b", &other, ADMIN, Some(&g.root));
    let gone = g.member("human:b", &other, REVOKED, Some(&g.root));
    let no_effect = g.member("human:b", &keypair(), REVOKED, Some(&other));
    let refused = g.redaction("refused", "human:b", Some(&other));
    g.redaction("leak", "human:a", Some(&admin));
    let roster = Roster::load(&g.store).unwrap();
    assert_eq!(roster.revocations(), std::slice::from_ref(&gone));
    assert_eq!(roster.admins().unverified, [no_effect]);
    assert_eq!(roster.admins(), &Admins::load(&g.store).unwrap());
    // It still goes by a revocation that is not there any more.
    fs::remove_file(object_file(&g.store, &gone)).unwrap();
    // One without effect changes nothing.
    g.member("human:a", &admin, REVOKED, Some(&other));
    g.member("human:a", &admin, REVOKED, None);
    assert!(roster.is_current().unwrap());
    let done = roster.apply_redactions().unwrap().unwrap();
    assert_eq!((done.applied, done.refused), (1, vec![refused]));
    assert_eq!(&done.admins, roster.admins());
    assert_ne!(g.content(), b"secret");
}

#[test]
fn the_digest_of_a_list_of_members_changes_with_what_has_an_effect() {
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    let digest = || Roster::load(&g.store).unwrap().digest();
    let mut seen = vec![digest()];
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    seen.push(digest());
    g.member("human:b", &other, ADMIN, None);
    g.member("human:a", &admin, REVOKED, Some(&other));
    assert_eq!(digest(), seen[1]);
    g.member("human:b", &other, ADMIN, Some(&g.root));
    seen.push(digest());
    g.member("human:a", &admin, REVOKED, Some(&g.root));
    seen.push(digest());
    assert_eq!(digest(), seen[3]);
    let different: std::collections::HashSet<_> = seen.iter().collect();
    assert_eq!(different.len(), seen.len());
}

#[test]
fn redactions_wait_for_the_members_to_be_read_again_if_another_came() {
    let revocations: [(&str, bool); 2] = [("new", false), ("signed now", true)];
    for (case, unsigned_first) in revocations {
        let g = Governed::new();
        let admin = keypair();
        g.member("human:a", &admin, ADMIN, Some(&g.root));
        if unsigned_first {
            g.member("human:a", &admin, REVOKED, None);
        }
        let red = g.redaction("leak", "human:a", Some(&admin));
        let roster = Roster::load(&g.store).unwrap();
        assert!(roster.is_current().unwrap(), "{case}");
        g.member("human:a", &admin, REVOKED, Some(&g.root));
        assert!(!roster.is_current().unwrap(), "{case}");
        assert!(roster.apply_redactions().unwrap().is_none(), "{case}");
        assert_eq!(g.content(), b"secret", "{case}");
        let again = Roster::load(&g.store).unwrap();
        let done = again.apply_redactions().unwrap().unwrap();
        assert_eq!((done.applied, done.refused), (0, vec![red]), "{case}");
    }
    // The first member, and a further one.
    let g = Governed::new();
    let (admin, other) = (keypair(), keypair());
    let red = g.redaction("leak", "human:b", Some(&other));
    for (actor, key, applied) in [("human:a", &admin, 0), ("human:b", &other, 1)] {
        let roster = Roster::load(&g.store).unwrap();
        g.member(actor, key, ADMIN, Some(&g.root));
        assert!(roster.apply_redactions().unwrap().is_none(), "{actor}");
        let done = g.apply();
        assert_eq!(done.applied, applied, "{actor}");
        assert_eq!(done.refused.contains(&red), applied == 0, "{actor}");
    }
    // One that is damaged may be a revocation.
    let roster = Roster::load(&g.store).unwrap();
    let revoked = g.member("human:b", &other, REVOKED, Some(&g.root));
    fs::write(object_file(&g.store, &revoked), [0xff; 90]).unwrap();
    let corrupt = |e| matches!(e, StoreError::Corrupt { .. });
    assert!(roster.apply_redactions().is_err_and(corrupt));
}

/// The example of [`Roster`]. `meanwhile` is called with the lock free, before it is taken, and
/// `known` tells the revocations that have to be there.
fn redact_in_order(
    store: &ObjectStore,
    mut meanwhile: impl FnMut(usize),
    known: impl Fn() -> Vec<String>,
) -> Result<Redactions, String> {
    for attempt in 0..=5 {
        let early = (attempt < 5).then(|| Roster::load(store).unwrap());
        meanwhile(attempt);
        let roster = early.unwrap_or_else(|| Roster::load(store).unwrap());
        if !roster.is_current().unwrap() {
            continue;
        }
        if !known().iter().all(|r| roster.revocations().contains(r)) {
            return Err(format!("gone at {attempt}"));
        }
        if let Some(done) = roster.apply_redactions().unwrap() {
            return Ok(done);
        }
    }
    Err("no end".into())
}

#[test]
fn a_revocation_that_just_came_is_told_from_one_that_is_gone() {
    // How often another one comes; from the sixth time on, the list is read with the lock held.
    for times in [0, 1, 3, 5, 6] {
        let g = Governed::new();
        let admin = keypair();
        g.member("human:a", &admin, ADMIN, Some(&g.root));
        g.redaction("leak", "human:a", Some(&admin));
        let known = std::cell::RefCell::new(Vec::new());
        let come = |attempt| {
            if attempt < times {
                let oid = g.member("human:b", &keypair(), REVOKED, Some(&g.root));
                known.borrow_mut().push(oid);
            }
        };
        let done = redact_in_order(&g.store, come, || known.borrow().clone()).unwrap();
        assert_eq!((done.applied, known.borrow().len()), (1, times), "{times}");
        assert_ne!(g.content(), b"secret", "{times}");
    }
    let g = Governed::new();
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let gone = g.member("human:a", &admin, REVOKED, Some(&g.root));
    g.redaction("leak", "human:a", Some(&admin));
    fs::remove_file(object_file(&g.store, &gone)).unwrap();
    // Also if another one comes at the same time.
    for times in [0, 1] {
        let come = |attempt| {
            if attempt < times {
                g.member("human:b", &keypair(), REVOKED, Some(&g.root));
            }
        };
        let told = redact_in_order(&g.store, come, || vec![gone.clone()]);
        assert_eq!(told.unwrap_err(), format!("gone at {times}"));
        assert_eq!(g.content(), b"secret");
    }
}

#[test]
fn what_the_root_signed_without_effect_is_told_as_well() {
    let g = Governed::new();
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let put = |body: &str| g.put(body, Some(&g.root));
    let revoked = put(&membership("human:a", "none", REVOKED));
    let appointed = put(&membership("human:a", "none", ADMIN));
    let no_role = put(&membership(
        "human:a",
        &keypair().public_key,
        r#""createdAt":"x""#,
    ));
    let foreign = g.member("human:a", &admin, REVOKED, Some(&admin));
    let (s, r) = opened(&g);
    assert!(r.ok());
    let told = |oid: &String| {
        let m = r.unverified.first.iter().find(|m| m.oid == *oid).unwrap();
        (m.revocation, m.signed, m.endorsed)
    };
    assert_eq!(told(&revoked), (true, true, true));
    assert_eq!(told(&foreign), (true, true, false));
    assert_eq!(told(&appointed), (false, true, true));
    assert_eq!(told(&no_role), (false, true, true));
    let mut all: Vec<_> = r.unverified.first.iter().map(|m| m.oid.clone()).collect();
    let mut without_effect = Admins::load(&s).unwrap().unverified;
    all.sort();
    without_effect.sort();
    assert_eq!(all, without_effect);
}

#[test]
fn without_a_root_key_nobody_is_an_admin_and_the_result_says_so() {
    let g = Governed::new();
    let admin = keypair();
    let member = g.member("human:a", &admin, ADMIN, Some(&g.root));
    let red = g.redaction("leak", "human:a", Some(&admin));
    let r = apply_redactions(&g._dir.store()).unwrap();
    assert_eq!((r.applied, r.refused), (0, vec![red]));
    assert_eq!(r.admins.governance, Governance::NoRoot);
    assert!(r.admins.is_empty());
    assert_eq!(r.admins.unverified, [member]);
    assert_eq!(g.content(), b"secret");

    assert_eq!(g.apply().applied, 1, "registering the root is enough");
}

#[test]
fn without_memberships_no_redaction_applies_until_they_are_there() {
    let g = Governed::new();
    let admin = keypair();
    let mut refused = vec![
        g.redaction("unsigned", "human:a", None),
        g.redaction("leak", "human:a", Some(&admin)),
    ];
    refused.sort();
    for store in [&g.store, &g._dir.store()] {
        let mut r = apply_redactions(store).unwrap();
        r.refused.sort();
        assert_eq!((r.applied, &r.refused), (0, &refused));
        assert_eq!(r.admins.governance, Governance::Ungoverned);
        assert_eq!(g.content(), b"secret");
    }
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    let r = g.apply();
    assert_eq!((r.applied, r.refused.len()), (1, 1));
    assert_eq!(g.content(), b"[REDACTED: leak]");
}

/// Copies of one redaction by `human:a`: the one `admin` signed, and others that do not count.
fn redaction_copies(g: &Governed, admin: &Keypair) -> (Value, Vec<Value>) {
    let blob = &g.blob;
    let body =
        format!(r#"{{"type":"redaction","blobOid":"{blob}","reason":"leak","by":"human:a"}}"#);
    let mut unread = obj(&body);
    if let Value::Obj(m) = &mut unread {
        m.insert("sig".into(), obj(r#"{"sig":"AAAA"}"#));
    }
    let others = vec![signed(&body, None), unread, signed(&body, Some(&keypair()))];
    (signed(&body, Some(admin)), others)
}

#[test]
fn the_copy_of_a_redaction_an_admin_signed_is_the_one_kept() {
    for write in WRITERS {
        for signed_first in [true, false] {
            for (pack_between, member_with) in [(false, false), (true, false), (false, true)] {
                let g = Governed::new();
                let admin = keypair();
                let member = membership("human:a", &admin.public_key, ADMIN);
                let member = signed(&member, Some(&g.root));
                let (kept, others) = redaction_copies(&g, &admin);
                let (first, second) = match signed_first {
                    true => (vec![kept.clone()], others),
                    false => (others, vec![kept.clone()]),
                };
                if member_with {
                    // Stored one by one, the membership has to come first.
                    let mut all = [first, second].concat();
                    let one_by_one = std::ptr::fn_addr_eq(write, WRITERS[0]);
                    all.insert(if one_by_one { 0 } else { all.len() }, member);
                    write(&g.store, &all);
                } else {
                    g.store.put(&member).unwrap();
                    write(&g.store, &first);
                    if pack_between {
                        g.store.pack().unwrap();
                    }
                    write(&g.store, &second);
                }
                let oid = oid_of(&kept);
                assert_eq!(g.store.get(&oid).unwrap().get("sig"), kept.get("sig"));
                let logged = g.store.read_obj_log().unwrap();
                assert_eq!(logged.iter().filter(|o| **o == oid).count(), 1);
                let r = g.apply();
                assert_eq!((r.applied, r.refused.len()), (1, 0));
                assert!(g.store.fsck(false).unwrap().ok());
            }
        }
    }
}

#[test]
fn a_redaction_nobody_could_check_yet_can_be_stored_again() {
    for write in WRITERS {
        let g = Governed::new();
        let admin = keypair();
        let (kept, others) = redaction_copies(&g, &admin);
        let sig = || g.store.get(&oid_of(&kept)).unwrap().get("sig").cloned();
        // A copy with a signature is kept rather than one without.
        write(&g.store, &others[..1]);
        write(&g.store, &others[1..2]);
        assert_eq!(sig().as_ref(), others[1].get("sig"));
        // Which signature counts is open.
        write(&g.store, std::slice::from_ref(&kept));
        assert_eq!(sig().as_ref(), others[1].get("sig"));

        g.member("human:a", &admin, ADMIN, Some(&g.root));
        let r = g.apply();
        assert_eq!((r.applied, r.refused), (0, vec![oid_of(&kept)]));
        write(&g.store, std::slice::from_ref(&kept));
        assert_eq!(sig().as_ref(), kept.get("sig"));
        assert_eq!(g.apply().applied, 1);
    }
}

#[test]
fn a_batch_looks_at_the_admins_again_when_it_is_committed() {
    for revoked in [false, true] {
        let g = Governed::new();
        let (admin, new) = (keypair(), keypair());
        if revoked {
            g.member("human:a", &admin, ADMIN, Some(&g.root));
        }
        let (by_admin, others) = redaction_copies(&g, &admin);
        let by_new = redaction_copies(&g, &new).0;
        let copies = [
            &others[..],
            &[by_admin.clone(), by_new.clone()],
            &others[..],
        ]
        .concat();
        let mut b = g.store.batch();
        for copy in &copies {
            b.put(copy).unwrap();
        }
        // Who is an admin changes after the batch asked.
        if revoked {
            g.member("human:a", &admin, REVOKED, Some(&g.root));
            g.member("human:a", &new, ADMIN, Some(&g.root));
        } else {
            g.member("human:a", &admin, ADMIN, Some(&g.root));
        }
        b.commit().unwrap();
        let kept = if revoked { by_new } else { by_admin };
        let stored = g.store.get(&oid_of(&kept)).unwrap();
        assert_eq!(stored.get("sig"), kept.get("sig"));
        assert_eq!(g.apply().applied, 1);
    }
}

#[test]
fn a_damaged_redaction_ends_up_as_the_copy_an_admin_signed() {
    for write in WRITERS {
        let g = Governed::new();
        let admin = keypair();
        g.member("human:a", &admin, ADMIN, Some(&g.root));
        let (kept, others) = redaction_copies(&g, &admin);
        let oid = g.store.put(&kept).unwrap();
        fs::write(object_file(&g.store, &oid), [0xff]).unwrap();
        write(&g.store, &others);
        assert!(g.store.get(&oid).is_ok());
        write(&g.store, std::slice::from_ref(&kept));
        assert_eq!(g.store.get(&oid).unwrap().get("sig"), kept.get("sig"));
        assert_eq!(g.apply().applied, 1);
    }
}

#[test]
fn a_redaction_signed_again_with_a_new_key_replaces_the_one_of_a_revoked_key() {
    let g = Governed::new();
    let (old, new) = (keypair(), keypair());
    g.member("human:a", &old, ADMIN, Some(&g.root));
    g.redaction("leak", "human:a", Some(&old));
    g.member("human:a", &old, REVOKED, Some(&g.root));
    g.member("human:a", &new, ADMIN, Some(&g.root));
    assert_eq!(g.apply().applied, 0);
    g.redaction("leak", "human:a", Some(&new));
    assert_eq!(g.apply().applied, 1);
    g.redaction("leak", "human:a", Some(&old));
    assert!(g.apply().refused.is_empty());
}

#[test]
fn while_a_membership_cannot_be_read_no_copy_of_a_redaction_is_preferred() {
    let g = Governed::new();
    let admin = keypair();
    let member = g.member("human:a", &admin, ADMIN, Some(&g.root));
    let (kept, others) = redaction_copies(&g, &admin);
    let oid = g.store.put(&others[1]).unwrap();
    fs::write(object_file(&g.store, &member), [0xff]).unwrap();
    g.store.put(&kept).unwrap();
    assert_eq!(g.store.get(&oid).unwrap().get("sig"), others[1].get("sig"));
    assert!(apply_redactions(&g.store).is_err());
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.store.put(&kept).unwrap();
    assert_eq!(g.apply().applied, 1);
}

#[test]
fn a_clone_is_told_which_redactions_it_did_not_apply() {
    // A blob that was evicted for a redaction without a signature.
    let source = Governed::new();
    let red = source.redaction("leak", "human:a", None);
    let stub = AnyObject::from(redacted_stub("leak", &red));
    source
        .store
        .overwrite_at(&source.blob, &stub.to_value().unwrap())
        .unwrap();
    let objects = source.store.list(None).unwrap();
    let objects: Vec<Value> = objects.collect::<Result<_, _>>().unwrap();

    let g = Governed::new();
    g.store.delete_object(&g.blob).unwrap();
    g.store.put_many(&objects).unwrap();
    let r = g.apply();
    assert_eq!((r.applied, r.refused), (0, vec![red.clone()]));
    assert!(!g.store.has(&g.blob).unwrap());
    // It heals once an admin signs the same redaction.
    let admin = keypair();
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    assert_eq!(g.redaction("leak", "human:a", Some(&admin)), red);
    assert_eq!(g.apply().applied, 1);
    assert_eq!(g.content(), b"[REDACTED: leak]");
}

#[test]
fn every_verified_key_of_an_actor_counts() {
    let g = Governed::new();
    let keys = [keypair(), keypair(), keypair()];
    for k in &keys {
        g.member("human:a", k, ADMIN, Some(&g.root));
    }
    g.member("human:a", &keypair(), ADMIN, None);
    g.member("human:a", &keys[1], REVOKED, Some(&g.root));
    let reds = keys
        .each_ref()
        .map(|k| g.redaction(&k.public_key[40..60], "human:a", Some(k)));
    let r = g.apply();
    assert_eq!(r.refused, [reds[1].clone()], "only the revoked key is out");
}

/// Bodies of every type of object that somebody it names has to sign, where that is `human:a`.
const SIGNED: [&str; 7] = [
    r#""type":"operation","actor":{"kind":"human","id":"human:a"},"lamport":1"#,
    r#""type":"evidence","producedBy":{"kind":"human","id":"human:a"}"#,
    r#""type":"decision","decidedBy":{"kind":"human","id":"human:a"}"#,
    r#""type":"approval","by":"human:a""#,
    r#""type":"release","signedBy":["human:c","human:a"]"#,
    r#""type":"override","by":"human:a""#,
    r#""type":"promotion","by":"human:a""#,
];
const REVIEWER: &str = r#""role":"reviewer","createdAt":"2026-01-02""#;

/// Copies of an object: the one that `member` signed, and others that do not count, of which the
/// last is signed by `other`.
fn signed_copies(body: &str, member: &Keypair, other: &Keypair) -> (Value, Vec<Value>) {
    let body = format!("{{{body}}}");
    let mut unread = obj(&body);
    if let Value::Obj(m) = &mut unread {
        m.insert("sig".into(), obj(r#"{"keyId":"human:a","sig":"AAAA"}"#));
    }
    let others = vec![
        signed(&body, None),
        unread,
        signed(&body, Some(&keypair())),
        signed(&body, Some(other)),
    ];
    (signed(&body, Some(member)), others)
}

#[test]
fn the_copy_that_who_is_named_signed_is_the_one_kept() {
    for (body, write) in SIGNED.iter().flat_map(|b| WRITERS.map(|w| (b, w))) {
        for signed_first in [true, false] {
            for (pack_between, pack_after, member_with) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (true, true, false),
                (false, false, true),
            ] {
                let g = Governed::new();
                let (key, other) = (keypair(), keypair());
                // A member, too, but not the one who is named.
                g.member("human:b", &other, ADMIN, Some(&g.root));
                let member = membership("human:a", &key.public_key, REVIEWER);
                let member = signed(&member, Some(&g.root));
                let (kept, others) = signed_copies(body, &key, &other);
                let (first, second) = match signed_first {
                    true => (vec![kept.clone()], others),
                    false => (others, vec![kept.clone()]),
                };
                if member_with {
                    // Stored one by one, the membership has to come first.
                    let mut all = [first, second].concat();
                    let one_by_one = std::ptr::fn_addr_eq(write, WRITERS[0]);
                    all.insert(if one_by_one { 0 } else { all.len() }, member);
                    write(&g.store, &all);
                } else {
                    g.store.put(&member).unwrap();
                    write(&g.store, &first);
                    if pack_between {
                        g.store.pack().unwrap();
                    }
                    write(&g.store, &second);
                }
                if pack_after {
                    g.store.pack().unwrap();
                }
                let oid = oid_of(&kept);
                assert_eq!(
                    g.store.get(&oid).unwrap().get("sig"),
                    kept.get("sig"),
                    "{body} {signed_first} {pack_between} {pack_after} {member_with}"
                );
                let logged = g.store.read_obj_log().unwrap();
                assert_eq!(logged.iter().filter(|o| **o == oid).count(), 1);
                assert!(g.store.fsck(false).unwrap().ok());
            }
        }
    }
}

#[test]
fn a_signed_copy_is_kept_before_anybody_can_check_it() {
    for body in SIGNED {
        let g = Governed::new();
        let key = keypair();
        let (kept, others) = signed_copies(body, &key, &keypair());
        let rootless = ObjectStore::new(&g._dir.0);
        let sig = || g.store.get(&oid_of(&kept)).unwrap().get("sig").cloned();
        rootless.put(&others[0]).unwrap();
        rootless.put(&others[1]).unwrap();
        assert_eq!(sig().as_ref(), others[1].get("sig"));
        g.store.put(&kept).unwrap();
        assert_eq!(sig().as_ref(), others[1].get("sig"));
        g.member("human:a", &key, REVIEWER, Some(&g.root));
        let put = &g.store.put_many(std::slice::from_ref(&kept)).unwrap()[0];
        assert!(put.existed && put.replaced);
        // Nobody without the root key can tell, so it stays.
        rootless.put(&others[2]).unwrap();
        rootless.pack().unwrap();
        rootless.put(&others[2]).unwrap();
        assert_eq!(sig().as_ref(), kept.get("sig"));
    }
}

#[test]
fn a_copy_signed_with_the_key_of_a_higher_role_is_preferred() {
    let g = Governed::new();
    let [reader, admin, gone, unknown] = [(); 4].map(|()| keypair());
    let role = |role: &str| format!(r#""role":"{role}","createdAt":"t""#);
    g.member("human:a", &reader, &role("reader"), Some(&g.root));
    g.member("human:a", &admin, ADMIN, Some(&g.root));
    g.member("human:a", &gone, ADMIN, Some(&g.root));
    g.member("human:a", &gone, REVOKED, Some(&g.root));
    g.member("human:a", &unknown, &role("owner"), Some(&g.root));
    let body = format!("{{{}}}", SIGNED[2]);
    let by = |k| signed(&body, Some(k));
    // The key id says nothing about who signed, but it has to be the right one for some.
    let mut named = by(&admin);
    if let Value::Obj(m) = &mut named
        && let Some(Value::Obj(sig)) = m.get_mut("sig")
    {
        sig.insert("keyId".into(), "human:a".into());
    }
    let ranked = [by(&gone), by(&reader), by(&admin), named];
    for (better, copy) in ranked.iter().enumerate() {
        let oid = g.store.put(copy).unwrap();
        for worse in ranked[..better].iter().chain([&by(&unknown)]) {
            g.store.put(worse).unwrap();
            if better > 0 {
                assert_eq!(g.store.get(&oid).unwrap().get("sig"), copy.get("sig"));
            }
        }
        g.store.delete_object(&oid).unwrap();
    }
    for copy in &ranked {
        let oid = g.store.put(copy).unwrap();
        assert_eq!(g.store.get(&oid).unwrap().get("sig"), copy.get("sig"));
    }
}

#[test]
fn whoever_stores_a_better_copy_is_told_that_it_replaced_another() {
    for body in SIGNED {
        let g = Governed::new();
        let key = keypair();
        let member = membership("human:a", &key.public_key, REVIEWER);
        let (kept, others) = signed_copies(body, &key, &keypair());
        // Only the membership tells which copy it is, so it takes the place of another.
        let mut objects = others[..2].to_vec();
        objects.extend([kept.clone(), op(7), signed(&member, Some(&g.root))]);
        let puts = g.store.put_many(&objects).unwrap();
        let oids: Vec<String> = puts.iter().map(|p| p.oid.clone()).collect();
        assert_eq!(oids, objects.iter().map(oid_of).collect::<Vec<_>>());
        let told: Vec<_> = puts.iter().map(|p| (p.existed, p.replaced)).collect();
        let copy = |existed| (existed, true);
        let other = (false, false);
        assert_eq!(told, [copy(false), copy(true), copy(true), other, other]);
        let again = g.store.put_many(&objects).unwrap();
        assert!(again.iter().all(|p| p.existed && !p.replaced));
    }
}

#[test]
fn an_object_is_logged_again_when_a_better_copy_takes_its_place() {
    for (kind, write) in (0..9).flat_map(|k| WRITERS.map(|w| (k, w))) {
        for pack in [false, true] {
            let g = Governed::new();
            let (key, other) = (keypair(), keypair());
            g.member("human:a", &key, ADMIN, Some(&g.root));
            g.member("human:b", &other, ADMIN, Some(&g.root));
            let (kept, others) = match kind {
                7 => redaction_copies(&g, &key),
                8 => {
                    let body = membership("human:c", "k", REVIEWER);
                    let others = [None, Some(&other)].map(|k| signed(&body, k));
                    (signed(&body, Some(&g.root)), others.to_vec())
                }
                _ => signed_copies(SIGNED[kind], &key, &other),
            };
            let oid = oid_of(&kept);
            let log = || g.store.read_obj_log_lines().unwrap();
            let start = log().len();
            write(&g.store, &others[..1]);
            write(&g.store, &others[..1]);
            assert_eq!(log()[start..], *std::slice::from_ref(&oid), "{oid} {pack}");
            if pack {
                g.store.pack().unwrap();
            }
            write(&g.store, std::slice::from_ref(&kept));
            assert_eq!(log()[start..], [oid.clone(), oid.clone()], "{oid} {pack}");
            // Neither the same copy nor another one that does not count changes anything.
            write(&g.store, &others);
            write(&g.store, std::slice::from_ref(&kept));
            g.store.pack().unwrap();
            write(&g.store, &others);
            write(&g.store, std::slice::from_ref(&kept));
            _ = g.store.remove_leftovers(Duration::ZERO).unwrap();
            assert_eq!(log().len(), start + 2, "{oid} {pack}");
            assert_eq!(g.store.get(&oid).unwrap().get("sig"), kept.get("sig"));

            // Who only wants to know what there is sees it once, and nothing is amiss.
            let once = g.store.read_obj_log().unwrap();
            assert_eq!(once.iter().filter(|o| **o == oid).count(), 1);
            for rebuild in [false, true] {
                let r = g.store.fsck(rebuild).unwrap();
                assert!(r.ok() && r.completed.is_none() && r.rebuilt.is_none());
            }
            assert_eq!(log().len(), start + 2);
        }
    }
}

#[test]
fn every_way_to_store_tells_that_another_copy_was_replaced() {
    for body in SIGNED {
        let g = Governed::new();
        let key = keypair();
        g.member("human:a", &key, REVIEWER, Some(&g.root));
        let (kept, others) = signed_copies(body, &key, &keypair());
        let told = |p: &Put| (p.oid == oid_of(&kept), p.existed, p.replaced);
        let one = |copy| told(&g.store.put_one(copy).unwrap());
        assert_eq!(one(&others[0]), (true, false, false));
        assert_eq!(one(&others[1]), (true, true, true));
        let mut b = g.store.batch();
        b.put(&kept).unwrap();
        let puts = b.commit().unwrap();
        assert_eq!(
            puts.iter().map(told).collect::<Vec<_>>(),
            [(true, true, true)]
        );
        assert_eq!(one(&kept), (true, true, false));
    }
}

#[test]
fn a_repaired_object_is_logged_again_on_a_line_of_its_own() {
    let t = Scratch::new();
    let s = t.store();
    let blob = obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#);
    let oid = s.put(&blob).unwrap();
    let log = s.root().join("objlog");
    fs::write(object_file(&s, &oid), [0xff]).unwrap();
    // Somebody was killed in the middle of a line, which does not count until it ends.
    fs::write(&log, format!("{oid}\noperation_0")).unwrap();
    assert_eq!(s.read_obj_log_lines().unwrap(), [oid.as_str()]);
    assert!(s.put_one(&blob).unwrap().replaced);
    assert_eq!(
        s.read_obj_log_lines().unwrap(),
        [oid.as_str(), "operation_0", oid.as_str()]
    );
    // A log that is not there yet is written whole when it is first read.
    fs::remove_file(&log).unwrap();
    fs::write(object_file(&s, &oid), [0xff]).unwrap();
    let other = s.put_one(&blob).unwrap();
    assert!(other.replaced && !log.exists());
    assert_eq!(s.read_obj_log_lines().unwrap(), [oid]);
}

#[test]
fn a_key_with_several_roles_counts_with_the_highest() {
    // Which membership is read first depends on its oid.
    for n in 0..8 {
        let g = Governed::new();
        let key = keypair();
        for role in ["reader", "admin", "reviewer"] {
            let rest = format!(r#""role":"{role}","createdAt":"{n}""#);
            g.member("human:a", &key, &rest, Some(&g.root));
        }
        g.redaction("leak", "human:a", Some(&key));
        assert_eq!(g.apply().applied, 1);
    }
}

#[test]
fn a_dropped_batch_writes_nothing_and_a_live_one_reads_its_own_writes() {
    let t = Scratch::new();
    let s = t.store();
    let mut b = s.batch();
    let oid = b.put(&op(1)).unwrap();
    b.append_entity_index("file:a", &oid);
    assert!(b.has(&oid).unwrap() && !s.has(&oid).unwrap());
    assert_eq!(
        b.read_op_log().unwrap()[0].meta.as_ref().unwrap().lamport,
        1
    );
    assert_eq!(
        b.read_entity_index("file:a").unwrap(),
        std::slice::from_ref(&oid)
    );
    drop(b);
    assert!(s.read_op_log().unwrap().is_empty());

    let mut b = s.batch();
    b.put(&op(1)).unwrap();
    b.append_entity_index("file:a", &oid);
    b.commit().unwrap();
    assert!(s.has(&oid).unwrap());
    assert_eq!(s.read_entity_index("file:a").unwrap(), [oid]);
}

#[test]
fn another_store_can_pack_while_this_one_is_open() {
    let t = Scratch::new();
    let (a, b) = (t.store(), t.store());
    let oids: Vec<_> = (0..300).map(op).collect();
    let oids: Vec<_> = a
        .put_many(&oids)
        .unwrap()
        .into_iter()
        .map(|p| p.oid)
        .collect();
    let blob = a
        .put(&obj(r#"{"type":"blob","data":"","encoding":"base64"}"#))
        .unwrap();
    assert!(
        !a.has("operation_00").unwrap(),
        "caches the empty pack index"
    );
    assert_eq!(b.pack().unwrap(), 300);
    assert_eq!(
        files_under(&a.root().join("objects")),
        1,
        "the blob stays loose"
    );
    for o in &oids {
        a.get(o).unwrap();
    }
    assert_eq!(a.list_oids(None).unwrap().len(), 301);
    assert!(a.has(&blob).unwrap());
    assert!(a.fsck(false).unwrap().ok());
}

/// The packs of a store, by the oids in each.
fn packed_oids(s: &ObjectStore) -> Vec<Vec<String>> {
    let mut files = pack_files(s, "packs");
    files.retain(|(name, _)| name.ends_with(".idx"));
    files.sort_by_key(|(name, _)| (name.len(), name.clone()));
    let lines = |text: &[u8]| String::from_utf8(text.to_vec()).unwrap();
    let oid = |line: &str| line.split(' ').next().unwrap().to_owned();
    files
        .iter()
        .map(|(_, text)| lines(text).lines().map(oid).collect())
        .collect()
}

/// Packs of this size, however many objects that are.
fn bytes(bytes: usize) -> PackLimit {
    let objects = usize::MAX;
    PackLimit { bytes, objects }
}

#[test]
fn a_part_has_no_more_objects_than_asked_for() {
    for (objects, bytes, calls) in [
        (0, usize::MAX, 10),
        (1, usize::MAX, 10),
        (3, usize::MAX, 4),
        (5, usize::MAX, 2),
        (10, usize::MAX, 1),
        (usize::MAX, usize::MAX, 1),
        // Whichever is reached first.
        (3, 1, 10),
    ] {
        let g = Governed::new();
        let mut oids: Vec<_> = (0..10).map(|n| g.store.put(&op(n)).unwrap()).collect();
        // These stay loose, and do not count.
        for n in 0..4 {
            let damaged = g.put(&format!(r#"{{"type":"note","n":{n}}}"#), None);
            fs::write(object_file(&g.store, &damaged), [0xff; 9]).unwrap();
        }
        oids.sort();
        for call in 1..=calls {
            let done = g.store.pack_up_to(PackLimit { bytes, objects }).unwrap();
            assert!((1..=objects.max(1)).contains(&done.packed), "{done:?}");
            // Damaged ones at the end can be told only by looking.
            assert!(done.more || call == calls, "{objects} {call}");
            for oid in &oids {
                assert!(g.store.get(oid).is_ok());
            }
        }
        let done = g.store.pack_up_to(PackLimit { bytes, objects }).unwrap();
        assert_eq!((done.packed, done.more), (0, false));
        assert_eq!(packed_oids(&g.store).concat(), oids);
    }
}

#[test]
fn packing_in_parts_ends_and_leaves_nothing_out() {
    // The third is larger than a whole part, and one cannot be read.
    for most in [0, 1, 300, 100_000, usize::MAX] {
        let g = Governed::new();
        let mut oids = Vec::new();
        for n in 0..12 {
            let long = "x".repeat(if n == 2 { 5000 } else { 60 });
            oids.push(g.put(&format!(r#"{{"type":"note","n":{n},"x":"{long}"}}"#), None));
        }
        let admin = g.member("human:a", &keypair(), ADMIN, Some(&g.root));
        let damaged = g.put(r#"{"type":"note","damaged":true}"#, None);
        fs::write(object_file(&g.store, &damaged), [0xff; 90]).unwrap();
        oids.push(admin);
        oids.sort();
        let (mut calls, mut count) = (0, 0);
        loop {
            let done = g.store.pack_up_to(bytes(most)).unwrap();
            (calls, count) = (calls + 1, count + done.packed);
            // Each part is complete by itself.
            for oid in &oids {
                assert!(opened(&g).0.get(oid).is_ok(), "{most} {oid}");
            }
            if !done.more {
                break;
            }
            assert!(done.packed > 0 && calls < 20, "{most} {done:?}");
        }
        assert_eq!(count, oids.len(), "{most}");
        let packs = packed_oids(&g.store);
        assert_eq!(packs.concat(), oids, "{most}");
        match most {
            0 | 1 => assert_eq!(packs.len(), oids.len()),
            300 => assert!((4..13).contains(&packs.len()), "{}", packs.len()),
            _ => assert_eq!(packs.len(), 1),
        }
        for (name, data) in pack_files(&g.store, "packs") {
            let n: usize = name.split(['-', '.']).nth(1).unwrap().parse().unwrap();
            if name.ends_with(".pack") && packs[n].len() > 1 {
                assert!(data.len() <= most, "{most} {name} {}", data.len());
            }
        }
        // What cannot be read stays where it can be replaced.
        assert!(object_file(&g.store, &damaged).exists());
        assert_eq!(g.store.pack().unwrap(), 0);
        let again = g.store.pack_up_to(bytes(most)).unwrap();
        assert_eq!((again.packed, again.more), (0, false));
    }
}

#[test]
fn fsck_finds_damage_and_rebuilds_the_log() {
    let t = Scratch::new();
    let s = t.store();
    let (a, b) = (s.put(&op(1)).unwrap(), s.put(&op(2)).unwrap());
    let path = |o: &str| {
        s.root()
            .join("objects")
            .join(&o[10..12])
            .join(format!("{o}.json"))
    };
    fs::remove_file(s.root().join("oplog")).unwrap();
    let r = s.fsck(true).unwrap();
    assert!(!r.ok() && r.rebuilt == Some(2));
    assert!(s.fsck(false).unwrap().ok());

    fs::copy(path(&a), path(&b)).unwrap();
    fs::write(path(&a), [0xa1]).unwrap();
    assert_eq!(s.fsck(false).unwrap().corrupt.len(), 2);
    assert!(matches!(s.get(&a), Err(StoreError::Corrupt { .. })));
}

#[test]
fn fsck_repairs_damaged_lines_of_the_op_log() {
    let t = Scratch::new();
    let s = t.store();
    let ops = [1, 2, 3, 4, 5].map(|n| {
        obj(&format!(
            r#"{{"type":"operation","lamport":{n},"line":"l{n}","workspace":"w{n}"}}"#
        ))
    });
    let oids = ops.each_ref().map(|op| s.put(op).unwrap());
    let path = s.root().join("oplog");
    let whole = fs::read_to_string(&path).unwrap();
    let expected = s.read_op_log().unwrap();
    let line: Vec<&str> = whole.lines().collect();
    let gone = format!("operation_{}", "0".repeat(32));
    let logs = [
        // One is missing.
        format!("{}\n{}\n{}\n{}\n", line[0], line[1], line[2], line[3]),
        // Cut short in the oid, at the end or with the next line right behind it.
        format!(
            "{}\n{}\n{}\n{}\noperation_12",
            line[0], line[1], line[2], line[3]
        ),
        format!(
            "{}\n{}\n{}\noperation_12{}\n{}\n",
            line[0], line[1], line[2], line[3], line[4]
        ),
        // Cut short in the last field, so that it says something else.
        format!(
            "{}\n{}\n{}\n{}{}\n",
            line[0],
            line[1],
            line[2],
            &line[3][..line[3].len() - 1],
            line[4]
        ),
        // Without its fields, mentioned twice, naming something that is gone, and not text.
        format!(
            "{}\n{}\n{gone}\n{}\n{}\n\u{1}\n",
            oids[0], line[1], line[1], line[2]
        ),
    ];
    for (n, log) in logs.iter().enumerate() {
        fs::write(&path, log).unwrap();
        let r = s.fsck(true).unwrap();
        assert!(!r.ops_missing_from_log.is_empty() && r.rebuilt.is_some());
        let mut now = s.read_op_log().unwrap();
        assert_eq!(now.iter().any(|e| e.oid == gone), n == 4);
        now.retain(|e| e.oid != gone);
        // Undamaged lines are where they were.
        assert_eq!(now[1..3], expected[1..3], "{n}");
        now.sort_by_key(|e| e.meta.as_ref().map(|m| m.lamport));
        assert_eq!(now, expected, "{n}");
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() > log.len() && bytes.ends_with(b"\n"));
        let r = s.fsck(true).unwrap();
        assert!(r.ok() && r.rebuilt.is_none());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn fsck_does_not_disturb_those_who_write_meanwhile() {
    let t = Scratch::new();
    let s = t.store();
    s.put(&op(0)).unwrap();
    let path = s.root().join("oplog");
    // Somebody who opened the log before, and writes to it after.
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let late = s.put(&op(1)).unwrap();
    let log = fs::read_to_string(&path).unwrap();
    let (first, second) = log.split_once('\n').unwrap();
    fs::write(&path, format!("{}\n", &first[..20])).unwrap();
    assert_eq!(s.fsck(true).unwrap().rebuilt, Some(2));
    let other = format!("operation_{}\t7\tmain\t\n", "a".repeat(32));
    writer.write_all(other.as_bytes()).unwrap();
    let logged = s.read_op_log().unwrap();
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[2].oid, &other[..42]);
    assert!(second.starts_with(&late));

    // Many at once, with something to repair every time.
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let t = &t;
                scope.spawn(move || {
                    let s = t.store();
                    (0..60).for_each(|n| _ = s.put(&op(100 + w * 100 + n)).unwrap())
                })
            })
            .collect();
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
                log.write_all(b"operation_12\n").unwrap();
                s.fsck(true).unwrap();
            }
        });
        writers.into_iter().for_each(|w| w.join().unwrap());
        done.store(true, Ordering::Relaxed);
    });
    assert!(s.fsck(false).unwrap().ok());
    assert_eq!(s.list_oids(None).unwrap().len(), 242);
}

#[test]
fn fsck_completes_the_object_log_at_its_end() {
    let g = Governed::new();
    let (s, admin) = (&g.store, keypair());
    let member = g.member("human:a", &admin, ADMIN, Some(&g.root));
    let packed = s.put(&op(1)).unwrap();
    s.pack().unwrap();
    let loose = s.put(&op(2)).unwrap();
    // The mark of a blob that never arrived is not an object to offer.
    let body = format!(
        r#"{{"type":"redaction","blobOid":"blob_{}","reason":"r","by":"human:a"}}"#,
        "f".repeat(32)
    );
    g.put(&body, Some(&admin));
    assert_eq!(g.apply().applied, 1);
    let log = s.root().join("objlog");
    let whole = fs::read_to_string(&log).unwrap();
    assert!(s.fsck(true).unwrap().objects_missing_from_log.is_empty());
    assert_eq!(fs::read_to_string(&log).unwrap(), whole);

    let mut missing = vec![member, packed, loose];
    missing.sort();
    let kept: Vec<&str> = whole
        .lines()
        .filter(|l| !missing.iter().any(|m| m == l))
        .collect();
    // The log ends with a line, or in the middle of one.
    for end in ["\n", "\noperation_0"] {
        let start = kept.join("\n") + end;
        fs::write(&log, &start).unwrap();
        for rebuild in [false, true] {
            let r = s.fsck(rebuild).unwrap();
            assert!(!r.ok() && r.ops_missing_from_log.is_empty());
            assert_eq!(r.objects_missing_from_log, missing);
            assert_eq!(r.completed, rebuild.then_some(3));
        }
        let now = fs::read_to_string(&log).unwrap();
        let added = now.strip_prefix(&start).expect("earlier positions stay");
        let added: Vec<&str> = added.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(added, missing);
        let r = s.fsck(true).unwrap();
        assert!(r.ok() && r.completed.is_none());
    }

    // A file that somebody left there does not get in.
    let stray = s.root().join("objects/1");
    fs::create_dir_all(&stray).unwrap();
    fs::write(stray.join("note_1.json"), "{}").unwrap();
    let r = s.fsck(true).unwrap();
    assert!(r.foreign.count == 1 && r.ok());
    fs::remove_dir_all(&stray).unwrap();

    // Without a log there is nothing to complete: it is written whole when it is first read.
    fs::remove_file(&log).unwrap();
    assert!(s.fsck(true).unwrap().objects_missing_from_log.is_empty());
    assert!(!log.exists());
}

#[test]
fn files_that_a_killed_writer_left_are_removed() {
    let t = Scratch::new();
    let s = t.store();
    let blob = s
        .put(&obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#))
        .unwrap();
    s.set_ref("a/b", &blob).unwrap();
    s.write_aux("snapshot/main.cbor", b"x").unwrap();
    s.pack().unwrap();
    fs::create_dir_all(s.root().join("shared/tool")).unwrap();
    let object = object_file(&s, &blob);
    let beside = |file: &Path, end: &str| {
        let name = file.file_name().unwrap().to_str().unwrap();
        file.with_file_name(format!("{name}{end}"))
    };
    let left: Vec<PathBuf> = [
        object.clone(),
        s.root().join("refs/a%2Fb"),
        s.root().join("HEAD"),
        s.root().join("objlog"),
        s.root().join("snapshot/main.cbor"),
        s.root().join("pack-0.idx"),
    ]
    .iter()
    .flat_map(|f| {
        [
            beside(f, ".tmp-12-3"),
            beside(f, ".tmp.new-00000000000000ab-3"),
        ]
    })
    .collect();
    for file in &left {
        fs::write(file, "left").unwrap();
    }
    // Not from this store.
    let foreign = [
        s.root().join("shared/tool/x.tmp-1-2"),
        s.root().join("locks/x.tmp-1-2"),
        s.root().join("notes.tmp"),
    ];
    for file in &foreign {
        fs::write(file, "x").unwrap();
    }
    assert_eq!(s.list_refs().unwrap().len(), 1);
    let hour = Duration::from_secs(3600);
    // Until when to wait goes by the youngest.
    let made = |file: &Path, ago: Duration| {
        let file = fs::File::options().write(true).open(file).unwrap();
        file.set_modified(SystemTime::now() - ago).unwrap();
    };
    let minute = Duration::from_secs(60);
    for (n, file) in left.iter().enumerate() {
        made(file, (10 + n as u32) * minute);
    }
    let some = s.remove_leftovers(hour).unwrap();
    assert_eq!((some.removed, some.undecided), (0, 0));
    let again_in = some.again_in.unwrap();
    assert!(again_in <= 50 * minute && again_in > 49 * minute);
    made(&left[0], 2 * hour);
    let some = s.remove_leftovers(hour).unwrap();
    assert!(some.removed == 1 && some.again_in.is_some());
    assert!(!left[0].exists());
    let rest = s.remove_leftovers(Duration::ZERO).unwrap();
    assert_eq!((rest.removed, rest.again_in), (left.len() - 1, None));
    assert_eq!(s.remove_leftovers(hour).unwrap(), Leftovers::default());
    assert!(left.iter().all(|f| !f.exists()));
    assert!(foreign.iter().all(|f| f.exists()));
    assert_eq!(s.get_head().unwrap(), "main");
    assert_eq!(s.get_ref("a/b").unwrap(), Some(blob.clone()));
    assert!(s.get(&blob).is_ok() && s.fsck(false).unwrap().ok());

    // So nothing that is meant to stay may be named like that.
    for name in ["x.tmp-1-2", "a/x.tmp.new-00000000000000ab-2"] {
        assert!(matches!(
            s.set_ref(name, &blob),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            s.write_aux(name, b""),
            Err(StoreError::Invalid(_))
        ));
    }
}

#[test]
fn hidden_files_among_the_objects_are_passed_over() {
    let t = Scratch::new();
    let s = t.store();
    let oid = s.put(&op(1)).unwrap();
    let file = object_file(&s, &oid);
    fs::write(file.with_file_name(format!("._{oid}.json")), "x").unwrap();
    assert_eq!(s.list_oids(None).unwrap(), std::slice::from_ref(&oid));
    assert!(s.fsck(false).unwrap().ok());
    assert_eq!(s.pack().unwrap(), 1);
    assert!(s.get(&oid).is_ok());
}

#[test]
fn a_pointer_file_shares_one_store() {
    let t = Scratch::new();
    let main = t.0.join("main");
    fs::create_dir_all(&main).unwrap();
    ObjectStore::new(&main).init().unwrap();
    let linked = t.0.join("linked/deep");
    fs::create_dir_all(&linked).unwrap();
    fs::write(t.0.join("linked/.avcs"), "avcsdir:  ../main/.avcs \n").unwrap();
    assert_eq!(resolve_store_dir(&t.0.join("linked")), main.join(".avcs"));
    assert_eq!(find_repo_root(&linked), Some(t.0.join("linked")));
}

#[test]
fn locks_exclude_time_out_and_are_reclaimed() {
    let t = Scratch::new();
    let short = LockOptions {
        max_wait: Duration::from_millis(60),
        ..Default::default()
    };
    let held = acquire(&t.0, "line:feature/x", &short).unwrap();
    assert!(matches!(
        acquire(&t.0, "line:feature/x", &short),
        Err(StoreError::LockTimeout(_))
    ));
    drop(held);
    drop(acquire(&t.0, "line:feature/x", &short).unwrap());

    // A crashed holder: an old stamp is reclaimed. Without one it may still be acquiring.
    fs::create_dir(t.0.join("dead.lock")).unwrap();
    assert!(acquire(&t.0, "dead", &short).is_err());
    fs::write(t.0.join("dead.lock/owner"), "1:1000").unwrap();
    drop(acquire(&t.0, "dead", &short).unwrap());
    assert!(!t.0.join("dead.lock").exists());
}

#[test]
fn a_lock_without_a_stamp_is_reclaimed_once_it_is_old() {
    let t = Scratch::new();
    let opts = LockOptions {
        max_wait: Duration::from_secs(20),
        stale: Duration::from_millis(300),
        heartbeat: None,
    };
    for stamp in [None, Some(""), Some("1:")] {
        let dir = t.0.join("dead.lock");
        fs::create_dir(&dir).unwrap();
        if let Some(stamp) = stamp {
            fs::write(dir.join("owner"), stamp).unwrap();
        }
        let start = Instant::now();
        drop(acquire(&t.0, "dead", &opts).unwrap());
        assert!(start.elapsed() >= Duration::from_millis(200), "not at once");
        assert!(!dir.exists());
    }
}

#[test]
fn a_damaged_copy_is_written_again_when_the_object_comes_again() {
    for write in WRITERS {
        for packed in [false, true] {
            let t = Scratch::new();
            let s = t.store();
            let oid = s.put(&op(1)).unwrap();
            let file = if packed {
                s.pack().unwrap();
                s.root().join("packs/pack-0.pack")
            } else {
                let shard = s.root().join("objects").join(&oid[10..12]);
                shard.join(format!("{oid}.json"))
            };
            let len = fs::metadata(&file).unwrap().len() as usize;
            fs::write(&file, vec![0xff; len]).unwrap();
            assert!(matches!(s.get(&oid), Err(StoreError::Corrupt { .. })));
            write(&s, &[op(1)]);
            assert_eq!(s.get(&oid).unwrap().get("lamport"), op(1).get("lamport"));
            assert_eq!(s.read_obj_log().unwrap(), [oid]);
            assert!(s.fsck(false).unwrap().ok());
        }
    }
}

#[test]
fn a_damaged_membership_is_replaced_only_by_one_the_root_signed() {
    let g = Governed::new();
    let body = membership("human:a", &keypair().public_key, REVOKED);
    let oid = g.put(&body, Some(&g.root));
    let shard = g.store.root().join("objects").join(&oid[11..13]);
    fs::write(shard.join(format!("{oid}.json")), [0xff]).unwrap();
    let plain = signed(&body, None);
    assert!(matches!(g.store.put(&plain), Err(StoreError::Unreadable(o)) if o == oid));
    let put = &g.store.put_many(std::slice::from_ref(&plain)).unwrap()[0];
    assert!(put.existed && put.unreadable);
    assert!(matches!(g.store.get(&oid), Err(StoreError::Corrupt { .. })));

    // It can be read once one of the copies is good, in the same chunk or a later one.
    for between in [0, 200] {
        fs::write(shard.join(format!("{oid}.json")), [0xff]).unwrap();
        let mut objects = vec![plain.clone()];
        objects.extend((0..between).map(|n| signed(&membership("x", &n.to_string(), ADMIN), None)));
        objects.extend([signed(&body, Some(&g.root)), plain.clone()]);
        let puts = g.store.put_many(&objects).unwrap();
        assert!(puts.iter().all(|p| !p.unreadable));
        assert!(g.store.get(&oid).unwrap().get("sig").is_some());
    }
    fs::write(shard.join(format!("{oid}.json")), [0xff]).unwrap();
    g.put(&body, Some(&g.root));
    assert!(g.store.get(&oid).unwrap().get("sig").is_some());
}

#[test]
fn a_damaged_blob_is_written_again_unless_a_record_names_it() {
    let blob = obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#);
    let oid = oid_of(&blob);
    let record = |body: &str| Some(obj(&body.replace("OID", &oid)));
    let undo = r#"{"type":"undo","purged":["OID"]}"#;
    let redaction = r#"{"type":"redaction","blobOid":"OID","reason":"r","by":"b"}"#;
    // The record that goes with the blob, whether it is damaged too, and whether the blob comes
    // back.
    let cases = [
        (None, false, true),
        (record(r#"{"type":"undo","ops":[]}"#), false, true),
        (
            record(r#"{"type":"undo","purged":["blob_00"]}"#),
            false,
            true,
        ),
        (record(undo), false, false),
        (record(redaction), false, false),
        (record(undo), true, false),
    ];
    for (record, record_damaged, back) in &cases {
        let t = Scratch::new();
        let s = t.store();
        let damage = |oid: &str| {
            let shard = &oid.split_once('_').unwrap().1[..2];
            let file = format!("objects/{shard}/{oid}.json");
            fs::write(s.root().join(file), [0xff]).unwrap();
        };
        s.put(&blob).unwrap();
        damage(&oid);
        if let Some(record) = record {
            let record = s.put(record).unwrap();
            if *record_damaged {
                damage(&record);
            }
        }
        let put = &s.put_many(std::slice::from_ref(&blob)).unwrap()[0];
        assert_eq!(put.unreadable, !back, "{record:?}");
        assert_eq!(s.get(&oid).is_ok(), *back, "{record:?}");
    }
}

#[test]
fn whoever_stores_a_blob_that_stays_unreadable_is_told() {
    let blob = obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#);
    let oid = oid_of(&blob);
    let undo = obj(&format!(r#"{{"type":"undo","purged":["{oid}"]}}"#));
    let t = Scratch::new();
    let s = t.store();
    s.put_many(&[blob.clone(), undo]).unwrap();
    let staged_before = {
        let mut b = s.batch();
        fs::remove_file(object_file(&s, &oid)).unwrap();
        b.put(&blob).unwrap();
        b.put(&op(2)).unwrap();
        b.append_entity_index("k", &oid);
        b
    };
    fs::write(object_file(&s, &oid), [0xff]).unwrap();

    let told = |r: Result<(), StoreError>| matches!(r, Err(StoreError::Unreadable(o)) if o == oid);
    assert!(told(s.put(&blob).map(drop)));
    assert!(told(s.batch().put(&blob).map(drop)));
    // The others are stored all the same.
    let puts = s.put_many(&[op(1), blob.clone(), blob.clone()]).unwrap();
    let unreadable: Vec<bool> = puts.iter().map(|p| p.unreadable).collect();
    assert_eq!(unreadable, [false, true, true]);
    assert!(s.has(&puts[0].oid).unwrap());
    assert!(told(staged_before.commit().map(drop)));
    assert!(s.has(&oid_of(&op(2))).unwrap());
    assert_eq!(
        s.read_entity_index("k").unwrap(),
        std::slice::from_ref(&oid)
    );
    assert_eq!(fs::read(object_file(&s, &oid)).unwrap(), [0xff]);

    // Somebody looked into it and wants the content back.
    s.delete_object(&oid).unwrap();
    s.put(&blob).unwrap();
    assert_eq!(s.get(&oid).unwrap().get("data"), blob.get("data"));
    assert!(s.fsck(false).unwrap().ok());
}

fn object_file(s: &ObjectStore, oid: &str) -> PathBuf {
    let shard = &oid.split_once('_').unwrap().1[..2];
    s.root().join(format!("objects/{shard}/{oid}.json"))
}

#[test]
fn a_lock_that_changed_hands_is_left_to_its_new_holder() {
    let t = Scratch::new();
    let opts = LockOptions {
        heartbeat: Some(Duration::from_millis(20)),
        ..Default::default()
    };
    let owner = t.0.join("l.lock/owner");
    let first = acquire(&t.0, "l", &opts).unwrap();
    assert!(first.renew() && first.is_held());
    fs::rename(t.0.join("l.lock"), t.0.join("gone")).unwrap();
    let second = acquire(&t.0, "l", &LockOptions::default()).unwrap();
    let stamp = fs::read_to_string(&owner).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!first.is_held() && !first.renew());
    drop(first);
    assert_eq!(fs::read_to_string(&owner).unwrap(), stamp);
    assert!(second.is_held());
    drop(second);
    assert!(!owner.exists());
}

#[test]
fn waiters_that_reclaim_the_same_lock_all_get_it_in_the_end() {
    let t = Scratch::new();
    let opts = LockOptions {
        max_wait: Duration::from_secs(20),
        stale: Duration::from_millis(500),
        heartbeat: None,
    };
    for _ in 0..100 {
        fs::create_dir(t.0.join("dead.lock")).unwrap();
        fs::write(t.0.join("dead.lock/owner"), "1:1000").unwrap();
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    drop(acquire(&t.0, "dead", &opts).unwrap());
                });
            }
        });
        // One that lost its lock while acquiring it may have left the directory to go stale.
        let _ = fs::remove_dir_all(t.0.join("dead.lock"));
    }
}

#[test]
fn whoever_makes_a_key_slowly_keeps_the_lock_on_it() {
    let t = Scratch::new();
    let ks = Keystore::new(&t.0);
    let held = ks.lock().unwrap();
    // Without the heartbeat the lock would be taken over after 3 of these seconds.
    let (ks, start) = (&ks, Instant::now());
    std::thread::scope(|s| {
        let next = s.spawn(move || {
            let _next = ks.lock().unwrap();
            start.elapsed()
        });
        std::thread::sleep(Duration::from_millis(4500));
        assert!(held.is_held());
        drop(held);
        assert!(next.join().unwrap() >= Duration::from_millis(4500));
    });
}

#[test]
fn a_heartbeat_keeps_a_long_held_lock_alive() {
    let t = Scratch::new();
    // A busy machine may delay the heartbeat, by far less than `stale`.
    let opts = LockOptions {
        max_wait: Duration::from_secs(6),
        stale: Duration::from_secs(4),
        heartbeat: Some(Duration::from_millis(50)),
    };
    let held = acquire(&t.0, "watch", &opts).unwrap();
    // Without the heartbeat the lock would be reclaimed after 4 of these 6 seconds.
    assert!(acquire(&t.0, "watch", &opts).is_err());
    assert!(held.is_held());
    drop(held);
    assert!(!t.0.join("watch.lock").exists());
}

#[test]
fn key_files_are_private_even_when_replacing_a_loose_one() {
    let t = Scratch::new();
    let ks = Keystore::new(&t.0);
    let key = KeyFile {
        actor_id: "human:h".into(),
        private_key: "k".into(),
        actor_kind: None,
        auto: false,
    };
    fs::create_dir_all(t.0.join("private")).unwrap();
    fs::write(t.0.join("private/human:h.json"), "x".repeat(500)).unwrap();
    assert_eq!(
        ks.load("human:h").unwrap(),
        None,
        "unparseable counts as absent"
    );
    let path = ks.save(&key).unwrap();
    assert_eq!(ks.load("human:h").unwrap(), Some(key.clone()));
    assert_eq!(ks.list().unwrap(), ["human:h"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
    }
    assert!(!format!("{key:?}").contains("private"));
    assert!(ks.load("../x").is_err());
}

#[test]
fn a_damaged_object_stays_loose_until_it_is_stored_again() {
    let t = Scratch::new();
    let s = t.store();
    let oids = [1, 2, 3].map(|n| s.put(&op(n)).unwrap());
    let other = raw_object("note", "a").1;
    fs::write(object_file(&s, &oids[0]), [0xff]).unwrap();
    fs::write(object_file(&s, &oids[1]), &other).unwrap();
    for _ in 0..2 {
        s.pack().unwrap();
        let loose = oids.each_ref().map(|oid| object_file(&s, oid).exists());
        assert_eq!(loose, [true, true, false]);
        assert_eq!(s.fsck(false).unwrap().corrupt.len(), 2);
    }
    // Then there is no trace of the damage.
    for n in [1, 2] {
        s.put(&op(n)).unwrap();
    }
    assert_eq!(s.pack().unwrap(), 2);
    assert!(s.fsck(false).unwrap().ok());
}

#[test]
fn a_damaged_file_is_told_whatever_letters_its_name_has() {
    let g = Governed::new();
    let (oid, raw) = raw_object("signs", "a");
    for name in [oid.to_uppercase(), oid.replace('s', "\u{17f}")] {
        let file = g.store.root().join(format!("objects/zz/{name}.json"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, &raw[..raw.len() - 1]).unwrap();
        let r = g.store.fsck(false).unwrap();
        assert!(r.is_damaged() && r.foreign.is_empty(), "{name}: {r:?}");
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn a_copy_that_was_moved_aside_is_put_back_from_any_directory() {
    let g = Governed::new();
    // Its directory is to go with it, so the blob must not be there too.
    let key = loop {
        let key = keypair();
        let oid = oid_of(&obj(&membership("human:a", &key.public_key, REVOKED)));
        if object_file(&g.store, &oid).parent() != object_file(&g.store, &g.blob).parent() {
            break key;
        }
    };
    let oid = g.member("human:a", &key, REVOKED, Some(&g.root));
    let file = object_file(&g.store, &oid);
    let elsewhere = g.store.root().join("objects/ZZ");
    fs::create_dir_all(&elsewhere).unwrap();
    let aside = elsewhere.join(format!("{oid}.json.tmp.old-7"));
    fs::rename(&file, &aside).unwrap();
    fs::remove_dir(file.parent().unwrap()).unwrap();
    _ = g.store.remove_leftovers(Duration::ZERO).unwrap();
    assert!(!aside.exists() && g.store.get(&oid).is_ok());
}

#[test]
fn the_copy_that_the_admin_a_redaction_names_signed_is_found_among_all() {
    // Which copy is loose, and which are packed: 0 has no signature, 1 one of another admin, and 2
    // the one that counts.
    for (loose, packed) in [
        (0, &[2][..]),
        (1, &[2]),
        (0, &[2, 1]),
        (0, &[1, 2]),
        (1, &[2, 0]),
    ] {
        for renamed in [false, true] {
            let (g, admin) = with_admin();
            let other = keypair();
            g.member("human:b", &other, ADMIN, Some(&g.root));
            let copy = |n: usize| {
                let signer = [None, Some(&other), Some(&admin)][n];
                let (oid, v) = nested_redaction(&redaction_of(&g.blob, "leak"), 200, signer);
                (oid, FORMS[0](&v))
            };
            for (n, &which) in packed.iter().enumerate() {
                write_pack(&g.store, n as u32, &[copy(which)]);
            }
            let (oid, raw) = copy(loose);
            write_object(&g.store, &oid, &raw);
            if renamed {
                if !folds_case(&g._dir.0) {
                    continue;
                }
                let file = object_file(&g.store, &oid);
                let name = format!("{}.json", oid.to_uppercase());
                fs::rename(&file, file.with_file_name(name)).unwrap();
            }
            let r = g.apply();
            assert_eq!(
                (r.applied, r.refused.len()),
                (1, 0),
                "{loose} {packed:?} {r:?}"
            );
            assert_eq!(g.content(), b"[REDACTED: leak]");
        }
    }
}

/// The files of a store root that hold packs, by name.
fn pack_files(s: &ObjectStore, dir: &str) -> Vec<(String, Vec<u8>)> {
    let Ok(files) = fs::read_dir(s.root().join(dir)) else {
        return Vec::new();
    };
    let files = files.map(|f| f.unwrap().path());
    let mut files: Vec<_> = files
        .map(|f| {
            (
                f.file_name().unwrap().to_str().unwrap().to_owned(),
                fs::read(&f).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

/// Damages a pack and its index, given where the second of three objects starts and ends.
type Damage = fn(&mut Vec<u8>, &mut String, [usize; 2]);

const DAMAGE: [Damage; 6] = [
    |data, _, [start, _]| data.truncate(start + 9),
    |data, _, [start, end]| data[start..end].fill(0xff),
    // It can be read, but is not what it was.
    |data, _, [start, end]| {
        let text = data[start..end].windows(5).position(|w| w == b"\x64type");
        data[start + text.unwrap() + 1] ^= 1;
    },
    |data, index, [start, _]| {
        data.truncate(start + 9);
        index.truncate(index.find('\n').unwrap() + 30);
    },
    |data, index, [start, _]| {
        data.truncate(start);
        index.truncate(index.find('\n').unwrap() + 30);
    },
    |data, index, _| {
        data.clear();
        index.clear();
        index.push('x');
    },
];

#[test]
fn a_damaged_pack_is_replaced_once_nothing_of_it_is_missing() {
    for (n, damage) in DAMAGE.iter().enumerate() {
        for given_up in [false, true] {
            let g = Governed::new();
            let key = keypair();
            let first = g.put(r#"{"type":"note","n":1}"#, None);
            let member = g.member("human:a", &key, ADMIN, Some(&g.root));
            let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
            let raw = |oid: &String| (oid.clone(), fs::read(object_file(&g.store, oid)).unwrap());
            // The first membership is what the root stands for without the revocation.
            let objects = [raw(&first), raw(&revoked), raw(&member)];
            write_pack(&g.store, 3, &objects);
            for oid in [&first, &revoked] {
                fs::remove_file(object_file(&g.store, oid)).unwrap();
            }
            let base = g.store.root().join("packs/pack-3");
            let start = objects[0].1.len();
            let mut data = fs::read(base.with_extension("pack")).unwrap();
            let mut index = fs::read_to_string(base.with_extension("idx")).unwrap();
            damage(&mut data, &mut index, [start, start + objects[1].1.len()]);
            fs::write(base.with_extension("pack"), &data).unwrap();
            fs::write(base.with_extension("idx"), &index).unwrap();
            let damaged = pack_files(&g.store, "packs");

            // Until the revocation comes again, everything stays and tells of the damage.
            let mut told = Vec::new();
            for _ in 0..2 {
                let (s, r) = opened(&g);
                assert!(r.is_damaged(), "{n}");
                let done = s.salvage(&[]).unwrap();
                assert!(
                    !done.is_complete() && done.set_aside.is_empty(),
                    "{n}: {done:?}"
                );
                assert!(done.memberships.contains(&revoked), "{n}: {done:?}");
                assert_eq!(done.unnamed.is_empty(), n < 3, "{n}: {done:?}");
                assert_eq!(pack_files(&s, "packs"), damaged);
                assert!(opened(&g).1.is_damaged());
                told = [
                    done.memberships,
                    done.missing,
                    done.unconfirmed,
                    done.unnamed,
                ]
                .concat();
            }
            if given_up {
                let done = g.store.salvage(&told).unwrap();
                assert!(
                    done.is_complete() && done.set_aside.len() == 2,
                    "{n}: {done:?}"
                );
            } else {
                g.member("human:a", &key, REVOKED, Some(&g.root));
                g.put(r#"{"type":"note","n":1}"#, None);
                let give_up: &[String] = if n < 3 { &[] } else { &["pack-3.idx".into()] };
                let done = opened(&g).0.salvage(give_up).unwrap();
                assert!(
                    done.is_complete() && done.set_aside.len() == 2,
                    "{n}: {done:?}"
                );
            }
            assert_eq!(pack_files(&g.store, "damaged"), damaged, "{n}");
            let (s, r) = opened(&g);
            assert!(!r.is_damaged() && r.lost.is_empty(), "{n}: {r:?}");
            assert_eq!(s.get(&first).is_ok(), n < 5 || !given_up, "{n}");
            assert!(s.get(&member).is_ok());
            // It was given up knowingly.
            assert_eq!(Admins::load(&s).unwrap().is_empty(), !given_up, "{n}");
            // Again there is nothing to do.
            let files = pack_files(&s, "packs");
            assert_eq!(s.salvage(&[]).unwrap(), Default::default());
            assert_eq!(pack_files(&s, "packs"), files);
        }
    }
}

/// [`reopened`], also if something is lost.
fn opened(g: &Governed) -> (ObjectStore, avcs_store::FsckReport) {
    let trusted = PublicKey::from_pem(&g.root.public_key).unwrap();
    let s = ObjectStore::new(&g._dir.0).with_roots([trusted]);
    _ = s.remove_leftovers(Duration::ZERO).unwrap();
    _ = s.compare_copies().unwrap();
    let report = s.fsck(true).unwrap();
    (s, report)
}

#[test]
fn an_object_that_may_have_lost_its_signature_is_given_up_by_name() {
    let g = Governed::new();
    let raw = |n| {
        (oid_of(&op(n)), {
            let Value::Obj(mut m) = op(n) else { panic!() };
            m.insert("oid".into(), oid_of(&op(n)).into());
            FORMS[0](&Value::Obj(m))
        })
    };
    write_pack(&g.store, 0, &[raw(1), raw(2), raw(3)]);
    let pack = g.store.root().join("packs/pack-0.pack");
    let mut data = fs::read(&pack).unwrap();
    data[raw(1).1.len()..][..raw(2).1.len()].fill(0xff);
    fs::write(&pack, &data).unwrap();
    let oid = &raw(2).0;
    assert_eq!(
        &g.store.salvage(&[]).unwrap().missing,
        std::slice::from_ref(oid)
    );
    // Whoever has it has no signature of it either.
    g.store.put(&op(2)).unwrap();
    let done = g.store.salvage(&[]).unwrap();
    assert_eq!(&done.unconfirmed, std::slice::from_ref(oid));
    assert!(done.missing.is_empty() && !g.store.fsck(false).unwrap().lost.is_empty());
    let done = g.store.salvage(std::slice::from_ref(oid)).unwrap();
    assert_eq!((done.is_complete(), done.recovered), (true, 2));
    assert!(!opened(&g).1.is_damaged());
    for n in 1..4 {
        assert!(g.store.get(&raw(n).0).is_ok());
    }
}

#[test]
fn an_object_of_a_damaged_pack_does_not_make_up_for_itself() {
    let g = Governed::new();
    let [first, second] = [1, 2].map(|n| as_stored(&op(n)));
    write_pack(&g.store, 0, &[first.clone(), second.clone()]);
    let base = g.store.root().join("packs/pack-0");
    let mut data = fs::read(base.with_extension("pack")).unwrap();
    data.extend([0xff; 9]);
    fs::write(base.with_extension("pack"), data).unwrap();
    let mut index = fs::read_to_string(base.with_extension("idx")).unwrap();
    index.truncate(index.find('\n').unwrap() + 1);
    fs::write(base.with_extension("idx"), index).unwrap();
    let done = g.store.salvage(&[]).unwrap();
    assert_eq!(done.missing, [second.0], "{done:?}");
    assert!(!done.unconfirmed.contains(&done.missing[0]));
}

#[test]
fn an_index_with_a_wrong_name_loses_nothing() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    g.member("human:a", &key, REVOKED, Some(&g.root));
    g.store.pack().unwrap();
    let index = g.store.root().join("packs/pack-0.idx");
    let text = fs::read_to_string(&index).unwrap();
    let digit = text.find(' ').unwrap() - 1;
    let other = if text.as_bytes()[digit] == b'0' {
        "1"
    } else {
        "0"
    };
    fs::write(&index, [&text[..digit], other, &text[digit + 1..]].concat()).unwrap();
    assert!(opened(&g).1.is_damaged());
    let done = g.store.salvage(&[]).unwrap();
    // There may have been an object of that name.
    assert_eq!(done.memberships.len(), 1, "{done:?}");
    let done = g.store.salvage(&done.memberships).unwrap();
    assert_eq!((done.is_complete(), done.recovered), (true, 2), "{done:?}");
    assert!(!opened(&g).1.is_damaged() && Admins::load(&g.store).unwrap().is_empty());
}

#[test]
fn what_a_pack_hid_stays_hidden_by_it() {
    // Which copy each pack has; the first one is damaged. The last one is read.
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let body = r#"{"type":"decision","decidedBy":{"id":"human:a"},"n":1}"#;
    let copies = [signed(body, None), signed(body, Some(&key))].map(|v| {
        let Value::Obj(mut m) = v else { panic!() };
        let oid = oid_of(&Value::Obj(m.clone()));
        m.insert("oid".into(), oid.as_str().into());
        (oid, FORMS[0](&Value::Obj(m)))
    });
    let spoiled = (oid_of(&op(5)), vec![0xff; 20]);
    write_pack(&g.store, 0, &[copies[0].clone(), spoiled.clone()]);
    write_pack(&g.store, 1, &copies[1..]);
    let done = g.store.salvage(&[spoiled.0]).unwrap();
    assert!(done.is_complete() && done.recovered == 1, "{done:?}");
    let sig = g.store.get(&copies[0].0).unwrap().get("sig").cloned();
    assert_eq!(sig.as_ref(), signed(body, Some(&key)).get("sig"));
    // All the copies are still there to choose from.
    let r = g.store.fsck(true).unwrap();
    assert!(r.outranked.is_empty() && !r.is_damaged(), "{r:?}");
    let packs = pack_files(&g.store, "packs");
    let has = |raw: &[u8]| {
        packs
            .iter()
            .any(|(_, d)| d.windows(raw.len()).any(|w| w == raw))
    };
    assert!(copies.iter().all(|(_, raw)| has(raw)));
}

#[test]
fn an_object_out_of_place_is_put_in_its_place_and_its_file_set_aside() {
    let g = Governed::new();
    let (key, other) = (keypair(), keypair());
    let member = g.member("human:a", &key, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
    let good = fs::read(object_file(&g.store, &revoked)).unwrap();
    let unsigned = signed(
        &membership("human:a", &key.public_key, REVOKED),
        Some(&other),
    );
    let put = |raw: &[u8]| {
        let stray = g.store.root().join(format!("objects/zz/{revoked}.json"));
        fs::create_dir_all(stray.parent().unwrap()).unwrap();
        fs::write(&stray, raw).unwrap();
        stray
    };
    let place = object_file(&g.store, &revoked);
    let mut lesser = unsigned.as_obj().unwrap().clone();
    lesser.insert("oid".into(), revoked.as_str().into());
    let lesser = FORMS[0](&Value::Obj(lesser));

    // The better copy ends up in place, wherever it was.
    for (stray, there) in [
        (&good, None),
        (&good, Some(&lesser)),
        (&lesser, Some(&good)),
    ] {
        _ = fs::remove_file(&place);
        there
            .iter()
            .for_each(|raw| write_object(&g.store, &revoked, raw));
        let file = put(stray);
        assert!(opened(&g).1.is_damaged());
        let done = g.store.salvage(&[]).unwrap();
        assert!(done.is_complete() && done.set_aside.len() == 1, "{done:?}");
        assert_eq!(&fs::read(&done.set_aside[0]).unwrap(), stray);
        assert!(!file.exists() && fs::read(&place).unwrap() == good);
        assert!(!opened(&g).1.is_damaged());
    }
    // A damaged one stays as long as it may be the only one that a root signed.
    for there in [None, Some(&lesser)] {
        fs::remove_file(&place).unwrap_or_default();
        there
            .iter()
            .for_each(|raw| write_object(&g.store, &revoked, raw));
        let file = put(&good[..good.len() - 1]);
        let done = g.store.salvage(&[]).unwrap();
        assert_eq!(&done.memberships, std::slice::from_ref(&revoked));
        assert!(file.exists() && opened(&g).1.is_damaged());
    }
    // So does another one that nobody can vouch for.
    let another = signed(
        &membership("human:a", &key.public_key, REVOKED),
        Some(&keypair()),
    );
    let another = as_stored(&another).1;
    write_object(&g.store, &revoked, &lesser);
    let file = put(&another);
    let done = g.store.salvage(&[]).unwrap();
    assert_eq!(&done.memberships, std::slice::from_ref(&revoked));
    assert!(file.exists() && done.set_aside.is_empty(), "{done:?}");
    write_object(&g.store, &revoked, &good);
    assert!(g.store.salvage(&[]).unwrap().is_complete());
    assert!(!opened(&g).1.is_damaged() && Admins::load(&g.store).unwrap().is_empty());
    assert!(g.store.get(&member).is_ok());

    // What is no object is left alone.
    let note = g.store.root().join("objects/zz/readme.json");
    fs::write(&note, "x").unwrap();
    assert_eq!(g.store.salvage(&[]).unwrap(), Default::default());
    assert!(note.exists());
}

#[test]
fn a_membership_that_was_given_up_does_not_keep_others_from_being_confirmed() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let decision = signed(
        r#"{"type":"decision","decidedBy":{"id":"human:a"},"n":1}"#,
        Some(&key),
    );
    let unsigned = oid_of(&obj(&membership("human:b", "k", ADMIN)));
    let damaged = [oid_of(&decision), unsigned.clone()].map(|oid| (oid, vec![0xff; 20]));
    write_pack(&g.store, 0, &damaged);
    g.store.put(&decision).unwrap();
    let done = g.store.salvage(&[]).unwrap();
    assert_eq!(done.memberships, std::slice::from_ref(&unsigned));
    let done = g.store.salvage(&[unsigned]).unwrap();
    assert!(done.is_complete() && done.set_aside.len() == 2, "{done:?}");
    assert!(!opened(&g).1.is_damaged());
}

/// The stored form of the object `v`: its oid and its bytes.
fn as_stored(v: &Value) -> (String, Vec<u8>) {
    let (oid, mut m) = (oid_of(v), v.as_obj().unwrap().clone());
    m.insert("oid".into(), oid.as_str().into());
    (oid, FORMS[0](&Value::Obj(m)))
}

#[test]
fn a_membership_that_may_have_lost_its_signature_is_listed_apart() {
    // How the pack is damaged, given where its last object starts, and whether the lesser copy is
    // in a pack.
    let damage: [Damage; 3] = [
        |data, index, [start, _]| {
            data[start..].fill(0xff);
            index.truncate(index[..index.len() - 1].rfind('\n').unwrap() + 30);
        },
        |data, index, [start, _]| {
            data[start..].fill(0xff);
            index.truncate(index[..index.len() - 1].rfind('\n').unwrap() + 1);
        },
        // The line has another name.
        |data, index, [start, _]| {
            data[start..].fill(0xff);
            let line = index[..index.len() - 1].rfind('\n').unwrap() + 1;
            let digit = line + index[line..].find(' ').unwrap() - 1;
            let other = if index.as_bytes()[digit] == b'0' {
                "1"
            } else {
                "0"
            };
            index.replace_range(digit..=digit, other);
        },
    ];
    for (n, damage) in damage.iter().enumerate() {
        for packed in [false, true] {
            let g = Governed::new();
            let key = keypair();
            g.member("human:a", &key, ADMIN, Some(&g.root));
            let body = membership("human:a", &key.public_key, REVOKED);
            let [good, lesser] =
                [Some(&g.root), None].map(|signer| as_stored(&signed(&body, signer)));
            let revoked = &good.0;
            let (ours, others) = (as_stored(&op(1)), as_stored(&op(2)));
            g.store.put(&op(2)).unwrap();
            match packed {
                true => write_pack(&g.store, 0, std::slice::from_ref(&lesser)),
                false => write_object(&g.store, revoked, &lesser.1),
            }
            let objects = [ours.clone(), good.clone()];
            write_pack(&g.store, 1, &objects);
            _ = g.store.fsck(true).unwrap();
            let base = g.store.root().join("packs/pack-1");
            let mut data = fs::read(base.with_extension("pack")).unwrap();
            let mut index = fs::read_to_string(base.with_extension("idx")).unwrap();
            let at = ours.1.len();
            let end = data.len();
            damage(&mut data, &mut index, [at, end]);
            fs::write(base.with_extension("pack"), data).unwrap();
            fs::write(base.with_extension("idx"), index).unwrap();
            let damaged = pack_files(&g.store, "packs");

            // Whatever else is given up, this one stays.
            let mut give_up = Vec::new();
            for _ in 0..3 {
                let (s, r) = opened(&g);
                assert!(r.is_damaged(), "{n} {packed}");
                let done = s.salvage(&give_up).unwrap();
                assert!(!done.is_complete(), "{n} {packed}: {done:?}");
                assert!(done.memberships.contains(revoked), "{n} {packed}: {done:?}");
                let others = [&done.missing, &done.unconfirmed].into_iter().flatten();
                assert!(others.clone().all(|oid| !oid.starts_with("membership_")));
                give_up.extend(others.cloned());
                give_up.extend(done.unnamed);
                give_up.extend(done.memberships.into_iter().filter(|oid| oid != revoked));
                assert_eq!(pack_files(&s, "packs"), damaged);
            }
            // The other objects may have had a signature in this pack, too.
            assert_eq!(give_up.contains(&others.0), n < 2, "{give_up:?}");

            g.store.put(&signed(&body, Some(&g.root))).unwrap();
            let done = opened(&g).0.salvage(&give_up).unwrap();
            assert!(done.is_complete(), "{n} {packed}: {done:?}");
            let (s, r) = opened(&g);
            assert!(!r.is_damaged(), "{n} {packed}: {r:?}");
            assert!(Admins::load(&s).unwrap().is_empty());
            assert!(s.get(&ours.0).is_ok());
        }
    }
}

#[test]
fn an_index_without_its_pack_is_damage_and_no_error() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
    let other = g.store.put(&op(1)).unwrap();
    g.store.pack().unwrap();
    assert!(g.store.get(&revoked).is_ok());
    fs::remove_file(g.store.root().join("packs/pack-0.pack")).unwrap();
    // One that was open all along, and one that is opened now.
    for s in [&g.store, &opened(&g).0] {
        let done = s.salvage(&[]).unwrap();
        assert_eq!(done.memberships.len(), 2, "{done:?}");
        assert!(done.memberships.contains(&revoked) && done.set_aside.is_empty());
        assert_eq!(done.missing, std::slice::from_ref(&other));
        assert!(matches!(Admins::load(s), Err(StoreError::Corrupt { .. })));
        assert!(opened(&g).1.is_damaged());
    }
    g.member("human:a", &key, REVOKED, Some(&g.root));
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let done = g.store.salvage(std::slice::from_ref(&other)).unwrap();
    assert!(done.is_complete() && done.set_aside.len() == 1, "{done:?}");
    let (s, r) = opened(&g);
    assert!(
        !r.is_damaged() && Admins::load(&s).unwrap().is_empty(),
        "{r:?}"
    );
}

#[test]
fn a_pack_without_an_index_is_told_if_it_has_something_of_its_own() {
    for lesser in [false, true] {
        let g = Governed::new();
        let key = keypair();
        g.member("human:a", &key, ADMIN, Some(&g.root));
        let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
        let note = g.put(r#"{"type":"note","n":1}"#, None);
        g.store.pack().unwrap();
        fs::remove_file(g.store.root().join("packs/pack-0.idx")).unwrap();
        let data = pack_files(&g.store, "packs");
        if lesser {
            // A copy without its signature is not as good.
            for body in [REVOKED, ADMIN] {
                let v = signed(&membership("human:a", &key.public_key, body), None);
                let (oid, raw) = as_stored(&v);
                write_object(&g.store, &oid, &raw);
            }
            g.put(r#"{"type":"note","n":1}"#, None);
        }
        let (s, r) = opened(&g);
        assert_eq!(r.corrupt.len(), 1, "{r:?}");
        assert_eq!(r.corrupt[0].oid, "pack-0.pack");
        assert_eq!(pack_files(&s, "packs"), data);
        let done = s.salvage(&[]).unwrap();
        assert!(done.is_complete() && done.set_aside.len() == 1, "{done:?}");
        assert_eq!(pack_files(&s, "damaged"), data);
        let (s, r) = opened(&g);
        assert!(!r.is_damaged(), "{r:?}");
        assert!(Admins::load(&s).unwrap().is_empty());
        assert!(s.get(&revoked).is_ok() && s.get(&note).is_ok());
    }
}

#[test]
fn a_pack_that_was_never_finished_is_no_damage_and_is_set_aside() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let body = membership("human:a", &key.public_key, REVOKED);
    let lesser = as_stored(&signed(&body, None));
    let note = as_stored(&obj(r#"{"type":"note","n":1}"#));
    g.put(r#"{"type":"note","n":1}"#, None);
    // A better copy came since.
    g.member("human:a", &key, REVOKED, Some(&g.root));
    write_pack(&g.store, 0, &[lesser.clone(), note.clone()]);
    fs::remove_file(g.store.root().join("packs/pack-0.idx")).unwrap();
    let files = pack_files(&g.store, "packs");
    assert!(!g.store.fsck(false).unwrap().is_damaged());
    assert_eq!(g.store.salvage(&[]).unwrap(), Default::default());
    // It may still be written.
    _ = g.store.remove_leftovers(Duration::from_secs(3600)).unwrap();
    assert_eq!(pack_files(&g.store, "packs"), files);
    let done = g.store.remove_leftovers(Duration::ZERO).unwrap();
    assert_eq!(done.removed, 1);
    let empty = [("pack-0.pack".to_owned(), Vec::new())];
    assert_eq!(pack_files(&g.store, "packs"), empty);
    assert_eq!(pack_files(&g.store, "damaged"), files);
    assert_eq!(g.store.remove_leftovers(Duration::ZERO).unwrap().removed, 0);

    // Without root keys nobody can tell which copy is the better one.
    write_pack(&g.store, 1, &[lesser]);
    fs::remove_file(g.store.root().join("packs/pack-1.idx")).unwrap();
    let files = pack_files(&g.store, "packs");
    let s = ObjectStore::new(&g._dir.0);
    assert_eq!(s.remove_leftovers(Duration::ZERO).unwrap().removed, 0);
    assert_eq!(pack_files(&s, "packs"), files);
}

#[test]
fn the_names_of_packs_that_were_replaced_stay_taken() {
    let g = Governed::new();
    for n in 1..4 {
        g.store.put(&op(n)).unwrap();
        g.store.pack().unwrap();
    }
    for n in [0, 1] {
        let pack = g.store.root().join(format!("packs/pack-{n}.pack"));
        fs::write(pack, [0xff; 9]).unwrap();
        // The reference implementation takes the number of packs for the name of the next one.
        let done = g.store.salvage(&[]).unwrap();
        let give_up = [done.missing, done.unconfirmed, done.unnamed].concat();
        assert!(g.store.salvage(&give_up).unwrap().is_complete());
        let files = pack_files(&g.store, "packs");
        let packs = files.iter().filter(|(name, _)| name.ends_with(".pack"));
        let next = packs.count();
        assert!(
            !files
                .iter()
                .any(|(name, _)| *name == format!("pack-{next}.pack"))
        );
        // As if it was stopped before the name was taken again.
        let name = g.store.root().join(format!("packs/pack-{n}.pack"));
        fs::remove_file(&name).unwrap();
        _ = g.store.salvage(&[]).unwrap();
        assert!(name.exists());
        fs::remove_file(&name).unwrap();
        _ = g.store.remove_leftovers(Duration::ZERO).unwrap();
        assert_eq!(fs::read(&name).unwrap(), b"");
        // Another pack that has it by now stays as it is.
        fs::write(&name, "x").unwrap();
        _ = g.store.remove_leftovers(Duration::ZERO).unwrap();
        assert_eq!(fs::read(&name).unwrap(), b"x");
        fs::write(&name, "").unwrap();
    }
}

#[test]
fn copies_that_a_damaged_pack_still_has_count() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
    g.store.pack().unwrap();
    let index = g.store.root().join("packs/pack-0.idx");
    let text = fs::read_to_string(&index).unwrap();
    let lines: Vec<_> = text.lines().map(|l| l.split_once(' ').unwrap()).collect();
    let [(a, at_a), (b, at_b)] = lines[..] else {
        panic!("{text}")
    };
    fs::write(&index, format!("{b} {at_a}\n{a} {at_b}\n")).unwrap();
    assert!(opened(&g).1.is_damaged());
    let done = g.store.salvage(&[]).unwrap();
    assert_eq!((done.is_complete(), done.recovered), (true, 2), "{done:?}");
    let (s, r) = opened(&g);
    assert!(!r.is_damaged(), "{r:?}");
    assert!(Admins::load(&s).unwrap().is_empty() && s.get(&revoked).is_ok());
}

#[test]
fn a_pack_that_was_put_back_without_its_index_is_looked_at() {
    let g = Governed::new();
    let key = keypair();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
    g.store.pack().unwrap();
    let pack = g.store.root().join("packs/pack-0.pack");
    let whole = fs::read(&pack).unwrap();
    fs::remove_file(&pack).unwrap();
    g.member("human:a", &key, ADMIN, Some(&g.root));
    let give_up = std::slice::from_ref(&revoked);
    assert!(g.store.salvage(give_up).unwrap().is_complete());
    assert!(!opened(&g).1.is_damaged());

    fs::write(&pack, &whole).unwrap();
    let (s, r) = opened(&g);
    let told: Vec<_> = r.corrupt.iter().map(|c| c.oid.as_str()).collect();
    assert_eq!(told, ["pack-0.pack"]);
    assert_eq!(fs::read(&pack).unwrap(), whole);
    let done = s.salvage(&[]).unwrap();
    assert!(done.is_complete() && done.set_aside.len() == 1, "{done:?}");
    let (s, r) = opened(&g);
    assert!(!r.is_damaged(), "{r:?}");
    assert!(Admins::load(&s).unwrap().is_empty() && s.get(&revoked).is_ok());
}

#[test]
fn salvaging_ends_after_the_index_was_set_aside_alone() {
    for (n, damage) in DAMAGE.iter().enumerate() {
        let g = Governed::new();
        let objects = [1, 2, 3].map(|n| as_stored(&obj(&format!(r#"{{"type":"note","n":{n}}}"#))));
        write_pack(&g.store, 0, &objects);
        _ = g.store.fsck(true).unwrap();
        let base = g.store.root().join("packs/pack-0");
        let mut data = fs::read(base.with_extension("pack")).unwrap();
        let mut index = fs::read_to_string(base.with_extension("idx")).unwrap();
        let start = objects[0].1.len();
        damage(&mut data, &mut index, [start, start + objects[1].1.len()]);
        fs::write(base.with_extension("pack"), &data).unwrap();
        fs::write(base.with_extension("idx"), index).unwrap();
        let done = g.store.salvage(&[]).unwrap();
        let give_up = [
            done.memberships,
            done.missing,
            done.unconfirmed,
            done.unnamed,
        ]
        .concat();
        assert!(!give_up.is_empty(), "{n}");
        assert!(g.store.salvage(&give_up).unwrap().is_complete(), "{n}");
        // As if it was stopped halfway, or a person put the pack back.
        fs::write(base.with_extension("pack"), &data).unwrap();
        let (s, _) = opened(&g);
        let done = s.salvage(&give_up).unwrap();
        // It asks about what the pack alone does not tell, and once only.
        let more = [done.missing, done.unconfirmed, done.unnamed].concat();
        assert!(more.len() <= 1, "{n}: {give_up:?} {more:?}");
        let done = s.salvage(&[give_up, more].concat()).unwrap();
        assert!(done.is_complete(), "{n}: {done:?}");
        let (_, r) = opened(&g);
        assert!(!r.is_damaged(), "{n}: {r:?}");
        assert_eq!(fs::read(base.with_extension("pack")).unwrap(), b"");
    }
}

#[test]
fn a_blob_in_a_pack_that_may_have_been_evicted_is_only_set_aside() {
    for (record, withheld) in [("undo", true), ("note", false)] {
        for together in [false, true] {
            let g = Governed::new();
            let blob = as_stored(&obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#));
            let json = format!(r#"{{"type":"{record}","purged":["{}"]}}"#, blob.0);
            let mut objects = vec![blob.clone()];
            match together {
                true => objects.push(as_stored(&obj(&json))),
                false => _ = g.put(&json, None),
            }
            write_pack(&g.store, 0, &objects);
            fs::remove_file(g.store.root().join("packs/pack-0.idx")).unwrap();
            let done = g.store.salvage(&[]).unwrap();
            assert!(done.is_complete(), "{done:?}");
            assert_eq!(done.withheld.contains(&blob.0), withheld, "{done:?}");
            assert_eq!(g.store.get(&blob.0).is_ok(), !withheld);
            assert!(!opened(&g).1.is_damaged());
        }
    }
}

#[test]
fn a_blob_that_may_have_been_evicted_is_not_put_in_its_place() {
    for (record, withheld) in [("undo", true), ("redaction", true), ("note", false)] {
        let g = Governed::new();
        let blob = &g.blob;
        g.put(
            &format!(
                r#"{{"type":"{record}","purged":["{blob}"],"blobOid":"{blob}","reason":"r","by":"human:a"}}"#
            ),
            None,
        );
        let file = object_file(&g.store, blob);
        let raw = fs::read(&file).unwrap();
        let stray = g.store.root().join(format!("objects/zz/{blob}.json"));
        fs::create_dir_all(stray.parent().unwrap()).unwrap();
        fs::rename(&file, &stray).unwrap();
        let done = g.store.salvage(&[]).unwrap();
        assert_eq!(done.withheld.contains(blob), withheld, "{record}: {done:?}");
        assert_eq!((file.exists(), stray.exists()), (!withheld, false));
        assert_eq!(fs::read(&done.set_aside[0]).unwrap(), raw);
        // A person may still want it back.
        g.store
            .put(&obj(
                r#"{"type":"blob","data":"c2VjcmV0","encoding":"base64"}"#,
            ))
            .unwrap();
        assert_eq!(g.content(), b"secret");
    }
}

#[test]
fn an_index_that_was_set_aside_does_not_answer_for_another_pack() {
    let g = Governed::new();
    let objects = [1, 2].map(|n| as_stored(&obj(&format!(r#"{{"type":"note","n":{n}}}"#))));
    write_pack(&g.store, 0, &objects);
    let base = g.store.root().join("packs/pack-0");
    fs::create_dir_all(g.store.root().join("damaged")).unwrap();
    let index = g.store.root().join("damaged/pack-0.idx");
    fs::rename(base.with_extension("idx"), index).unwrap();
    // The first object is the same.
    let other = [&objects[0].1[..], &vec![0xff; objects[1].1.len()]].concat();
    fs::write(base.with_extension("pack"), other).unwrap();
    g.put(r#"{"type":"note","n":2}"#, None);
    let done = opened(&g).0.salvage(&[]).unwrap();
    assert_eq!(done.unnamed, ["pack-0.pack"]);
    let done = g.store.salvage(&done.unnamed).unwrap();
    assert!(done.is_complete(), "{done:?}");
    assert!(!opened(&g).1.is_damaged());
}

#[test]
fn an_index_that_was_set_aside_tells_what_else_there_was() {
    let g = Governed::new();
    let objects = [1, 2].map(|n| as_stored(&obj(&format!(r#"{{"type":"note","n":{n}}}"#))));
    write_pack(&g.store, 0, &objects);
    let base = g.store.root().join("packs/pack-0");
    fs::create_dir_all(g.store.root().join("damaged")).unwrap();
    let index = g.store.root().join("damaged/pack-0.idx");
    fs::rename(base.with_extension("idx"), index).unwrap();
    fs::write(base.with_extension("pack"), &objects[0].1).unwrap();
    let done = opened(&g).0.salvage(&[]).unwrap();
    assert_eq!(done.missing, [&objects[1].0[..]], "{done:?}");
    assert!(g.store.salvage(&done.missing).unwrap().is_complete());
    assert!(g.store.get(&objects[0].0).is_ok());
}

#[test]
fn an_object_with_an_address_that_is_wrong_is_told() {
    // Whether what is written there still looks like an address.
    for is_one in [false, true] {
        let g = Governed::new();
        let key = keypair();
        g.member("human:a", &key, ADMIN, Some(&g.root));
        let body = membership("human:a", &key.public_key, REVOKED);
        let (oid, mut raw) = as_stored(&signed(&body, Some(&g.root)));
        let at = raw.windows(oid.len()).position(|w| w == oid.as_bytes());
        match is_one {
            true => raw[at.unwrap()] ^= 1,
            false => raw[at.unwrap() + oid.len() - 1] = b'~',
        }
        write_pack(&g.store, 0, &[(oid, raw)]);
        fs::remove_file(g.store.root().join("packs/pack-0.idx")).unwrap();
        let (s, r) = opened(&g);
        assert!(r.is_damaged());
        let done = s.salvage(&[]).unwrap();
        assert_eq!(
            (done.unnamed.len(), done.missing.len()),
            (usize::from(!is_one), usize::from(is_one))
        );
        assert!(opened(&g).1.is_damaged());
        let give_up = [done.unnamed, done.missing].concat();
        assert!(s.salvage(&give_up).unwrap().is_complete());
        assert!(!opened(&g).1.is_damaged());
    }
}

#[test]
fn a_blob_that_another_pack_has_is_told_apart_from_one_that_is_gone() {
    let blob = as_stored(&obj(r#"{"type":"blob","data":"eA==","encoding":"base64"}"#));
    for elsewhere in [false, true] {
        let g = Governed::new();
        g.put(
            &format!(r#"{{"type":"undo","purged":["{}"]}}"#, blob.0),
            None,
        );
        let note = as_stored(&obj(r#"{"type":"note"}"#));
        write_pack(&g.store, 0, &[blob.clone(), note]);
        fs::remove_file(g.store.root().join("packs/pack-0.idx")).unwrap();
        if elsewhere {
            write_pack(&g.store, 1, std::slice::from_ref(&blob));
        }
        let done = g.store.salvage(&[]).unwrap();
        assert!(done.is_complete(), "{done:?}");
        let (told, other) = match elsewhere {
            true => (&done.still_read, &done.withheld),
            false => (&done.withheld, &done.still_read),
        };
        assert_eq!((&told[..], &other[..]), (&[blob.0.clone()][..], &[][..]));
        assert_eq!(g.store.get(&blob.0).is_ok(), elsewhere);
    }
}

#[test]
fn a_membership_that_no_root_confirms_is_told_and_is_no_damage() {
    let other_root = keypair();
    for packed in [false, true] {
        let g = Governed::new();
        let key = keypair();
        let admin = g.member("human:a", &key, ADMIN, Some(&g.root));
        assert!(g.store.fsck(true).unwrap().unverified.is_empty());
        let bare = g.member("human:b", &keypair(), ADMIN, None);
        let revoked = g.member("human:a", &key, REVOKED, Some(&g.root));
        let foreign = g.member("human:c", &keypair(), REVOKED, Some(&other_root));
        assert_eq!(opened(&g).1.unverified.count, 2);
        // The signature is not what it was.
        let file = object_file(&g.store, &revoked);
        let mut raw = fs::read(&file).unwrap();
        let sig = g.store.get(&revoked).unwrap();
        let sig = sig.get("sig").unwrap().str_field("sig").unwrap().to_owned();
        let at = raw.windows(sig.len()).position(|w| w == sig.as_bytes());
        let at = at.unwrap();
        raw[at] = if raw[at] == b'A' { b'B' } else { b'A' };
        fs::write(&file, raw).unwrap();
        if packed {
            g.store.pack().unwrap();
        }
        let (s, r) = opened(&g);
        assert!(r.ok(), "{r:?}");
        let mut told: Vec<_> = r.unverified.first.iter().collect();
        told[..2].sort_by_key(|m| m.oid != revoked);
        let told: Vec<_> = told
            .iter()
            .map(|m| (&m.oid, m.revocation, m.signed))
            .collect();
        let all = [
            (&revoked, true, true),
            (&foreign, true, true),
            (&bare, false, false),
        ];
        assert_eq!(told, all, "{packed}");
        assert!(!told.iter().any(|(oid, ..)| **oid == admin));
        // Without root keys nobody can tell.
        let unrooted = ObjectStore::new(&g._dir.0);
        assert!(unrooted.fsck(false).unwrap().unverified.is_empty());
        // The signed copy again takes it off the list.
        g.member("human:a", &key, REVOKED, Some(&g.root));
        assert_eq!(opened(&g).1.unverified.count, 2);
        assert!(Admins::load(&s).unwrap().is_empty());
    }
}

/// Where versions before the shard was taken from the hash put an object whose type has a `_`.
fn former_file(s: &ObjectStore, oid: &str) -> PathBuf {
    let shard = &oid.split_once('_').unwrap().1[..2];
    s.root()
        .join("objects")
        .join(shard)
        .join(format!("{oid}.json"))
}

fn own_file(s: &ObjectStore, oid: &str) -> PathBuf {
    let shard = &oid.rsplit_once('_').unwrap().1[..2];
    s.root()
        .join("objects")
        .join(shard)
        .join(format!("{oid}.json"))
}

fn record(kind: &str, n: usize) -> Value {
    obj(&format!(r#"{{"type":"{kind}","n":{n}}}"#))
}

/// Store `value` and move it to where earlier versions put it.
fn put_formerly(s: &ObjectStore, value: &Value) -> String {
    let oid = s.put(value).unwrap();
    let former = former_file(s, &oid);
    fs::create_dir_all(former.parent().unwrap()).unwrap();
    fs::rename(own_file(s, &oid), former).unwrap();
    oid
}

#[test]
fn the_shard_is_the_start_of_the_hash_whatever_the_type() {
    let dir = Scratch::new();
    let s = dir.store().without_fsync();
    for kind in ["new_run", "new_server_key", "new_approval"] {
        let records: Vec<Value> = (0..1000).map(|n| record(kind, n)).collect();
        let mut shards = std::collections::HashMap::<String, usize>::new();
        for put in s.put_many(&records).unwrap() {
            assert!(own_file(&s, &put.oid).exists());
            let shard = put.oid.rsplit_once('_').unwrap().1[..2].to_owned();
            *shards.entry(shard).or_default() += 1;
        }
        assert!(shards.len() > 200, "{kind}: {}", shards.len());
        assert!(shards.values().all(|n| *n < 20), "{kind}");
    }
    // For a type without a `_` this is where it always was.
    let oid = s.put(&op(1)).unwrap();
    assert_eq!(own_file(&s, &oid), former_file(&s, &oid));
    assert!(own_file(&s, &oid).exists());
    assert_eq!(s.list_oids(None).unwrap().len(), 3001);
    assert!(s.fsck(false).unwrap().ok());
}

#[test]
fn what_is_where_earlier_versions_put_it_is_an_object() {
    let dir = Scratch::new();
    let s = dir.store();
    let value = record("new_run", 1);
    let oid = put_formerly(&s, &value);
    assert!(s.has(&oid).unwrap() && s.get(&oid).is_ok());
    assert!(s.loose_age(&oid).unwrap().is_some());
    assert_eq!(s.list_oids(Some("new_run")).unwrap(), [oid.as_str()]);
    let r = s.fsck(false).unwrap();
    assert!(r.ok() && r.foreign.is_empty(), "{r:?}");
    // It is stored already, so nothing is written.
    let put = &s.put_many(std::slice::from_ref(&value)).unwrap()[0];
    assert!(put.existed && !put.replaced && !own_file(&s, &oid).exists());
    assert_eq!(s.pack().unwrap(), 1);
    assert!(!former_file(&s, &oid).exists() && !own_file(&s, &oid).exists());
    assert!(s.get(&oid).is_ok() && s.fsck(false).unwrap().ok());
    assert_eq!(s.pack().unwrap(), 0);

    let oid = put_formerly(&s, &record("new_run", 2));
    s.delete_object(&oid).unwrap();
    assert!(!s.has(&oid).unwrap());
}

#[test]
fn a_copy_in_its_place_or_in_a_pack_comes_before_a_former_one() {
    let dir = Scratch::new();
    let s = dir.store();
    let value = record("new_server_key", 1);
    let oid = put_formerly(&s, &value);
    let former = former_file(&s, &oid);
    fs::write(&former, [0xff]).unwrap();
    assert!(s.get(&oid).is_err());
    assert_eq!(s.fsck(false).unwrap().corrupt.len(), 1);

    let put = &s.put_many(std::slice::from_ref(&value)).unwrap()[0];
    assert!(put.replaced && !put.unreadable && own_file(&s, &oid).exists());
    for packed in [false, true] {
        assert!(former.exists() && s.get(&oid).is_ok(), "{packed}");
        assert_eq!(s.list_oids(None).unwrap(), [oid.as_str()]);
        let r = s.fsck(false).unwrap();
        assert!(r.ok() && r.foreign.is_empty(), "{r:?}");
        assert_eq!(s.pack().unwrap(), usize::from(!packed));
    }
    assert!(!own_file(&s, &oid).exists());
}
