//! Long text that looks random.

use std::ops::Range;

use crate::Why;
use crate::scan::{Span, is_placeholder, run, run_back};

/// The least length of a value that is found without a name.
const LEAST: usize = 20;
/// The least length of one that has the name of a secret.
const LEAST_NAMED: usize = 16;
/// Longer ones are files in a text, such as pictures.
const MOST: usize = 200;

/// Whether `b` is in either alphabet of base64.
pub fn is_base64(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+/_-".contains(&b)
}

/// Add every long value in `text` that looks random, other than what is in `blocks`.
pub fn find(text: &[u8], blocks: &[Range<usize>], found: &mut Vec<Span>) {
    let mut blocks = blocks.iter().peekable();
    let mut at = 0;
    while at < text.len() {
        if !is_base64(text[at]) {
            at += 1;
            continue;
        }
        let end = run(text, at, is_base64);
        // A list starts with a dash, and an option with two.
        let start = run(&text[..end], at, |b| b == b'-');
        at = end;
        while blocks.next_if(|block| block.end <= start).is_some() {}
        let is_open = blocks.peek().is_some_and(|block| block.start <= start);
        if is_open || !(LEAST_NAMED..=MOST).contains(&(end - start)) {
            continue;
        }
        let value = &text[start..end];
        let why = if is_public(text, start, end) || is_placeholder(value) {
            continue;
        } else if is_random(value) {
            Why::Random
        } else if is_mixed(value) && has_secret_name(text, start) {
            Why::Named
        } else {
            continue;
        };
        let end = run(text, end, |b| b == b'=').min(end + 2);
        found.push(Span { start, end, why });
    }
}

/// What a text is made of.
#[derive(Default)]
struct Mix {
    lower: usize,
    upper: usize,
    digits: usize,
    others: usize,
    /// How often a byte is of another kind than the one before it.
    changes: usize,
    is_hex: bool,
    /// How many of its bytes are in words.
    in_words: usize,
    /// How many bits it takes to tell a byte of it.
    entropy: f64,
}

impl Mix {
    fn of(value: &[u8]) -> Self {
        let mut mix = Self {
            is_hex: value.iter().all(u8::is_ascii_hexdigit),
            in_words: in_words(value),
            ..Self::default()
        };
        let mut counts = [0_u32; 256];
        let mut before = None;
        for b in value {
            counts[usize::from(*b)] += 1;
            let (count, kind) = match b {
                b'a'..=b'z' => (&mut mix.lower, 0),
                b'A'..=b'Z' => (&mut mix.upper, 1),
                b'0'..=b'9' => (&mut mix.digits, 2),
                _ => (&mut mix.others, 3),
            };
            *count += 1;
            mix.changes += usize::from(before.is_some_and(|before| before != kind));
            before = Some(kind);
        }
        let len = value.len() as f64;
        let shares = counts.iter().filter(|n| **n > 0);
        let bits = shares.map(|n| f64::from(*n) / len).map(|p| -p * p.log2());
        mix.entropy = bits.sum();
        mix
    }

    /// Whether it is mostly made of words, as the name of a function is.
    fn is_wordy(&self, len: usize) -> bool {
        // In small letters and digits alone, long rows of letters are chance.
        self.lower > 0 && self.upper > 0 && self.in_words * 2 >= len
    }

    /// Whether at least `percent` of the steps from one byte to the next change the kind.
    fn changes_in(&self, percent: usize, len: usize) -> bool {
        self.changes * 100 >= percent * (len - 1)
    }
}

/// How many bytes of `value` are in words: at least four letters of one case, of which the first
/// may be a capital, with a vowel.
fn in_words(value: &[u8]) -> usize {
    let (mut count, mut at) = (0, 0);
    while at < value.len() {
        let upper = run(value, at, |b| b.is_ascii_uppercase());
        let lower = run(value, upper, |b| b.is_ascii_lowercase());
        // The last capital starts the word that follows.
        let first = if lower > upper {
            upper.saturating_sub(1).max(at)
        } else {
            upper
        };
        for word in [&value[at..first], &value[first..lower]] {
            let has_vowel = word.iter().any(|b| b"aeiouyAEIOUY".contains(b));
            count += if word.len() >= 4 && has_vowel {
                word.len()
            } else {
                0
            };
        }
        at = lower.max(at + 1);
    }
    count
}

