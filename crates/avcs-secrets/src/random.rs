//! Long text that looks random.

use crate::scan::{Span, is_placeholder, run, run_back};
use crate::{Why, forms};

/// The least length of a value that is found without a name.
const LEAST: usize = 20;
/// The least length of one that has the name of a secret.
const LEAST_NAMED: usize = 16;
/// The least length of one that has such a name and nothing else around it.
const LEAST_WHOLE: usize = 8;
/// The most length of one that has such a name and signs in it.
const MOST_WHOLE: usize = 64;
/// The most bytes of a name that are read, from its end.
const MOST_NAME: usize = 64;
/// Longer ones are files in a text, such as pictures.
const MOST: usize = 200;

/// Whether `b` is in either alphabet of base64.
pub fn is_base64(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+/_-".contains(&b)
}

/// Every value in `text` that looks random, other than what is in an open block. `name` is the
/// name that the whole text is given to.
pub fn find<'t>(text: &'t [u8], name: Option<&str>) -> impl Iterator<Item = Span> + 't {
    // As much of it as is read of a name in the text.
    let name = name.unwrap_or_default().as_bytes();
    let is_named = is_secret(&name[name.len().saturating_sub(MOST_NAME)..]);
    let mut blocks = forms::open_blocks(text).peekable();
    let mut at = 0;
    // Where the last whole values that were looked at end: many runs may be in one.
    let (mut word_to, mut quoted_to) = (0, 0);
    std::iter::from_fn(move || {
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
            if blocks.peek().is_some_and(|block| block.start <= start) {
                continue;
            }
            let mut span = None;
            if start < end && start >= word_to {
                word_to = run(text, end, is_in_word);
                span = whole(text, start, word_to, is_in_word, is_named);
            }
            if span.is_none() && start < end && start >= quoted_to {
                quoted_to = run(text, end, is_in_quotes);
                span = whole(text, start, quoted_to, is_in_quotes, is_named);
            }
            if let Some(span) = span.or_else(|| long(text, start, end, is_named)) {
                at = span.end;
                return Some(span);
            }
        }
        None
    })
}

/// The long value from `start` to `end`, if it looks random.
fn long(text: &[u8], start: usize, end: usize, is_named: bool) -> Option<Span> {
    if !(LEAST_NAMED..=MOST).contains(&(end - start)) {
        return None;
    }
    let value = &text[start..end];
    let has_name = || has_secret_name(text, start) || is_named && is_whole(text, start, end);
    let why = if is_random(value) {
        Why::Random
    } else if is_mixed(value, 1) && has_name() {
        Why::Named
    } else {
        return None;
    };
    if is_public(text, start, end) || is_placeholder(value) {
        return None;
    }
    let end = run(&text[..text.len().min(end + 2)], end, |b| b == b'=');
    Some(Span { start, end, why })
}

/// Whether the value from `start` to `end` is all of `text`, but for one word before it, as in
/// `Bearer x`.
fn is_whole(text: &[u8], start: usize, end: usize) -> bool {
    start <= 32
        && text.len() - end <= 4
        && !text[..start].trim_ascii().contains(&b' ')
        && text[end..].iter().all(|b| b"= \r\n".contains(b))
}

/// Whether `b` can be in a value that is found as a whole, wherever it stands.
fn is_in_word(b: u8) -> bool {
    is_in_quotes(b) && !b"=<>{}$()[]".contains(&b)
}

/// Whether `b` can be in one that has quotes around it, or nothing.
fn is_in_quotes(b: u8) -> bool {
    b.is_ascii_graphic() && !b"\"'`\\".contains(&b)
}

/// The value around `at` that ends at `end`, is made of what `is_in` holds for and is given to the
/// name of a secret. It is in quotes, or the value of a line `NAME=value`, or all of `text` if that
/// `is_named`.
fn whole(
    text: &[u8],
    at: usize,
    end: usize,
    is_in: fn(u8) -> bool,
    is_named: bool,
) -> Option<Span> {
    let start = run_back(text, at, MOST_WHOLE + 1, is_in);
    let value = &text[start..end];
    // Without signs, a longer one is for `long` to tell.
    let has_signs = || run(value, run(value, 0, is_base64), |b| b == b'=') < value.len();
    if !(LEAST_WHOLE..=MOST_WHOLE).contains(&value.len())
        || !value.iter().any(u8::is_ascii_digit)
        || value.iter().all(u8::is_ascii_digit)
        || value.len() >= LEAST_NAMED && !has_signs()
    {
        return None;
    }
    let after = text[end..].strip_prefix(b"\\").unwrap_or(&text[end..]);
    let has_name = match text[..start] {
        [] if end == text.len() => is_named,
        [.., quote @ (b'"' | b'\'' | b'`')] if after.first() == Some(&quote) => {
            has_secret_name(text, start)
        }
        [.., b'='] if is_line_end(text, end) => {
            is_line_name(text, start - 1) && has_secret_name(text, start)
        }
        _ => false,
    };
    // An address is no secret, and the password in one is found by its form, as keys are.
    let is_other = || {
        value.windows(3).any(|part| part == b"://")
            || is_open_text(value)
            || is_put_together(value)
            || is_placeholder(value)
            || forms::find(value).next().is_some()
    };
    let why = Why::Named;
    (has_name && !is_other()).then_some(Span { start, end, why })
}

