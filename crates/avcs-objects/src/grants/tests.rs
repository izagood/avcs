use std::collections::{BTreeSet, HashMap};

use avcs_core::Value;

use super::{By, Checked, Grants, plain};
use crate::verify::fields;

/// Numbers that look random and are the same each time.
struct Dice(u64);

impl Dice {
    /// A number below `sides`.
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).unwrap() % sides
    }

    fn one<'v, T: ?Sized>(&mut self, of: &[&'v T]) -> &'v T {
        of[self.roll(of.len())]
    }

    fn is(&mut self, percent: usize) -> bool {
        self.roll(100) < percent
    }

    /// Up to `most` keys, each once.
    fn keys(&mut self, most: usize) -> Vec<String> {
        let count = self.roll(most) + 1;
        let keys: BTreeSet<String> = (0..count).map(|_| self.key()).collect();
        keys.into_iter().collect()
    }

    fn key(&mut self) -> String {
        format!("k{}", self.roll(KEYS))
    }
}

const KEYS: usize = 20;
const FOUNDER: &str = "k0";
const TIMES: [&str; 4] = ["1", "2", "3", "4"];

fn quoted(text: Option<&str>) -> String {
    text.map_or("null".to_owned(), |text| format!("\"{text}\""))
}

/// Both ways to follow the same.
struct Both {
    new: Grants,
    plain: plain::Grants,
    dice: Dice,
    made: u32,
    /// How often each thing was said: what was done, or why it was wrong.
    said: HashMap<String, u32>,
}

impl Both {
    fn new(seed: u64) -> Self {
        Self {
            new: Grants::of_founder(FOUNDER, Some("a0")),
            plain: plain::Grants::of_founder(FOUNDER, Some("a0")),
            dice: Dice(seed),
            made: 0,
            said: HashMap::new(),
        }
    }

    /// All computers of the new way, as the plain one has them.
    fn state(&self) -> HashMap<String, plain::Computer> {
        let key_of = |place: usize| (*self.new.places[place].key).to_owned();
        let all = self.new.at.iter().map(|(key, place)| {
            let its = &self.new.places[*place];
            let computer = its.computer.clone().unwrap();
            let power = computer.power;
            let computer = plain::Computer {
                can: power.can,
                grants: computer.grants,
                under: its.links.under.map(key_of),
                account: power.account,
                expires_at: power.expires_at,
            };
            ((**key).to_owned(), computer)
        });
        all.collect()
    }

    fn assert_same(&self) {
        assert_eq!(self.state(), self.plain.0);
        // Who is right under one is told in two ways.
        let mut linked = 0;
        for place in self.new.at.values() {
            let mut before = None;
            for its in self.new.right_under(*place) {
                assert_eq!(self.new.places[its].links.under, Some(*place));
                assert_eq!(self.new.places[its].links.before, before);
                assert!(self.new.places[its].computer.is_some());
                before = Some(its);
                linked += 1;
            }
        }
        let under = self.plain.0.values().filter(|its| its.under.is_some());
        assert_eq!(linked, under.count());
    }

    /// A key that is in, most of the time.
    fn some_key(&mut self) -> String {
        let mut are_in: Vec<&str> = self.plain.0.keys().map(String::as_str).collect();
        are_in.sort_unstable();
        match are_in.is_empty() || self.dice.is(5) {
            true => self.dice.key(),
            false => self.dice.one(&are_in).to_owned(),
        }
    }

    /// Do something, right or wrong, in both ways.
    fn act(&mut self) -> Checked {
        self.made += 1;
        let oid = format!("o{}", self.made);
        let time = self.dice.one(&TIMES[..2]);
        let mut by = self.some_key();
        if self.dice.is(80) {
            let may = |key: &&str| self.plain.0[*key].may("invite", time);
            let mut may: Vec<&str> = self
                .plain
                .0
                .keys()
                .map(String::as_str)
                .filter(may)
                .collect();
            may.sort_unstable();
            if !may.is_empty() {
                by = self.dice.one(&may).to_owned();
            }
        }
        let is_grant = self.dice.is(75);
        let (kind, text) = match is_grant {
            true => ("grant", self.grant(&by)),
            false => self.revoke(&by),
        };
        let value = Value::from_json(&text).unwrap();
        let map = fields(&value).unwrap();
        let (new, plain) = if is_grant {
            let by = match self.dice.is(4) {
                true => By::Before,
                false => By::Computer(&by),
            };
            (
                self.new.grant(&oid, map, by, time),
                self.plain.grant(&oid, map, by, time),
            )
        } else {
            let owner = self.dice.one(&[Some("a0"), Some("a2"), None].each_ref());
            (
                self.new.revoke(&oid, map, &by, *owner, time),
                self.plain.revoke(&oid, map, &by, *owner, time),
            )
        };
        assert_eq!(new, plain, "{text}");
        let said = match &new {
            Ok(()) => format!("{kind} is right"),
            Err(why) => why.replace(&oid, "_"),
        };
        *self.said.entry(said).or_default() += 1;
        new
    }

