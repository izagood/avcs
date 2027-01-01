//! Which server an address is on.

use std::ffi::OsStr;
use std::fmt;
use std::net::Ipv6Addr;

use crate::HubError;
use crate::said::is_about_tokens;

/// A server as `scheme://host[:port]`, in the one way to write it: in lower case, without the port
/// that the scheme has anyway, and an IPv6 address in its short form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin(String);

impl Origin {
    /// Read an address that has nothing after the server.
    pub fn parse(text: &str) -> Result<Self, HubError> {
        let (scheme, server) = text
            .split_once("://")
            .ok_or(HubError::Address(WRONG_SCHEME))?;
        if server.contains(['/', '\\', '?', '#']) {
            return Err(HubError::Address("it has more than a server in it"));
        }
        Self::of(scheme, server)
    }

    /// `server` is what an address has between the `//` and its path.
    pub(crate) fn of(scheme: &str, server: &str) -> Result<Self, HubError> {
        let scheme = scheme.to_ascii_lowercase();
        let usual = match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => return Err(HubError::Address(WRONG_SCHEME)),
        };
        if server.contains('@') {
            return Err(HubError::Address(WRONG_HOST));
        }
        // The colons of an IPv6 address are in its brackets.
        let end = server.find(']').map_or(0, |at| at + 1);
        let (host, port) = match server[end..].find(':') {
            Some(at) => (&server[..end + at], Some(&server[end + at + 1..])),
            None => (server, None),
        };
        let host = read_host(host).ok_or(HubError::Address(WRONG_HOST))?;
        let port = port.map(|p| read_port(p).ok_or(HubError::Address(WRONG_PORT)));
        Ok(Self(match port.transpose()? {
            Some(port) if port != usual => format!("{scheme}://{host}:{port}"),
            _ => format!("{scheme}://{host}"),
        }))
    }

    /// The server that a redirect of `self` points to, to be shown to a person. What is no server
    /// is shown as it is, but without a name before it and with everything unusual spelled out.
    /// `None` if it does not say.
    pub(crate) fn pointed_to(&self, location: &[u8]) -> Option<Pointed> {
        let text = String::from_utf8_lossy(location);
        let text = text.trim_matches([' ', '\t']);
        if text.is_empty() {
            return None;
        }
        let start = text.find(['/', '\\', '?', '#']).unwrap_or(text.len());
        let (scheme, rest) = match text[..start].split_once(':') {
            Some((scheme, _)) => (scheme, &text[scheme.len() + 1..]),
            None => (self.0.split(':').next().unwrap_or_default(), text),
        };
        let Some(rest) = rest.strip_prefix("//") else {
            // Only a path, which is on the same server.
            return (rest.len() == text.len()).then(|| Pointed::To(self.0.clone()));
        };
        let server = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
        let server = server.rsplit('@').next().unwrap_or_default();
        let all = format!("{scheme}://{server}");
        // That has to be looked for before anything is spelled out or cut off.
        if is_about_tokens(&all) {
            return Some(Pointed::AboutTokens);
        }
        Some(Pointed::To(match Self::of(scheme, server) {
            Ok(origin) => origin.0,
            Err(_) => spelled_out(&all),
        }))
    }

    /// As text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a redirect points to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pointed {
    /// This server, in plain text.
    To(String),
    /// Something that is not to be shown, as it is about how the token is set.
    AboutTokens,
}

impl Pointed {
    /// What may be shown of it.
    pub fn shown(self) -> Option<String> {
        match self {
            Self::To(server) => Some(server),
            Self::AboutTokens => None,
        }
    }
}

const WRONG_SCHEME: &str = "it has to start with https:// or http://";
const WRONG_HOST: &str = "it needs a host, and no name before it";
const WRONG_PORT: &str = "its port has to be a number from 1 to 65535";

fn read_host(host: &str) -> Option<String> {
    if let Some(inner) = host.strip_prefix('[') {
        let address: Ipv6Addr = inner.strip_suffix(']')?.parse().ok()?;
        return Some(format!("[{address}]"));
    }
    let is_known = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
    (!host.is_empty() && host.bytes().all(is_known)).then(|| host.to_ascii_lowercase())
}

fn read_port(port: &str) -> Option<u16> {
    // `parse` would also take a sign.
    let is_number = port.bytes().all(|b| b.is_ascii_digit());
    let port = is_number.then(|| port.parse().ok())??;
    (port != 0).then_some(port)
}

/// `text` in ASCII that a terminal shows as it is, and not too much of it.
fn spelled_out(text: &str) -> String {
    const MOST: usize = 300;
    let mut shown = String::new();
    for (n, c) in text.chars().enumerate() {
        if n == MOST {
            shown.push_str("...");
            break;
        }
        match c {
            '!'..='~' => shown.push(c),
            c => shown.extend(c.escape_unicode()),
        }
    }
    shown
}

/// The server that the token is for, as `AVCS_HUB_TOKEN_ORIGIN` says. `None` if that is empty. One
/// that cannot be read is an error, so that the token is not sent to just any server.
pub fn token_origin_from_env() -> Result<Option<Origin>, HubError> {
    let set = std::env::var_os("AVCS_HUB_TOKEN_ORIGIN");
    set.map_or(Ok(None), |text| read_token_origin(&text))
}

