//! What is kept of operations while one request is judged, so that each is read and compared with
//! its oid once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::Rc;

use avcs_core::value::Map;
use avcs_core::{Value, decode_cbor, encode_cbor};

use crate::RepoError;
use crate::read::{check_oid, is_oid_of};

/// About how many bytes a [`Memo`] may take up. Operations beyond that are read again each time.
const MAX_BYTES: usize = 64 << 20;
/// About what a name takes up besides its text: its places in the two tables.
const NAME: usize = 96;
/// The same for an operation.
const OPERATION: usize = 64;

/// Operations that are what their oids stand for.
///
/// Each is given back as it was when it was read first, whatever happens to the stored copy
/// meanwhile. So nothing is taken from here that was not compared with its oid. Contents are not
/// kept.
#[derive(Default)]
pub(crate) struct Memo(RefCell<Kept>);

#[derive(Default)]
struct Kept {
    /// By the number of their oid.
    operations: HashMap<u32, Compact>,
    /// Oids by their number, and the other way round.
    names: Vec<Rc<str>>,
    numbers: HashMap<Rc<str>, u32>,
    bytes: usize,
}

/// An operation. Most of what one takes up is the list of those that it was built on, which many
/// others name too.
struct Compact {
    /// Everything else, encoded.
    rest: Box<[u8]>,
    /// The numbers of the oids in the list, if it has one.
    deps: Option<Box<[u32]>>,
}

#[cfg(not(test))]
fn max_bytes() -> usize {
    MAX_BYTES
}

#[cfg(test)]
thread_local! {
    /// [`MAX_BYTES`] in the tests of this thread.
    static ROOM: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_BYTES) };
}

#[cfg(test)]
fn max_bytes() -> usize {
    ROOM.get()
}

/// The list of what an operation was built on.
const DEPS: &str = "causalDeps";

impl Memo {
    /// The operation `oid`, if it is kept, and the oid that it was compared with.
    fn get(&self, oid: &str) -> Option<Operation> {
        let kept = self.0.borrow();
        let (name, number) = kept.numbers.get_key_value(oid)?;
        let Compact { rest, deps } = kept.operations.get(number)?;
        let Ok(Value::Obj(mut fields)) = decode_cbor(rest) else {
            return None;
        };
        if let Some(deps) = deps {
            let names = deps.iter().map(|&n| Value::from(&*kept.names[n as usize]));
            fields.insert(DEPS.to_owned(), Value::Arr(names.collect()));
        }
        Some(Operation {
            obj: Value::Obj(fields),
            checked: Some(name.clone()),
        })
    }

    /// `obj`, stored as `oid`. It is kept if it is what `oid` stands for and there is room.
    fn keep(&self, oid: &str, obj: Value) -> Operation {
        let kept = &mut *self.0.borrow_mut();
        let full = kept.bytes >= max_bytes();
        let checked = match obj.as_obj() {
            Some(fields) if !full && check_oid(oid, &obj).is_ok() => kept.add(oid, fields),
            _ => None,
        };
        Operation { obj, checked }
    }
}

impl Kept {
    /// Keep the operation `oid`. `None` if there is no room for it, or if it names something else
    /// than operations.
    fn add(&mut self, oid: &str, fields: &Map) -> Option<Rc<str>> {
        let deps = match fields.get(DEPS) {
            Some(Value::Arr(deps)) => {
                let numbers = deps.iter().map(|dep| self.number(dep.as_str()?));
                Some(numbers.collect::<Option<Box<[u32]>>>()?)
            }
            Some(_) => return None,
            None => None,
        };
        let rest = fields.iter().filter(|(k, _)| *k != DEPS);
        let rest: Map = rest.map(|(k, v)| (k.clone(), v.clone())).collect();
        let rest = encode_cbor(&Value::Obj(rest)).ok()?.into_boxed_slice();
        let number = self.number(oid)?;
        let more = OPERATION + rest.len() + size_of_val(deps.as_deref().unwrap_or_default());
        self.take(more)?;
        self.operations.insert(number, Compact { rest, deps });
        Some(self.names[number as usize].clone())
    }

