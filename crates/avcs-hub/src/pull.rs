//! Getting objects from a hub.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use avcs_core::{CoreError, Value, assert_interop_safe, base64, compute_oid};
use avcs_objects::{AnyObject, Operation, RoleName};
use avcs_reducer::keys_of;
use avcs_store::lock::LockOptions;
use avcs_store::membership::{Admins, Governance, Roster};
use avcs_store::redaction::{Redactions, apply_redactions};
use avcs_store::{Listed, ObjectStore, Reader, Refusal, StoreError, Stored, is_used_to_check};
use serde::Deserialize;
use serde_json::{Value as Json, json};

use crate::client::{Does, LISTS, OBJECTS, Request, SMALL, is_too_much};
use crate::oids::{Oids, is_oid, type_of};
use crate::push::{
    Staying, arrange, keys_in_refs, keys_of_next, places_of_keys, read, read_next, staying,
};
use crate::{Hub, HubError};

/// How far each hub was read, by address. The reference implementation uses the same file.
const CURSORS: &str = "sync-cursors.json";
/// What each hub named but did not give, by address.
const PENDING: &str = "hub-pending.json";
/// Is there while redactions may wait to be applied.
const DUE: &str = "redactions-due";
/// The [members](Roster::digest) by whom each hub was last asked for better copies, by address.
const ASKED_BY: &str = "hub-members.json";
/// If more is missing, the hub is read from the same place again instead.
const MOST_PENDING: usize = 10_000;
/// How many oids are kept in mind to bring waiting records into order, for all of them together.
const MOST_NEEDS: usize = 1_000_000;
/// How many times as many records may be asked for once more in one pull as were asked for at first.
/// From a hub that keeps to the order of a request each is once, and again if a key was replaced.
const MOST_AGAIN: usize = 4;
/// The set of landed workspaces: a blob with their names.
pub(crate) const LANDED: &str = "workspaces.landed";
/// What counts only with the signature of who made it, and may come again with a better one.
/// Memberships and redactions do too, but the store tells which of those to get again.
const SIGNED: [&str; 7] = [
    "operation",
    "evidence",
    "decision",
    "approval",
    "release",
    "override",
    "promotion",
];

/// What counts without a signature, and may come again with a right one.
const MAY_BE_SIGNED: [&str; 2] = ["intent", "session"];

/// How to pull.
#[derive(Debug, Clone)]
pub struct PullOptions {
    /// Get these again, though they are here: objects that are damaged or have lost their
    /// signature, see [`fsck`](ObjectStore::fsck). The store keeps the better copy.
    pub again: Vec<String>,
    /// How many objects to ask for at once.
    pub at_once: usize,
}

impl Default for PullOptions {
    fn default() -> Self {
        Self {
            again: Vec::new(),
            at_once: 512,
        }
    }
}

/// What came of a pull.
#[derive(Debug, Clone)]
pub struct Pulled {
    /// How many objects are new here.
    pub pulled: usize,
    /// How many were here already, and now are a better copy.
    pub replaced: usize,
    /// The highest lamport time of the operations that came, or 0. Later operations have to come
    /// after it.
    pub max_lamport: i64,
    /// Blobs of which the hub has only the mark of their eviction. They are not stored: if a
    /// redaction that counts names them, applying it leaves the mark here, too.
    pub withheld: Listed<String>,
    /// Objects that are not what their oid stands for, or that this implementation cannot read.
    /// They are not stored, and are asked for again the next time.
    pub unusable: Listed<String>,
    /// Records that were not stored because it takes a newer version of avcs to check them, or a
    /// record that they are checked with. Nothing is known to be wrong with them, and nothing that
    /// they are right. They are asked for again the next time, so **tell the user** to update avcs
    /// and pull again.
    pub needs_newer: Listed<String>,
    /// Records that were not stored because the one that it takes to check them is not here, such as
    /// the one with the key. They are asked for again the next time.
    pub unchecked: Listed<String>,
    /// Objects that the hub named and did not give. They are asked for again the next time.
    pub missing: Listed<String>,
    /// Objects whose stored copy cannot be read and was not replaced; see
    /// [`Put::unreadable`](avcs_store::Put::unreadable).
    pub unreadable: Listed<String>,
    /// What came of the redactions in the store, which were applied after all objects were here.
    /// **Tell the user of what was left out**, as its content may still be here.
    pub redactions: Redactions,
}

