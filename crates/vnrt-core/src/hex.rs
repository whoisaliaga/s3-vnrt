//! Lowercase hexadecimal helpers, kept private so the crate needs no dependency.

/// Encodes bytes as a lowercase hexadecimal string.
pub(crate) fn encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes exactly 16 bytes from a 32-character lowercase hexadecimal string.
pub(crate) fn decode_16(input: &str) -> Option<[u8; 16]> {
    if input.len() != 32 {
        return None;
    }

    let bytes = input.as_bytes();
    let mut out = [0u8; 16];
    for (index, slot) in out.iter_mut().enumerate() {
        let high = (bytes[index * 2] as char).to_digit(16)?;
        let low = (bytes[index * 2 + 1] as char).to_digit(16)?;
        *slot = ((high as u8) << 4) | low as u8;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_sixteen_bytes() {
        let bytes = [
            0x00, 0x01, 0x0f, 0x10, 0xab, 0xcd, 0xef, 0x7f, 0, 0, 0, 0, 0, 0, 0, 0xff,
        ];

        let encoded = encode(&bytes);

        assert_eq!(encoded, "00010f10abcdef7f00000000000000ff");
        assert_eq!(decode_16(&encoded), Some(bytes));
    }

    #[test]
    fn rejects_wrong_length_or_non_hex() {
        assert_eq!(decode_16("00"), None);
        assert_eq!(decode_16(&"z".repeat(32)), None);
    }
}
