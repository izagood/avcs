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

/// `text` as one word of a command that a person may paste into a shell.
pub fn word(text: &str) -> Cow<'_, str> {
    let is_bare = |c: char| c.is_alphanumeric() || "_-./:@%+,".contains(c);
    if !text.is_empty() && text.chars().all(is_bare) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', r"'\''")).into()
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
    fn a_word_is_one_word_of_a_shell() {
        for same in ["human:h", "/a/b-c_d.json", "이름", "a@b.example"] {
            assert_eq!(word(same), same);
        }
        assert_eq!(word(""), "''");
        for text in [
            "a b",
            "it's",
            "''",
            "$(x) `y` \\ \"z\" !1",
            "~/a",
            "a;b",
            "=a",
            "*",
        ] {
            assert_eq!(word(text).chars().next(), Some('\''), "{text}");
        }
        assert_eq!(word("it's"), r"'it'\''s'");
        #[cfg(unix)]
        for text in [
            "",
            "a b",
            "it's",
            "''",
            "$(x) `y` \\ \"z\" !1",
            "~/a",
            "a;b&c|d>e",
            "이름",
        ] {
            let script = format!("printf %s {}", word(text));
            let said = std::process::Command::new("sh")
                .args(["-c", &script])
                .output();
            assert_eq!(said.unwrap().stdout, text.as_bytes(), "{script}");
        }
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