impl Hub {
    /// Get what `store` lacks from this hub, then apply the redactions.
    ///
    /// Give the store its root keys first; see [`ObjectStore::with_roots`]. An object that is here
    /// already is asked for again if the copy here has no signature that counts: a membership, a
    /// redaction, or another object that the hub names anew. All others without one are asked for
    /// when the members are not those of the last time this hub was asked, however that came about.
    ///
    /// Redactions are applied only if everything was read without an error, and the place up to
    /// which the hub was read is kept only after that. So after an error, pull again, and until it
    /// succeeds do not show or write out content: some may have come that is to be evicted.
    ///
    /// The policy, protections and heads of the hub are taken over like in the reference
    /// implementation. Who is a member is not: only the signature of a root tells.
    pub fn pull(&self, store: &ObjectStore, options: &PullOptions) -> Result<Pulled, HubError> {
        store.init()?;
        let base = self.address().as_str();
        let batch = self.abilities()?.batch;
        let (named, cursor) = self.named(self.cursor(store)?)?;

        let mut seen = HashSet::new();
        let (mut wanted, mut held) = (Vec::new(), Vec::new());
        for oid in named.into_iter().chain(pending(store, base)?) {
            if seen.insert(oid.clone()) {
                match store.has(&oid)? {
                    true => held.push(oid),
                    false => wanted.push(oid),
                }
            }
        }
        // Until the redactions are applied, what they evict may be here.
        store.write_aux(DUE, b"")?;
        let mut fetch = Fetch::new(self, store, batch, options.at_once);
        fetch.get_all(wanted)?;
        // Of what is here already, only the copy is in question, so nothing is missing without it.
        let mut lacking = std::mem::take(&mut fetch.lacking);
        let mut roster = Roster::load(store).map_err(HubError::Redactions)?;
        let mut again: BTreeSet<String> = options.again.iter().cloned().collect();
        if roster.admins().governance == Governance::Rooted {
            // These come first, as they decide which copies of the others count.
            again.extend(roster.admins().unverified.iter().cloned());
        }
        again.retain(|oid| is_oid(oid));
        fetch.members_came = false;
        fetch.get_all(again.into_iter().collect())?;
        if fetch.members_came {
            roster = Roster::load(store).map_err(HubError::Redactions)?;
        }
        // Without a root nobody can tell which copy is the better one.
        let is_rooted = roster.admins().governance == Governance::Rooted;
        let members = is_rooted.then(|| roster.digest());
        let asked_by = asked_by(store, base)?;
        if is_rooted {
            let look = Look {
                held: held.into_iter().collect(),
                new: std::mem::take(&mut fetch.stored),
                named_all: cursor.is_none(),
                was_asked: asked_by.is_some(),
                members_changed: asked_by != members,
            };
            let uncounted = uncounted(store, roster.admins(), &look);
            fetch.get_all(uncounted.map_err(HubError::Redactions)?)?;
        }
        // Only now, so that a pull that ends before this leaves it to the next one. If the members
        // changed since they were read, they differ from these the next time.
        if asked_by != members {
            keep_asked_by(store, base, members)?;
        }
        for oid in fetch.waiting.keys() {
            if !store.has(oid)? {
                lacking.insert(oid.clone());
            }
        }

        let mut redactions = apply_redactions(store).map_err(HubError::Redactions)?;
        let better: Vec<String> = redactions
            .refused
            .iter()
            .chain(redactions.damaged.first.iter().map(|c| &c.oid))
            .filter(|oid| is_oid(oid))
            .cloned()
            .collect();
        if !better.is_empty() {
            let applied = redactions.applied;
            fetch.get(better)?;
            redactions = apply_redactions(store).map_err(HubError::Redactions)?;
            redactions.applied += applied;
        }
        settled(store, &redactions)?;
        self.adopt_refs(store)?;
        self.adopt_landed(store)?;
        if let Some(cursor) = cursor {
            keep(store, base, cursor, &lacking)?;
        }

        let Fetch {
            mut came, waiting, ..
        } = fetch;
        let waiting = waiting.into_iter().map(|(oid, waits)| (oid, waits.key));
        let waiting = without_newer(waiting.collect(), &mut came.needs_newer);
        let is_told = |oid: &String| {
            came.is_unusable.contains(oid)
                || came.needs_newer.contains(oid)
                || waiting.contains_key(oid)
        };
        let missing = lacking.into_iter().filter(|oid| !is_told(oid)).collect();
        Ok(Pulled {
            pulled: came.pulled,
            replaced: came.replaced,
            max_lamport: came.max_lamport,
            withheld: came.withheld.into_iter().collect(),
            unusable: came.is_unusable.into_iter().collect(),
            needs_newer: came.needs_newer.into_iter().collect(),
            unchecked: waiting.into_keys().collect(),
            missing,
            unreadable: came.unreadable,
            redactions,
        })
    }

    /// Up to which place `store` has read this hub.
    pub fn cursor(&self, store: &ObjectStore) -> Result<u64, HubError> {
        let cursors = kept(store, CURSORS)?;
        let cursor = cursors.get(self.address().as_str());
        Ok(cursor.and_then(Json::as_u64).unwrap_or(0))
    }

    /// The objects that were stored on the hub after `since`, and the place to go on from. An older
    /// hub names all it has, without a place.
    fn named(&self, since: u64) -> Result<(Vec<String>, Option<u64>), HubError> {
        #[derive(Deserialize)]
        struct News {
            oids: Oids,
            cursor: u64,
        }
        let query = format!("?since={since}");
        let request = Request {
            query: &query,
            ..Request::get("/sync", LISTS)
        };
        let answer = self.ask(&request)?;
        if answer.is_unsupported() {
            return Ok((self.have()?, None));
        }
        let news: News = answer.json(&request)?;
        Ok((news.oids.0, Some(news.cursor)))
    }

    /// How many objects the hub has that `store` lacks.
    pub fn count_new(&self, store: &ObjectStore) -> Result<usize, HubError> {
        let mut new = 0;
        for oid in self.have()? {
            new += usize::from(!store.has(&oid)?);
        }
        Ok(new)
    }

    /// The head of `view` on the hub, if it has one.
    pub fn head(&self, view: &str) -> Result<Option<String>, HubError> {
        let request = Request::get("/refs", SMALL);
        let said: Json = self.ask(&request)?.json(&request)?;
        let head = said["refs"][format!("head:{view}")].as_str();
        Ok(head.map(str::to_owned))
    }

