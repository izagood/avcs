//! Which conversation of an agent something was done in. It is a label and proves nothing, so nothing
//! that somebody may do depends on it.

use std::collections::HashMap;

use avcs_core::Value;

use crate::RepoError;
use crate::read::{Source, if_present, is_oid_of, read};

/// The longest id or name that is taken, in characters.
const LONGEST: usize = 200;

/// A conversation, and how its id is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Which one it is.
    pub id: String,
    /// The program that it is held in.
    pub tool: String,
    /// Where the id is from.
    pub source: ConversationSource,
}

/// Where the id of a [`Conversation`] is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationSource {
    /// It came with this call.
    Call,
    /// It was set when this process was started, and may be over by now.
    Process,
    /// None was given, so this process made one up when it started.
    Made,
}

impl Conversation {
    /// The one that the program which started this process has told of, if it did.
    pub fn of_process() -> Option<Self> {
        let id = std::env::var("CLAUDE_CODE_SESSION_ID").ok()?;
        Some(Self {
            id: Self::usable(&id)?,
            tool: "claude-code".to_owned(),
            source: ConversationSource::Process,
        })
    }

    /// `text` if it can be an id or a name: some text on one line that is not too long.
    pub fn usable(text: &str) -> Option<String> {
        let is_usable = !text.trim().is_empty()
            && text.chars().count() <= LONGEST
            && !text.chars().any(char::is_control);
        is_usable.then(|| text.to_owned())
    }

    /// As a session has it.
    pub fn to_value(&self) -> Value {
        let source = match self.source {
            ConversationSource::Call => "call",
            ConversationSource::Process => "process",
            ConversationSource::Made => "made",
        };
        serde_json::json!({ "id": self.id, "tool": self.tool, "source": source }).into()
    }
}

/// The ids of the conversations that sessions belong to, each session read once.
pub(crate) struct Conversations<'s> {
    store: Source<'s>,
    known: HashMap<String, Option<String>>,
}

impl<'s> Conversations<'s> {
    pub fn new(store: Source<'s>) -> Self {
        Self {
            store,
            known: HashMap::new(),
        }
    }

    /// The one of `session`, or `None` if it has none or is not here.
    pub fn of(&mut self, session: &str) -> Result<Option<String>, RepoError> {
        if let Some(known) = self.known.get(session) {
            return Ok(known.clone());
        }
        if !is_oid_of("session", session) {
            return Ok(None);
        }
        let found = match if_present(read(self.store, session)) {
            Err(RepoError::Malformed { .. }) => None,
            found => found?,
        };
        let id = found.as_ref().and_then(|session| {
            let id = session.get("conversation")?.str_field("id")?;
            Conversation::usable(id)
        });
        self.known.insert(session.to_owned(), id.clone());
        Ok(id)
    }
}

/// Whether two conversations are not known to be different ones.
pub(crate) fn may_be_same(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}
