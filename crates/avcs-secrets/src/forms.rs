//! Keys that can be told by their form.

use std::ops::Range;

use crate::Why;
use crate::random::{is_base64, is_mixed};
use crate::scan::{Span, is_placeholder, is_start, run};

/// The bytes that follow the first ones of a key.
#[derive(Clone, Copy)]
enum Set {
    Upper,
    Alnum,
    Hex,
    /// With `_` and `-`.
    Word,
}

impl Set {
    fn has(self, b: u8) -> bool {
        match self {
            Self::Upper => b.is_ascii_uppercase() || b.is_ascii_digit(),
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::Hex => b.is_ascii_hexdigit(),
            Self::Word => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
        }
    }
}

/// The kind of a key, how it starts, and what and how much follows.
struct Form(&'static str, &'static str, Set, usize, usize);

const ANY: usize = 512;

const FORMS: &[Form] = &[
    Form("AWS access key id", "AKIA", Set::Upper, 16, 16),
    Form("AWS access key id", "ASIA", Set::Upper, 16, 16),
    Form("GitHub token", "ghp_", Set::Alnum, 36, 255),
    Form("GitHub token", "gho_", Set::Alnum, 36, 255),
    Form("GitHub token", "ghu_", Set::Alnum, 36, 255),
    Form("GitHub token", "ghs_", Set::Word, 36, ANY),
    Form("GitHub token", "ghr_", Set::Alnum, 36, 255),
    Form("GitHub token", "github_pat_", Set::Word, 40, 255),
    Form("GitLab token", "glpat-", Set::Word, 20, 255),
    Form("Slack token", "xoxb-", Set::Word, 20, ANY),
    Form("Slack token", "xoxp-", Set::Word, 20, ANY),
    Form("Slack token", "xoxa-", Set::Word, 20, ANY),
    Form("Slack token", "xoxr-", Set::Word, 20, ANY),
    Form("Slack token", "xoxs-", Set::Word, 20, ANY),
    Form("Slack token", "xapp-", Set::Word, 20, ANY),
    Form("Google API key", "AIza", Set::Word, 35, 35),
    Form("Google client secret", "GOCSPX-", Set::Word, 28, 28),
    Form("Google access token", "ya29.", Set::Word, 30, ANY),
    Form("Stripe key", "sk_live_", Set::Alnum, 16, 255),
    Form("Stripe key", "sk_test_", Set::Alnum, 16, 255),
    Form("Stripe key", "rk_live_", Set::Alnum, 16, 255),
    Form("Stripe key", "rk_test_", Set::Alnum, 16, 255),
    Form("webhook secret", "whsec_", Set::Alnum, 24, 255),
    Form("npm token", "npm_", Set::Alnum, 36, 36),
    Form("PyPI token", "pypi-", Set::Word, 80, ANY),
    Form("Hugging Face token", "hf_", Set::Alnum, 30, 40),
    Form("DigitalOcean token", "dop_v1_", Set::Hex, 64, 64),
    Form("Shopify token", "shpat_", Set::Hex, 32, 32),
    Form("Databricks token", "dapi", Set::Hex, 32, 32),
    Form("Vault token", "hvs.", Set::Word, 24, ANY),
    Form("Linear key", "lin_api_", Set::Alnum, 32, 64),
    Form("Notion token", "ntn_", Set::Alnum, 40, 60),
    Form("Twilio key", "SK", Set::Hex, 32, 32),
    Form("age key", "AGE-SECRET-KEY-1", Set::Upper, 58, 58),
];

/// Add every key in `text` that has a known form.
pub fn find(text: &[u8], found: &mut Vec<Span>) {
    let mut starts = [false; 256];
    for Form(_, first, ..) in FORMS {
        starts[usize::from(first.as_bytes()[0])] = true;
    }
    for b in *b"-:es0123456789" {
        starts[usize::from(b)] = true;
    }
    let mut at = 0;
    while at < text.len() {
        if starts[usize::from(text[at])]
            && let Some(span) = at_byte(text, at)
        {
            at = span.end;
            found.push(span);
        } else {
            at += 1;
        }
    }
}

