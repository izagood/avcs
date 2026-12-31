//! Which computers are in a repository at a commit, what each may do, and who let it in.
//!
//! This follows the `grant` and `revoke` in the `auth` of the commits, one after the other. What an
//! owner approved is not followed here: that needs a newer version.
//!
//! How many computers one may end in a day is not looked at: only the server knows when each came.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem::{replace, take};
use std::rc::Rc;

use avcs_core::Value;
use avcs_core::value::Map;

use crate::record::CAN;
use crate::verify::{is_null, items, text};

/// What a computer may do, as its last grant says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Power {
    /// What it may do.
    can: BTreeSet<String>,
    account: Option<String>,
    /// When its time is over.
    expires_at: Option<String>,
}

impl Power {
    /// Whether it may do `what` in a commit that was made at `time`.
    fn may(&self, what: &str, time: &str) -> bool {
        !self.is_over(time) && self.can.contains(what)
    }

    fn is_over(&self, time: &str) -> bool {
        // All times are written the same way, so the later one is also the larger text.
        self.expires_at.as_deref().is_some_and(|end| end <= time)
    }
}

/// A computer that was let in and not ended. One is still in after its time is over.
#[derive(Debug, Clone)]
struct Computer {
    power: Power,
    /// Its grants since it came in, the last one at the end. The founder has none.
    grants: Vec<String>,
}

/// Where a computer is among the others. These are places in [`Grants::places`].
#[derive(Debug, Clone, Copy, Default)]
struct Links {
    /// The one that it is right under, if any.
    under: Option<usize>,
    /// One of those right under it. The others follow as `next`.
    first: Option<usize>,
    next: Option<usize>,
    before: Option<usize>,
}

/// The place of a computer that came in. One that comes in again gets another.
#[derive(Debug, Clone)]
struct Place {
    key: Rc<str>,
    /// None after it was ended.
    computer: Option<Computer>,
    links: Links,
    /// The [`Grants::turn`] in which `links` were last kept to be put back.
    kept_in: u64,
    /// The last walk that passed it.
    passed_in: u64,
}

/// What was done, with what it takes to undo that.
#[derive(Debug, Clone)]
enum Step {
    Came(usize),
    Ended(usize, Computer),
    /// It had this before.
    Changed(usize, Power),
}

/// Who signed a `grant` or a `revoke`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum By<'k> {
    /// The computer with this key.
    Computer(&'k str),
    /// What came from before the commits: the server or an older root, in the first commit only.
    Before,
}

/// The computers that are in.
///
/// What is done to them stays open until [`Grants::settle`] or [`Grants::undo`]. After something was
/// wrong, only `undo` is right: a part can have been done.
#[derive(Debug, Clone, Default)]
pub(crate) struct Grants {
    /// The places of those that are in, by their public keys.
    at: HashMap<Rc<str>, usize>,
    places: Vec<Place>,
    /// How often it was settled or undone.
    turn: u64,
    /// How many walks there were.
    walks: u64,
    /// What was done in this turn.
    steps: Vec<Step>,
    /// The links that were changed in this turn, as they were before it.
    links: Vec<(usize, Links)>,
}

/// What is wrong.
type Checked = Result<(), String>;

fn wrong(why: impl Into<String>) -> Checked {
    Err(why.into())
}

fn owned(map: &Map, name: &str) -> Option<String> {
    text(map, name).map(str::to_owned)
}

impl Grants {
    /// Only the computer that made the repository, which may do everything. That it came is not
    /// settled yet.
    pub(crate) fn of_founder(key: &str, account: Option<&str>) -> Self {
        let power = Power {
            can: CAN.iter().map(|can| (*can).to_owned()).collect(),
            account: account.map(str::to_owned),
            expires_at: None,
        };
        let grants = Vec::new();
        let mut only = Self::default();
        only.let_in(key, Computer { power, grants }, None);
        only
    }