    fn grant(&mut self, by: &str) -> String {
        let last = |of: Option<&plain::Computer>| of.and_then(|its| its.grants.last().cloned());
        let changes = self.dice.is(35);
        let key = match changes {
            true => self.some_key(),
            false => {
                let keys: Vec<String> = (0..4).map(|_| self.dice.key()).collect();
                let new = keys.iter().find(|key| !self.plain.0.contains_key(*key));
                new.unwrap_or(&keys[0]).clone()
            }
        };
        let mut replaces = changes.then(|| last(self.plain.0.get(&key))).flatten();
        let mut parent = last(self.plain.0.get(by));
        for oid in [&mut replaces, &mut parent] {
            if self.dice.is(4) {
                *oid = Some(format!("o{}", self.dice.roll(50)));
            }
        }
        let can = match self.dice.roll(6) {
            0 => r#"["read"]"#,
            1 => r#"["read","write"]"#,
            _ => r#"["invite","read","write"]"#,
        };
        let account = self.dice.one(&["a0", "a1", "a1", "a1", "a2"]);
        let ends = match self.dice.is(20) {
            true => Some(self.dice.one(&TIMES)),
            false => None,
        };
        format!(
            r#"{{"key":"{key}","can":{can},"account":"{account}","expiresAt":{},"replaces":{},"parent":{}}}"#,
            quoted(ends),
            quoted(replaces.as_deref()),
            quoted(parent.as_deref()),
        )
    }

    fn revoke(&mut self, by: &str) -> (&'static str, String) {
        let (mut keys, mut keep) = match self.dice.is(50) {
            true => (vec![self.some_key()], Vec::new()),
            false => (self.dice.keys(4), self.dice.keys(3)),
        };
        if self.dice.is(10) {
            keys = vec![by.to_owned()];
        }
        let account = self.dice.one(&["a0", "a1", "a2"]);
        let mode = self
            .dice
            .one(&["below", "single", "single", "account", "owner"]);
        if mode == "account" && self.dice.is(80) {
            let its = |its: &plain::Computer| its.account.as_deref() == Some(account);
            let all = self.plain.0.iter().filter(|(_, computer)| its(computer));
            keys = all.map(|(key, _)| key.clone()).collect();
        }
        if mode == "below" && self.dice.is(80) {
            let up = |key: &String| self.plain.0.get(key).and_then(|its| its.under.clone());
            let is_under =
                |key: &&String| std::iter::successors(up(key), up).any(|above| above == by);
            let mut under: Vec<_> = self.plain.0.keys().filter(is_under).cloned().collect();
            under.sort_unstable();
            if !under.is_empty() {
                let mut some = |most| -> Vec<String> {
                    let all = under.iter().filter(|_| self.dice.is(most));
                    all.cloned().collect()
                };
                (keys, keep) = (some(40), some(15));
                if keys.is_empty() {
                    keys.push(under[0].clone());
                }
                if self.dice.is(80) {
                    // Only what would end.
                    let ends = |key: &String| {
                        std::iter::successors(up(key), up).any(|above| keys.contains(&above))
                    };
                    keep = under.iter().filter(|key| ends(key)).cloned().collect();
                    keep.retain(|_| self.dice.is(50));
                }
            }
        }
        let list = |keys: &[String]| format!("[\"{}\"]", keys.join("\",\""));
        let keep = match keep.is_empty() || mode != "below" {
            true => "[]".to_owned(),
            false => list(&keep),
        };
        let text = format!(
            r#"{{"target":{{"keys":{},"account":"{account}"}},"mode":"{mode}","keep":{keep}}}"#,
            list(&keys)
        );
        let kind = match mode {
            "below" if keep != "[]" => "below with keep",
            "below" => "below",
            "single" => "single",
            _ => "account",
        };
        (kind, text)
    }

    /// Some of these, which are then kept or undone together, as those of one commit are.
    fn turn(&mut self) {
        let before = self.plain.clone();
        let mut is_right = true;
        for _ in 0..=self.dice.roll(6) {
            // Nothing comes after what was wrong.
            is_right = self.act().is_ok();
            if !is_right {
                break;
            }
            self.assert_same();
        }
        // More can be wrong with a commit than this.
        if !is_right || self.dice.is(20) {
            self.new.undo();
            self.plain = before;
        } else {
            let (came, ended) = self.new.settle();
            let keys = |of: &plain::Grants| of.0.keys().cloned().collect::<BTreeSet<_>>();
            let (old, now) = (keys(&before), keys(&self.plain));
            assert!(came.iter().eq(now.difference(&old)), "{came:?}");
            assert!(ended.iter().eq(old.difference(&now)), "{ended:?}");
        }
        self.assert_same();
    }
}

#[test]
fn it_is_the_same_as_in_the_plain_way() {
    let mut said: HashMap<String, u32> = HashMap::new();
    for seed in 1..=400 {
        let mut both = Both::new(seed * 0x9e37_79b9);
        let (came, ended) = both.new.settle();
        assert_eq!((came, ended), (vec![FOUNDER.to_owned()], Vec::new()));
        for _ in 0..60 {
            both.turn();
        }
        for (what, count) in both.said {
            *said.entry(what).or_default() += count;
        }
    }
    // It went everywhere, and not only once.
    for what in [
        "grant is right",
        "below is right",
        "below with keep is right",
        "single is right",
        "account is right",
        "_ is by a computer that may not let others in",
        "_ gives more than who made it has",
        "_ gives more time than who made it has",
        "_ lets in a computer that is in already",
        "the parent of _ is not a grant of who made it",
        "_ replaces nothing that is there",
        "_ does not replace the last grant of its key",
        "_ changes a computer that is not under who made it",
        "_ has another account than before",
        "_ is by a computer that may not end others",
        "_ ends a computer that is not in",
        "_ ends one that is not under who made it",
        "_ ends one that is under who made it",
        "_ keeps one that it would not end",
        "_ needs accounts that are not known",
        "_ ends its own account or that of the owner",
        "_ ends a computer of another account",
        "_ has a mode that is only for the owner",
    ] {
        let count = said.get(what).copied().unwrap_or_default();
        assert!(count >= 20, "{what}: {count}, of {said:#?}");
    }
}
