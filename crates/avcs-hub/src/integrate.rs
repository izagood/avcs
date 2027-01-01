//! Asking a hub to make a checkpoint the head of a view. Mirrors `src/hub/hubClient.ts`.

use avcs_store::ObjectStore;
use serde_json::{Map, Value as Json, json};

use crate::answer::{FINALIZED, Fields, INTEGRATED, INTEGRATION, known};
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
    /// The ticket that an earlier answer named, to go on with it.
    pub ticket: Option<&'a str>,
}

impl Hub {
    /// Whether this hub has a queue, so that [`integrate`](Self::integrate) can be asked of it. One
    /// that has none, or does not say, only has [`finalize`](Self::finalize). Fails only if nothing
    /// more is to be asked of it.
    pub fn has_queue(&self) -> Result<bool, HubError> {
        match self.abilities() {
            Err(e) if e.is_final() => Err(e),
            said => Ok(said.is_ok_and(|a| a.integrate)),
        }
    }

    /// `POST /integrate`: the answer of the queue, whose `verdict` is always there, with the HTTP
    /// `status`. A hub that only says why it did not look at the request has rejected it, and so has
    /// one whose verdict is none that avcs knows.
    ///
    /// Of this and the other answers here, only the fields that avcs knows are passed on. Texts in
    /// them are marked as [text of the hub](crate::HubText), and the `id` of a conflict is not what
    /// the hub says but what its key gives.
    pub fn integrate(&self, asked: &Submission) -> Result<Map<String, Json>, HubError> {
        let Submission {
            view,
            checkpoint,
            by,
            ticket,
        } = asked;
        let mut body = json!({ "view": view, "checkpoint": checkpoint, "by": by });
        let ticket = ticket.unwrap_or_default();
        if !ticket.is_empty() {
            body["ticketId"] = ticket.into();
        }
        if let Some(signer) = &self.signer {
            body["sig"] = signer.sig(&format!("integrate:{view}:{checkpoint}:{ticket}"))?;
        }
        let (status, mut answer) = self.judged("/integrate", &body, INTEGRATED)?;
        answer.insert("status".into(), status.into());
        answer.entry("verdict").or_insert_with(|| "rejected".into());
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
            ..
        } = asked;
        let mut body =
            json!({ "view": view, "newCheckpoint": checkpoint, "parentHead": parent, "by": by });
        if let Some(signer) = &self.signer {
            let parent = parent.unwrap_or_default();
            body["sig"] = signer.sig(&format!("finalize:{view}:{checkpoint}:{parent}"))?;
        }
        Ok(self.judged("/finalize", &body, FINALIZED)?.1)
    }

    /// `GET /integrations/<ticket>`: what the queue decided about `ticket`, as the hub says it. That
    /// it does not know the ticket is an answer as well, but not that it does not know who asks.
    pub fn integration(&self, view: &str, ticket: &str) -> Result<Json, HubError> {
        let path = format!("/integrations/{}", quoted(ticket));
        let query = format!("?view={}", quoted(view));
        let request = Request {
            query: &query,
            limit_failed: LISTS,
            ..Request::get(&path, LISTS)
        };
        let answer = self.ask(&request)?;
        if answer.status == 401 {
            return Err(answer.failure(&request));
        }
        let said = answer.text.as_deref().unwrap_or_default();
        match serde_json::from_str(said) {
            Ok(Json::Object(said)) => Ok(known(INTEGRATION, said).into()),
            Ok(_) => Err(request.misread("it is not a JSON object")),
            Err(_) => Err(match answer.text(&request) {
                Ok(_) => request.misread("it is not JSON"),
                Err(e) => e,
            }),
        }
    }

    /// What the hub says to `body`. A refusal has a status of its own, so that does not make it an
    /// error, unless the hub does not know who asks; one that judges nothing gets the status and what
    /// else the hub says.
    fn judged(
        &self,
        path: &str,
        body: &Json,
        fields: Fields,
    ) -> Result<(u16, Map<String, Json>), HubError> {
        let body = body.to_string();
        let request = Request {
            limit_failed: LISTS,
            ..Request::post(Does::Write, path, &body, LISTS)
        };
        let answer = self.ask(&request)?;
        if answer.status == 401 {
            return Err(answer.failure(&request));
        }
        let sent: Map<String, Json> = match answer.is_ok() {
            true => answer.json(&request)?,
            false => {
                serde_json::from_str(answer.text.as_deref().unwrap_or_default()).unwrap_or_default()
            }
        };
        let has_verdict = sent.get("verdict").is_some_and(Json::is_string);
        let mut said = known(fields, sent);
        let is_there = |key: &str| said.contains_key(key);
        if !["verdict", "finalized", "reason"].into_iter().any(is_there) {
            let why = match answer.is_ok() {
                false => Some(answer.failure(&request).to_string()),
                true if has_verdict => {
                    Some("the hub sent a verdict that avcs does not know".into())
                }
                true => None,
            };
            said.extend(why.map(|why| ("reason".into(), why.into())));
        }
        Ok((answer.status, said))
    }
}

/// `text` as one part of an address.
fn quoted(text: &str) -> String {
    let mut all = String::new();
    for b in text.bytes() {
        match b {
            b if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) => all.push(b.into()),
            b => all.push_str(&format!("%{b:02X}")),
        }
    }
    all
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
