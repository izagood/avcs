//! `avcs sync --watch`: sync whenever the hub has news, and tell when somebody else's operation
//! arrives on something that is being worked on here.
//!
//! The reference is `src/hub/syncWatch.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use avcs_hub::{Hub, HubError};
use avcs_objects::AnyObject;
use avcs_reducer::keys_of;
use avcs_repo::{Concern, contention, iso};
use avcs_store::lock::LockOptions;
use avcs_store::{ObjectStore, StoreError};
use serde_json::{Value as Json, json};
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::Output;
use crate::error::CliError;
use crate::hub::{connect, sync_with, url_of};
use crate::worktree::who;

/// How long the hub waits for news before it answers, and how often one that cannot is asked.
const ROUND: Duration = Duration::from_secs(30);
const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How soon it is noticed that the person wants to stop.
const NOTICE: Duration = Duration::from_millis(50);

/// Whose operations are looked at together.
#[derive(PartialEq)]
struct By {
    actor: String,
    /// The name that is shown, if any.
    name: Option<String>,
    line: String,
    /// The id of the conversation, if it is known.
    conversation: Option<String>,
}

/// Whether the person wants to stop.
struct Stop(Arc<AtomicBool>);

impl Stop {
    /// From now on Ctrl-C does not end the process.
    fn on_signals() -> Result<Self, CliError> {
        let flag = Arc::new(AtomicBool::new(false));
        for signal in [SIGINT, SIGTERM] {
            signal_hook::flag::register(signal, Arc::clone(&flag))
                .map_err(|e| CliError::told(format!("cannot listen for Ctrl-C: {e}")))?;
        }
        Ok(Self(flag))
    }

    fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn sleep(&self, time: Duration) {
        let start = Instant::now();
        while !self.is_set() {
            match time.checked_sub(start.elapsed()) {
                Some(left) if !left.is_zero() => thread::sleep(left.min(NOTICE)),
                _ => return,
            }
        }
    }

    /// What `ask` returns, or `None` if the person wants to stop before that. Then it is left
    /// alone, so it must not write anything.
    fn unless<T: Send + 'static>(&self, ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tell, told) = mpsc::channel();
        thread::spawn(move || tell.send(ask()));
        while !self.is_set() {
            match told.recv_timeout(NOTICE) {
                Ok(answer) => return Some(answer),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }
}

/// `avcs sync --watch`
pub fn watch(
    store: &ObjectStore,
    remote: &str,
    named: Option<&str>,
    output: &mut Output,
) -> Result<(), CliError> {
    let stop = Stop::on_signals()?;
    output.say(format!(
        "watching {remote} — live convergence via long-poll (Ctrl-C to stop)"
    ));
    output.flush();
    let url = url_of(store, remote)?;
    let (hub, _) = connect(store, &url, named, output)?;
    let options = LockOptions {
        max_wait: Duration::from_millis(100),
        stale: Duration::from_secs(60),
        heartbeat: Some(Duration::from_secs(10)),
    };
    let _alone = store.lock("syncd", &options).map_err(|e| match e {
        StoreError::LockTimeout(_) => CliError::told(
            "sync --watch is already running for this repo (lock \"syncd\" is held) — one watcher per repo",
        ),
        e => e.into(),
    })?;
    let mut watcher = Watcher {
        store,
        remote,
        hub,
        named,
        stop,
        output,
        backoff: MIN_BACKOFF,
        heads: BTreeMap::new(),
        // Taken before the first sync, so that what comes with it is looked at too.
        inspected: store.read_obj_log()?.len(),
    };
    watcher.run()
}

struct Watcher<'a> {
    store: &'a ObjectStore,
    remote: &'a str,
    hub: Hub,
    /// Who the person says to be. Their own operations do not come from somebody else.
    named: Option<&'a str>,
    stop: Stop,
    output: &'a mut Output,
    backoff: Duration,
    /// The heads that were told of, by view.
    heads: BTreeMap<String, String>,
    /// How much of the object log was looked at for operations of others. The log has everything
    /// that came, also by another command in the meantime.
    inspected: usize,
}

