//! Sending objects to a hub.

use std::collections::{BTreeMap, HashMap, HashSet};

use avcs_core::{CoreError, Value, compute_oid};
use avcs_store::lock::LockOptions;
use avcs_store::{Listed, ObjectStore, Reader, StoreError, Stored, is_used_to_check};
use serde::Deserialize;
use serde_json::{Value as Json, json};

use crate::client::{Does, Request, SMALL};
use crate::error::one_line;
use crate::oids::{is_oid, type_of};
use crate::pull::landed;
use crate::{Hub, HubError};

/// Which operations other replicas may have: by oid, the hubs that they were sent to. An undo
/// goes by this, so it must never lack one. The reference implementation uses the same file.
const LEDGER: &str = "pushed-ops.json";

/// How to push.
#[derive(Debug, Clone)]
pub struct PushOptions {
    /// Send these though the hub has them, because the copy here is better signed.
    pub again: Vec<String>,
    /// How many bytes to send at once. A hub may ask for less.
    pub bytes_at_once: usize,
    /// How many objects to send at once.
    pub at_once: usize,
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            again: Vec::new(),
            bytes_at_once: 4 << 20,
            at_once: 500,
        }
    }
}

/// An object that the hub did not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// Which one.
    pub oid: String,
    /// What the hub says, on one line.
    pub reason: String,
}

/// What came of a push.
#[derive(Debug, Clone, Default)]
pub struct Pushed {
    /// How many objects the hub took.
    pub pushed: usize,
    /// Those that it did not take.
    pub refused: Listed<Refused>,
    /// How many blobs belong only to operations that stay here, so they stay as well.
    pub private: usize,
    /// How many blobs stay because an operation here cannot be read: it may be a private one that they
    /// belong to, and nothing else names them.
    pub unclear: usize,
    /// How many blobs were evicted here, so there is nothing to send.
    pub evicted: usize,
    /// Objects that cannot be read here or are not what their oid stands for. They were not sent.
    pub damaged: Listed<String>,
    /// Redactions that have no effect on the hub, if it tells: an admin has to sign them again.
    pub unapplied: Listed<String>,
    /// Why the hub did not take the names of the landed workspaces. An older one does not know
    /// them; that is not told here.
    pub landed: Option<String>,
}

/// An object on its way.
struct Item {
    oid: String,
    json: String,
}

impl Hub {
    /// Send this hub what it lacks. Private operations stay here, with the content that nothing else
    /// names.
    ///
    /// The operations that were sent are written down, also when this fails and it is not known
    /// whether the hub took them.
    pub fn push(&self, store: &ObjectStore, options: &PushOptions) -> Result<Pushed, HubError> {
        // Fails now rather than after something was sent.
        ledger(store)?;
        let have: HashSet<String> = self.have()?.into_iter().collect();
        let abilities = self.abilities()?;
        let again: HashSet<&String> = options.again.iter().collect();
        let mut lacks = store.list_oids(None)?;
        lacks.retain(|oid| !have.contains(oid) || again.contains(oid));

        let most = usize::try_from(abilities.batch_max_bytes.unwrap_or(u64::MAX));
        let mut push = Push {
            hub: self,
            batch: abilities.batch,
            bytes: options.bytes_at_once.min(most.unwrap_or(usize::MAX)).max(1),
            at_once: options.at_once.max(1),
            sent: Vec::new(),
            done: Pushed::default(),
        };
        let result = push.all(store, lacks);
        let Push { sent, mut done, .. } = push;
        record(store, self.address().as_str(), sent)?;
        result?;
        done.landed = self.tell_landed(store)?;
        Ok(done)
    }

    /// Tell the names of the landed workspaces, without which the hub leaves their operations out of
    /// the view. Returns why it did not take them.
    fn tell_landed(&self, store: &ObjectStore) -> Result<Option<String>, HubError> {
        let names = landed(store)?;
        if names.is_empty() {
            return Ok(None);
        }
        let body = json!({ "workspaces": names }).to_string();
        let request = Request::post(Does::Write, "/landed", &body, SMALL);
        // The objects are there either way.
        Ok(match self.ask(&request) {
            Ok(answer) if answer.is_ok() || answer.is_unsupported() => None,
            Ok(answer) => Some(answer.failure(&request).to_string()),
            Err(e) if e.is_final() => return Err(e),
            Err(e) => Some(e.to_string()),
        })
    }
}

