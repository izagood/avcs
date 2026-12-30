//! Which conversation of an agent a call belongs to. It is a label and proves nothing.

use std::io;

use avcs_repo::{Conversation, ConversationSource as Source};
use serde_json::Value as Json;

/// The conversations that this process is asked from.
#[derive(Debug)]
pub struct Conversations {
    /// The program at the other end, if it said so.
    client: Option<String>,
    /// The one that this process was started from.
    process: Option<Conversation>,
    made: String,
}

impl Conversations {
    pub fn new() -> io::Result<Self> {
        let mut made = [0; 16];
        getrandom::fill(&mut made).map_err(io::Error::other)?;
        Ok(Self {
            client: None,
            process: Conversation::of_process(),
            made: made.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    /// Take note of what the client says it is.
    pub fn introduce(&mut self, client: &Json) {
        self.client = client["name"].as_str().and_then(Conversation::usable);
    }

    /// The one that a call with `meta` belongs to. The program that calls sets `meta`; what the
    /// model wrote is in the arguments, and is not looked at.
    pub fn of(&self, meta: &Json) -> Conversation {
        let client = || self.client.clone().unwrap_or_else(|| "unknown".to_owned());
        if let Some(id) = meta["threadId"].as_str().and_then(Conversation::usable) {
            return Conversation {
                id,
                tool: client(),
                source: Source::Call,
            };
        }
        match &self.process {
            Some(conversation) => conversation.clone(),
            None => Conversation {
                id: self.made.clone(),
                tool: client(),
                source: Source::Made,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const LONGEST: usize = 200;

    fn known(client: Option<&str>, process: Option<&str>) -> Conversations {
        Conversations {
            client: client.map(str::to_owned),
            process: process.map(|id| Conversation {
                id: id.to_owned(),
                tool: "claude-code".to_owned(),
                source: Source::Process,
            }),
            made: "00ff".to_owned(),
        }
    }

    #[test]
    fn what_comes_with_a_call_goes_first() {
        let call = json!({ "threadId": "t-1" });
        for (of, meta, expected) in [
            (
                known(Some("codex"), Some("p-1")),
                &call,
                ["t-1", "codex", "call"],
            ),
            (
                known(Some("x"), Some("p-1")),
                &Json::Null,
                ["p-1", "claude-code", "process"],
            ),
            (known(Some("x"), None), &Json::Null, ["00ff", "x", "made"]),
            (
                known(None, None),
                &json!({ "threadId": 7 }),
                ["00ff", "unknown", "made"],
            ),
        ] {
            let [id, tool, source] = expected;
            let expected = json!({ "id": id, "tool": tool, "source": source });
            assert_eq!(of.of(meta).to_value(), expected.into());
        }
    }

    #[test]
    fn an_id_is_one_short_line() {
        let of = known(None, None);
        for id in ["", " ", "a\nb", &"x".repeat(LONGEST + 1)] {
            let found = of.of(&json!({ "threadId": id }));
            assert_eq!(found.source, Source::Made, "{id:?}");
        }
        let longest = "é".repeat(LONGEST);
        assert_eq!(of.of(&json!({ "threadId": longest })).id, longest);
    }
}