    /// Keep what was done. Gives the keys of those that came in and of those that were ended by it.
    pub(crate) fn settle(&mut self) -> (Vec<String>, Vec<String>) {
        // Whether each was in before the first thing that was done to it.
        let mut was_in = BTreeMap::new();
        for step in take(&mut self.steps) {
            let (place, was) = match step {
                Step::Came(place) => (place, false),
                Step::Ended(place, _) => (place, true),
                Step::Changed(..) => continue,
            };
            was_in.entry(&*self.places[place].key).or_insert(was);
        }
        let (mut came, mut ended) = (Vec::new(), Vec::new());
        for (key, was) in was_in {
            match (was, self.at.contains_key(key)) {
                (false, true) => came.push(key.to_owned()),
                (true, false) => ended.push(key.to_owned()),
                _ => {}
            }
        }
        self.links.clear();
        self.turn += 1;
        (came, ended)
    }

    /// Put back all that was done since it was last settled.
    pub(crate) fn undo(&mut self) {
        for (place, links) in self.links.drain(..) {
            self.places[place].links = links;
        }
        while let Some(step) = self.steps.pop() {
            match step {
                Step::Came(place) => {
                    // The last one: those that came later are gone already.
                    self.at.remove(&self.places[place].key);
                    self.places.truncate(place);
                }
                Step::Ended(place, computer) => {
                    let its = &mut self.places[place];
                    its.computer = Some(computer);
                    self.at.insert(Rc::clone(&its.key), place);
                }
                Step::Changed(place, power) => {
                    if let Some(its) = &mut self.places[place].computer {
                        its.power = power;
                        its.grants.pop();
                    }
                }
            }
        }
        self.turn += 1;
    }

    /// The place of the computer with `key`, and the computer.
    fn get(&self, key: &str) -> Option<(usize, &Computer)> {
        let place = *self.at.get(key)?;
        Some((place, self.places[place].computer.as_ref()?))
    }

    /// Whether the computer with `key` may do `what` in a commit that was made at `time`.
    pub(crate) fn may(&self, key: &str, what: &str, time: &str) -> bool {
        self.get(key)
            .is_some_and(|(_, its)| its.power.may(what, time))
    }

    /// Whether each of `places` is somewhere under `above`, or, if not `are`, whether none is.
    fn are_under(&mut self, places: &[usize], above: usize, are: bool) -> bool {
        self.walks += 1;
        places.iter().all(|place| {
            let mut at = *place;
            loop {
                let its = &mut self.places[at];
                match its.links.under {
                    Some(up) if up == above => return are,
                    // What is above this one was looked at for another.
                    _ if its.passed_in == self.walks => return true,
                    Some(up) => {
                        its.passed_in = self.walks;
                        at = up;
                    }
                    None => return !are,
                }
            }
        })
    }

    /// The links of the one at `place`, to change them.
    fn links(&mut self, place: usize) -> &mut Links {
        let its = &mut self.places[place];
        if its.kept_in != self.turn {
            its.kept_in = self.turn;
            self.links.push((place, its.links));
        }
        &mut its.links
    }

    /// Put the one at `place` right under `under`, and not where it was.
    fn put_under(&mut self, place: usize, under: Option<usize>) {
        let was = *self.links(place);
        if let Some(next) = was.next {
            self.links(next).before = was.before;
        }
        match (was.before, was.under) {
            (Some(before), _) => self.links(before).next = was.next,
            (None, Some(above)) => self.links(above).first = was.next,
            (None, None) => {}
        }
        let next = under.and_then(|above| self.links(above).first.replace(place));
        if let Some(next) = next {
            self.links(next).before = Some(place);
        }
        let its = self.links(place);
        (its.under, its.next, its.before) = (under, next, None);
    }

    /// Those right under the one at `place`.
    fn right_under(&self, place: usize) -> impl Iterator<Item = usize> {
        let first = self.places[place].links.first;
        std::iter::successors(first, |at| self.places[*at].links.next)
    }

    fn let_in(&mut self, key: &str, computer: Computer, under: Option<usize>) {
        let (place, key) = (self.places.len(), Rc::<str>::from(key));
        self.at.insert(Rc::clone(&key), place);
        self.places.push(Place {
            key,
            computer: Some(computer),
            links: Links::default(),
            // It goes away if this is undone, so there is nothing to keep.
            kept_in: self.turn,
            passed_in: 0,
        });
        self.steps.push(Step::Came(place));
        self.put_under(place, under);
    }