impl Watcher<'_> {
    /// Go on until the person wants to stop, or nothing more is to be asked of the hub.
    fn run(&mut self) -> Result<(), CliError> {
        let hub = self.hub.clone();
        let live = self.stop.unless(move || hub.has_events());
        let live = match live {
            Some(Err(e)) if e.is_final() => return Err(e.into()),
            live => matches!(live, Some(Ok(true))),
        };
        self.emit(
            "started",
            json!({ "remote": self.remote, "url": self.hub.address().as_str(), "legacyPolling": !live }),
        );
        self.sync_or_back_off()?;
        while !self.stop.is_set() {
            if !live {
                self.stop.sleep(ROUND);
                if self.stop.is_set() {
                    break;
                }
            } else if !self.has_news()? {
                continue;
            }
            self.sync_or_back_off()?;
        }
        self.emit("stopped", json!({ "reason": "aborted" }));
        Ok(())
    }

    /// Wait for news. Also returns `false` after an error, or when it is time to stop.
    fn has_news(&mut self) -> Result<bool, CliError> {
        let since = match self.hub.cursor(self.store) {
            Ok(since) => since,
            Err(e) => {
                self.back_off(e.into())?;
                return Ok(false);
            }
        };
        let hub = self.hub.clone();
        let news = match self.stop.unless(move || hub.events(since, ROUND)) {
            None => return Ok(false),
            Some(Err(e)) => {
                self.back_off(e.into())?;
                return Ok(false);
            }
            Some(Ok(news)) => news,
        };
        self.backoff = MIN_BACKOFF;
        let mut heads = news.refs.iter().filter_map(|(name, oid)| {
            let view = name.strip_prefix("head:")?;
            Some((view, oid))
        });
        if news.has_objects() || heads.any(|(view, oid)| self.heads.get(view) != Some(oid)) {
            return Ok(true);
        }
        // Another command may have pulled what is new.
        if let Err(e) = self.tell_contention() {
            self.back_off(e)?;
            return Ok(false);
        }
        self.emit("heartbeat", json!({ "cursor": news.cursor }));
        Ok(false)
    }

    fn sync_or_back_off(&mut self) -> Result<(), CliError> {
        self.sync().or_else(|e| self.back_off(e))
    }

    fn sync(&mut self) -> Result<(), CliError> {
        let done = sync_with(self.store, self.remote, &self.hub, self.output);
        // What is wrong was told, and it may be right again the next time.
        self.output.failed = false;
        let (pulled, sent) = done?;
        self.log(
            "sync.completed",
            json!({
                "remote": self.remote,
                "url": self.hub.address().as_str(),
                "pulled": pulled,
                "pushed": sent.pushed,
                "rejected": sent.refused.count,
            }),
        );
        self.emit("synced", json!({ "pulled": pulled, "pushed": sent.pushed }));
        self.backoff = MIN_BACKOFF;
        let mut heads = BTreeMap::new();
        for (name, oid) in self.store.list_refs()? {
            let Some(view) = name.strip_prefix("head:") else {
                continue;
            };
            if self.heads.get(view) != Some(&oid) {
                self.emit("head", json!({ "view": view, "checkpoint": oid }));
                let short = oid.get(..24).unwrap_or(&oid);
                self.output.say(format!("↑ head:{view} → {short}…"));
                self.output.flush();
            }
            heads.insert(view.to_owned(), oid);
        }
        self.heads = heads;
        self.tell_contention()
    }

    /// Tell of operations that came since the last time, if they are on something that others work
    /// on as well.
    fn tell_contention(&mut self) -> Result<(), CliError> {
        let log = self.store.read_obj_log()?;
        let fresh = log.get(self.inspected..).unwrap_or_default();
        self.inspected = log.len();

        // By who did it and line, in the order in which they came: the last operation on each key.
        let mut groups: Vec<(By, HashMap<String, &str>)> = Vec::new();
        for oid in fresh.iter().filter(|oid| oid.starts_with("operation_")) {
            // One that cannot be read is told of by the commands that need it.
            let Ok(object) = self.store.get(oid) else {
                continue;
            };
            let Ok(AnyObject::Operation(op)) = AnyObject::from_value(&object) else {
                continue;
            };
            if op.private == Some(true) || self.named == Some(op.actor.id.as_str()) {
                continue;
            }
            let keys = keys_of(&op).unwrap_or_default();
            let session = self.store.get(&op.session_oid).ok();
            let conversation = session.as_ref().and_then(|session| {
                let id = session.get("conversation")?.str_field("id")?;
                Some(id.to_owned())
            });
            let line = op.line.unwrap_or_else(|| "main".to_owned());
            let by = By {
                actor: op.actor.id,
                name: op.actor.name,
                line,
                conversation,
            };
            let at = groups.iter().position(|(known, _)| *known == by);
            let at = at.unwrap_or_else(|| {
                groups.push((by, HashMap::new()));
                groups.len() - 1
            });
            groups[at]
                .1
                .extend(keys.into_iter().map(|key| (key, oid.as_str())));
        }

        for (by, op_by_key) in groups {
            let actor = &by.actor;
            let asked = Concern {
                keys: op_by_key.keys().cloned().collect(),
                actor: Some(actor),
                name: by.name.as_deref(),
                conversation: by.conversation.as_deref(),
                line: Some(&by.line),
                ..Concern::default()
            };
            for warning in contention(self.store, &asked)? {
                let Some(incoming) = op_by_key.get(&warning.key) else {
                    continue;
                };
                if warning.theirs.is_empty() {
                    continue;
                }
                let local = warning.theirs.iter();
                let local = local
                    .map(|t| {
                        let mut op = json!({ "op": t.op, "actor": t.actor, "purpose": t.purpose });
                        if let Some(name) = &t.other_name {
                            op["otherName"] = json!(name);
                        }
                        op
                    })
                    .collect::<Vec<_>>();
                self.emit(
                    "contention",
                    json!({
                        "key": warning.key,
                        "incomingOp": incoming,
                        "incomingActor": actor,
                        "localOps": local,
                    }),
                );
                let mut seen = BTreeSet::new();
                let others = warning.theirs.iter();
                let mut others: Vec<String> = others
                    .map(|t| who(&t.actor, t.other_name.as_deref(), t.other_conversation))
                    .collect();
                others.retain(|other| seen.insert(other.clone()));
                self.output.say(format!(
                    "⚠ contention @ {}: {actor}'s op {}… arrived on a key with local work by {}",
                    warning.key,
                    incoming.get(..16).unwrap_or(incoming),
                    others.join(", ")
                ));
                self.output.flush();
            }
        }
        Ok(())
    }

    /// Wait after `e`, or return it if waiting does not help.
    fn back_off(&mut self, e: CliError) -> Result<(), CliError> {
        if self.stop.is_set() {
            return Ok(());
        }
        if matches!(&e, CliError::Hub(e) if HubError::is_final(e)) {
            return Err(e);
        }
        self.emit(
            "error",
            json!({ "error": e.to_string(), "backoffMs": self.backoff.as_millis() as u64 }),
        );
        // Not all come back at the same time after a hub was gone.
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let random = f64::from(now.map_or(0, |t| t.subsec_micros()) % 1_000) / 1_000.0;
        self.stop.sleep(self.backoff + self.backoff.mul_f64(random));
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
        Ok(())
    }

    fn emit(&mut self, kind: &str, mut more: Json) {
        more["type"] = kind.into();
        self.log(&format!("watch.{kind}"), more);
    }

    /// Write a line of JSON for whoever keeps a log, after what was printed so far.
    fn log(&mut self, event: &str, mut entry: Json) {
        entry["ts"] = iso(SystemTime::now()).into();
        entry["level"] = "info".into();
        entry["event"] = event.into();
        self.output.err.push_str(&format!("{entry}\n"));
        self.output.flush();
    }
}
