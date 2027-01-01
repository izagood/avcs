//! Requests to a hub, and when they are made again.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use avcs_core::{CoreError, sha256_hex};
use serde::de::DeserializeOwned;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, DefaultConnector};

use crate::auth::{Asks, Signer, is_quotable, usable_token};
use crate::heads::{self, Heads, is_redirect};
use crate::origin::Pointed;
use crate::said::unlike;
use crate::{HubError, HubText, Origin, oids};

/// The SHA-256 of the body of a write, for a hub that wants to know who sends a body before the
/// body is there.
const BODY_HASH: &str = "avcs-content-sha256";

const MIB: u64 = 1 << 20;
/// The most that is read of an answer with objects. A hub cuts its answers short long before that,
/// but one object alone can be large.
pub(crate) const OBJECTS: u64 = 80 * MIB;
/// The most that is read of a list of oids.
pub(crate) const LISTS: u64 = 64 * MIB;
/// The most that is read of any other answer.
pub(crate) const SMALL: u64 = 8 * MIB;
/// The most that is read of what a hub says about a failure.
const FAILURE: u64 = 64 << 10;

/// How often a request is made again when a connection was cut off.
const RECONNECTS: u32 = 2;

/// Where a repository is on a hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    base: String,
    /// The server, which is what is connected to.
    origin: Origin,
    /// Where the path starts.
    path: usize,
}

impl Address {
    /// Read an address such as `https://host/org/repo`. One that could be read in another way by
    /// the hub than here is refused, as the path is signed.
    pub fn parse(url: &str) -> Result<Self, HubError> {
        let base = url.strip_suffix('/').unwrap_or(url);
        let scheme = ["https", "http"].into_iter().find(|scheme| {
            let rest = base.strip_prefix(scheme);
            rest.is_some_and(|rest| rest.starts_with("://"))
        });
        let scheme = scheme.ok_or(HubError::Address(
            "it has to start with https:// or http://, in lower case",
        ))?;
        let start = scheme.len() + "://".len();
        let is_plain = |b| is_quotable(b) && !b" #<>?\\^`{|}".contains(&b);
        if !base.bytes().all(is_plain) {
            return Err(HubError::Address(
                "it has characters that do not belong there, or a query",
            ));
        }
        let path = base[start..].find('/').map_or(base.len(), |at| start + at);
        let origin = Origin::of(scheme, &base[start..path])?;
        let is_dots = |s: &str| {
            let s = s.to_ascii_lowercase().replace("%2e", ".");
            s == "." || s == ".."
        };
        let mut segments = base[path..].split('/').skip(1);
        if segments.any(|s| s.is_empty() || is_dots(s)) {
            return Err(HubError::Address("its path has an empty or a dotted part"));
        }
        Ok(Self {
            base: base.to_owned(),
            origin,
            path,
        })
    }

    /// The address without a slash at the end.
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// The server that it is on.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The path of the repository, which a credential is for. Empty if the hub has only one.
    fn scope(&self) -> &str {
        &self.base[self.path..]
    }
}

/// How long to go on when a hub asks to come again later.
#[derive(Debug, Clone)]
pub struct Retry {
    /// How often a request is made again.
    pub attempts: u32,
    /// The first wait, doubled each time, if the hub does not say how long.
    pub base: Duration,
    /// The longest single wait, whatever the hub says.
    pub max: Duration,
    /// The longest time to wait for one request in all.
    pub budget: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 6,
            base: Duration::from_millis(250),
            max: Duration::from_secs(30),
            budget: Duration::from_secs(60),
        }
    }
}

/// Why a token is not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Withheld {
    /// It is for this server, which is not the one that is connected to.
    ForAnother(Origin),
    /// It is not known which server it is for.
    WithoutOrigin,
}

/// A repository on a hub.
#[derive(Clone)]
pub struct Hub {
    address: Address,
    pub(crate) signer: Option<Signer>,
    token: Option<String>,
    /// Why there is no token here though one is set.
    withheld: Option<Withheld>,
    /// Whether to read with the token even if there is a signer.
    prefers_token: bool,
    /// Whether the hub answered the token with 401 and then took a signature. Clones share it.
    token_refused: Arc<AtomicBool>,
    retry: Retry,
    agent: Agent,
}

