// SPDX-License-Identifier: MPL-2.0
//! Lowercase hex for keys, signatures and SHA-256 sums.

/// Lowercase hex of `bytes`.
#[must_use]
pub fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// Exactly `N` bytes from `2 * N` hex digits of either case; surrounding white space is ignored.
#[must_use]
pub fn decode<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.trim().as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *slot = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(out)
}

fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rejects() {
        let bytes = [0x00, 0x7f, 0x80, 0xff, 0x12];
        let text = encode(&bytes);
        assert_eq!(text, "007f80ff12");
        assert_eq!(decode::<5>(&text), Some(bytes));
        assert_eq!(decode::<5>(" 007F80FF12\n"), Some(bytes));
        assert_eq!(decode::<5>("007f80ff1"), None);
        assert_eq!(decode::<5>("007f80ff1200"), None);
        assert_eq!(decode::<5>("007f80ff1g"), None);
        assert_eq!(decode::<1>("+1"), None);
        assert_eq!(decode::<0>(""), Some([]));
    }
}
