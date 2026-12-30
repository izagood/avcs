//! Text from a repository in what is told about it.

use std::fmt::Write;

/// Characters of a text that are shown.
const MOST_CHARS: usize = 200;

/// Those that control a terminal. Names in a config cannot have them either, so that these stay as
/// they are.
pub(crate) fn is_control(c: char) -> bool {
    matches!(c, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Those that break a line or change the direction of the text.
fn moves(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// The beginning of `text`, as one line that only shows something. `…` stands for the rest.
pub(crate) fn shown(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    for c in chars.by_ref().take(MOST_CHARS) {
        if is_control(c) || moves(c) {
            // Writing to a string does not fail.
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_acts_is_rewritten() {
        for same in [
            "",
            "src/한글 \u{1f600}.txt",
            r#"C:\new "x""#,
            "e\u{301}\u{200d}",
        ] {
            assert_eq!(shown(same), same);
        }
        assert_eq!(
            shown("a\n\u{1b}[2J\u{7f}\u{9b}"),
            r"a\u000a\u001b[2J\u007f\u009b"
        );
        let all = "\u{61c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}";
        assert!(shown(all).is_ascii());
    }

    #[test]
    fn a_long_text_is_cut_before_it_is_rewritten() {
        let exact = "가".repeat(200);
        assert_eq!(shown(&exact), exact);
        assert_eq!(shown(&format!("{exact}b")), format!("{exact}…"));
        assert_eq!(
            shown(&"\u{202e}".repeat(201)),
            format!("{}…", r"\u202e".repeat(200))
        );
    }
}