impl fmt::Debug for Hub {
    /// Leaves the token out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("address", &self.address)
            .field("signer", &self.signer)
            .field("has_token", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

/// What a request does. A token is enough for reading only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Does {
    Read,
    Write,
}

pub(crate) struct Request<'a> {
    pub does: Does,
    /// Below the repository. This is what is signed.
    pub path: &'a str,
    /// With the `?`, or empty.
    pub query: &'a str,
    /// What to post. Without it this is a `GET`.
    pub body: Option<&'a str>,
    /// The most to read of the answer.
    pub limit: u64,
    /// The most to read of it if its status is that of a failure.
    pub limit_failed: u64,
}

impl<'a> Request<'a> {
    pub fn get(path: &'a str, limit: u64) -> Self {
        Self {
            does: Does::Read,
            path,
            query: "",
            body: None,
            limit,
            limit_failed: FAILURE,
        }
    }

    pub fn post(does: Does, path: &'a str, body: &'a str, limit: u64) -> Self {
        Self {
            does,
            path,
            query: "",
            body: Some(body),
            limit,
            limit_failed: FAILURE,
        }
    }

    fn method(&self) -> &'static str {
        if self.body.is_some() { "POST" } else { "GET" }
    }

    /// What to call this in an error.
    fn name(&self) -> String {
        format!("{} {}", self.method(), self.path)
    }

    pub fn misread(&self, reason: impl Into<String>) -> HubError {
        HubError::Answer {
            request: self.name(),
            reason: reason.into(),
        }
    }
}

pub(crate) struct Answer {
    pub status: u16,
    /// `None` if it is longer than what is read.
    pub text: Option<String>,
}

impl Answer {
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Whether the hub does not know what was asked for. Older ones do not have everything.
    pub fn is_unsupported(&self) -> bool {
        matches!(self.status, 404 | 405 | 501)
    }

    /// The error that this is.
    pub fn failure(&self, request: &Request) -> HubError {
        HubError::Status {
            request: request.name(),
            status: self.status,
            reason: self.reason(),
        }
    }

    /// What the hub says about a failure.
    pub fn reason(&self) -> HubText {
        #[derive(serde::Deserialize)]
        struct Said {
            error: String,
        }
        let said = self.said::<Said>();
        HubText::new(said.map_or(String::new(), |s| s.error))
    }

    fn said<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_str(self.text.as_deref()?).ok()
    }

    /// Whether the hub says that the request was signed for another server.
    fn is_wrong_origin(&self) -> bool {
        #[derive(serde::Deserialize)]
        struct Said {
            code: String,
        }
        self.said().is_some_and(|s: Said| s.code == "wrong_origin")
    }

    /// The text of a good answer.
    pub fn text(&self, request: &Request) -> Result<&str, HubError> {
        if !self.is_ok() {
            return Err(self.failure(request));
        }
        let text = self.text.as_deref();
        text.ok_or_else(|| request.misread(format!("more than {} bytes", request.limit)))
    }

    /// A good answer, read as JSON.
    pub fn json<T: DeserializeOwned>(&self, request: &Request) -> Result<T, HubError> {
        serde_json::from_str(self.text(request)?).map_err(|e| request.misread(unlike(&e)))
    }
}

/// What a hub says about itself.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Abilities {
    /// Whether it takes and gives many objects at once.
    pub batch: bool,
    /// How large a request it wants at most.
    pub batch_max_bytes: Option<u64>,
    /// Whether it tells of news when there are some.
    pub events: bool,
    /// Whether it has a queue for what is to become a head.
    pub integrate: bool,
}