    /// End the one at `place`, if it is in. None may be under it that stays.
    fn end(&mut self, place: usize) {
        if let Some(computer) = self.places[place].computer.take() {
            self.at.remove(&self.places[place].key);
            self.steps.push(Step::Ended(place, computer));
            self.put_under(place, None);
        }
    }

    /// Let in the computer of `grant`, or change what it may do. `oid` is that of the grant.
    pub(crate) fn grant(&mut self, oid: &str, grant: &Map, by: By, time: &str) -> Checked {
        let key = text(grant, "key").unwrap_or_default();
        let can = items(grant, "can").iter().filter_map(Value::as_str);
        let can: BTreeSet<String> = can.map(str::to_owned).collect();
        let account = owned(grant, "account");
        let expires_at = owned(grant, "expiresAt");
        let of = match by {
            By::Before => None,
            By::Computer(by) => match self.get(by) {
                Some((at, of))
                    if of.power.may("invite", time) || by == key && !of.power.is_over(time) =>
                {
                    Some((at, of))
                }
                _ => return wrong(format!("{oid} is by a computer that may not let others in")),
            },
        };
        if of.is_some_and(|(_, of)| !can.is_subset(&of.power.can)) {
            return wrong(format!("{oid} gives more than who made it has"));
        }
        // That holds for its own computer, too. All times are written the same way.
        if let Some(end) = of.and_then(|(_, of)| of.power.expires_at.as_deref())
            && expires_at.as_deref().is_none_or(|its| its > end)
        {
            return wrong(format!("{oid} gives more time than who made it has"));
        }
        let power = Power {
            can,
            account,
            expires_at,
        };
        let before = self.get(key);
        if is_null(grant, "replaces") {
            if before.is_some() {
                return wrong(format!("{oid} lets in a computer that is in already"));
            }
            // One of any of its grants: that it was changed since does not matter.
            let is_right = match (text(grant, "parent"), of) {
                (None, None) => true,
                (None, Some((_, of))) => of.grants.is_empty(),
                (Some(parent), Some((_, of))) => of.grants.iter().any(|its| its == parent),
                (Some(_), None) => false,
            };
            if !is_right {
                return wrong(format!("the parent of {oid} is not a grant of who made it"));
            }
            let under = of.map(|(by, _)| by);
            let grants = vec![oid.to_owned()];
            self.let_in(key, Computer { power, grants }, under);
            return Ok(());
        }

        let (Some((place, before)), Some((by, _))) = (before, of) else {
            return wrong(format!("{oid} replaces nothing that is there"));
        };
        if text(grant, "replaces") != before.grants.last().map(String::as_str) {
            return wrong(format!("{oid} does not replace the last grant of its key"));
        }
        let has_other_account =
            before.power.account.is_some() && before.power.account != power.account;
        // It may do less itself, or for a shorter time. That it may not do more was looked at.
        if by != place && !self.are_under(&[place], by, true) {
            return wrong(format!(
                "{oid} changes a computer that is not under who made it"
            ));
        }
        if has_other_account {
            return wrong(format!("{oid} has another account than before"));
        }
        if let Some(its) = &mut self.places[place].computer {
            its.grants.push(oid.to_owned());
            let before = replace(&mut its.power, power);
            self.steps.push(Step::Changed(place, before));
        }
        Ok(())
    }