    fn number(&mut self, oid: &str) -> Option<u32> {
        if let Some(&number) = self.numbers.get(oid) {
            return Some(number);
        }
        if !is_oid_of("operation", oid) {
            return None;
        }
        self.take(NAME + oid.len())?;
        let (number, name) = (u32::try_from(self.names.len()).ok()?, Rc::<str>::from(oid));
        self.names.push(name.clone());
        self.numbers.insert(name, number);
        Some(number)
    }

    fn take(&mut self, more: usize) -> Option<()> {
        self.bytes = self.bytes.saturating_add(more);
        (self.bytes <= max_bytes()).then_some(())
    }
}

/// An object that is stored under the oid of an operation, or of whatever else an operation names.
pub(crate) struct Operation {
    obj: Value,
    /// The oid that `obj` is known to have.
    checked: Option<Rc<str>>,
}

impl Operation {
    /// Read `oid` with `read`, or take what `memo` keeps of it.
    pub fn read(
        memo: Option<&Memo>,
        oid: &str,
        read: impl FnOnce() -> Result<Value, RepoError>,
    ) -> Result<Self, RepoError> {
        let Some(memo) = memo.filter(|_| is_oid_of("operation", oid)) else {
            let (obj, checked) = (read()?, None);
            return Ok(Self { obj, checked });
        };
        match memo.get(oid) {
            Some(known) => Ok(known),
            None => Ok(memo.keep(oid, read()?)),
        }
    }

    /// Fail unless this is what `oid` stands for.
    pub fn check(&self, oid: &str) -> Result<(), RepoError> {
        match &self.checked {
            Some(checked) if **checked == *oid => Ok(()),
            _ => check_oid(oid, &self.obj),
        }
    }
}

impl Deref for Operation {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.obj
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashSet;

    use avcs_core::identity::{Keypair, sign_message};
    use serde_json::json;

    use super::*;
    use crate::finalize::common::{Repo, keypair};
    use crate::read::{Source, closure, read_operation};
    use crate::{
        Finalize, FoldOptions, Integrate, Integrated, Refusal, Verdict, finalize_message,
        finalize_until, fold_view, integrate, integrate_message,
    };

    /// Give a [`Memo`] this much room while `run` runs.
    fn with_room<T>(bytes: usize, run: impl FnOnce() -> T) -> T {
        let before = ROOM.replace(bytes);
        let done = run();
        ROOM.set(before);
        done
    }

    fn operation(r: &Repo, fields: serde_json::Value) -> String {
        let mut op = json!({ "type": "operation", "declaredPurpose": "p" });
        let more = fields.as_object().unwrap().clone();
        op.as_object_mut().unwrap().extend(more);
        r.put(op, Some(&keypair()))
    }

    /// What is wrong with `oid` once it is read from `store`.
    fn wrong(store: Source, oid: &str) -> bool {
        read_operation(store, oid).unwrap().check(oid).is_err()
    }

    #[test]
    fn an_operation_is_given_back_as_it_was() {
        let r = Repo::new();
        let first = operation(&r, json!({}));
        let absent = format!("operation_{}", "a".repeat(32));
        let kept = [
            json!({ "causalDeps": [] }),
            json!({ "causalDeps": [first, absent, first] }),
            json!({ "more": [15, -3, null, { "causalDeps": ["x"] }], "lamport": 1e15 }),
        ];
        let not_kept = [
            json!({ "causalDeps": [first, "x"] }),
            json!({ "causalDeps": [first, 1] }),
            json!({ "causalDeps": "x" }),
            json!({ "causalDeps": null }),
        ];
        let memo = Memo::default();
        let store = Source::new(&r.store).with(&memo);
        for (all, keeps) in [(&kept[..], true), (&not_kept[..], false)] {
            for fields in all {
                let oid = operation(&r, fields.clone());
                let stored = r.store.get(&oid).unwrap();
                assert_eq!(*read_operation(store, &oid).unwrap(), stored);
                assert_eq!(memo.get(&oid).is_some(), keeps, "{fields}");
                let again = read_operation(store, &oid).unwrap();
                assert_eq!(*again, stored);
                again.check(&oid).unwrap();
                // It is known to be that one, and not whatever it is taken for.
                assert!(again.check(&first).is_err());
            }
        }
    }

