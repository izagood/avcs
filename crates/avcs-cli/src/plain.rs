use std::borrow::Cow;
use std::fmt::Write;

/// `text` as one line that only shows something: characters that control a terminal, break the line
/// or change the direction of the text are written as in JSON, so that JSON stays the same JSON.
pub fn plain(text: &str) -> Cow<'_, str> {
    if !text.contains(acts) {
        return text.into();
    }
    let mut shown = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\n' => shown.push_str("\\n"),
            '\r' => shown.push_str("\\r"),
            '\t' => shown.push_str("\\t"),
            c if acts(c) => {
                // All of them have four digits at most. Writing to a string does not fail.
                let _ = write!(shown, "\\u{:04x}", u32::from(c));
            }
            c => shown.push(c),
        }
    }
    shown.into()
}

fn acts(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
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
            "e\u{301} \u{200d}",
        ] {
            assert_eq!(plain(same), same);
        }
        assert_eq!(plain("a\nb\r\tc"), r"a\nb\r\tc");
        assert_eq!(
            plain("\0\u{1b}[2J\u{7f}\u{9b}"),
            r"\u0000\u001b[2J\u007f\u009b"
        );
        assert_eq!(plain("\u{202e}\u{2066}\u{2028}"), r"\u202e\u2066\u2028");
    }

    #[test]
    fn json_stays_the_same_json() {
        let value = serde_json::json!({ "a\u{9b}": "b\u{7f}\n\u{202e}\\" });
        let text = value.to_string();
        let back: serde_json::Value = serde_json::from_str(&plain(&text)).unwrap();
        assert_eq!(back, value);
        assert!(!plain(&text).contains(acts));
    }
}
