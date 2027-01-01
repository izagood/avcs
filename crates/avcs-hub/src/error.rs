use avcs_core::CoreError;
use avcs_store::StoreError;

use crate::Origin;

/// Why something with a hub failed.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    /// This cannot be the address of a hub.
    #[error("not the address of a hub: {0}")]
    Address(&'static str),
    /// It cannot be told which server the token is for.
    #[error(
        "AVCS_HUB_TOKEN_ORIGIN has to be a server and nothing else, such as https://host or https://host:8420: {0}"
    )]
    TokenOrigin(&'static str),
    /// The signer cannot sign requests.
    #[error("cannot sign requests: {0}")]
    Signer(&'static str),
    /// There was no answer.
    #[error("{request}: {source}")]
    Unreachable {
        /// Method and path.
        request: String,
        /// What went wrong.
        source: Box<ureq::Error>,
    },
    /// The hub did not do it.
    #[error("{request}: {status} {reason}")]
    Status {
        /// Method and path.
        request: String,
        /// The HTTP status.
        status: u16,
        /// What the hub says about it: on one line, and cut off if it is long.
        reason: String,
    },
    /// The hub points to another address. Nothing is sent there.
    #[error("{request}: {status}: {}", pointing(.to.as_deref()))]
    Moved {
        /// Method and path.
        request: String,
        /// The HTTP status.
        status: u16,
        /// The server that it points to, in plain text, if it says which.
        to: Option<String>,
    },
    /// The hub says that the address which a request was signed for is not one of its own.
    #[error(
        "{request}: 401: the hub does not know {origin} as its address, and that is where avcs connected to and what it signed for"
    )]
    WrongOrigin {
        /// Method and path.
        request: String,
        /// Where the request was sent.
        origin: Origin,
    },
    /// The hub wants to know who asks, and the token is for another one.
    #[error(
        "{request}: 401 {reason} — the token was not sent, as it is for {token_origin} and this is {origin}"
    )]
    TokenForAnother {
        /// Method and path.
        request: String,
        /// What the hub says about it, like in [`Status`](Self::Status).
        reason: String,
        /// Where the request was sent.
        origin: Origin,
        /// The server that the token is for.
        token_origin: Origin,
    },
    /// The answer is not what this client understands.
    #[error("{request}: {reason}")]
    Answer {
        /// Method and path.
        request: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The objects are here, but the redactions could not be applied. **Content that was to be
    /// evicted may still be there, so show or write out none** until pulling again succeeds.
    #[error("the redactions could not be applied: {0}")]
    Redactions(#[source] StoreError),
    /// The local store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Something could not be signed or encoded.
    #[error(transparent)]
    Core(#[from] CoreError),
}

impl HubError {
    /// Whether nothing more is to be asked of this hub, as it is the wrong one or has to be told
    /// something else.
    pub fn is_final(&self) -> bool {
        self.is_refusal() || matches!(self, Self::Moved { .. })
    }

    /// Whether the hub refused the request before it did anything.
    pub(crate) fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::WrongOrigin { .. } | Self::TokenForAnother { .. }
        )
    }
}

fn pointing(to: Option<&str>) -> String {
    match to {
        Some(to) => format!(
            "the hub points to {to}, and avcs does not go there by itself — if that is the right address, use it instead"
        ),
        None => "the hub points to another address, but does not say which".into(),
    }
}

/// Text from a hub on one line, without what would change how a terminal shows the rest.
pub(crate) fn one_line(text: &str) -> String {
    const MOST: usize = 300;
    let is_plain = |c: &char| {
        !c.is_control()
            && !matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let shown = text.chars().take(MOST);
    shown.map(|c| if is_plain(&c) { c } else { ' ' }).collect()
}
