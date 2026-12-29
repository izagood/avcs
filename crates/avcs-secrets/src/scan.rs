//! One pass over a text for each group of rules.

use crate::Why;
use crate::{forms, personal, random};

/// A part of a text that was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub why: Why,
}

/// Everything in `text`, in order and without overlaps. Of two that overlap, the one with the
/// surer reason stays. `name` is the name that the whole text is given to, if it has one.
///
/// Nothing is kept here, so a text with many finds takes no more memory than one with few.
pub fn spans<'t>(text: &'t [u8], name: Option<&str>) -> impl Iterator<Item = Span> + 't {
    let sure = over(forms::find(text), random::find(text, name));
    over(sure, personal::find(text))
}

/// The spans of both, in order, without those of `second` that overlap another.
fn over(
    first: impl Iterator<Item = Span>,
    second: impl Iterator<Item = Span>,
) -> impl Iterator<Item = Span> {
    let (mut first, mut second) = (first.peekable(), second.peekable());
    let mut done = 0;
    std::iter::from_fn(move || {
        let next = loop {
            let Some(two) = second.peek() else {
                break first.next();
            };
            if two.start < done {
                second.next();
                continue;
            }
            match first.peek() {
                Some(one) if one.end <= two.start => break first.next(),
                Some(one) if one.start < two.end => {
                    second.next();
                }
                _ => break second.next(),
            }
        };
        done = next.map_or(done, |span| span.end);
        next
    })
}

/// Where the run of bytes from `from` ends that `is` holds for.
pub fn run(text: &[u8], from: usize, is: impl Fn(u8) -> bool) -> usize {
    let rest = text.get(from..).unwrap_or_default();
    from + rest.iter().position(|b| !is(*b)).unwrap_or(rest.len())
}

/// Where the run of at most `most` bytes that ends before `to` starts.
pub fn run_back(text: &[u8], to: usize, most: usize, is: impl Fn(u8) -> bool) -> usize {
    let before = text[to.saturating_sub(most)..to].iter().rev();
    to - before.take_while(|b| is(**b)).count()
}

/// Whether a word can start at `at`: there is no letter or digit before it, other than that of an
/// escape such as `\n`.
pub fn is_start(text: &[u8], at: usize) -> bool {
    match text[..at] {
        [.., b'\\', b'n' | b'r' | b't'] => true,
        [.., before] => !before.is_ascii_alphanumeric(),
        [] => true,
    }
}

/// Whether `value` only stands for a value, as in a manual.
pub fn is_placeholder(value: &[u8]) -> bool {
    let is_same = |same: &[u8]| same.iter().all(|b| *b == same[0]);
    let holds = |word: &[u8]| {
        let mut parts = value.windows(word.len());
        parts.any(|part| part.eq_ignore_ascii_case(word))
    };
    value.windows(6).any(is_same)
        || holds(b"example")
        || holds(b"placeholder")
        || holds(b"your_")
        || holds(b"your-")
}
