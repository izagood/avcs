//! Phone numbers and mail addresses.

use crate::Why;
use crate::scan::{Span, is_start, run, run_back};

/// Every phone number and mail address in `text`.
pub fn find(text: &[u8]) -> impl Iterator<Item = Span> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let mut found = None;
        while found.is_none() && at < text.len() {
            (found, at) = at_byte(text, at);
        }
        found
    })
}

/// What is at `at`, and where to go on.
fn at_byte(text: &[u8], at: usize) -> (Option<Span>, usize) {
    let span = match text[at] {
        b'@' => mail(text, at),
        b'0'..=b'9' | b'+' | b'(' => phone(text, at),
        _ => None,
    };
    let next = match (&span, text[at].is_ascii_digit()) {
        (Some(span), _) => span.end,
        // Not from the middle of a number.
        (None, true) => run(text, at, |b| b.is_ascii_digit()),
        (None, false) => at + 1,
    };
    (span, next)
}

/// The address around the `@` at `at`.
fn mail(text: &[u8], at: usize) -> Option<Span> {
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let start = run_back(text, at, 64, is_name);
    // The letter of an escape such as `\n` is not part of the name.
    let start =
        start + usize::from(start > 0 && text[start - 1] == b'\\' && b"nrt".contains(&text[start]));
    let start = run(&text[..at], start, |b| !b.is_ascii_alphanumeric());
    let is_host = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    let end = run(&text[..text.len().min(at + 256)], at + 1, is_host);
    let end = run_back(text, end, 256, |b| !b.is_ascii_alphanumeric()).max(at + 1);
    let name = text[start..at].to_ascii_lowercase();
    let host = text[at + 1..end].to_ascii_lowercase();
    let dot = host.iter().rposition(|b| *b == b'.')?;
    let (before, last) = (&host[..dot], &host[dot + 1..]);
    let is_real = !name.is_empty()
        && before.first().is_some_and(u8::is_ascii_alphanumeric)
        && !before.windows(2).any(|two| two == b"..")
        && (2..=24).contains(&last.len())
        && last.iter().all(u8::is_ascii_alphabetic);
    let is_kept = is_real && !is_file(last) && !is_nobody(&name, &host, last);
    let why = Why::Mail;
    is_kept.then_some(Span { start, end, why })
}

/// Whether `last` is the end of the name of a file, as in `icon@2x.png`.
fn is_file(last: &[u8]) -> bool {
    const FILES: &[&[u8]] = &[
        b"png", b"jpg", b"jpeg", b"gif", b"svg", b"webp", b"ico", b"js", b"ts", b"mjs", b"cjs",
        b"json", b"css", b"html", b"yaml", b"yml", b"toml", b"lock", b"tgz", b"gz", b"zip", b"txt",
        b"xml", b"service",
    ];
    FILES.contains(&last)
}

/// Whether the address is one that nobody reads, or the login of a program.
fn is_nobody(name: &[u8], host: &[u8], last: &[u8]) -> bool {
    const HOSTS: &[&[u8]] = &[
        b"example.com",
        b"example.org",
        b"example.net",
        b"users.noreply.github.com",
    ];
    const LAST: &[&[u8]] = &[b"example", b"test", b"invalid", b"localhost", b"local"];
    const NAMES: &[&[u8]] = &[b"git", b"noreply", b"no-reply", b"donotreply"];
    let is_under = |known: &&[u8]| {
        let before = host.strip_suffix(*known);
        before.is_some_and(|before| before.is_empty() || before.ends_with(b"."))
    };
    HOSTS.iter().any(is_under) || LAST.contains(&last) || NAMES.contains(&name)
}

/// The number that starts at `at`.
fn phone(text: &[u8], at: usize) -> Option<Span> {
    let before = text[..at].last();
    if !is_start(text, at)
        || before.is_some_and(|b| b"._-+#$%=&".contains(b)) && !is_after_name(text, at)
    {
        return None;
    }
    let has_plus = text[at] == b'+';
    let mut groups: Vec<&[u8]> = Vec::new();
    let mut gaps: Vec<&[u8]> = Vec::new();
    let mut from = at + usize::from(has_plus);
    let is_bracketed = text.get(from) == Some(&b'(');
    from += usize::from(is_bracketed);
    let end = loop {
        let end = run(text, from, |b| b.is_ascii_digit());
        if end == from || end - from > 15 || groups.len() == 5 {
            return None;
        }
        groups.push(&text[from..end]);
        let next = run(&text[..text.len().min(end + 2)], end, |b| {
            b"-. ()".contains(&b)
        });
        if next == end || !text.get(next).is_some_and(u8::is_ascii_digit) {
            break end;
        }
        gaps.push(&text[end..next]);
        from = next;
    };
    let ends = match &text[end..] {
        [b'-' | b'_', next, ..] => !next.is_ascii_alphanumeric(),
        [b'.', next, ..] => !next.is_ascii_digit(),
        [next, ..] => !next.is_ascii_alphanumeric(),
        [] => true,
    };
    let is_number = ends && is_phone(has_plus, is_bracketed, &groups, &gaps);
    let why = Why::Phone;
    is_number.then_some(Span {
        start: at,
        end,
        why,
    })
}

/// Whether what is before `at` gives a value to a name, as in `tel=`.
fn is_after_name(text: &[u8], at: usize) -> bool {
    matches!(text[..at], [.., name, b'='] if name.is_ascii_alphanumeric())
}

fn is_phone(has_plus: bool, is_bracketed: bool, groups: &[&[u8]], gaps: &[&[u8]]) -> bool {
    let digits = groups.concat();
    let lens: Vec<usize> = groups.iter().map(|group| group.len()).collect();
    let is_even = gaps.windows(2).all(|two| two[0] == two[1]);
    let last = &digits[digits.len().saturating_sub(8)..];
    let is_made_up = last == b"12345678" || last.iter().all(|b| *b == last[0]);
    if is_made_up {
        return false;
    }
    if has_plus {
        return match digits[..] {
            [b'8', b'2', ..] => (10..=13).contains(&digits.len()),
            [b'1', ..] => digits.len() == 11,
            [b'0', ..] => false,
            _ => (9..=15).contains(&digits.len()) && groups.len() >= 3,
        };
    }
    match digits[..] {
        [b'0', b'1', b'0' | b'1' | b'6'..=b'9', ..] => {
            let is_split = matches!(lens[..], [3, 3 | 4, 4]) && (is_even || is_bracketed);
            is_split || (groups.len() == 1 && matches!(digits.len(), 10 | 11))
        }
        [b'8', b'2', b'1', b'0', ..] if groups.len() == 1 => digits.len() == 12,
        [b'0', b'2', ..] => matches!(lens[..], [2, 3 | 4, 4]) && is_even,
        [b'0', b'3'..=b'7', _, ..] => matches!(lens[..], [3, 3 | 4, 4]) && is_even,
        [b'2'..=b'9', _, _, b'2'..=b'9', ..] => {
            let is_dashed = gaps.iter().all(|gap| *gap == b"-");
            let is_kept_free = digits[3..].starts_with(b"55501");
            matches!(lens[..], [3, 3, 4]) && (is_dashed || is_bracketed) && !is_kept_free
        }
        _ => false,
    }
}
