//! The `AVCS-Sig` credential of a request. Mirrors `src/hub/transportAuth.ts`.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use avcs_core::CoreError;
use avcs_core::identity::{public_key_from_private, sign_message};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value as Json, json};

use crate::{HubError, Origin};

/// Who signs requests: an actor, with the key that signs their objects.
#[derive(Clone)]
pub struct Signer {
    key_id: String,
    private_key: String,
}

impl fmt::Debug for Signer {
    /// Leaves the private key out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// What a credential is for.
pub(crate) struct Asks<'a> {
    pub method: &'a str,
    /// Below the repository.
    pub path: &'a str,
    /// With the `?`, or empty.
    pub query: &'a str,
    /// The SHA-256 of the body.
    pub hash: &'a str,
    /// The path of the repository on the hub, empty if it has none.
    pub scope: &'a str,
    /// Where the request is sent.
    pub origin: &'a Origin,
}

impl Signer {
    /// `private_key` is a PKCS#8 PEM.
    pub fn new(
        key_id: impl Into<String>,
        private_key: impl Into<String>,
    ) -> Result<Self, HubError> {
        let (key_id, private_key) = (key_id.into(), private_key.into());
        if key_id.is_empty() || !key_id.bytes().all(is_quotable) {
            return Err(HubError::Signer(
                "the name of the key has to be printable ASCII without quotes",
            ));
        }
        public_key_from_private(&private_key)?;
        Ok(Self {
            key_id,
            private_key,
        })
    }

    /// What an object or a request has as its `sig` if this one signs `message`.
    pub(crate) fn sig(&self, message: &str) -> Result<Json, HubError> {
        let sig = sign_message(&self.private_key, message)?;
        Ok(json!({ "keyId": self.key_id, "alg": "ed25519", "sig": sig }))
    }