    #[test]
    fn what_is_not_what_its_oid_stands_for_is_not_kept() {
        let r = Repo::new();
        let oid = operation(&r, json!({ "causalDeps": [] }));
        let sound = r.store.get(&oid).unwrap();
        r.alter(&oid, "declaredPurpose", json!("another"));
        let memo = Memo::default();
        let store = Source::new(&r.store).with(&memo);
        assert!(wrong(store, &oid) && wrong(store, &oid));
        r.store.overwrite_at(&oid, &sound).unwrap();
        assert!(!wrong(store, &oid));

        // From now on the stored copy does not matter, but it does for the next request.
        r.alter(&oid, "declaredPurpose", json!("another"));
        assert_eq!(*read_operation(store, &oid).unwrap(), sound);
        assert!(!wrong(store, &oid));
        assert!(wrong(Source::new(&r.store), &oid));
        assert!(wrong(Source::new(&r.store).with(&Memo::default()), &oid));
        r.store.delete_object(&oid).unwrap();
        assert_eq!(*read_operation(store, &oid).unwrap(), sound);
        assert!(read_operation(Source::new(&r.store).with(&Memo::default()), &oid).is_err());
    }

    #[test]
    fn contents_are_not_kept() {
        let r = Repo::new();
        let blob = r.blob("x");
        let memo = Memo::default();
        let store = Source::new(&r.store).with(&memo);
        read_operation(store, &blob).unwrap();
        r.store.delete_object(&blob).unwrap();
        assert!(read_operation(store, &blob).is_err());
        assert_eq!(memo.0.borrow().bytes, 0);
    }

    #[test]
    fn there_is_no_more_than_it_has_room_for() {
        let r = Repo::new();
        let mut last = operation(&r, json!({}));
        for _ in 0..50 {
            last = operation(&r, json!({ "causalDeps": [last] }));
        }
        let below = |store: Source| closure(store, [last.clone()], true, &HashSet::new()).unwrap();
        let all = below(Source::new(&r.store));
        assert_eq!(all.len(), 51);
        // One that names too many by itself.
        let names: Vec<String> = (0..200).map(|n| format!("operation_{n:032x}")).collect();
        let large = operation(&r, json!({ "causalDeps": names }));
        with_room(8 << 10, || {
            let memo = Memo::default();
            let store = Source::new(&r.store).with(&memo);
            let stored = r.store.get(&large).unwrap();
            assert_eq!(*read_operation(store, &large).unwrap(), stored);
            assert!(memo.get(&large).is_none());
            assert!(memo.0.borrow().names.len() < 100);
        });
        for (room, least, most) in [(0, 0, 0), (8 << 10, 5, 45), (MAX_BYTES, 51, 51)] {
            with_room(room, || {
                let memo = Memo::default();
                let store = Source::new(&r.store).with(&memo);
                assert_eq!(below(store), all);
                assert_eq!(below(store), all);
                let kept = memo.0.borrow().operations.len();
                assert!((least..=most).contains(&kept), "{kept} in {room}");
            });
        }
    }

