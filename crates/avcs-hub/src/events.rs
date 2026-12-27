//! Waiting for news of a hub.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::client::{LISTS, Request};
use crate::{Hub, HubError};

/// What a hub has that is new.
#[derive(Debug, Clone, Deserialize)]
pub struct News {
    /// The place in its log up to which it told.
    pub cursor: u64,
    oids: Vec<IgnoredAny>,
    /// Its refs, name to oid.
    #[serde(default)]
    pub refs: BTreeMap<String, String>,
}

impl News {
    /// Whether objects were stored since.
    pub fn has_objects(&self) -> bool {
        !self.oids.is_empty()
    }
}

impl Hub {
    /// Whether [`events`](Self::events) can be asked for. Older hubs do not have it.
    pub fn has_events(&self) -> Result<bool, HubError> {
        Ok(self.abilities()?.events)
    }

    /// What was stored after the place `since`. If there is nothing, the hub waits up to `wait` for
    /// something to come before it answers.
    pub fn events(&self, since: u64, wait: Duration) -> Result<News, HubError> {
        let query = format!("?since={since}&timeoutMs={}", wait.as_millis());
        let request = Request {
            query: &query,
            ..Request::get("/events", LISTS)
        };
        self.ask(&request)?.json(&request)
    }
}
