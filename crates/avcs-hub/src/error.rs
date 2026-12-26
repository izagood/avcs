use avcs_core::CoreError;
use avcs_store::StoreError;

/// Why something with a hub failed.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    /// This cannot be the address of a hub.
    #[error("not the address of a hub: {0}")]
    Address(&'static str),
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