fn at_byte(text: &[u8], at: usize) -> Option<Span> {
    // Nothing here is longer, other than what looks further by itself.
    let whole = text;
    let text = &text[..text.len().min(at + 4 * ANY)];
    let rest = &text[at..];
    let key = |kind, start, end| {
        let why = Why::Key(kind);
        Some(Span { start, end, why })
    };
    if rest.starts_with(b"-----BEGIN ") {
        return key("private key", at, private_block(whole, at)?);
    }
    if rest.starts_with(b"://") {
        return password(text, at + 3);
    }
    if !is_start(text, at) {
        return None;
    }
    for Form(kind, first, set, least, most) in FORMS {
        if !rest.starts_with(first.as_bytes()) {
            continue;
        }
        let from = at + first.len();
        let end = run(text, from, |b| set.has(b));
        // In another alphabet it would go on: then it is something else.
        let goes_on = text.get(end).is_some_and(u8::is_ascii_alphanumeric);
        if (*least..=*most).contains(&(end - from)) && !goes_on && !is_placeholder(&text[at..end]) {
            return key(kind, at, end);
        }
    }
    if rest.starts_with(b"sk-") {
        let end = run(&text[..text.len().min(at + ANY + 4)], at, |b| {
            Set::Word.has(b)
        });
        let value = &text[at + 3..end];
        let is_key = (20..=ANY).contains(&value.len()) && is_mixed(value);
        return key("API key", at, end).filter(|_| is_key && !is_placeholder(value));
    }
    if rest.starts_with(b"eyJ") {
        let part = |from| Some(run(text, from, |b| Set::Word.has(b))).filter(|to| to - from >= 10);
        let head = part(at)?;
        let body = part(head + 1).filter(|_| text[head..].starts_with(b".eyJ"))?;
        let end = part(body + 1).filter(|_| text[body] == b'.')?;
        return key("signed web token", at, end);
    }
    if rest[0].is_ascii_digit() {
        let from = run(text, at, |b| b.is_ascii_digit());
        if (8..=10).contains(&(from - at)) && text[from..].starts_with(b":AA") {
            let end = run(text, from + 1, |b| Set::Word.has(b));
            return key("Telegram token", at, end).filter(|_| end - from == 36);
        }
    }
    None
}

/// The end of the private key whose first line is at `at`. Without one after it, the line is only
/// being talked about.
fn private_block(text: &[u8], at: usize) -> Option<usize> {
    const MOST: usize = 1 << 14;
    let label = label(text, at)?;
    let words = &text[label.clone()];
    let is_private = words.windows(11).any(|part| part == b"PRIVATE KEY");
    let block = &text[label.end..text.len().min(label.end + MOST)];
    let body = &block[..block.len().min(400)];
    let ends = |part: &[u8]| part.windows(9).position(|part| part == b"-----END ");
    let body = &body[..ends(body).unwrap_or(body.len())];
    let has_key = body
        .windows(24)
        .any(|part| part.iter().all(|b| is_base64(*b)));
    if !is_private || !has_key {
        return None;
    }
    let from = label.end;
    Some(match ends(block) {
        Some(end) => crate::forms::label(text, from + end).map_or(from + end + 9, |l| l.end + 5),
        None => run(text, from, |b| {
            is_base64(b) || b.is_ascii_whitespace() || b"-=\\\":,".contains(&b)
        })
        .min(from + MOST),
    })
}

/// The words between the dashes of the line at `at`.
fn label(text: &[u8], at: usize) -> Option<Range<usize>> {
    let from = at + 5;
    let end = run(text, from, |b| {
        b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' '
    });
    let is_label = end - from <= 64 && text[end..].starts_with(b"-----");
    is_label.then_some(from..end)
}

/// The bodies of blocks such as certificates and public keys, which look random and are open.
pub fn open_blocks(text: &[u8]) -> Vec<Range<usize>> {
    let mut blocks = Vec::new();
    let mut at = 0;
    while let Some(next) = text[at..].iter().position(|b| *b == b'-') {
        at += next;
        if !text[at..].starts_with(b"-----BEGIN ") {
            at = run(text, at, |b| b == b'-');
            continue;
        }
        let Some(label) = label(text, at) else {
            at += 11;
            continue;
        };
        let is_private = text[label.clone()]
            .windows(7)
            .any(|part| part == b"PRIVATE");
        let end = run(text, label.end + 5, |b| {
            is_base64(b) || b.is_ascii_whitespace() || b"=\\\"',".contains(&b)
        });
        if !is_private {
            blocks.push(label.end..end);
        }
        at = end;
    }
    blocks
}

/// The password of the URL whose part after `://` is at `from`.
fn password(text: &[u8], from: usize) -> Option<Span> {
    let is_in = |b: u8| b.is_ascii_graphic() && !b"/@:\"'`<>{}$()[]\\".contains(&b);
    let name = run(&text[..text.len().min(from + 128)], from, is_in);
    if text.get(name) != Some(&b':') {
        return None;
    }
    let start = name + 1;
    let end = run(&text[..text.len().min(start + 256)], start, is_in);
    let value = text[start..end].to_ascii_lowercase();
    let is_word = [
        &b"password"[..],
        b"passwd",
        b"pass",
        b"pw",
        b"secret",
        b"token",
    ]
    .contains(&&value[..])
        || value == text[from..name].to_ascii_lowercase()
        || value.iter().all(|b| b"*x.".contains(b));
    let is_password = text.get(end) == Some(&b'@') && value.len() >= 4 && !is_word;
    let why = Why::Password;
    (is_password && !is_placeholder(&value)).then_some(Span { start, end, why })
}
