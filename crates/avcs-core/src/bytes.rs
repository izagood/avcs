//! Byte-level content predicates.

/// Git scans the first 8000 bytes for a NUL; presence of one means "treat as binary".
const SNIFF_BYTES: usize = 8000;

/// True iff `buf` looks binary: a NUL byte within the first 8000 bytes (git's heuristic).
pub fn is_binary(buf: &[u8]) -> bool {
    buf.iter().take(SNIFF_BYTES).any(|b| *b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nul_counts_only_inside_the_sniff_window() {
        let mut b = vec![b'a'; 9000];
        assert!(!is_binary(&b));
        b[8000] = 0;
        assert!(!is_binary(&b));
        b[7999] = 0;
        assert!(is_binary(&b));
        assert!(!is_binary(b""));
    }
}