    /// End the computers of `revoke`. `owner` is the account of the owner, if that is known.
    pub(crate) fn revoke(
        &mut self,
        oid: &str,
        revoke: &Map,
        by: &str,
        owner: Option<&str>,
        time: &str,
    ) -> Checked {
        let Some(target) = revoke.get("target").and_then(Value::as_obj) else {
            return wrong(format!("{oid} has no target"));
        };
        let keys: Vec<&str> = items(target, "keys")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // Each may end itself.
        let by_place = match self.get(by) {
            Some((at, of))
                if of.power.may("invite", time) || keys == [by] && !of.power.is_over(time) =>
            {
                at
            }
            _ => return wrong(format!("{oid} is by a computer that may not end others")),
        };
        let places: Option<Vec<usize>> =
            keys.iter().map(|key| self.at.get(*key).copied()).collect();
        let Some(places) = places else {
            return wrong(format!("{oid} ends a computer that is not in"));
        };
        match text(revoke, "mode") {
            Some("below") => {
                if !self.are_under(&places, by_place, true) {
                    return wrong(format!("{oid} ends one that is not under who made it"));
                }
                self.end_with_those_under(oid, revoke, by_place, &places)
            }
            Some("single") => {
                if !self.are_under(&places, by_place, false) {
                    return wrong(format!("{oid} ends one that is under who made it"));
                }
                self.end_each(&places);
                Ok(())
            }
            Some("account") => {
                let of = |key: &str| {
                    let (_, its) = self.get(key)?;
                    its.power.account.as_deref()
                };
                let account = text(target, "account");
                let (Some(its), Some(mine), Some(owner)) = (account, of(by), owner) else {
                    return wrong(format!("{oid} needs accounts that are not known"));
                };
                if its == mine || its == owner {
                    return wrong(format!("{oid} ends its own account or that of the owner"));
                }
                if keys.iter().any(|key| of(key) != Some(its)) {
                    return wrong(format!("{oid} ends a computer of another account"));
                }
                self.end_each(&places);
                Ok(())
            }
            _ => wrong(format!("{oid} has a mode that is only for the owner")),
        }
    }

    /// End those at `places` and all under them. What `keep` has comes right under `by`.
    fn end_with_those_under(
        &mut self,
        oid: &str,
        revoke: &Map,
        by: usize,
        places: &[usize],
    ) -> Checked {
        self.walks += 1;
        let mut below = Vec::new();
        let mut left = places.to_vec();
        while let Some(above) = left.pop() {
            let from = left.len();
            left.extend(self.right_under(above));
            // Not again what is under one that was passed.
            let mut at = from;
            while let Some(place) = left.get(at).copied() {
                let its = &mut self.places[place];
                if replace(&mut its.passed_in, self.walks) == self.walks {
                    left.swap_remove(at);
                } else {
                    below.push(place);
                    at += 1;
                }
            }
        }
        let mut keep = BTreeSet::new();
        for key in items(revoke, "keep").iter().filter_map(Value::as_str) {
            match self.at.get(key) {
                Some(place) if self.places[*place].passed_in == self.walks => keep.insert(*place),
                _ => return wrong(format!("{oid} keeps one that it would not end")),
            };
        }
        for place in &keep {
            self.put_under(*place, Some(by));
        }
        // Also one of `places` that `keep` has.
        let ended = below.iter().filter(|place| !keep.contains(place));
        for place in ended.chain(places) {
            self.end(*place);
        }
        Ok(())
    }

    /// End those at `places` and nobody else. Those right under one come under who was above it.
    fn end_each(&mut self, places: &[usize]) {
        self.walks += 1;
        for place in places {
            self.places[*place].passed_in = self.walks;
        }
        // Who is above each that is ended, of those that stay.
        let mut above: HashMap<usize, Option<usize>> = HashMap::new();
        for place in places {
            let mut passed = Vec::new();
            let mut at = Some(*place);
            while let Some(ended) = at.filter(|at| self.places[*at].passed_in == self.walks) {
                // Not walked again for the next one.
                if let Some(stays) = above.get(&ended) {
                    at = *stays;
                    break;
                }
                passed.push(ended);
                at = self.places[ended].links.under;
            }
            above.extend(passed.into_iter().map(|ended| (ended, at)));
        }
        for place in places {
            let under: Vec<usize> = self.right_under(*place).collect();
            for its in under {
                if self.places[its].passed_in != self.walks {
                    self.put_under(its, above[place]);
                }
            }
        }
        for place in places {
            self.end(*place);
        }
    }
}

#[cfg(test)]
mod plain;
#[cfg(test)]
mod tests;