impl Hub {
    /// `signer` signs all requests. A hub may let everybody read, and one that does not gate what
    /// it stores needs none for writing either.
    pub fn new(address: Address, signer: Option<Signer>) -> Self {
        // Deprecated because it cannot do key exchanges that hold against quantum computers. The one
        // that can takes more tools to build.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let config = Agent::config_builder()
            .http_status_as_error(false)
            // A credential is for one path on one hub, so it is of no use elsewhere.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .proxy(None)
            .user_agent(concat!("avcs-hub/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_send_body(Some(Duration::from_secs(600)))
            .timeout_recv_response(Some(Duration::from_secs(300)))
            .timeout_recv_body(Some(Duration::from_secs(600)))
            .tls_config(tls)
            .build();
        Self {
            address,
            signer,
            token: None,
            withheld: None,
            prefers_token: false,
            token_refused: Arc::default(),
            retry: Retry::default(),
            agent: Agent::with_parts(
                config,
                DefaultConnector::new().chain(Heads),
                DefaultResolver::default(),
            ),
        }
    }

    /// Read with `token` if there is no signer and `origin`, the server that the token is for, is this
    /// one. Otherwise go on as if there were none: a token is not sent to a server that nobody named.
    /// It is never sent with a request that changes something. See
    /// [`token_from_env`](crate::token_from_env) and
    /// [`token_origin_from_env`](crate::token_origin_from_env).
    #[must_use]
    pub fn with_token_for(mut self, token: Option<&str>, origin: Option<&Origin>) -> Self {
        // What the hub said was about another one.
        self.token_refused = Arc::default();
        (self.token, self.withheld) = match (token.and_then(usable_token), origin) {
            (None, _) => (None, None),
            (Some(token), Some(origin)) if origin == self.address.origin() => (Some(token), None),
            (Some(_), Some(other)) => (None, Some(Withheld::ForAnother(other.clone()))),
            (Some(_), None) => (None, Some(Withheld::WithoutOrigin)),
        };
        self
    }

    /// Why the token is not sent, if there is one that was left out.
    pub fn withheld_token(&self) -> Option<&Withheld> {
        self.withheld.as_ref()
    }

    /// Read with the token also if there is a signer. That is for a key that the hub may not know,
    /// as it refuses such a request even where the token would do. What changes something is signed,
    /// and so is what the hub answers with 401 if it has the token. Once it took such a signature,
    /// all that is read after that is signed too.
    #[must_use]
    pub fn preferring_token(mut self) -> Self {
        self.prefers_token = true;
        self
    }

    /// Whether requests that only read have the token, and no signature unless the hub refuses it.
    pub fn reads_with_token(&self) -> bool {
        self.token.is_some() && (self.signer.is_none() || self.prefers_token)
    }

    /// Change how long to go on when the hub is busy.
    #[must_use]
    pub fn with_retry(mut self, retry: Retry) -> Self {
        self.retry = retry;
        self
    }

    /// Where it is.
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Make a request, again and again while the hub is too busy for it.
    ///
    /// Everything that is asked of a hub here can be asked twice: objects are stored under their
    /// content, and names are added to a set. Each time the request is signed anew, as a hub takes
    /// a credential only once.
    ///
    /// If the hub does not take the token, the request is made once more with a signature if there
    /// is a signer. If that one has to be repeated, it is signed too. Once it succeeds, so is all
    /// that this and its clones read later. If it fails, the next read has the token again, as the
    /// hub may have refused that only for a while.
    ///
    /// A hub that points elsewhere, does not know the address as its own, or wants to know who asks
    /// while there is only a token that is [not sent](Withheld) is not asked again: that is an error,
    /// and [final](HubError::is_final).
    ///
    /// The last answer is returned as it is otherwise, so a hub that stays busy is told of and not waited
    /// for without end.
    pub(crate) fn ask(&self, request: &Request) -> Result<Answer, HubError> {
        let (mut again, mut cut_off, mut waited) = (0, 0, Duration::ZERO);
        let mut with_token = request.does == Does::Read
            && self.reads_with_token()
            && !self.token_refused.load(Ordering::Relaxed);
        let mut refused = false;
        loop {
            let (answer, after) = match self.ask_once(request, with_token) {
                Err(HubError::Unreachable { source, .. })
                    if is_cut_off(&source)
                        && cut_off < RECONNECTS
                        && again < self.retry.attempts =>
                {
                    cut_off += 1;
                    (None, None)
                }
                Err(e) => return Err(e),
                // Tokens are for one hub, but the same one may be set for all.
                Ok((answer, _)) if answer.status == 401 && with_token && self.signer.is_some() => {
                    refused = true;
                    with_token = false;
                    continue;
                }
                Ok((answer, _)) if !matches!(answer.status, 408 | 429 | 503) => {
                    if refused && answer.is_ok() {
                        self.token_refused.store(true, Ordering::Relaxed);
                    }
                    return self.settled(answer, request, with_token);
                }
                // Without a time to come again, it is not because of too many requests.
                Ok((answer, None)) if answer.status == 503 => return Ok(answer),
                Ok((answer, after)) => (Some(answer), after),
            };
            let wait = after
                .unwrap_or_else(|| self.backoff(again))
                .min(self.retry.max);
            match answer {
                Some(a) if again >= self.retry.attempts || waited + wait > self.retry.budget => {
                    return Ok(a);
                }
                _ => {}
            }
            sleep(wait);
            waited += wait;
            again += 1;
        }
    }

    /// `answer`, unless it says that this hub is not to be asked for more, or wants to know who asks
    /// and was told nothing of that. What it says about the latter is left out: what is missing is
    /// known here.
    fn settled(
        &self,
        answer: Answer,
        request: &Request,
        with_token: bool,
    ) -> Result<Answer, HubError> {
        if answer.status != 401 || with_token {
            return Ok(answer);
        }
        let (request_name, origin) = (request.name(), self.address.origin.clone());
        if self.signer.is_some() {
            return match answer.is_wrong_origin() {
                true => Err(HubError::WrongOrigin {
                    request: request_name,
                    origin,
                }),
                false => Ok(answer),
            };
        }
        if request.does == Does::Write {
            return Ok(answer);
        }
        Err(match &self.withheld {
            Some(Withheld::ForAnother(token_origin)) => HubError::TokenForAnother {
                request: request_name,
                origin,
                token_origin: token_origin.clone(),
            },
            Some(Withheld::WithoutOrigin) => HubError::TokenWithoutOrigin {
                request: request_name,
            },
            None => HubError::Unsigned {
                request: request_name,
            },
        })
    }

    /// Between half of what the attempt number `again` may wait and all of it, so that clients
    /// that were turned away together do not come back together.
    fn backoff(&self, again: u32) -> Duration {
        let most = self.retry.base.saturating_mul(1 << again.min(20));
        let most = most.min(self.retry.max);
        let mut random = [0; 2];
        // Without randomness they all wait equally long, which does no harm.
        let _ = getrandom::fill(&mut random);
        most / 2 + (most / 2).mul_f64(f64::from(u16::from_le_bytes(random)) / 65_536.0)
    }

    /// Also returns the `Retry-After` of the answer.
    fn ask_once(
        &self,
        request: &Request,
        with_token: bool,
    ) -> Result<(Answer, Option<Duration>), HubError> {
        let method = request.method();
        let Address { origin, .. } = &self.address;
        let scope = self.address.scope();
        let url = format!("{origin}{scope}{}{}", request.path, request.query);
        let mut headers = Vec::new();
        if let Some(token) = self.token.as_ref().filter(|_| with_token) {
            headers.push(("authorization", format!("Bearer {token}")));
        } else if let Some(signer) = &self.signer {
            let hash = sha256_hex(request.body.unwrap_or_default());
            let credential = signer.header(&Asks {
                method,
                path: request.path,
                query: request.query,
                hash: &hash,
                scope,
                origin,
            })?;
            headers.push(("authorization", credential));
            if request.does == Does::Write {
                headers.push((BODY_HASH, hash));
            }
        }
        let unreachable = |e: ureq::Error| HubError::Unreachable {
            request: request.name(),
            source: Box::new(e),
        };
        heads::forget();
        let answer = match request.body {
            Some(body) => {
                let mut post = self.agent.post(&url).content_type("application/json");
                for (name, value) in headers {
                    post = post.header(name, value);
                }
                post.send(body)
            }
            None => {
                let mut get = self.agent.get(&url);
                for (name, value) in headers {
                    get = get.header(name, value);
                }
                get.call()
            }
        };
        let moved = |status: u16, to: Option<&[u8]>| {
            let to = to.and_then(|to| origin.pointed_to(to));
            HubError::Moved {
                request: request.name(),
                status,
                is_hidden: matches!(to, Some(Pointed::AboutTokens)),
                to: to.and_then(Pointed::shown),
            }
        };
        let mut answer = answer.map_err(|e| match heads::unread_redirect() {
            Some((status, to)) => moved(status, to.as_deref()),
            None => unreachable(e),
        })?;
        let status = answer.status().as_u16();
        if is_redirect(status) {
            let to = answer.headers().get("location");
            return Err(moved(status, to.map(|to| to.as_bytes())));
        }
        let after = answer.headers().get("retry-after");
        let after = after.and_then(|v| retry_after(v.to_str().ok()?, SystemTime::now()));
        let limit = match status {
            200..300 => request.limit,
            _ => request.limit_failed,
        };
        let body = answer.body_mut().with_config().limit(limit).read_to_vec();
        let text = match body {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(ureq::Error::BodyExceedsLimit(_)) => None,
            Err(e) => return Err(unreachable(e)),
        };
        Ok((Answer { status, text }, after))
    }

    /// `GET /version`. A hub that does not answer it can do the least.
    pub(crate) fn abilities(&self) -> Result<Abilities, HubError> {
        let request = Request::get("/version", SMALL);
        let answer = self.ask(&request)?;
        Ok(answer.json(&request).unwrap_or_default())
    }

    /// `GET /have`: all that the hub has.
    pub(crate) fn have(&self) -> Result<Vec<String>, HubError> {
        let request = Request::get("/have", LISTS);
        Ok(self.ask(&request)?.json::<oids::Oids>(&request)?.0)
    }
}

/// Whether an error is that of a connection which ended too early.
fn is_cut_off(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::UnexpectedEof
        ),
        ureq::Error::ConnectionFailed => true,
        _ => false,
    }
}

