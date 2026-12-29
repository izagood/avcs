//! Which conversation of an agent a call belongs to. It is a label and proves nothing.

use std::io;

use serde_json::{Value as Json, json};

/// The longest id or name that is taken, in characters.
const LONGEST: usize = 200;

/// A conversation, and how its id is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    id: String,
    /// The program that it is held in.
    tool: String,
    source: Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// It came with this call.
    Call,
    /// It was set when this process was started, and may be over by now.
    Process,
    /// None was given, so this process made one up when it started.
    Made,
}

impl Conversation {
    /// As a session has it.
    pub fn to_json(&self) -> Json {
        let source = match self.source {
            Source::Call => "call",
            Source::Process => "process",
            Source::Made => "made",
        };
        json!({ "id": self.id, "tool": self.tool, "source": source })
    }
}

/// The conversations that this process is asked from.
#[derive(Debug)]
pub struct Conversations {
    /// The program at the other end, if it said so.
    client: Option<String>,
    /// What Claude Code set for this process.
    process: Option<String>,
    made: String,
}

impl Conversations {
    pub fn new() -> io::Result<Self> {
        let mut made = [0; 16];
        getrandom::fill(&mut made).map_err(io::Error::other)?;
        let process = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
        Ok(Self {
            client: None,
            process: process.as_deref().and_then(usable),
            made: made.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    /// Take note of what the client says it is.
    pub fn introduce(&mut self, client: &Json) {
        self.client = client["name"].as_str().and_then(usable);
    }

    /// The one that a call with `meta` belongs to. The program that calls sets `meta`; what the
    /// model wrote is in the arguments, and is not looked at.
    pub fn of(&self, meta: &Json) -> Conversation {
        let client = || self.client.clone().unwrap_or_else(|| "unknown".to_owned());
        if let Some(id) = meta["threadId"].as_str().and_then(usable) {
            return Conversation {
                id,
                tool: client(),
                source: Source::Call,
            };
        }
        match &self.process {
            Some(id) => Conversation {
                id: id.clone(),
                tool: "claude-code".to_owned(),
                source: Source::Process,
            },
            None => Conversation {
                id: self.made.clone(),
                tool: client(),
                source: Source::Made,
            },
        }
    }
}

/// `text` if it can be an id or a name: some text on one line that is not too long.
fn usable(text: &str) -> Option<String> {
    let is_usable = !text.trim().is_empty()
        && text.chars().count() <= LONGEST
        && !text.chars().any(char::is_control);
    is_usable.then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(client: Option<&str>, process: Option<&str>) -> Conversations {
        Conversations {
            client: client.map(str::to_owned),
            process: process.map(str::to_owned),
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
            assert_eq!(of.of(meta).to_json(), expected);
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
