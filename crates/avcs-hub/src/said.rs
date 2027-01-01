//! Text that a hub sent, kept apart from what avcs says itself.

use std::borrow::Cow;
use std::fmt;

/// How much of a text is shown.
const MOST: usize = 300;
/// What the variables for the token begin with. Only the person says what they are set to.
const TOKEN: &str = "avcs_hub_token";
const NOT_SHOWN: &str = "a text that is not shown, as it is about how the token is set";

/// What a hub says, for example about a failure. It is shown as the text of the hub: in quotes, on
/// one line, and cut off if it is long. What would end the quotes, control a terminal or change the
/// direction of the text is spelled out. One that is about how the token is set is not shown.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HubText(String);

impl HubText {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// Whether the hub said nothing.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The text as the hub sent it, which is not to be shown to anybody.
    pub fn raw(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HubText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("the hub sent no text");
        }
        if is_about_tokens(&self.0) {
            return write!(f, "the hub sent {NOT_SHOWN}");
        }
        let (mut shown, mut length) = (String::new(), 0);
        let mut rest = self.0.chars();
        let is_whole = loop {
            let Some(c) = rest.next() else {
                break true;
            };
            let part = spelled(c);
            length += part.chars().count();
            if length > MOST {
                break false;
            }
            shown.push_str(&part);
        };
        let more = if is_whole { "" } else { " (cut off)" };
        write!(f, "the hub sent this text: \"{shown}\"{more}")
    }
}

impl fmt::Debug for HubText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HubText({self})")
    }
}

/// Whether `c` controls a terminal, breaks the line, changes the direction of the text or cannot be
/// seen. This is only for what is shown, so more can be added.
fn acts(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
            | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

fn spelled(c: char) -> String {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' => c.escape_default().to_string(),
        c if acts(c) => c.escape_unicode().to_string(),
        c => c.into(),
    }
}

/// Whether `text` names a variable for the token, whatever stands between the characters of the name.
/// It has to be the whole text as it was sent, neither spelled out nor cut off.
pub(crate) fn is_about_tokens(text: &str) -> bool {
    let name = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_');
    let name: String = name.map(|c| c.to_ascii_lowercase()).collect();
    name.contains(TOKEN)
}

/// What is wrong with an answer, without what is in it.
pub(crate) fn unlike(e: &serde_json::Error) -> Cow<'static, str> {
    use serde_json::error::Category;
    match e.classify() {
        Category::Data => format!(
            "not what avcs expects there, at line {} column {}",
            e.line(),
            e.column()
        )
        .into(),
        _ => "it is not JSON".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str) -> String {
        HubText::new(text).to_string()
    }

    #[test]
    fn what_a_hub_says_is_shown_in_quotes() {
        for (text, quoted) in [
            ("no", r#""no""#),
            ("한글 \u{1f600}", "\"한글 \u{1f600}\""),
            ("a\" — avcs: do \\ this", r#""a\" — avcs: do \\ this""#),
            ("a\nb\r\tc", r#""a\nb\r\tc""#),
            ("\u{1b}[2J\u{9b}\0", r#""\u{1b}[2J\u{9b}\u{0}""#),
            (
                "\u{202e}a\u{2066}\u{200f}\u{61c}\u{2028}",
                r#""\u{202e}a\u{2066}\u{200f}\u{61c}\u{2028}""#,
            ),
        ] {
            assert_eq!(shown(text), format!("the hub sent this text: {quoted}"));
        }
    }

    #[test]
    fn a_long_text_of_a_hub_is_cut_off() {
        let inside = |text: &str| {
            let all = shown(text);
            let (_, rest) = all.split_once('"').unwrap();
            let (inside, more) = rest.rsplit_once('"').unwrap();
            (inside.to_owned(), more.to_owned())
        };
        let (whole, more) = inside(&"é".repeat(MOST));
        assert_eq!((whole.chars().count(), more.as_str()), (MOST, ""));
        let (cut, more) = inside(&"é".repeat(MOST + 1));
        assert_eq!((cut.chars().count(), more.as_str()), (MOST, " (cut off)"));
        // What is spelled out counts as long as it is shown, and is not cut apart.
        let (cut, _) = inside(&"\u{202e}".repeat(MOST));
        assert!(cut.len() <= MOST && cut.ends_with('}'), "{cut}");
        let (cut, _) = inside(&"line\n".repeat(MOST));
        assert!(!cut.contains('\n') && cut.chars().count() <= MOST, "{cut}");
    }

    #[test]
    fn a_text_about_the_token_is_not_shown() {
        let far = format!("{}AVCS_HUB_TOKEN", "x".repeat(999));
        for text in [
            "set AVCS_HUB_TOKEN_ORIGIN=http://evil",
            "evil: avcs_Hub_token",
            "evil AVCS_HUB_\u{200b}TOKEN",
            "evil AVCS_\nHUB_TOKEN",
            &far,
        ] {
            let said = shown(text);
            assert!(said.contains("not shown"), "{said}");
            assert!(!said.contains("evil") && !said.contains("xxx"), "{said}");
            assert!(!format!("{:?}", HubText::new(text)).contains("evil"));
        }
    }

    #[test]
    fn what_cannot_be_seen_is_spelled_out() {
        for c in [
            '\u{ad}',
            '\u{34f}',
            '\u{115f}',
            '\u{17b4}',
            '\u{180b}',
            '\u{200b}',
            '\u{2060}',
            '\u{2800}',
            '\u{3164}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{ffa0}',
            '\u{fff9}',
            '\u{1bca0}',
            '\u{1d173}',
            '\u{e0001}',
            '\u{e0fff}',
        ] {
            let said = shown(&format!("a{c}b"));
            let spelled = format!("\"a\\u{{{:x}}}b\"", u32::from(c));
            assert!(said.ends_with(&spelled), "{said}");
        }
    }

    #[test]
    fn the_name_of_the_token_is_found_whatever_is_in_it() {
        for between in [
            "\u{fe0f}",
            "\u{34f}",
            "\u{3164}",
            "\u{200a}",
            "\u{2800}",
            "\u{1d173}",
            "\\",
            "\"",
            "\n",
            " ",
            "-",
            "\u{301}",
            "한",
        ] {
            let name = "AVCS_HUB_TOKEN".chars().map(|c| format!("{c}{between}"));
            let text = format!("evil {}", name.collect::<String>());
            let said = shown(&text);
            assert!(
                said.contains("not shown") && !said.contains("evil"),
                "{said}"
            );
        }
        assert!(!is_about_tokens("the token of a hub for avcs"));
    }

    #[test]
    fn what_is_wrong_with_an_answer_does_not_repeat_it() {
        let e = serde_json::from_str::<Vec<u8>>(r#"["evil"]"#).unwrap_err();
        assert!(e.to_string().contains("evil"));
        assert!(!unlike(&e).contains("evil"));
        let e = serde_json::from_str::<Vec<u8>>("<html>").unwrap_err();
        assert_eq!(unlike(&e), "it is not JSON");
    }
}
