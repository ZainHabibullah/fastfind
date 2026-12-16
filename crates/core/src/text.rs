//! Name encoding (WTF-8) and length-preserving case folding. See SPEC.md §4.

use std::borrow::Cow;

/// Simple, length-preserving case fold of one character.
///
/// Returns the Unicode simple lowercase mapping of `c` when that mapping is a
/// single character with the same UTF-8 length; otherwise returns `c`
/// unchanged. Keeping the length means the folded arena stays byte-parallel
/// to the original arena.
#[inline]
pub fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
        _ => c,
    }
}

/// Folds a query string with the same rule used for indexed names.
pub fn fold_str(s: &str) -> String {
    s.chars().map(fold_char).collect()
}

/// Appends the WTF-8 encoding of `units` to `out` and its folded form to
/// `folded`. Both get exactly the same number of bytes.
///
/// Returns `true` if the name contained an unpaired surrogate (encoded
/// losslessly as a 3-byte WTF-8 sequence).
pub fn push_utf16<I>(units: I, out: &mut Vec<u8>, folded: &mut Vec<u8>) -> bool
where
    I: IntoIterator<Item = u16>,
{
    let mut lossy = false;
    let mut buf = [0u8; 4];
    for decoded in char::decode_utf16(units) {
        match decoded {
            Ok(c) => {
                let n = c.encode_utf8(&mut buf).len();
                out.extend_from_slice(&buf[..n]);
                let f = fold_char(c);
                let m = f.encode_utf8(&mut buf).len();
                debug_assert_eq!(n, m);
                folded.extend_from_slice(&buf[..m]);
            }
            Err(e) => {
                lossy = true;
                let s = e.unpaired_surrogate();
                let bytes = [
                    0xE0 | (s >> 12) as u8,
                    0x80 | ((s >> 6) & 0x3F) as u8,
                    0x80 | (s & 0x3F) as u8,
                ];
                out.extend_from_slice(&bytes);
                folded.extend_from_slice(&bytes);
            }
        }
    }
    lossy
}

/// Converts WTF-8 bytes into a displayable string. Valid UTF-8 is borrowed;
/// each encoded unpaired surrogate (and any other invalid sequence) becomes
/// a single U+FFFD.
pub fn display(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(display_slow(bytes)),
    }
}

fn display_slow(mut bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let (valid, rest) = bytes.split_at(e.valid_up_to());
                // `valid` is valid UTF-8 by construction of `valid_up_to`.
                out.push_str(&String::from_utf8_lossy(valid));
                out.push(char::REPLACEMENT_CHARACTER);
                // A WTF-8 surrogate is ED A0..BF 80..BF: skip all three bytes.
                let skip = match rest {
                    [0xED, b1, b2, ..]
                        if (0xA0..=0xBF).contains(b1) && (0x80..=0xBF).contains(b2) =>
                    {
                        3
                    }
                    _ => e.error_len().unwrap_or(rest.len()).max(1),
                };
                bytes = &rest[skip.min(rest.len())..];
                if bytes.is_empty() {
                    return out;
                }
            }
        }
    }
}

/// Decodes WTF-8 bytes back to the original UTF-16 units (lossless for
/// anything produced by [`push_utf16`]).
pub fn to_utf16(bytes: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let (cp, len) = if b0 < 0x80 {
            (u32::from(b0), 1)
        } else if b0 >> 5 == 0b110 && i + 1 < bytes.len() {
            (
                (u32::from(b0 & 0x1F) << 6) | u32::from(bytes[i + 1] & 0x3F),
                2,
            )
        } else if b0 >> 4 == 0b1110 && i + 2 < bytes.len() {
            (
                (u32::from(b0 & 0x0F) << 12)
                    | (u32::from(bytes[i + 1] & 0x3F) << 6)
                    | u32::from(bytes[i + 2] & 0x3F),
                3,
            )
        } else if b0 >> 3 == 0b11110 && i + 3 < bytes.len() {
            (
                (u32::from(b0 & 0x07) << 18)
                    | (u32::from(bytes[i + 1] & 0x3F) << 12)
                    | (u32::from(bytes[i + 2] & 0x3F) << 6)
                    | u32::from(bytes[i + 3] & 0x3F),
                4,
            )
        } else {
            (0xFFFD, 1)
        };
        if cp >= 0x1_0000 {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
        i += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(units: &[u16]) -> (Vec<u8>, Vec<u8>, bool) {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let lossy = push_utf16(units.iter().copied(), &mut a, &mut b);
        (a, b, lossy)
    }

    #[test]
    fn ascii_and_unicode_fold() {
        let s: Vec<u16> = "Hello ÜBER 文件 Σ.TXT".encode_utf16().collect();
        let (orig, folded, lossy) = enc(&s);
        assert!(!lossy);
        assert_eq!(orig, "Hello ÜBER 文件 Σ.TXT".as_bytes());
        assert_eq!(folded, "hello über 文件 σ.txt".as_bytes());
        assert_eq!(orig.len(), folded.len());
    }

    #[test]
    fn length_changing_folds_are_left_alone() {
        // U+212A KELVIN SIGN lowercases to 'k' (1 byte vs 3) -> kept as is.
        // U+0130 'İ' lowercases to two chars -> kept as is.
        assert_eq!(fold_char('\u{212A}'), '\u{212A}');
        assert_eq!(fold_char('\u{0130}'), '\u{0130}');
        assert_eq!(fold_str("İK"), "İk");
    }

    #[test]
    fn unpaired_surrogate_round_trips() {
        let units = [0x0061, 0xD800, 0x0062, 0xDC01];
        let (orig, folded, lossy) = enc(&units);
        assert!(lossy);
        assert_eq!(orig, folded);
        assert_eq!(to_utf16(&orig), units);
        assert_eq!(display(&orig), "a\u{FFFD}b\u{FFFD}");
    }

    #[test]
    fn surrogate_pair_round_trips() {
        let s = "a😀b";
        let units: Vec<u16> = s.encode_utf16().collect();
        let (orig, _, lossy) = enc(&units);
        assert!(!lossy);
        assert_eq!(orig, s.as_bytes());
        assert_eq!(to_utf16(&orig), units);
    }
}
