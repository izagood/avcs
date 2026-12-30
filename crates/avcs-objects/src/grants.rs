//! Which computers are in a repository at a commit, what each may do, and who let it in.
//!
//! This follows the `grant` and `revoke` in the `auth` of the commits, one after the other. What an
//! owner approved is not followed here: that needs a newer version.
//!
//! How many computers one may end in a day is not looked at: only the server knows when each came.

use std::collections::{BTreeSet, HashMap};

use avcs_core::Value;
use avcs_core::value::Map;

use crate::record::CAN;
use crate::verify::{is_null, items, text};

/// A computer that was let in and not ended. One is still in after its time is over.
#[derive(Debug, Clone)]
struct Computer {
    /// What it may do.
    can: BTreeSet<String>,
    /// Its grants since it came in, the last one at the end. The founder has none.
    grants: Vec<String>,
    /// The key of the one that it is right under, if any.
    under: Option<String>,
    account: Option<String>,
    /// When its time is over.
    expires_at: Option<String>,
}

impl Computer {
    /// Whether it may do `what` in a commit that was made at `time`.
    fn may(&self, what: &str, time: &str) -> bool {
        !self.is_over(time) && self.can.contains(what)
    }

    fn is_over(&self, time: &str) -> bool {
        // All times are written the same way, so the later one is also the larger text.
        self.expires_at.as_deref().is_some_and(|end| end <= time)
    }
}

/// Who signed a `grant` or a `revoke`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum By<'k> {
    /// The computer with this key.
    Computer(&'k str),
    /// What came from before the commits: the server or an older root, in the first commit only.
    Before,
}

/// The computers that are in, by their public keys.
#[derive(Debug, Clone)]
pub(crate) struct Grants(HashMap<String, Computer>);

/// What is wrong.
type Checked = Result<(), String>;

fn wrong(why: impl Into<String>) -> Checked {
    Err(why.into())
}

fn owned(map: &Map, name: &str) -> Option<String> {
    text(map, name).map(str::to_owned)
}

impl Grants {
    /// Only the computer that made the repository, which may do everything.
    pub(crate) fn of_founder(key: &str, account: Option<&str>) -> Self {
        let founder = Computer {
            can: CAN.iter().map(|can| (*can).to_owned()).collect(),
            grants: Vec::new(),
            under: None,
            account: account.map(str::to_owned),
            expires_at: None,
        };
        Self(HashMap::from([(key.to_owned(), founder)]))
    }

    /// The keys of all that are in, also of those whose time is over.
    pub(crate) fn keys(&self) -> BTreeSet<&str> {
        self.0.keys().map(String::as_str).collect()
    }

    /// Whether the computer with `key` may do `what` in a commit that was made at `time`.
    pub(crate) fn may(&self, key: &str, what: &str, time: &str) -> bool {
        self.0.get(key).is_some_and(|its| its.may(what, time))
    }