fn read_token_origin(text: &OsStr) -> Result<Option<Origin>, HubError> {
    let text = text
        .to_str()
        .ok_or(HubError::TokenOrigin("it is no text"))?;
    let text = text.trim_matches([' ', '\t']);
    if text.is_empty() {
        return Ok(None);
    }
    Origin::parse(text).map(Some).map_err(|e| match e {
        HubError::Address(why) => HubError::TokenOrigin(why),
        e => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_written_in_one_way() {
        for (text, origin) in [
            ("https://h", "https://h"),
            ("HTTPS://Host:443", "https://host"),
            ("http://h:80", "http://h"),
            ("http://h:443", "http://h:443"),
            ("https://h:80", "https://h:80"),
            ("http://h:8420", "http://h:8420"),
            ("http://h:008420", "http://h:8420"),
            ("http://h:0000000080", "http://h"),
            ("http://h:65535", "http://h:65535"),
            // With a dot at the end it is another name.
            ("http://H.", "http://h."),
            ("http://h.:80", "http://h."),
            ("http://127.0.0.1:1", "http://127.0.0.1:1"),
            ("http://[::1]", "http://[::1]"),
            (
                "https://[2001:DB8:0:0:0:0:0:1]:443",
                "https://[2001:db8::1]",
            ),
            ("https://[2001:db8::0:1]:8443", "https://[2001:db8::1]:8443"),
        ] {
            assert_eq!(Origin::parse(text).unwrap().as_str(), origin, "{text:?}");
        }
    }

    #[test]
    fn what_is_not_only_a_server_is_refused() {
        for text in [
            "",
            "h",
            "https:/h",
            "ftp://h",
            "https://",
            "https://:80",
            "https://h/",
            "https://h/a",
            "https://h?a",
            "https://h#a",
            "https://h\\a",
            "https://u@h",
            "https://u:p@h",
            "https://h:",
            "https://h:0",
            "https://h:99999",
            "https://h:65536",
            "https://h:+80",
            "https://h:-1",
            "https://h:80;x",
            "https://h:80:80",
            "https://h: 80",
            "https://h:８０",
            "https://é",
            "https://h h",
            "https://h%2e",
            "https://h;x",
            "https://[::1",
            "https://::1",
            "https://[::1]x",
            "https://[::1]x:80",
            "https://[::1]:",
            "https://[h]",
            "https://[::1%25lo]",
            "https://x[::1]",
            "https://h\n",
        ] {
            assert!(Origin::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_server_for_the_token_that_cannot_be_read_is_an_error() {
        let read = |text: &str| read_token_origin(OsStr::new(text));
        assert_eq!(read("").unwrap(), None);
        assert_eq!(read(" \t").unwrap(), None);
        let read_as = |text| read(text).unwrap().unwrap().0;
        assert_eq!(read_as(" HTTPS://Host:443 "), "https://host");
        for text in [
            "https://h/a",
            "https://h/",
            "https://secret@h",
            "https://h?a",
            "h",
        ] {
            let e = read(text).unwrap_err().to_string();
            assert!(e.contains("https://host:8420"), "{e}");
            assert!(!e.contains("secret"), "{e}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(read_token_origin(OsStr::from_bytes(b"https://h\xff")).is_err());
        }
    }

    #[test]
    fn a_redirect_is_shown_as_a_server_in_plain_text() {
        let from = Origin::parse("http://here:8420").unwrap();
        let shown = |location: &[u8]| from.pointed_to(location).and_then(Pointed::shown);
        let to = |location: &str| shown(location.as_bytes());
        for (location, shown) in [
            ("https://There:443/a?b#c", "https://there"),
            ("https://u:p@there/a", "https://there"),
            ("https://here@evil", "https://evil"),
            ("https://evil\\@here/", "https://evil"),
            ("https://there?x=https://other", "https://there"),
            ("//there:81/a", "http://there:81"),
            ("/a//b", "http://here:8420"),
            ("a?b=c:d", "http://here:8420"),
            ("https://th\u{e9}re/a", "https://th\\u{e9}re"),
            (
                "https://a\u{202e}b\u{1b}[2J/a",
                "https://a\\u{202e}b\\u{1b}[2J",
            ),
            ("https://h:x/a", "https://h:x"),
            ("ftp://u@h/a", "ftp://h"),
        ] {
            assert_eq!(to(location).as_deref(), Some(shown), "{location:?}");
        }
        assert_eq!(to(""), None);
        assert_eq!(to("mailto:a"), None);
        assert!(shown(b"https://a\xffb/").unwrap().is_ascii());
        // Also if the name is broken up, or beyond what is shown.
        for hidden in [
            "avcs_hub_\u{200b}token",
            &format!("{}avcs_hub_token", "a!".repeat(999)),
        ] {
            let location = format!("https://{hidden}/");
            assert_eq!(
                from.pointed_to(location.as_bytes()),
                Some(Pointed::AboutTokens)
            );
        }
        let long = to(&format!("https://{}!", "a".repeat(999))).unwrap();
        assert!(long.len() < 310 && long.ends_with("..."), "{long}");
    }
}