/// A `Retry-After`, in seconds or as a date.
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // One that does not fit is a long time.
        return Some(Duration::from_secs(
            value.parse().unwrap_or(u32::MAX).into(),
        ));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or_default())
}

/// Whether an answer has to be asked for in smaller parts, as it is more than can be read.
pub(crate) fn is_too_much(e: &CoreError) -> bool {
    matches!(e, CoreError::TooLarge | CoreError::TooDeep)
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    #[test]
    fn an_address_has_one_reading() {
        let scope = |url| Address::parse(url).map(|a| a.scope().to_owned());
        assert_eq!(scope("https://h/a/b/").unwrap(), "/a/b");
        assert_eq!(scope("http://127.0.0.1:80").unwrap(), "");
        assert_eq!(scope("http://[::1]:80/").unwrap(), "");
        let base = Address::parse("https://h/a/b/").unwrap();
        assert_eq!(base.as_str(), "https://h/a/b");
        for url in [
            "",
            "h/a",
            "ftp://h/a",
            "https://",
            "https:///a",
            "https://u:p@h/a",
            "https://h/a?b",
            "https://h/a#b",
            "https://h/a b",
            "https://h/a\"b",
            "https://h/a\n",
            "https://h/é",
            "https://h/a//",
            "https://h//a",
            "https://h/a/../b",
            "https://h/%2E./b",
            "https://h\\a",
            "https://h:/a",
            "https://h:0/a",
            "https://h:99999/a",
            "https://h:80;x/a",
        ] {
            assert!(scope(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn a_hub_tells_when_to_come_again_in_two_ways() {
        let now = UNIX_EPOCH + Duration::from_secs(784_111_770);
        let after = |v| retry_after(v, now).map(|d| d.as_secs());
        assert_eq!(after("7"), Some(7));
        assert_eq!(after("Sun, 06 Nov 1994 08:49:37 GMT"), Some(7));
        assert_eq!(after("Sun, 06 Nov 1994 08:49:00 GMT"), Some(0));
        assert_eq!(after("99999999999999999999"), Some(u32::MAX.into()));
        assert_eq!(after("soon"), None);
        assert_eq!(after(""), None);
    }
}