    /// Whether `key` is somewhere under `above`.
    fn is_under(&self, key: &str, above: &str) -> bool {
        let up = |key: &str| self.0.get(key).and_then(|its| its.under.as_deref());
        let mut at = up(key);
        while let Some(key) = at {
            if key == above {
                return true;
            }
            at = up(key);
        }
        false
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
            By::Computer(by) => match self.0.get(by) {
                Some(of) if of.may("invite", time) || by == key && !of.is_over(time) => {
                    Some((by, of))
                }
                _ => return wrong(format!("{oid} is by a computer that may not let others in")),
            },
        };
        if of.is_some_and(|(_, of)| !can.is_subset(&of.can)) {
            return wrong(format!("{oid} gives more than who made it has"));
        }
        let before = self.0.get(key);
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
            let computer = Computer {
                can,
                grants: vec![oid.to_owned()],
                under: of.map(|(by, _)| by.to_owned()),
                account,
                expires_at,
            };
            self.0.insert(key.to_owned(), computer);
            return Ok(());
        }

        let (Some(before), Some((by, _))) = (before, of) else {
            return wrong(format!("{oid} replaces nothing that is there"));
        };
        if text(grant, "replaces") != before.grants.last().map(String::as_str) {
            return wrong(format!("{oid} does not replace the last grant of its key"));
        }
        if by == key {
            // It may do less, or for a shorter time. That it may not do more was looked at.
            let is_longer = match (&before.expires_at, &expires_at) {
                (Some(before), Some(after)) => after > before,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if is_longer {
                return wrong(format!("{oid} gives its own computer more time"));
            }
        } else if !self.is_under(key, by) {
            return wrong(format!(
                "{oid} changes a computer that is not under who made it"
            ));
        }
        if before.account.is_some() && before.account != account {
            return wrong(format!("{oid} has another account than before"));
        }
        if let Some(its) = self.0.get_mut(key) {
            its.can = can;
            its.account = account;
            its.expires_at = expires_at;
            its.grants.push(oid.to_owned());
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
        let may = match self.0.get(by) {
            Some(of) => of.may("invite", time) || keys == [by] && !of.is_over(time),
            None => false,
        };
        if !may {
            return wrong(format!("{oid} is by a computer that may not end others"));
        }
        if keys.iter().any(|key| !self.0.contains_key(*key)) {
            return wrong(format!("{oid} ends a computer that is not in"));
        }
        match text(revoke, "mode") {
            Some("below") => {
                if keys.iter().any(|key| !self.is_under(key, by)) {
                    return wrong(format!("{oid} ends one that is not under who made it"));
                }
                self.end_with_those_under(oid, revoke, by, &keys)
            }
            Some("single") => {
                if keys.iter().any(|key| self.is_under(key, by)) {
                    return wrong(format!("{oid} ends one that is under who made it"));
                }
                self.end_each(&keys);
                Ok(())
            }
            Some("account") => {
                let of = |key: &str| self.0.get(key).and_then(|its| its.account.as_deref());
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
                self.end_each(&keys);
                Ok(())
            }
            _ => wrong(format!("{oid} has a mode that is only for the owner")),
        }
    }

    /// End `keys` and all under them. What `keep` has comes right under `by`.
    fn end_with_those_under(
        &mut self,
        oid: &str,
        revoke: &Map,
        by: &str,
        keys: &[&str],
    ) -> Checked {
        let mut right_under: HashMap<&str, Vec<&str>> = HashMap::new();
        for (key, its) in &self.0 {
            if let Some(above) = &its.under {
                right_under.entry(above).or_default().push(key);
            }
        }
        let mut below: BTreeSet<&str> = BTreeSet::new();
        let mut left = keys.to_vec();
        while let Some(above) = left.pop() {
            for key in right_under.get(above).into_iter().flatten() {
                if below.insert(key) {
                    left.push(key);
                }
            }
        }
        let keep = items(revoke, "keep").iter().filter_map(Value::as_str);
        let keep: BTreeSet<&str> = keep.collect();
        if !keep.is_subset(&below) {
            return wrong(format!("{oid} keeps one that it would not end"));
        }
        let ended = below.difference(&keep).chain(keys);
        let ended: Vec<String> = ended.map(|key| (*key).to_owned()).collect();
        for key in &ended {
            self.0.remove(key);
        }
        for key in keep {
            if let Some(its) = self.0.get_mut(key) {
                its.under = Some(by.to_owned());
            }
        }
        Ok(())
    }

    /// End `keys` and nobody else. Those right under one come under who was above it.
    fn end_each(&mut self, keys: &[&str]) {
        // Who is above each that was ended, of those that stay.
        let mut above: HashMap<String, Option<String>> = HashMap::new();
        for key in keys {
            if let Some(ended) = self.0.remove(*key) {
                above.insert((*key).to_owned(), ended.under);
            }
        }
        for key in keys {
            let mut passed = vec![(*key).to_owned()];
            let mut at = above.get(*key).cloned().flatten();
            while let Some(next) = at.as_ref().and_then(|key| above.get(key)).cloned() {
                passed.extend(at);
                at = next;
            }
            // Not walked again for the next one.
            for key in passed {
                above.insert(key, at.clone());
            }
        }
        for its in self.0.values_mut() {
            if let Some(stays) = its.under.as_ref().and_then(|key| above.get(key)) {
                its.under.clone_from(&stays.clone());
            }
        }
    }
}