/// Whether a program puts something in the place of `value`, or of a part of it: a variable, or
/// names in brackets.
fn is_put_together(value: &[u8]) -> bool {
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"_-.,:".contains(&b);
    let is_pair = |at: usize| {
        let close = match value[at] {
            b'{' => b'}',
            b'(' => b')',
            b'[' => b']',
            b'<' => b'>',
            _ => return false,
        };
        value.get(run(value, at + 1, is_name)) == Some(&close)
    };
    value.starts_with(b"$") || (0..value.len()).any(is_pair)
}

/// Whether nothing but blanks and a comment follows in the line from `from`.
fn is_line_end(text: &[u8], from: usize) -> bool {
    let to = run(text, from, is_blank);
    match text[to..] {
        [] | [b'\r' | b'\n', ..] => true,
        [b'#', ..] => to > from,
        _ => false,
    }
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// Whether what ends before `to` is a name at the start of its line, or after the word that a
/// shell, a list or the file of an image has there.
fn is_line_name(text: &[u8], to: usize) -> bool {
    let from = run_back(text, to, 64, |b| b.is_ascii_alphanumeric() || b == b'_');
    let trimmed = |to| &text[..run_back(text, to, to, is_blank)];
    let mut before = trimmed(from);
    if before.len() < from {
        let words = [&b"export"[..], b"ENV", b"-"];
        let word = words.iter().find_map(|word| before.strip_suffix(*word));
        before = word.map_or(before, |rest| trimmed(rest.len()));
    }
    from < to && matches!(before, [] | [.., b'\n'] | b"\xef\xbb\xbf")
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

/// Whether `value` has letters and at least so many digits in no order that a person would write.
pub fn is_mixed(value: &[u8], least_digits: usize) -> bool {
    let mix = Mix::of(value);
    let is_long_hex = mix.is_hex && value.len() >= 32;
    mix.digits >= least_digits
        && !mix.is_wordy(value.len())
        && mix.lower + mix.upper >= 2
        && mix.others * 8 <= value.len()
        && mix.entropy >= if is_long_hex { 2.8 } else { 3.2 }
        && mix.changes_in(25, value.len())
}

/// What stands before a hash or a file in a text.
const BEFORE_OPEN: &[&[u8]] = &[b"h1:", b"base64,", b"sha256:", b"sha512:", b"SHA256:"];

/// Whether `value` starts as what may be read by anybody.
fn is_open_text(value: &[u8]) -> bool {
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
    let mut firsts = FIRST.iter().chain(BEFORE_OPEN);
    firsts.any(|first| value.starts_with(first))
}

/// Whether what is around the value tells that it may be read by anybody.
fn is_public(text: &[u8], start: usize, end: usize) -> bool {
    is_open_text(&text[start..end])
        || BEFORE_OPEN
            .iter()
            .any(|before| text[..start].ends_with(before))
        || is_in_lines(text, start, end)
}

/// Whether the value is in one of several lines of base64, as a file in a text is: at least two
/// long ones, and a last one of any length.
fn is_in_lines(text: &[u8], start: usize, end: usize) -> bool {
    const LONG: usize = 60;
    let is_line = |line: &[u8]| {
        let line = line.trim_ascii();
        let line = line.strip_suffix(b"=").unwrap_or(line);
        let line = line.strip_suffix(b"=").unwrap_or(line);
        // A line that is drawn has no letters.
        line.iter().all(|b| is_base64(*b)) && line.iter().any(u8::is_ascii_alphanumeric)
    };
    let is_long = |line: &[u8]| line.trim_ascii().len() >= LONG && is_line(line);
    let from = run_back(text, start, 64, |b| b != b'\n');
    let to = run(&text[..text.len().min(end + 64)], end, |b| b != b'\n');
    if !is_line(&text[from..to]) {
        return false;
    }
    // The line that ends before `to`, and where it starts.
    let before = |to: usize| {
        let to = to.saturating_sub(1);
        let from = run_back(text, to, MOST, |b| b != b'\n');
        (is_long(&text[from..to]), from)
    };
    let (is_after_long, above) = before(from);
    if is_long(&text[from..to]) {
        let below = &text[text.len().min(to + 1)..text.len().min(to + 1 + MOST)];
        is_after_long || is_long(&below[..run(below, 0, |b| b != b'\n')])
    } else {
        is_after_long && before(above).0
    }
}

/// Whether the value at `start` is given to a name that tells of a secret.
fn has_secret_name(text: &[u8], start: usize) -> bool {
    let gap = run_back(text, start, 12, |b| b" \t\"'`:=>\\(".contains(&b));
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"_-.".contains(&b);
    let name = &text[run_back(text, gap, MOST_NAME, is_name)..gap];
    let is_given = text[gap..start].iter().any(|b| b":=>(".contains(b))
        || name.to_ascii_lowercase().ends_with(b"bearer");
    is_given && is_secret(name)
}

/// The letters and digits of a name, all small.
fn plain(name: &[u8]) -> String {
    let name = name.iter().filter(|b| b.is_ascii_alphanumeric());
    name.map(|b| char::from(b.to_ascii_lowercase())).collect()
}

/// Whether `name` tells of a secret.
fn is_secret(name: &[u8]) -> bool {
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
    let name = plain(name);
    SECRET.iter().any(|w| name.contains(w)) && !OPEN.iter().any(|w| name.contains(w))
}