    /// Take over the refs that say how the repository is governed. The others are local.
    fn adopt_refs(&self, store: &ObjectStore) -> Result<(), HubError> {
        #[derive(Deserialize)]
        struct Refs {
            refs: BTreeMap<String, Json>,
        }
        let request = Request::get("/refs", SMALL);
        let answer = self.ask(&request)?;
        if answer.is_unsupported() {
            return Ok(());
        }
        for (name, oid) in answer.json::<Refs>(&request)?.refs {
            let kind = match name.split_once(':') {
                None if name == "policy" => "policy",
                Some(("member", _)) => "membership",
                Some(("protection", _)) => "protection",
                Some(("head", _)) => "checkpoint",
                _ => continue,
            };
            let oid = oid
                .as_str()
                .filter(|oid| is_oid(oid) && type_of(oid) == kind);
            if let Some(oid) = oid
                && store.has(oid)?
            {
                match store.set_ref(&name, oid) {
                    // The hub's name for it cannot be one here.
                    Ok(()) | Err(StoreError::Invalid(_)) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    /// Add the landed workspaces of the hub to those here. Older hubs do not tell them.
    fn adopt_landed(&self, store: &ObjectStore) -> Result<(), HubError> {
        #[derive(Deserialize)]
        struct Landed {
            landed: Vec<String>,
        }
        let request = Request::get("/landed", SMALL);
        let answer = self.ask(&request)?;
        if answer.is_unsupported() {
            return Ok(());
        }
        let theirs = answer.json::<Landed>(&request)?.landed;
        let _alone = store.lock(LANDED, &LockOptions::default())?;
        let mut names = landed(store)?;
        let before = names.len();
        names.extend(theirs);
        if names.len() > before {
            let text = serde_json::to_string(&names).map_err(|e| CoreError::Json(e.to_string()))?;
            let blob = json!({
                "type": "blob", "data": base64::encode(text.as_bytes()), "encoding": "base64"
            });
            let oid = store.put(&blob.into())?;
            store.set_ref(LANDED, &oid)?;
        }
        Ok(())
    }
}

/// Nothing more is due, unless a redaction may still turn out to count once a root key is trusted.
fn settled(store: &ObjectStore, redactions: &Redactions) -> Result<(), StoreError> {
    let is_rooted = redactions.admins.governance == Governance::Rooted;
    if is_rooted || redactions.refused.is_empty() {
        store.remove_aux(DUE)?;
    }
    Ok(())
}

/// Apply the redactions that a pull has left to apply. Call this before showing or writing out any
/// content; if it fails, some may be there that is to be evicted.
pub fn apply_due(store: &ObjectStore) -> Result<(), StoreError> {
    if store.read_aux(DUE)?.is_some() {
        settled(store, &apply_redactions(store)?)?;
    }
    Ok(())
}

/// What came of a pull from another store.
#[derive(Debug, Clone)]
pub struct Copied {
    /// How many objects are new here.
    pub copied: usize,
    /// How many were here already, and now are a better copy.
    pub replaced: usize,
    /// How many blobs belong only to private operations there, so they were not taken.
    pub private: usize,
    /// How many blobs were not taken because an operation there cannot be read; see
    /// [`Pushed::unclear`](crate::Pushed::unclear).
    pub unclear: usize,
    /// Objects that cannot be read there or are not what their oid stands for, and records that are
    /// not right.
    pub damaged: Listed<String>,
    /// Records that were not taken because it takes a newer version of avcs to check them, or a
    /// record that they are checked with. With that version, pull again.
    pub needs_newer: Listed<String>,
    /// Records that were not taken because no right copy of the one that it takes to check them, such
    /// as the one with the key, is here or there.
    pub unchecked: Listed<String>,
    /// Objects whose copy here cannot be read and was not replaced; see
    /// [`Put::unreadable`](avcs_store::Put::unreadable).
    pub unreadable: Listed<String>,
    /// What came of the redactions in the store.
    pub redactions: Redactions,
}

/// Who is an admin of `store`, or `None` if a membership cannot be read.
fn admins_of(store: &ObjectStore) -> Result<Option<Admins>, StoreError> {
    match Admins::load(store) {
        Err(StoreError::Corrupt { .. }) => Ok(None),
        admins => admins.map(Some),
    }
}

/// Of `held`, which are in both stores, those that decide which copies of the others count and do not
/// count themselves as they are here: memberships without the signature of a root, and records that
/// are not right.
fn doubtful(store: &ObjectStore, held: &[String]) -> Result<Vec<String>, HubError> {
    let mut doubtful = BTreeSet::new();
    // All at once, as one can be needed for many.
    for (oid, _) in store.not_right(held.iter())? {
        doubtful.insert(oid);
    }
    // Without a root nobody can tell which copy is the better one.
    let admins = match store.has_roots() {
        true => admins_of(store)?,
        false => return Ok(doubtful.into_iter().collect()),
    };
    match admins {
        Some(admins) => {
            let unverified: HashSet<String> = admins.unverified.into_iter().collect();
            doubtful.extend(held.iter().filter(|o| unverified.contains(*o)).cloned());
        }
        None => {
            let members = held.iter().filter(|oid| type_of(oid) == "membership");
            doubtful.extend(members.cloned());
        }
    }
    Ok(doubtful.into_iter().collect())
}

/// Whether `other` may have a better copy of `oid`, which is in both stores, by who signed it: the
/// same that a hub is asked for again, see [`uncounted`]. Storing it tells.
fn may_be_better(
    store: &ObjectStore,
    other: &ObjectStore,
    admins: Option<&Admins>,
    oid: &str,
) -> Result<bool, HubError> {
    let kind = type_of(oid);
    let is_rooted = admins.is_some_and(|admins| admins.governance == Governance::Rooted);
    let needs_one = kind == "redaction" || SIGNED.contains(&kind);
    if !MAY_BE_SIGNED.contains(&kind) && !(needs_one && is_rooted) {
        return Ok(false);
    }
    let here = read(store, oid)?;
    if let (Some(here), Some(admins)) = (&here, admins)
        && match kind {
            "redaction" => admins.vouched(oid, here, &RoleName::Admin),
            _ => admins.is_settled(oid, here),
        }
    {
        // So the other store is not read for most of them.
        return Ok(false);
    }
    let there = read(other, oid)?.filter(|obj| obj.get("sig").is_some());
    Ok(there.is_some() && there != here)
}

/// Get what `store` lacks from the store `other`, and the copies that are better there, then apply
/// the redactions. Which copy is the better one is told as for a [hub](Hub::pull), so give `store`
/// its root keys first. Private operations stay there, with the content that nothing else names, and
/// so do refs.
pub fn pull_from_store(store: &ObjectStore, other: &ObjectStore) -> Result<Copied, HubError> {
    let (mut lacks, mut held) = (Vec::new(), Vec::new());
    for oid in other.list_oids(None)? {
        match store.has(&oid)? {
            true if type_of(&oid) != "blob" => held.push(oid),
            true => {}
            false => lacks.push(oid),
        }
    }
    store.write_aux(DUE, b"")?;
    lacks.extend(doubtful(store, &held)?);
    let mut copying = Copying {
        store,
        other,
        copied: 0,
        replaced: 0,
        damaged: Listed::default(),
        needs_newer: BTreeSet::new(),
        waiting: BTreeMap::new(),
        unreadable: Listed::default(),
    };
    let staying = copying.take(lacks)?;
    // Only now it is known who the members are.
    let admins = admins_of(store)?;
    let mut better = Vec::new();
    for oid in held {
        if may_be_better(store, other, admins.as_ref(), &oid)? {
            better.push(oid);
        }
    }
    copying.take(better)?;
    let redactions = apply_redactions(store).map_err(HubError::Redactions)?;
    settled(store, &redactions)?;
    let unchecked = without_newer(copying.waiting, &mut copying.needs_newer);
    let private = staying.private.iter();
    Ok(Copied {
        copied: copying.copied,
        replaced: copying.replaced,
        private: private.filter(|oid| type_of(oid) == "blob").count(),
        unclear: staying.unclear.len(),
        damaged: copying.damaged,
        needs_newer: copying.needs_newer.into_iter().collect(),
        unchecked: unchecked.into_keys().collect(),
        unreadable: copying.unreadable,
        redactions,
    })
}

/// Move to `needs_newer` those of `waiting` that wait for one of these, itself or by way of others.
/// Each is given with the record that it waits for. Returns the rest.
///
/// A record that comes together with the one that it needs is told to need a newer version, too. So
/// this makes it the same for one that comes later.
fn without_newer(
    mut waiting: BTreeMap<String, String>,
    needs_newer: &mut BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut waiters: HashMap<String, Vec<String>> = HashMap::new();
    for (oid, key) in &waiting {
        waiters.entry(key.clone()).or_default().push(oid.clone());
    }
    let mut keys: Vec<String> = needs_newer.iter().cloned().collect();
    while let Some(key) = keys.pop() {
        // Each waits for one, so none is found twice.
        for oid in waiters.remove(&key).unwrap_or_default() {
            waiting.remove(&oid);
            needs_newer.insert(oid.clone());
            keys.push(oid);
        }
    }
    waiting
}

/// Takes objects from one store to another.
struct Copying<'a> {
    store: &'a ObjectStore,
    other: &'a ObjectStore,
    copied: usize,
    replaced: usize,
    damaged: Listed<String>,
    needs_newer: BTreeSet<String>,
    /// The records that could not be checked, each with the one that was found to be missing.
    waiting: BTreeMap<String, String>,
    unreadable: Listed<String>,
}

impl Copying<'_> {
    /// Store the copies that the other store has of `oids`, without those that stay there. Returns
    /// which these are.
    fn take(&mut self, mut oids: Vec<String>) -> Result<Staying, HubError> {
        let staying = staying(self.other, &oids)?;
        oids.retain(|oid| !staying.has(oid));
        if oids.is_empty() {
            return Ok(staying);
        }
        // So each part has all that it takes to check it, or that is here already.
        let mut reader = self.other.reader();
        let places = self.places(&mut reader, &oids)?;
        arrange(self.other, places, &mut oids)?;
        for part in oids.chunks(128) {
            self.take_part(&mut reader, part)?;
        }
        Ok(staying)
    }

    /// The [places](places_of_keys) of `oids`, of which `reader` reads the copies there. One can need
    /// another by way of a record that is not right there and will be here, so these count, too.
    fn places(
        &self,
        reader: &mut Reader,
        oids: &[String],
    ) -> Result<HashMap<String, usize>, HubError> {
        let is_key = |oid: &String| is_used_to_check(type_of(oid));
        let mut keys: Vec<String> = oids.iter().filter(|oid| is_key(oid)).cloned().collect();
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        for oid in self.store.list_oids(None)?.into_iter().filter(is_key) {
            if !self.other.has(&oid)? {
                keys.push(oid);
            }
        }
        let mut here = self.store.reader();
        Ok(places_of_keys(&keys, |oid| {
            Ok(match keys_of_next(reader, oid)? {
                Some(needs) => needs,
                None => keys_of_next(&mut here, oid)?.unwrap_or_default(),
            })
        })?)
    }

    /// Whether the record `oid` came and could not be stored for want of another one or of a newer
    /// version.
    fn waits(&self, oid: &str) -> bool {
        self.waiting.contains_key(oid) || self.needs_newer.contains(oid)
    }

    fn take_part(&mut self, reader: &mut Reader, part: &[String]) -> Result<(), HubError> {
        let mut good = Vec::with_capacity(part.len());
        for oid in part {
            // What cannot be checked there may be right with what is here: storing it tells.
            let (object, key) = match read_next(reader, oid)? {
                Some(Stored::Whole(object)) => (Some(object), None),
                Some(Stored::Unchecked(object, key)) => (Some(object), Some(key)),
                None => (None, None),
            };
            match object.as_ref().map(identify) {
                Some(Is::Object(actual)) if actual == *oid => match key {
                    // No right copy of that one is here either, so this is not looked at again.
                    Some(key) if self.waits(&key) => {
                        self.waiting.insert(actual, key);
                    }
                    _ => good.extend(object),
                },
                // Only the mark of its eviction is there.
                Some(Is::Evicted(_)) => {}
                _ => self.damaged.push(oid.clone()),
            }
        }
        let mut index = Vec::new();
        for (obj, put) in good.iter().zip(self.store.put_many(&good)?) {
            match put.refused {
                None => {}
                Some(Refusal::Missing(key)) => {
                    self.waiting.insert(put.oid, key);
                    continue;
                }
                Some(Refusal::Newer(_)) => {
                    self.needs_newer.insert(put.oid);
                    continue;
                }
                Some(Refusal::Wrong(_)) => {
                    self.damaged.push(put.oid);
                    continue;
                }
            }
            if put.unreadable {
                self.unreadable.push(put.oid);
                continue;
            }
            self.replaced += usize::from(put.replaced);
            self.copied += usize::from(!put.existed);
            if !put.existed && type_of(&put.oid) == "operation" {
                index.extend(keys(obj).into_iter().map(|key| (key, put.oid.clone())));
            }
        }
        Ok(self.store.append_entity_index_many(&index)?)
    }
}

/// The names of the landed workspaces. If they cannot be read that is an error and no empty set,
/// as the next write would make that the set.
pub(crate) fn landed(store: &ObjectStore) -> Result<BTreeSet<String>, StoreError> {
    let Some(oid) = store.get_ref(LANDED)? else {
        return Ok(BTreeSet::new());
    };
    let blob = store.get(&oid)?;
    let data = base64::decode_lenient(blob.str_field("data").unwrap_or_default());
    serde_json::from_slice(&data).map_err(|e| StoreError::Corrupt {
        oid,
        reason: format!("not the names of workspaces: {e}"),
    })
}

/// Where to look for copies that do not count.
struct Look {
    /// What was here before the pull, of what the hub names anew or of all it has.
    held: HashSet<String>,
    /// What this pull has stored. So the copy that is here now is that of the hub.
    new: HashSet<String>,
    /// Whether the hub names all it has each time.
    named_all: bool,
    /// Whether the hub was asked before, by any members.
    was_asked: bool,
    /// Whether it was not asked by the members of now.
    members_changed: bool,
}

/// Of the objects that are here, those whose copy does not count by `admins`, and of which the hub
/// may have a better one. Memberships are not among them.
fn uncounted(store: &ObjectStore, admins: &Admins, look: &Look) -> Result<Vec<String>, StoreError> {
    let mut again = Vec::new();
    let oids = match look.members_changed {
        true => store.list_oids(None)?,
        false => look.held.iter().cloned().collect(),
    };
    for oid in oids {
        let counts_unsigned = MAY_BE_SIGNED.contains(&type_of(&oid));
        if look.new.contains(&oid) || !counts_unsigned && !SIGNED.contains(&type_of(&oid)) {
            continue;
        }
        match store.get(&oid) {
            Ok(obj) if admins.is_settled(&oid, &obj) => {}
            // Any signature would have taken the place of none, so the hub had none either.
            Ok(obj)
                if counts_unsigned
                    && look.was_asked
                    && obj.get("sig").is_none()
                    && !look.held.contains(&oid) => {}
            // The hub names it each time, which does not tell of a better copy.
            Ok(_) if counts_unsigned && look.named_all && !look.members_changed => {}
            Ok(_) | Err(StoreError::Corrupt { .. }) => again.push(oid),
            Err(StoreError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(again)
}

/// By which members the hub at `base` was last asked for better copies.
fn asked_by(store: &ObjectStore, base: &str) -> Result<Option<String>, StoreError> {
    let all = kept(store, ASKED_BY)?;
    Ok(all.get(base).and_then(Json::as_str).map(str::to_owned))
}

/// Keep that, or that it is not known.
fn keep_asked_by(
    store: &ObjectStore,
    base: &str,
    members: Option<String>,
) -> Result<(), StoreError> {
    let _alone = store.lock("hub-cursors", &LockOptions::default())?;
    let mut all = kept(store, ASKED_BY)?;
    match members {
        Some(members) => all.insert(base.into(), members.into()),
        None => all.remove(base),
    };
    store.write_aux(ASKED_BY, Json::Object(all).to_string().as_bytes())
}

/// A file of the store that keeps something for each hub. One that cannot be read counts as empty:
/// then more is asked for than needed.
fn kept(store: &ObjectStore, file: &str) -> Result<serde_json::Map<String, Json>, StoreError> {
    let raw = store.read_aux(file)?;
    Ok(raw
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default())
}

fn pending(store: &ObjectStore, base: &str) -> Result<Vec<String>, StoreError> {
    let all = kept(store, PENDING)?;
    let oids = all.get(base).and_then(Json::as_array);
    let oids = oids.into_iter().flatten().filter_map(Json::as_str);
    Ok(oids.filter(|oid| is_oid(oid)).map(str::to_owned).collect())
}

/// Keep how far the hub was read, and what it still owes.
fn keep(
    store: &ObjectStore,
    base: &str,
    cursor: u64,
    lacking: &BTreeSet<String>,
) -> Result<(), StoreError> {
    if lacking.len() > MOST_PENDING {
        return Ok(());
    }
    let _alone = store.lock("hub-cursors", &LockOptions::default())?;
    let write = |file, all| store.write_aux(file, Json::Object(all).to_string().as_bytes());
    let mut all = kept(store, PENDING)?;
    let changed = match lacking.is_empty() {
        true => all.remove(base).is_some(),
        false => all.insert(base.into(), json!(lacking)) != Some(json!(lacking)),
    };
    // First what is owed: the hub does not name it again after the cursor.
    if changed {
        write(PENDING, all)?;
    }
    let mut cursors = kept(store, CURSORS)?;
    cursors.insert(base.into(), cursor.into());
    write(CURSORS, cursors)
}

/// What came so far.
#[derive(Default)]
struct Came {
    pulled: usize,
    replaced: usize,
    max_lamport: i64,
    withheld: BTreeSet<String>,
    is_unusable: BTreeSet<String>,
    needs_newer: BTreeSet<String>,
    unreadable: Listed<String>,
}

/// Gets objects and stores them.
struct Fetch<'a> {
    hub: &'a Hub,
    store: &'a ObjectStore,
    /// Whether the hub gives many at once.
    batch: bool,
    at_once: usize,
    /// Whether a membership came that was not here, or a better copy of one.
    members_came: bool,
    /// What was stored: it was not here, or a better copy came.
    stored: HashSet<String>,
    /// The records that came since the last time [`get_all`](Self::get_all) asked, and that others
    /// are checked with.
    keys_came: HashSet<String>,
    /// Whether one of those was here already, and now is a better copy. What waits may need it by way
    /// of others that are here, so it cannot be told which of them that helps.
    key_replaced: bool,
    /// The records that came before the one that it takes to check them.
    waiting: BTreeMap<String, Waits>,
    /// How many oids are in the `needs` of those, and how many may be.
    needs: usize,
    most_needs: usize,
    /// How many objects [`get_all`](Self::get_all) was to get, and how many of them it asked for once
    /// more because they waited.
    asked: usize,
    asked_again: usize,
    /// What was asked for and did not come, or not in a form that can be stored.
    lacking: BTreeSet<String>,
    came: Came,
}

/// What a record waits for.
struct Waits {
    /// The record that was found to be missing.
    key: String,
    /// All that it refers to and that it may be checked with. Nothing if that is too much to keep:
    /// then it is asked for after `key`, without regard to the others.
    needs: Vec<String>,
}

/// What an object from the hub is.
enum Is {
    /// The object with this oid.
    Object(String),
    /// The mark of the eviction of this blob.
    Evicted(String),
    /// Something else, sent as the object with this oid.
    Other(Option<String>),
}

fn identify(obj: &Value) -> Is {
    let claimed = obj.str_field("oid").filter(|oid| is_oid(oid));
    let kind = obj.str_field("type").unwrap_or_default();
    let is_safe = assert_interop_safe(obj, kind).is_ok();
    let actual = obj.as_obj().filter(|_| is_safe);
    let actual = actual.and_then(|map| compute_oid(kind, map).ok());
    match (actual, claimed.map(str::to_owned)) {
        (Some(actual), Some(claimed)) if actual != claimed => {
            let is_mark = obj.get("redacted").and_then(Value::as_bool) == Some(true);
            match is_mark && kind == "blob" && type_of(&claimed) == "blob" {
                true => Is::Evicted(claimed),
                false => Is::Other(Some(claimed)),
            }
        }
        (Some(actual), _) => Is::Object(actual),
        (None, claimed) => Is::Other(claimed),
    }
}

impl<'a> Fetch<'a> {
    fn new(hub: &'a Hub, store: &'a ObjectStore, batch: bool, at_once: usize) -> Self {
        Self {
            hub,
            store,
            batch,
            at_once: at_once.max(1),
            members_came: false,
            stored: HashSet::new(),
            keys_came: HashSet::new(),
            key_replaced: false,
            waiting: BTreeMap::new(),
            needs: 0,
            most_needs: MOST_NEEDS,
            asked: 0,
            asked_again: 0,
            lacking: BTreeSet::new(),
            came: Came::default(),
        }
    }

    /// Get `wanted`, and then those again that could not be checked, if what they waited for came.
    ///
    /// Only what came tells what a record needs. So the second time each is asked for after those
    /// that it needs, and there is a third time only if the hub gives them in another order. After
    /// [`MOST_AGAIN`] the rest is left waiting, for the next pull.
    ///
    /// If what others are checked with does not fit in one request, all of that comes before the
    /// rest, so that the rest is asked for once.
    fn get_all(&mut self, wanted: Vec<String>) -> Result<(), HubError> {
        self.asked += wanted.len();
        let is_first = |oid: &String| {
            let kind = type_of(oid);
            kind == "membership" || is_used_to_check(kind)
        };
        let (first, rest): (Vec<_>, Vec<_>) = wanted.into_iter().partition(is_first);
        if !self.batch || first.len() > self.at_once {
            self.get_with_waiting(first)?;
            return self.get_with_waiting(rest);
        }
        self.get_with_waiting([first, rest].concat())
    }

    fn get_with_waiting(&mut self, mut wanted: Vec<String>) -> Result<(), HubError> {
        while !wanted.is_empty() {
            // Memberships decide which copy of the rest is the better one.
            wanted.sort_by_key(|oid| match type_of(oid) {
                "membership" => 0,
                kind if is_used_to_check(kind) => 1,
                "redaction" => 3,
                _ => 2,
            });
            self.keys_came.clear();
            self.key_replaced = false;
            self.get(wanted)?;
            wanted = self.ready()?;
            self.asked_again += wanted.len();
            if self.asked_again > self.asked.saturating_mul(MOST_AGAIN) {
                break;
            }
        }
        Ok(())
    }

    /// Those of the waiting records that can be stored now, as far as can be told: what they wait
    /// for came after them, or is one of these itself. If a better copy came of one that was here,
    /// all of them. Each comes after those that it needs.
    fn ready(&self) -> Result<Vec<String>, HubError> {
        let mut ready: Vec<String> = Vec::new();
        if self.key_replaced {
            ready.extend(self.waiting.keys().cloned());
        } else {
            let mut waiters: HashMap<&str, Vec<&str>> = HashMap::new();
            for (oid, waits) in &self.waiting {
                waiters.entry(&waits.key).or_default().push(oid);
            }
            let mut came: Vec<&str> = self.keys_came.iter().map(String::as_str).collect();
            while let Some(key) = came.pop() {
                // Each waits for one, so none is found twice.
                let found = waiters.remove(key).unwrap_or_default();
                ready.extend(found.iter().map(|oid| (*oid).to_owned()));
                came.extend(found);
            }
        }
        let places = places_of_keys(&ready, |oid| {
            let waits = self.waiting.get(oid);
            Ok(
                waits.map_or_else(Vec::new, |waits| match waits.needs.is_empty() {
                    true => vec![waits.key.clone()],
                    false => waits.needs.clone(),
                }),
            )
        })?;
        ready.sort_by_cached_key(|oid| (places.get(oid).copied(), oid.clone()));
        Ok(ready)
    }

    /// Get `wanted`, in this order.
    fn get(&mut self, wanted: Vec<String>) -> Result<(), HubError> {
        let mut parts: Vec<Vec<String>> = wanted.chunks(self.at_once).map(<[_]>::to_vec).collect();
        parts.reverse();
        while let Some(part) = parts.pop() {
            if !self.batch {
                for oid in part {
                    self.get_one(oid)?;
                }
                continue;
            }
            let body = json!({ "oids": part }).to_string();
            let request = Request::post(Does::Read, "/objects/fetch", &body, OBJECTS);
            let answer = self.hub.ask(&request)?;
            if answer.is_unsupported() {
                // It said that it could.
                self.batch = false;
                parts.push(part);
                continue;
            }
            if !answer.is_ok() {
                return Err(answer.failure(&request));
            }
            let read = answer.text.as_deref().map(Value::from_json);
            let read = match read {
                // One object may be the reason, and the others are not to go without because of it.
                None => None,
                Some(Err(e)) if is_too_much(&e) => None,
                Some(Err(e)) => return Err(request.misread(e.to_string())),
                Some(Ok(read)) => Some(read),
            };
            let Some(Value::Obj(mut read)) = read else {
                if read.is_some() {
                    return Err(request.misread("not an object"));
                }
                match part.len() {
                    1 => {
                        for oid in part {
                            self.get_one(oid)?;
                        }
                    }
                    n => {
                        let mut first = part;
                        let second = first.split_off(n / 2);
                        parts.extend([second, first]);
                    }
                }
                continue;
            };
            let Some(Value::Arr(objects)) = read.remove("objects") else {
                return Err(request.misread("no `objects`"));
            };
            let is_cut = read.get("truncated").and_then(Value::as_bool) == Some(true);
            let asked = part.len();
            let mut open: HashSet<String> = part.iter().cloned().collect();
            self.take(objects, &mut open)?;
            let rest: Vec<String> = part.into_iter().filter(|oid| open.contains(oid)).collect();
            // Without any progress, asking again would go on forever.
            match is_cut && rest.len() < asked {
                true if rest.is_empty() => {}
                true => parts.push(rest),
                false => self.lacking.extend(rest),
            }
        }
        Ok(())
    }

    fn get_one(&mut self, oid: String) -> Result<(), HubError> {
        // An oid has no characters that would have to be written in another way.
        let path = format!("/objects/{oid}");
        let request = Request::get(&path, OBJECTS);
        let answer = self.hub.ask(&request)?;
        if answer.status == 404 {
            self.lacking.insert(oid);
            return Ok(());
        }
        if !answer.is_ok() {
            return Err(answer.failure(&request));
        }
        let mut open = HashSet::from([oid.clone()]);
        if let Some(Ok(obj)) = answer.text.as_deref().map(Value::from_json) {
            self.take(vec![obj], &mut open)?;
        }
        if open.contains(&oid) {
            self.came.is_unusable.insert(oid.clone());
            self.lacking.insert(oid);
        }
        Ok(())
    }

    /// Store those of `objects` that are in `open`, and take them out of it. Whatever was not asked
    /// for is left out.
    fn take(&mut self, objects: Vec<Value>, open: &mut HashSet<String>) -> Result<(), HubError> {
        let mut good = Vec::with_capacity(objects.len());
        for obj in objects {
            match identify(&obj) {
                Is::Object(oid) if open.remove(&oid) => good.push(obj),
                Is::Evicted(oid) if open.remove(&oid) => {
                    self.came.withheld.insert(oid);
                }
                Is::Other(Some(oid)) if open.remove(&oid) => {
                    self.lacking.insert(oid.clone());
                    self.came.is_unusable.insert(oid);
                }
                _ => {}
            }
        }
        let puts = self.store.put_many(&good)?;
        let mut index = Vec::new();
        for (obj, put) in good.iter().zip(&puts) {
            if let Some(waits) = self.waiting.remove(&put.oid) {
                self.needs -= waits.needs.len();
            }
            match &put.refused {
                None => {}
                Some(Refusal::Missing(key)) => {
                    let (key, mut needs) = (key.clone(), keys_in_refs(obj));
                    if self.needs + needs.len() > self.most_needs {
                        needs = Vec::new();
                    }
                    self.needs += needs.len();
                    self.waiting.insert(put.oid.clone(), Waits { key, needs });
                    continue;
                }
                // Once the cursor is past it the hub does not name it again, but a newer version is
                // to get it.
                Some(Refusal::Newer(_)) => {
                    self.lacking.insert(put.oid.clone());
                    self.came.needs_newer.insert(put.oid.clone());
                    continue;
                }
                // Not what its name says, as far as can be told here.
                Some(Refusal::Wrong(_)) => {
                    self.lacking.insert(put.oid.clone());
                    self.came.is_unusable.insert(put.oid.clone());
                    continue;
                }
            }
            if put.unreadable {
                self.came.unreadable.push(put.oid.clone());
                continue;
            }
            self.came.replaced += usize::from(put.replaced);
            let kind = type_of(&put.oid);
            let is_new = put.replaced || !put.existed;
            self.members_came |= kind == "membership" && is_new;
            if is_new {
                self.stored.insert(put.oid.clone());
            }
            if is_used_to_check(kind) && is_new {
                self.keys_came.insert(put.oid.clone());
                self.key_replaced |= put.replaced;
            }
            if kind == "operation" {
                let lamport = obj.get("lamport").and_then(Value::as_int).unwrap_or(0);
                self.came.max_lamport = self.came.max_lamport.max(lamport);
            }
            if put.existed {
                continue;
            }
            self.came.pulled += 1;
            if kind == "operation" {
                index.extend(keys(obj).into_iter().map(|key| (key, put.oid.clone())));
            }
        }
        Ok(self.store.append_entity_index_many(&index)?)
    }
}

/// What an operation is indexed under. One of a kind that this version does not know is stored,
/// but not indexed.
fn keys(obj: &Value) -> Vec<String> {
    let op: Option<Operation> = match AnyObject::from_value(obj) {
        Ok(AnyObject::Operation(op)) => Some(*op),
        _ => None,
    };
    op.and_then(|op| keys_of(&op).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use avcs_core::compute_digest;
    use avcs_core::identity::{generate_keypair, sign_message};
    use avcs_objects::record::signed_text;

    use super::*;
    use crate::Address;

    /// `n` records with the key of a server, each after the one before it.
    fn row_of_keys(n: usize) -> Vec<Value> {
        let key = generate_keypair().unwrap();
        let (id, commit) = ("a".repeat(32), "1".repeat(64));
        let mut row: Vec<Value> = Vec::new();
        while row.len() < n {
            let mut record = json!({
                "type": "server_key", "step": "first", "prev": null, "publicKey": key.public_key,
                "uses": ["commit"], "serverKeyOid": null, "by": null, "nonce": id, "repoId": id,
                "createdAt": "2026-12-29T00:00:00.000Z",
            });
            if let Some(prev) = row.last() {
                let oid = prev.str_field("oid").unwrap();
                let digest = compute_digest("server_key", prev.as_obj().unwrap()).unwrap();
                let through = format!("commit_{}", &commit[..32]);
                record["step"] = json!("switch");
                record["prev"] = json!(oid);
                record["serverKeyOid"] = json!(oid);
                record["throughCommit"] = json!({ "oid": through, "digest": commit });
                record["refs"] = json!({ through: commit, oid: digest });
            }
            let value = Value::from(record.clone());
            let text = signed_text("server_key", value.as_obj().unwrap()).unwrap();
            record["sig"] = json!(sign_message(&key.private_key, &text).unwrap());
            let value = Value::from(record.clone());
            let oid = compute_oid("server_key", value.as_obj().unwrap()).unwrap();
            record["oid"] = json!(oid);
            row.push(record.into());
        }
        row
    }

    #[test]
    fn what_waiting_records_need_is_kept_up_to_a_limit() {
        let dir = std::env::temp_dir().join(format!("avcs-needs-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let row = row_of_keys(12);
        let by_oid: HashMap<&str, &Value> = row
            .iter()
            .map(|record| (record.str_field("oid").unwrap(), record))
            .collect();
        let hub = Hub::new(Address::parse("http://127.0.0.1:1/a/b").unwrap(), None);
        let mut fetch = Fetch::new(&hub, &store, true, 1);
        fetch.most_needs = 5;
        let mut wanted: Vec<String> = by_oid.keys().map(|oid| (*oid).to_owned()).collect();
        // The last one first.
        wanted.sort_by_key(|oid| std::cmp::Reverse(row.iter().position(|r| r == by_oid[&**oid])));
        let mut most = 0;
        while !wanted.is_empty() {
            fetch.keys_came.clear();
            for oid in wanted {
                let mut open = HashSet::from([oid.clone()]);
                fetch.take(vec![by_oid[&*oid].clone()], &mut open).unwrap();
                let kept: usize = fetch.waiting.values().map(|w| w.needs.len()).sum();
                assert_eq!(kept, fetch.needs);
                most = most.max(kept);
            }
            wanted = fetch.ready().unwrap();
        }
        assert_eq!(most, 5);
        assert_eq!((fetch.came.pulled, fetch.waiting.len()), (row.len(), 0));
        assert_eq!(fetch.needs, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn records_of_which_not_all_needs_are_kept_come_after_the_one_they_wait_for() {
        let dir = std::env::temp_dir().join(format!("avcs-order-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let row = row_of_keys(12);
        let hub = Hub::new(Address::parse("http://127.0.0.1:1/a/b").unwrap(), None);
        let mut fetch = Fetch::new(&hub, &store, true, 1);
        fetch.most_needs = 0;
        for record in row[1..].iter().rev() {
            let oid = record.str_field("oid").unwrap().to_owned();
            let mut open = HashSet::from([oid]);
            fetch.take(vec![record.clone()], &mut open).unwrap();
        }
        assert_eq!((fetch.waiting.len(), fetch.needs), (row.len() - 1, 0));
        fetch.key_replaced = true;
        let expected: Vec<&str> = row[1..]
            .iter()
            .map(|record| record.str_field("oid").unwrap())
            .collect();
        assert_eq!(fetch.ready().unwrap(), expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
