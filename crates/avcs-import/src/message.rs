//! Reading the text of a commit as the reference implementation does.

use crate::Person;

/// What counts as a space in JavaScript.
pub fn is_space(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{85}')
}

/// Those that `message` names in lines such as `Co-authored-by: Name <address>`.
pub fn co_authors(message: &str) -> Vec<Person> {
    message.split('\n').filter_map(co_author).collect()
}

fn co_author(line: &str) -> Option<Person> {
    const KEY: &str = "co-authored-by:";
    let line = line.trim_matches(is_space);
    let key = line.get(..KEY.len())?;
    let rest = line[KEY.len()..].strip_suffix('>')?;
    if !key.eq_ignore_ascii_case(KEY) {
        return None;
    }
    // An address has no `>`, but it may have a `<`: it starts at the first one that there can be.
    let from = rest.rfind('>').map_or(0, |at| at + 1);
    let is_end = |c: char| matches!(c, '\r' | '\u{2028}' | '\u{2029}');
    let person = |name: &str, at: usize| Person {
        name: name.to_owned(),
        email: rest[at + 1..].to_owned(),
    };
    let named = rest.match_indices('<').find_map(|(at, _)| {
        let name = rest[..at].trim_matches(is_space);
        let is_name = at >= from && !name.is_empty() && !name.contains(is_end);
        is_name.then(|| person(name, at))
    });
    named.or_else(|| {
        // There has to be a name, so a space is taken for one.
        let at = rest.find(|c| !is_space(c))?;
        let mut spaces = rest[..at].char_indices().rev();
        let (space, c) = spaces.find(|(_, c)| !is_end(*c))?;
        let is_address = rest[at..].starts_with('<') && at >= from;
        is_address.then(|| person(&rest[space..space + c.len_utf8()], at))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn co_authors_are_those_that_the_reference_implementation_finds() {
        let found = |line: &str| co_author(line).map(|p| (p.name, p.email));
        let is = |name: &str, email: &str| Some((name.to_owned(), email.to_owned()));
        for (line, person) in [
            ("Co-authored-by: A B <a@b>", is("A B", "a@b")),
            ("  CO-AUTHORED-BY:A<a@b>  \r", is("A", "a@b")),
            ("Co-authored-by: A <x> <a@b>", is("A <x>", "a@b")),
            ("Co-authored-by: A <x <a@b>", is("A", "x <a@b")),
            ("Co-authored-by: A <>", is("A", "")),
            ("Co-authored-by:  <a@b>", is(" ", "a@b")),
            ("Co-authored-by: <<a@b>", is("<", "a@b")),
            ("Co-authored-by: \r<a@b>", is(" ", "a@b")),
            ("Co-authored-by:<<a@b>", is("<", "a@b")),
            ("Co-authored-by:<a@b>", None),
            ("Co-authored-by: A <a@b> x", None),
            ("Co-authored-by: A a@b", None),
            ("Co-authored-by: A\rB <a@b>", None),
            ("Signed-off-by: A <a@b>", None),
            ("한글한글한글", None),
        ] {
            assert_eq!(found(line), person, "{line:?}");
        }
    }
}