fn is_private(op: &Value) -> bool {
    op.get("private").and_then(Value::as_bool) == Some(true)
}

/// The blobs that an operation names.
fn blobs_of(op: &Value) -> impl Iterator<Item = &str> {
    let body = op.get("body");
    let named = ["blobOid", "baseBlobOid"].into_iter();
    named.filter_map(move |field| body?.str_field(field))
}

/// The parts of a blob that is stored in parts.
fn chunks_of(blob: &Value) -> Vec<String> {
    match blob.get("chunks") {
        Some(Value::Arr(chunks)) => {
            let chunks = chunks.iter().filter_map(Value::as_str);
            chunks.map(str::to_owned).collect()
        }
        _ => Vec::new(),
    }
}

/// An object, or `None` if it is damaged or gone.
pub(crate) fn read(store: &ObjectStore, oid: &str) -> Result<Option<Value>, StoreError> {
    match store.get(oid) {
        Ok(obj) => Ok(Some(obj)),
        Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// An object as [`Reader::read`] gives it, or `None` if it is damaged or gone.
pub(crate) fn read_next(reader: &mut Reader, oid: &str) -> Result<Option<Stored>, StoreError> {
    match reader.read(oid) {
        Ok(copy) => Ok(Some(copy)),
        Err(StoreError::Corrupt { .. } | StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `obj` is what `oid` stands for. One that is not may have lost that it is private.
fn is_what_it_says(obj: &Value, oid: &str) -> bool {
    let map = obj.as_obj();
    map.and_then(|map| compute_oid(type_of(oid), map).ok())
        .as_deref()
        == Some(oid)
}

/// What does not leave a store.
#[derive(Default)]
pub(crate) struct Staying {
    /// The private operations, and the blobs that only they name.
    pub private: HashSet<String>,
    /// Blobs that may be such ones, as an operation cannot be read.
    pub unclear: HashSet<String>,
}

impl Staying {
    pub fn has(&self, oid: &String) -> bool {
        self.private.contains(oid) || self.unclear.contains(oid)
    }
}

/// Add every text in `value` that can be the oid of a blob.
fn name_all(value: &Value, to: &mut HashSet<String>) {
    match value {
        Value::Str(text) if type_of(text) == "blob" => {
            to.insert(text.clone());
        }
        Value::Arr(all) => all.iter().for_each(|v| name_all(v, to)),
        Value::Obj(all) => all.values().for_each(|v| name_all(v, to)),
        _ => {}
    }
}

/// Add the parts of the blobs in `to`.
fn add_parts(store: &ObjectStore, to: &mut HashSet<String>) -> Result<(), StoreError> {
    let whole: Vec<String> = to.iter().filter(|oid| is_oid(oid)).cloned().collect();
    for oid in whole {
        to.extend(read(store, &oid)?.iter().flat_map(chunks_of));
    }
    Ok(())
}

/// What stays of `lacks`. All private operations of the store count, also one that the other side
/// says it has.
pub(crate) fn staying(store: &ObjectStore, lacks: &[String]) -> Result<Staying, StoreError> {
    let has_blobs = lacks.iter().any(|oid| type_of(oid) == "blob");
    let ops = match has_blobs {
        true => store.list_oids(Some("operation"))?,
        // Then only the operations themselves are in question.
        false => lacks.to_vec(),
    };
    let mut stay = Staying::default();
    let (mut secret, mut public) = (HashSet::new(), HashSet::new());
    let mut is_unread = false;
    for oid in ops.iter().filter(|oid| type_of(oid) == "operation") {
        match read(store, oid)?.filter(|op| is_what_it_says(op, oid)) {
            Some(op) if is_private(&op) => {
                secret.extend(blobs_of(&op).map(str::to_owned));
                stay.private.insert(oid.clone());
            }
            Some(op) => public.extend(blobs_of(&op).map(str::to_owned)),
            None => is_unread = true,
        }
    }
    if !has_blobs || (secret.is_empty() && !is_unread) {
        return Ok(stay);
    }
    add_parts(store, &mut secret)?;
    add_parts(store, &mut public)?;
    let blobs = || lacks.iter().filter(|oid| type_of(oid) == "blob");
    let only_secret = blobs().filter(|oid| secret.contains(*oid) && !public.contains(*oid));
    stay.private.extend(only_secret.cloned());
    if is_unread {
        let mut reader = store.reader();
        for oid in store.list_oids(None)? {
            if !matches!(type_of(&oid), "blob" | "operation")
                && let Some(Stored::Whole(object)) = read_next(&mut reader, &oid)?
            {
                name_all(&object, &mut public);
            }
        }
        public.extend(store.list_refs()?.into_values());
        add_parts(store, &mut public)?;
        let unnamed = blobs().filter(|oid| !public.contains(*oid) && !stay.private.contains(*oid));
        stay.unclear = unnamed.cloned().collect();
    }
    Ok(stay)
}

/// The place of each of `oids` that others are checked with, so that one comes after those that it
/// refers to itself. `needs` gives the ones that an object refers to.
pub(crate) fn places_of_keys(
    oids: &[String],
    mut needs: impl FnMut(&str) -> Result<Vec<String>, StoreError>,
) -> Result<HashMap<String, usize>, StoreError> {
    let keys = oids.iter().filter(|oid| is_used_to_check(type_of(oid)));
    let mut open: HashSet<&str> = keys.map(String::as_str).collect();
    let mut places = HashMap::new();
    // How long a row of them is, is for whoever made them to say, so this does not call itself.
    let mut stack: Vec<(&str, bool)> = Vec::new();
    for oid in oids {
        stack.push((oid, false));
        while let Some((oid, is_done)) = stack.pop() {
            if is_done {
                places.insert(oid.to_owned(), places.len());
                continue;
            }
            let Some(oid) = open.take(oid) else {
                continue;
            };
            stack.push((oid, true));
            for named in needs(oid)? {
                if let Some(named) = open.get(named.as_str()) {
                    stack.push((named, false));
                }
            }
        }
    }
    Ok(places)
}

/// The oids in the `refs` of `object` of records that others are checked with.
pub(crate) fn keys_in_refs(object: &Value) -> Vec<String> {
    let refs = object.get("refs").and_then(Value::as_obj);
    let oids = refs.into_iter().flat_map(|refs| refs.keys());
    oids.filter(|oid| is_oid(oid) && is_used_to_check(type_of(oid)))
        .cloned()
        .collect()
}

/// The [`keys_in_refs`] of the object `oid`, or `None` if it is damaged or gone.
pub(crate) fn keys_of_next(
    reader: &mut Reader,
    oid: &str,
) -> Result<Option<Vec<String>>, StoreError> {
    let read = read_next(reader, oid)?;
    Ok(read.map(|read| match read {
        Stored::Whole(object) | Stored::Unchecked(object, _) => keys_in_refs(&object),
    }))
}

/// Bring objects of `store` into an order in which a hub can take them one after the other: who is a
/// member comes first, then the records that others are checked with, by their
/// [places](places_of_keys), content before the operations with it, and operations after those they
/// were built on.
pub(crate) fn arrange(
    store: &ObjectStore,
    places: HashMap<String, usize>,
    oids: &mut [String],
) -> Result<(), StoreError> {
    let log = store.read_op_log()?;
    let mut place: HashMap<String, usize> = log.into_iter().map(|e| e.oid).zip(1..).collect();
    place.extend(places);
    oids.sort_by_cached_key(|oid| {
        let rank = match type_of(oid) {
            "membership" => 0,
            kind if is_used_to_check(kind) => 1,
            "blob" => 2,
            "policy" | "protection" | "intent" | "session" => 3,
            "operation" => 4,
            "redaction" => 6,
            _ => 5,
        };
        (rank, place.get(oid).copied(), oid.clone())
    });
    Ok(())
}

struct Push<'a> {
    hub: &'a Hub,
    /// Whether the hub takes many at once.
    batch: bool,
    bytes: usize,
    at_once: usize,
    /// Operations that the hub has now, or may have.
    sent: Vec<String>,
    done: Pushed,
}

impl Push<'_> {
    fn all(&mut self, store: &ObjectStore, mut lacks: Vec<String>) -> Result<(), HubError> {
        let staying = staying(store, &lacks)?;
        let private = staying.private.iter();
        self.done.private = private.filter(|oid| type_of(oid) == "blob").count();
        self.done.unclear = staying.unclear.len();
        lacks.retain(|oid| !staying.has(oid));
        let mut reader = store.reader();
        let needs = |oid: &str| Ok(keys_of_next(&mut reader, oid)?.unwrap_or_default());
        let places = places_of_keys(&lacks, needs)?;
        arrange(store, places, &mut lacks)?;
        let (mut items, mut bytes) = (Vec::new(), 0);
        for oid in lacks {
            let Some(Stored::Whole(obj)) = read_next(&mut reader, &oid)? else {
                self.done.damaged.push(oid);
                continue;
            };
            let kind = obj.str_field("type").unwrap_or_default();
            let actual = obj.as_obj().and_then(|map| compute_oid(kind, map).ok());
            if actual.as_ref() != Some(&oid) {
                match obj.get("redacted").and_then(Value::as_bool) {
                    Some(true) => self.done.evicted += 1,
                    _ => self.done.damaged.push(oid),
                }
                continue;
            }
            let json = Json::from(&obj).to_string();
            let is_full = items.len() >= self.at_once || bytes + json.len() + 1 > self.room();
            if is_full && !items.is_empty() {
                self.send(std::mem::take(&mut items))?;
                bytes = 0;
            }
            bytes += json.len() + 1;
            items.push(Item { oid, json });
        }
        self.send(items)
    }

    /// How many bytes of objects fit into one request.
    fn room(&self) -> usize {
        self.bytes.saturating_sub(BEFORE.len() + AFTER.len())
    }

    fn send(&mut self, items: Vec<Item>) -> Result<(), HubError> {
        let mut parts = vec![items];
        while let Some(mut part) = parts.pop() {
            if part.is_empty() {
                continue;
            }
            if !self.batch {
                for item in &part {
                    self.send_one(item)?;
                }
                continue;
            }
            match self.send_many(&part)? {
                Sent::Done => {}
                Sent::Unsupported => {
                    // It said that it could.
                    self.batch = false;
                    parts.push(part);
                }
                Sent::TooLarge => {
                    self.bytes = (self.bytes / 2).max(1);
                    let second = part.split_off(part.len().div_ceil(2));
                    parts.extend([second, part]);
                }
            }
        }
        Ok(())
    }

    /// Write down that the hub may have these.
    fn may_have<'i>(&mut self, items: impl IntoIterator<Item = &'i Item>) {
        let ops = items.into_iter().filter(|i| type_of(&i.oid) == "operation");
        self.sent.extend(ops.map(|i| i.oid.clone()));
    }

    fn refuse(&mut self, item: &Item, reason: &str) {
        self.done.refused.push(Refused {
            oid: item.oid.clone(),
            reason: one_line(reason),
        });
    }

    fn send_one(&mut self, item: &Item) -> Result<(), HubError> {
        let request = Request::post(Does::Write, "/objects", &item.json, SMALL);
        let answer = match self.hub.ask(&request) {
            Ok(answer) => answer,
            Err(e) => {
                if !e.is_refusal() {
                    self.may_have([item]);
                }
                return Err(e);
            }
        };
        match answer.status {
            200..300 => {
                self.may_have([item]);
                self.done.pushed += 1;
                Ok(())
            }
            403 => {
                self.refuse(item, &reason(answer.failure(&request)));
                Ok(())
            }
            // Refused before anything was done.
            401 | 413 => Err(answer.failure(&request)),
            _ => {
                self.may_have([item]);
                Err(answer.failure(&request))
            }
        }
    }

    fn send_many(&mut self, items: &[Item]) -> Result<Sent, HubError> {
        #[derive(Deserialize)]
        struct Verdicts {
            results: Vec<Verdict>,
            #[serde(default, rename = "unappliedRedactions")]
            unapplied: Vec<String>,
        }
        #[derive(Deserialize)]
        struct Verdict {
            #[serde(default)]
            oid: Option<String>,
            status: String,
            #[serde(default)]
            reason: Option<String>,
        }
        let objects: Vec<&str> = items.iter().map(|i| i.json.as_str()).collect();
        let body = format!("{BEFORE}{}{AFTER}", objects.join(","));
        let request = Request::post(Does::Write, "/objects/batch", &body, SMALL);
        let answer = match self.hub.ask(&request) {
            Ok(answer) => answer,
            Err(e) => {
                if !e.is_refusal() {
                    self.may_have(items);
                }
                return Err(e);
            }
        };
        match answer.status {
            200..300 => {}
            404 | 405 | 501 => return Ok(Sent::Unsupported),
            413 if items.len() > 1 => return Ok(Sent::TooLarge),
            // Refused before anything was done.
            401 | 413 => return Err(answer.failure(&request)),
            403 => {
                let why = reason(answer.failure(&request));
                items.iter().for_each(|item| self.refuse(item, &why));
                return Ok(Sent::Done);
            }
            _ => {
                self.may_have(items);
                return Err(answer.failure(&request));
            }
        }
        let verdicts = answer.json::<Verdicts>(&request);
        let verdicts = verdicts.and_then(|v| match v.results.len() == items.len() {
            true => Ok(v),
            false => Err(request.misread("not one verdict for each object")),
        });
        let verdicts = match verdicts {
            Ok(verdicts) => verdicts,
            Err(e) => {
                self.may_have(items);
                return Err(e);
            }
        };
        let mut unclear = None;
        for (item, verdict) in items.iter().zip(verdicts.results) {
            let is_other = verdict.oid.is_some_and(|oid| oid != item.oid);
            match verdict.status.as_str() {
                "stored" if !is_other => {
                    self.may_have([item]);
                    self.done.pushed += 1;
                }
                "rejected" if !is_other => {
                    self.refuse(item, &verdict.reason.unwrap_or_default());
                }
                _ => {
                    self.may_have([item]);
                    unclear.get_or_insert(&item.oid);
                }
            }
        }
        for oid in verdicts.unapplied.into_iter().filter(|oid| is_oid(oid)) {
            if !self.done.unapplied.first.contains(&oid) {
                self.done.unapplied.push(oid);
            }
        }
        match unclear {
            Some(oid) => Err(request.misread(format!("no clear verdict for {oid}"))),
            None => Ok(Sent::Done),
        }
    }
}

const BEFORE: &str = r#"{"version":1,"objects":["#;
const AFTER: &str = "]}";

enum Sent {
    Done,
    Unsupported,
    TooLarge,
}

/// What the hub said with a failure.
fn reason(e: HubError) -> String {
    match e {
        HubError::Status { reason, .. } => reason,
        e => e.to_string(),
    }
}

type Ledger = BTreeMap<String, Vec<String>>;

fn ledger(store: &ObjectStore) -> Result<Ledger, StoreError> {
    let Some(raw) = store.read_aux(LEDGER)? else {
        return Ok(Ledger::new());
    };
    serde_json::from_slice(&raw).map_err(|e| {
        StoreError::Invalid(format!(
            "{LEDGER} tells which operations were sent to a hub, and cannot be read: {e}"
        ))
    })
}

fn record(store: &ObjectStore, base: &str, ops: Vec<String>) -> Result<(), HubError> {
    if ops.is_empty() {
        return Ok(());
    }
    let _alone = store.lock("pushed-ops", &LockOptions::default())?;
    let mut all = ledger(store)?;
    for oid in ops {
        let hubs = all.entry(oid).or_default();
        if !hubs.iter().any(|hub| hub == base) {
            hubs.push(base.to_owned());
        }
    }
    let text = serde_json::to_string_pretty(&all).map_err(|e| CoreError::Json(e.to_string()))?;
    Ok(store.write_aux(LEDGER, format!("{text}\n").as_bytes())?)
}
