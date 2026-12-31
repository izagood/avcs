//! What a computer waits for before it follows it: a new list of the owner, and a new key of the
//! server.
//!
//! Which commits are right does not depend on this. It is only about when this computer goes on.

/// How long a new list, or a move to another one, is waited for, in seconds. A new key of a server
/// says itself how long, which is not less.
pub(crate) const DAY: i64 = 24 * 60 * 60;

/// What this computer knows about the records that it waits for, by their oids: an `owner_list`, the
/// `owner_keys` that move to a list elsewhere, or a `server_key` that announces another.
#[derive(Clone, Copy)]
pub struct Seen<'a> {
    /// For how many seconds this computer has had the record. That begins when all of its signatures
    /// and approvals were found right, and not when a copy came: an oid does not cover those. None
    /// if that is not known, which is as if it came now.
    pub age: &'a dyn Fn(&str) -> Option<i64>,
    /// Whether it was taken back in time by a record that is right, also one that is in no commit.
    pub is_cancelled: &'a dyn Fn(&str) -> bool,
}

impl std::fmt::Debug for Seen<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Seen").finish_non_exhaustive()
    }
}

/// [`Seen`] when it looks at one commit.
#[derive(Clone, Copy)]
pub(crate) struct Now<'a> {
    pub(crate) seen: Seen<'a>,
    /// Whether the commit was there when this computer first got the repository. Nothing in it is
    /// waited for.
    pub(crate) was_there: bool,
}

impl Now<'_> {
    /// Whether `oid` is followed after `wait` seconds.
    pub(crate) fn may_follow(&self, oid: &str, wait: i64) -> bool {
        !(self.seen.is_cancelled)(oid)
            && (self.was_there || (self.seen.age)(oid).unwrap_or(0) >= wait)
    }
}

/// A list of the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) list: String,
    /// The account in it, if there is one.
    pub(crate) account: Option<String>,
}

/// A list that is not followed yet.
#[derive(Debug, Clone)]
struct Step {
    /// The `owner_keys` that lead to it.
    keys: String,
    to: Owner,
    /// All that has to be here for a day.
    after: Vec<String>,
}

/// The lists of the owner in the order of the commits, and which of them is followed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Lists {
    followed: Option<Owner>,
    /// The ones after that. None of them is followed before those in front of it.
    steps: Vec<Step>,
    /// The last one, followed or not, and the one before it.
    last: Option<Owner>,
    before: Option<Owner>,
}

impl Lists {
    /// The last one. What is right in a commit is told by this.
    pub(crate) fn last(&self) -> Option<&Owner> {
        self.last.as_ref()
    }

    /// The one before that.
    pub(crate) fn before(&self) -> Option<&Owner> {
        self.before.as_ref()
    }

    pub(crate) fn followed(&self) -> Option<&Owner> {
        self.followed.as_ref()
    }

    /// The `owner_keys` with the oid `keys` lead to `to`, which is followed a day after `after`.
    pub(crate) fn add(&mut self, keys: &str, to: Owner, after: Vec<String>, now: Now) {
        self.before = self.last.replace(to.clone());
        self.steps.push(Step {
            keys: keys.to_owned(),
            to,
            after,
        });
        self.settle(now);
    }

    /// The `owner_keys` with the oid `keys` go back to the list before `moved`, the last ones, or to
    /// one after that. `after` are the lists since then.
    pub(crate) fn go_back(
        &mut self,
        (moved, keys): (&str, &str),
        to: Owner,
        after: Vec<String>,
        now: Now,
    ) {
        let left = self.before.take();
        if self.steps.last().is_some_and(|step| step.keys == moved) {
            // It never went there.
            self.steps.pop();
        } else if let Some(left) = left {
            self.add(keys, left, Vec::new(), now);
        }
        self.add(keys, to, after, now);
    }

    /// Follow what was waited for long enough.
    pub(crate) fn settle(&mut self, now: Now) {
        let may = |step: &Step| step.after.iter().all(|oid| now.may_follow(oid, DAY));
        let ready = self.steps.iter().take_while(|step| may(step)).count();
        if let Some(step) = self.steps.drain(..ready).next_back() {
            self.followed = Some(step.to);
        }
    }

    /// What it waits for before it follows the last list.
    pub(crate) fn waits_for(&self, now: Now) -> Vec<String> {
        let all = self.steps.iter().flat_map(|step| &step.after);
        all.filter(|oid| !now.may_follow(oid, DAY))
            .cloned()
            .collect()
    }
}