/// Whether `value` looks random whatever its name is. A hash in hex does too, but is no secret.
fn is_random(value: &[u8]) -> bool {
    let (mix, len) = (Mix::of(value), value.len());
    if len < LEAST || mix.is_hex || mix.digits == 0 || mix.is_wordy(len) || mix.entropy < 3.5 {
        return false;
    }
    match (mix.lower, mix.upper) {
        // Paths and names have more separators than base64.
        (1.., 1..) => mix.others * 8 <= len && mix.changes_in(38, len),
        _ => len >= 24 && mix.others == 0 && mix.digits * 8 >= len && mix.changes_in(28, len),
    }
}

/// Whether `value` has letters and digits in no order that a person would write.
pub fn is_mixed(value: &[u8]) -> bool {
    let mix = Mix::of(value);
    let is_long_hex = mix.is_hex && value.len() >= 32;
    mix.digits >= 2
        && !mix.is_wordy(value.len())
        && mix.lower + mix.upper >= 2
        && mix.others * 8 <= value.len()
        && mix.entropy >= if is_long_hex { 2.8 } else { 3.2 }
        && mix.changes_in(25, value.len())
}

/// Whether what is around the value tells that it may be read by anybody.
fn is_public(text: &[u8], start: usize, end: usize) -> bool {
    const FIRST: &[&[u8]] = &[
        b"sha1-",
        b"sha256-",
        b"sha384-",
        b"sha512-",
        b"_ZN",
        b"AAAAB3NzaC1",
        b"AAAAC3NzaC1",
        b"AAAAE2VjZHNh",
    ];
    const BEFORE: &[&[u8]] = &[b"h1:", b"base64,", b"sha256:", b"sha512:", b"SHA256:"];
    let value = &text[start..end];
    FIRST.iter().any(|first| value.starts_with(first))
        || BEFORE.iter().any(|before| text[..start].ends_with(before))
        || is_in_lines(text, start, end)
}

/// Whether the value is one of several lines of base64, as a file in a text is. All but the last
/// are long.
fn is_in_lines(text: &[u8], start: usize, end: usize) -> bool {
    const LONG: usize = 60;
    let is_line = |from: usize, to: usize, least: usize| {
        let line = text[from..to].trim_ascii();
        let line = line.strip_suffix(b"==").or(line.strip_suffix(b"="));
        let line = line.unwrap_or(text[from..to].trim_ascii());
        line.len() >= least && line.iter().all(|b| is_base64(*b))
    };
    let from = run_back(text, start, 64, |b| b != b'\n');
    let to = run(&text[..text.len().min(end + 64)], end, |b| b != b'\n');
    if !is_line(from, to, 1) {
        return false;
    }
    let after = run(&text[..text.len().min(to + 1 + MOST)], to + 1, |b| {
        b != b'\n'
    });
    let before = run_back(text, from.saturating_sub(1), MOST, |b| b != b'\n');
    (end - start >= LONG && to < text.len() && is_line(to + 1, after, 4))
        || (from > 0 && is_line(before, from - 1, LONG))
}

/// Whether the value at `start` is given to a name that tells of a secret.
fn has_secret_name(text: &[u8], start: usize) -> bool {
    const SECRET: &[&str] = &[
        "secret",
        "token",
        "passw",
        "pwd",
        "apikey",
        "accesskey",
        "privatekey",
        "credential",
        "authorization",
        "bearer",
        "signingkey",
        "encryptionkey",
        "accountkey",
        "authkey",
    ];
    const OPEN: &[&str] = &["public", "hash", "digest", "checksum", "keyid"];
    let gap = run_back(text, start, 12, |b| b" \t\"'`:=>\\(".contains(&b));
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"_-.".contains(&b);
    let from = run_back(text, gap, 64, is_name);
    let name = text[from..gap].iter().filter(|b| b.is_ascii_alphanumeric());
    let name: String = name.map(|b| char::from(b.to_ascii_lowercase())).collect();
    let is_given = text[gap..start].iter().any(|b| b":=>(".contains(b)) || name.ends_with("bearer");
    is_given && SECRET.iter().any(|w| name.contains(w)) && !OPEN.iter().any(|w| name.contains(w))
}