    /// The value of the `Authorization` header for one request.
    pub(crate) fn header(&self, asks: &Asks) -> Result<String, HubError> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|e| CoreError::Random(e.to_string()))?;
        let nonce = URL_SAFE_NO_PAD.encode(nonce);
        self.header_at(asks, &timestamp(SystemTime::now()), &nonce)
    }

    fn header_at(&self, asks: &Asks, ts: &str, nonce: &str) -> Result<String, HubError> {
        let Asks {
            method,
            path,
            query,
            hash,
            scope,
            origin,
        } = asks;
        let message = format!("{method}\n{path}\n{ts}\n{nonce}\n{hash}");
        let sig = sign_message(&self.private_key, &message)?;
        let mut header = format!(
            r#"AVCS-Sig keyId="{}", ts="{ts}", nonce="{nonce}""#,
            self.key_id
        );
        // A hub checks those of the signatures that it knows.
        if scope.is_empty() {
            header.push_str(&format!(r#", sig="{sig}""#));
        } else {
            let bsig = sign_message(&self.private_key, &format!("{message}\n{scope}"))?;
            header.push_str(&format!(r#", scope="{scope}", sig="{sig}", bsig="{bsig}""#));
        }
        let whole = format!(
            "avcs-request/1\n{origin}\n{scope}\n{method}\n{path}\n{query}\n{ts}\n{nonce}\n{hash}"
        );
        let osig = sign_message(&self.private_key, &whole)?;
        header.push_str(&format!(r#", origin="{origin}", osig="{osig}""#));
        Ok(header)
    }
}

/// Whether a byte can be in a quoted value of the header.
pub(crate) fn is_quotable(b: u8) -> bool {
    matches!(b, b' '..=b'~') && b != b'"'
}

/// The token in `AVCS_HUB_TOKEN`, for reading from a hub without a key. `None` if it is empty or
/// cannot be sent.
pub fn token_from_env() -> Option<String> {
    usable_token(&std::env::var("AVCS_HUB_TOKEN").ok()?)
}

pub(crate) fn usable_token(token: &str) -> Option<String> {
    let token = token.trim_matches([' ', '\t']);
    let is_usable = !token.is_empty() && token.bytes().all(|b| matches!(b, b'!'..=b'~'));
    is_usable.then(|| token.to_owned())
}

/// `at` as in `2026-01-02T03:04:05.678Z`.
fn timestamp(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, second) = (since.as_secs() / 86_400, since.as_secs() % 86_400);
    // Years start in March here, so that a leap day is the last one: see "days_from_civil" by
    // Howard Hinnant.
    let day = days + 719_468;
    let era = day / 146_097;
    let of_era = day % 146_097;
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let date = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        second / 3_600,
        second / 60 % 60,
        second % 60,
        since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use avcs_core::identity::{generate_keypair, verify_message};
    use avcs_core::sha256_hex;

    use super::*;

    #[test]
    fn a_timestamp_is_the_date_in_utc() {
        for (seconds, text) in [
            (0, "1970-01-01T00:00:00.007Z"),
            (951_782_399, "2000-02-28T23:59:59.007Z"),
            (951_782_400, "2000-02-29T00:00:00.007Z"),
            (951_868_800, "2000-03-01T00:00:00.007Z"),
            (1_798_761_599, "2026-12-31T23:59:59.007Z"),
            (1_798_761_600, "2027-01-01T00:00:00.007Z"),
            (4_107_542_400, "2100-03-01T00:00:00.007Z"),
        ] {
            let at = UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(7);
            assert_eq!(timestamp(at), text);
        }
    }

    fn field<'a>(header: &'a str, name: &str) -> &'a str {
        let (_, rest) = header.split_once(&format!(" {name}=\"")).unwrap();
        rest.split_once('"').unwrap().0
    }

    #[test]
    fn a_credential_covers_the_request_and_the_repository() {
        let key = generate_keypair().unwrap();
        let signer = Signer::new("human:a", key.private_key).unwrap();
        let hash = sha256_hex("{}");
        let origin = Origin::parse("https://h:8420").unwrap();
        let asks = Asks {
            method: "POST",
            path: "/objects",
            query: "?q=1",
            hash: &hash,
            scope: "/a/b",
            origin: &origin,
        };
        let header = signer.header_at(&asks, "T", "N").unwrap();
        let field = |name: &str| field(&header, name);
        assert_eq!((field("keyId"), field("scope")), ("human:a", "/a/b"));
        let message = format!("POST\n/objects\nT\nN\n{hash}");
        assert!(verify_message(&key.public_key, &message, field("sig")));
        let bound = format!("{message}\n/a/b");
        assert!(verify_message(&key.public_key, &bound, field("bsig")));
        assert_eq!(field("origin"), "https://h:8420");
        let whole =
            format!("avcs-request/1\nhttps://h:8420\n/a/b\nPOST\n/objects\n?q=1\nT\nN\n{hash}");
        assert!(verify_message(&key.public_key, &whole, field("osig")));

        let bare = Asks {
            method: "GET",
            path: "/have",
            query: "",
            scope: "",
            ..asks
        };
        let bare = signer.header_at(&bare, "T", "N").unwrap();
        assert!(!bare.contains("scope") && !bare.contains("bsig"));
        let whole = format!("avcs-request/1\nhttps://h:8420\n\nGET\n/have\n\nT\nN\n{hash}");
        let osig = self::field(&bare, "osig");
        assert!(verify_message(&key.public_key, &whole, osig));
    }

    #[test]
    fn a_name_or_a_token_that_does_not_fit_a_header_is_not_used() {
        let key = generate_keypair().unwrap().private_key;
        for name in ["", "a\"b", "a\nb", "é"] {
            assert!(Signer::new(name, key.clone()).is_err(), "{name:?}");
        }
        assert!(Signer::new("human:a", "junk").is_err());
        assert!(!format!("{:?}", Signer::new("human:a", key).unwrap()).contains("PRIVATE"));
        assert_eq!(usable_token(" t-1 ").as_deref(), Some("t-1"));
        for token in ["", "  ", "a\r\nb", "a\n", "a b", "é"] {
            assert_eq!(usable_token(token), None, "{token:?}");
        }
    }
}
