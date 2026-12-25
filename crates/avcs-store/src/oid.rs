//! The form of object types and oids. Both are written into file names and into lines of text, so
//! they are checked in one place.

/// Longer ones would not fit into a file name together with the rest of it.
const MAX_TYPE: usize = 64;

fn is_word(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
}

/// Whether `kind` can be the type of an object: 1 to 64 lowercase letters, digits, `_` and `-`.
pub(crate) fn is_type(kind: &str) -> bool {
    (1..=MAX_TYPE).contains(&kind.len()) && kind.bytes().all(is_word)
}

/// Whether `oid` is one: a type, `_`, and 32 lowercase hex digits. Anything may lie in the objects
/// directory, but only this may enter a log or a pack.
pub(crate) fn is_oid(oid: &str) -> bool {
    let hex_digit = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    oid.rsplit_once('_')
        .is_some_and(|(kind, hex)| is_type(kind) && hex.len() == 32 && hex.bytes().all(hex_digit))
}

/// Whether a file may be looked for under this name. It need not be an oid.
pub(crate) fn is_file_name(oid: &str) -> bool {
    (1..=MAX_TYPE + 33).contains(&oid.len()) && oid.bytes().all(is_word)
}

/// Whether the object `oid` is of type `kind`. A type may contain `_`, so comparing the start is
/// not enough.
pub(crate) fn has_type(oid: &str, kind: &str) -> bool {
    type_of(oid) == Some(kind)
}

/// `name` without what a file system that does not tell upper from lower case takes for the same.
/// There are letters with one upper case that have two lower ones.
pub(crate) fn folded(name: &str) -> String {
    name.to_lowercase().to_uppercase()
}

/// The oid that a file called `name` may have been stored as, on such a file system.
pub(crate) fn oid_like(name: &str) -> String {
    folded(name).to_lowercase()
}

/// The type of the object `oid`.
pub(crate) fn type_of(oid: &str) -> Option<&str> {
    oid.rsplit_once('_').map(|(kind, _)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_and_oids_have_one_form() {
        let hex = "0123456789abcdef0123456789abcdef";
        let long = "a".repeat(MAX_TYPE);
        for kind in ["operation", "a", "x-1", "a_b", &long] {
            assert!(is_type(kind) && is_oid(&format!("{kind}_{hex}")), "{kind}");
        }
        let too_long = "a".repeat(MAX_TYPE + 1);
        for kind in [
            "", " ", "a b", "A", "a.b", "../a", "a/b", "a\\b", "a:b", "a\nb", "a\tb", "a\0", "é",
            &too_long,
        ] {
            assert!(
                !is_type(kind) && !is_oid(&format!("{kind}_{hex}")),
                "{kind:?}"
            );
        }
        for tail in ["", &hex[1..], "0123456789ABCDEF0123456789abcdef"] {
            assert!(!is_oid(&format!("a_{tail}")), "{tail}");
        }
        assert!(!is_oid(hex) && !is_oid(&format!("a_{hex}\n")));
        assert!(has_type(&format!("a_b_{hex}"), "a_b") && !has_type(&format!("a_b_{hex}"), "a"));
    }
}
