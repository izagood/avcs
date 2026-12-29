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
/// surer reason stays.
pub fn spans(text: &[u8]) -> Vec<Span> {
    let mut all = Vec::new();
    forms::find(text, &mut all);
    let blocks = forms::open_blocks(text);
    random::find(text, &blocks, &mut all);
    personal::find(text, &mut all);
    all.sort_by_key(|span| (span.why, span.start));
    let mut kept: Vec<Span> = Vec::with_capacity(all.len());
    // Those with the same reason are in order, so each group is put in at once.
    for group in all.chunk_by(|a, b| a.why == b.why) {
        let known = kept.len();
        let mut at = 0;
        for span in group {
            while at < known && kept[at].end <= span.start {
                at += 1;
            }
            let is_free = at == known || span.end <= kept[at].start;
            let last = kept[known..].last();
            if is_free && last.is_none_or(|last| last.end <= span.start) {
                kept.push(*span);
            }
        }
        kept.sort_by_key(|span| span.start);
    }
    kept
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