    #[test]
    fn it_is_asked_whether_to_go_on_before_each_operation() {
        let r = Repo::new();
        let oid = operation(&r, json!({}));
        let asked = Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) >= 2;
        let memo = Memo::default();
        let store = Source::until(&r.store, &stop).with(&memo);
        read_operation(store, &oid).unwrap();
        read_operation(store, &oid).unwrap();
        assert_eq!(asked.get(), 2);
        assert!(read_operation(store, &oid).err().unwrap().is_stopped());
    }

    /// A repository with a protected `main`.
    struct Team {
        r: Repo,
        ai: Keypair,
        maintainer: Keypair,
    }

    impl Team {
        fn new() -> Self {
            let r = Repo::new();
            r.protection(json!({}));
            let ai = r.member("ai:a", "proposer");
            let maintainer = r.member("human:m", "maintainer");
            Self { r, ai, maintainer }
        }

        fn sign(&self, message: &str) -> String {
            sign_message(&self.maintainer.private_key, message).unwrap()
        }

        fn finalize(&self, cp: &str, stop: &dyn Fn() -> bool) -> Result<Verdict, RepoError> {
            let parent = self.r.store.get_ref("head:main").unwrap();
            let signature = self.sign(&finalize_message("main", cp, parent.as_deref()));
            let request = Finalize {
                view: "main",
                checkpoint: cp,
                parent: parent.as_deref(),
                by: "human:m",
                signature: Some(&signature),
            };
            finalize_until(&self.r.store, &request, stop)
        }

        fn set_head(&self, head: Option<&str>) {
            let refs = self.r.store.root().join("refs");
            for file in std::fs::read_dir(refs).unwrap().flatten() {
                if file.file_name().to_string_lossy().starts_with("head") {
                    std::fs::remove_file(file.path()).unwrap();
                }
            }
            if let Some(head) = head {
                self.r.store.set_ref("head:main", head).unwrap();
            }
            assert_eq!(self.r.store.get_ref("head:main").unwrap().as_deref(), head);
        }

        fn integrate(&self, cp: &str) -> Result<Integrated, RepoError> {
            let signature = self.sign(&integrate_message("main", cp, None));
            let request = Integrate {
                view: "main",
                checkpoint: cp,
                by: "human:m",
                signature: Some(&signature),
                ticket: None,
                dry_run: true,
            };
            integrate(&self.r.store, &request)
        }
    }

    #[test]
    fn an_operation_that_changes_meanwhile_is_judged_as_one_or_the_other() {
        let t = Team::new();
        let below = t.r.write_blob("a", &t.r.blob("1"), &[], &t.ai);
        let op = t.r.write_blob("a", &t.r.blob("2"), &[&below], &t.ai);
        let cp = t.r.checkpoint(&[&op], &t.r.tree_hash());
        let sound = t.r.store.get(&below).unwrap();
        let damage = || t.r.alter(&below, "declaredPurpose", json!("another"));
        damage();
        let damaged = format!("{:?}", t.finalize(&cp, &|| false));
        assert!(!damaged.contains("Finalized"));
        let (mut fine, mut changed) = (0, 0);
        for at in 0.. {
            t.r.store.overwrite_at(&below, &sound).unwrap();
            let asked = Cell::new(0);
            let stop = || {
                if asked.replace(asked.get() + 1) == at {
                    damage();
                }
                false
            };
            let verdict = format!("{:?}", t.finalize(&cp, &stop));
            match verdict == "Ok(Finalized)" {
                true => fine += 1,
                false => {
                    assert_eq!(verdict, damaged, "changed at {at}");
                    changed += 1;
                }
            }
            t.set_head(None);
            if asked.get() <= at {
                break;
            }
        }
        assert!(changed > 0 && fine > changed, "{fine} and {changed}");
    }

    /// Random numbers, the same each time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 20) as usize % n
        }
    }

    /// Store some operations, most of them in order.
    fn random_history(t: &Team, dice: &mut Dice) -> Vec<String> {
        let (r, stranger) = (&t.r, keypair());
        let texts = ["a\nb\nc\nd\n", "a\nB\nc\nd\n", "a\nb\nc\nD\n", "x\n"];
        let blobs = texts.map(|text| r.blob(text));
        let mut ops: Vec<String> = Vec::new();
        for n in 0..4 + dice.below(8) {
            let path = ["f", "g", "h"][dice.below(3)];
            let deps: HashSet<String> = match ops.len() {
                0 => HashSet::new(),
                len => (0..dice.below(4))
                    .map(|_| ops[dice.below(len)].clone())
                    .collect(),
            };
            let mut deps: Vec<String> = deps.into_iter().collect();
            deps.sort();
            let blob = &blobs[dice.below(4)];
            let mut body = json!({ "kind": "put_file", "path": path, "blobOid": blob });
            if dice.below(2) == 0 {
                body["kind"] = json!("edit_file");
                body["baseBlobOid"] = json!(blobs[0]);
            }
            let signer = [&t.ai, &stranger][usize::from(dice.below(5) == 0)];
            let op = r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
                    "actor": { "kind": "ai_agent", "id": "ai:a" },
                    "target": { "entityKind": "file", "entityId": path }, "body": body,
                    "causalDeps": deps, "declaredPurpose": "p", "lamport": n, "createdAt": "t" }),
                Some(signer),
            );
            if std::ptr::eq(signer, &stranger) && dice.below(3) > 0 {
                r.promote(&op, "human:m", &t.maintainer);
            }
            ops.push(op);
        }
        match dice.below(12) {
            0 => r.alter(&ops[0], "declaredPurpose", json!("another")),
            1 => r.store.delete_object(&ops[0]).unwrap(),
            _ => (),
        }
        ops
    }

    #[test]
    fn the_answers_are_the_same_as_without_it() {
        let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
        let mut seen: HashMap<String, usize> = HashMap::new();
        for round in 0..16 {
            let t = Team::new();
            let ops = random_history(&t, &mut dice);
            for _ in 0..2 {
                // What there is now, a part of it, or a tree that is wrong.
                let fold = fold_view(&t.r.store, "main", &FoldOptions::default());
                let (mut heads, mut tree) = match fold {
                    Ok(fold) => (fold.reduction.head_ops, fold.reduction.tree_hash),
                    Err(_) => (ops.clone(), "h".to_owned()),
                };
                if dice.below(3) == 0 {
                    heads = vec![ops[dice.below(ops.len())].clone()];
                    let cp = t.r.checkpoint(&[&heads[0]], "h");
                    if let Ok(Verdict::Refused(Refusal::Tree { actual })) =
                        t.finalize(&cp, &|| false)
                        && dice.below(4) > 0
                    {
                        tree = actual;
                    }
                }
                let heads: Vec<&str> = heads.iter().map(String::as_str).collect();
                let cp = t.r.checkpoint(&heads, &tree);
                let answer = || match t.integrate(&cp) {
                    // The new head has the time in it.
                    Ok(Integrated::Advanced { .. }) => "advanced".to_owned(),
                    answer => format!("{answer:?}"),
                };
                let [without, with] = [0, MAX_BYTES].map(|room| with_room(room, answer));
                assert_eq!(with, without, "round {round}");
                let before = t.r.store.get_ref("head:main").unwrap();
                let parent = before.as_deref();
                let signature = t.sign(&finalize_message("main", &cp, parent));
                let request = Finalize {
                    view: "main",
                    checkpoint: &cp,
                    parent,
                    by: "human:m",
                    signature: Some(&signature),
                };
                let last = Cell::new(0);
                let count = || {
                    last.set(last.get() + 1);
                    false
                };
                let kept = finalize_until(&t.r.store, &request, &count);
                let asked = last.replace(0);
                t.set_head(parent);
                let plain = with_room(0, || finalize_until(&t.r.store, &request, &count));
                assert_eq!(format!("{kept:?}"), format!("{plain:?}"), "round {round}");
                assert_eq!(asked, last.get(), "round {round}");
                let what = match plain {
                    Ok(Verdict::Refused(why)) => why.code().to_owned(),
                    Ok(Verdict::Finalized) => "finalized".to_owned(),
                    Err(_) => "error".to_owned(),
                };
                *seen.entry(what).or_default() += 1;
            }
        }
        assert!(seen.len() >= 4 && seen["finalized"] >= 5, "{seen:?}");
    }
}
