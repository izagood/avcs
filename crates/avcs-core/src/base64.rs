//! Base64 as the reference implementation reads and writes it.

use ::base64::Engine as _;
use ::base64::engine::general_purpose::STANDARD;

/// Standard, padded base64.
pub fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Decode what [`encode`] writes, and no other way of writing the same bytes.
pub fn decode(s: &str) -> Option<Vec<u8>> {
    STANDARD.decode(s).ok().filter(|bytes| encode(bytes) == s)
}

/// Decode the way Node's `Buffer.from(s, "base64")` does: both alphabets are accepted,
/// padding is optional and anything else is skipped. It never fails.
///
/// The leniency is not a convenience. Whether a signature verifies decides which evidence
/// counts, so a signature string one replica decodes and another refuses would make them
/// reduce the same objects to different trees.
pub fn decode_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_decoding_accepts_what_node_accepts() {
        for s in ["+/8=", "-_8", " +/\n8 ", "+*/8"] {
            assert_eq!(decode_lenient(s), [0xfb, 0xff], "{s:?}");
        }
        assert_eq!(decode_lenient(""), b"");
        assert_eq!(encode(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn strict_decoding_accepts_one_way_of_writing() {
        assert_eq!(decode("+/8="), Some(vec![0xfb, 0xff]));
        for s in ["-_8=", "+/8", "+/8=\n", "+/\n8=", "+/9=", "+/8==", "+*/8="] {
            assert_eq!(decode(s), None, "{s:?}");
        }
    }
}
