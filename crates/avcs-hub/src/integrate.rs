//! Asking a hub to make a checkpoint the head of a view. Mirrors `src/hub/hubClient.ts`.

use avcs_store::ObjectStore;
use serde_json::{Map, Value as Json, json};

use crate::client::{Does, LISTS, Request};
use crate::oids::is_oid;
use crate::{Hub, HubError};

/// A checkpoint that is to become the head of a view.
#[derive(Debug, Clone, Copy)]
pub struct Submission<'a> {
    /// The name of the view.
    pub view: &'a str,
    /// The checkpoint. The hub has to have it, so push first.
    pub checkpoint: &'a str,
    /// Who asks for it: the actor whose key signs the requests.
    pub by: &'a str,
}

impl Hub {
    /// Whether this hub has a queue, so that [`integrate`](Self::integrate) can be asked of it. One
    /// that has none, or does not say, only has [`finalize`](Self::finalize).
    pub fn has_queue(&self) -> bool {
        self.abilities().is_ok_and(|a| a.integrate)
    }

    /// `POST /integrate`: the answer of the queue, whose `verdict` is always there. A hub that only
    /// says why it did not look at the request has rejected it.
    pub fn integrate(&self, asked: &Submission) -> Result<Map<String, Json>, HubError> {
        let Submission {
            view,
            checkpoint,
            by,
        } = asked;
        let mut body = json!({ "view": view, "checkpoint": checkpoint, "by": by });
        if let Some(signer) = &self.signer {
            body["sig"] = signer.sig(&format!("integrate:{view}:{checkpoint}:"))?;
        }
        let mut answer = self.judged("/integrate", &body)?;
        if !answer.get("verdict").is_some_and(Json::is_string) {
            answer.insert("verdict".into(), "rejected".into());
        }
        Ok(answer)
    }

    /// `POST /finalize`: make the checkpoint the head if the head is still `parent`. The answer has
    /// `finalized`, and the `head` or the `reason`.
    pub fn finalize(
        &self,
        asked: &Submission,
        parent: Option<&str>,
    ) -> Result<Map<String, Json>, HubError> {
        let Submission {
            view,
            checkpoint,
            by,
        } = asked;
        let mut body =
            json!({ "view": view, "newCheckpoint": checkpoint, "parentHead": parent, "by": by });
        if let Some(signer) = &self.signer {
            let parent = parent.unwrap_or_default();
            body["sig"] = signer.sig(&format!("finalize:{view}:{checkpoint}:{parent}"))?;
        }
        self.judged("/finalize", &body)
    }

    /// What the hub says to `body`. A refusal has a status of its own, so that does not make it an
    /// error; one that judges nothing gets the status and what else the hub says.
    fn judged(&self, path: &str, body: &Json) -> Result<Map<String, Json>, HubError> {
        let body = body.to_string();
        let request = Request {
            limit_failed: LISTS,
            ..Request::post(Does::Write, path, &body, LISTS)
        };
        let answer = self.ask(&request)?;
        if answer.is_ok() {
            return answer.json(&request);
        }
        let said = answer.text.as_deref().unwrap_or_default();
        let mut said: Map<String, Json> = serde_json::from_str(said).unwrap_or_default();
        let is_judged = ["verdict", "finalized", "reason"].map(|key| said.contains_key(key));
        if !is_judged.contains(&true) {
            let why = answer.failure(&request).to_string();
            said.insert("reason".into(), why.into());
        }
        Ok(said)
    }
}

/// The objects that an answer of the queue names as missing here and that `store` lacks. Without them
/// the files that it wants to have checked cannot be told.
pub fn lacking(store: &ObjectStore, answer: &Map<String, Json>) -> Result<Vec<String>, HubError> {
    let mut lacks = Vec::new();
    let named = answer.get("missingLocally").and_then(Json::as_array);
    for oid in named.into_iter().flatten().filter_map(Json::as_str) {
        if is_oid(oid) && !store.has(oid)? {
            lacks.push(oid.to_owned());
        }
    }
    Ok(lacks)
}
