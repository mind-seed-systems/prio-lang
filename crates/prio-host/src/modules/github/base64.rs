//! Base64 decoding (RFC 4648, the standard alphabet), as far as the contents
//! API needs it: GitHub sends a file as padded base64 broken into lines.

/// The value of a base64 digit.
fn digit(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' => Some(u32::from(byte - b'A')),
        b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes padded base64. Line breaks between the digits are skipped;
/// anything else that is not a digit, a wrong length, misplaced padding and
/// bits left over in the last digit are errors. The decoder is strict because
/// its result is presented as the content of a file: a text that decodes "more
/// or less" is not that content.
pub fn decode(text: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| !matches!(byte, b'\n' | b'\r'))
        .collect();
    if !digits.len().is_multiple_of(4) {
        return Err("the length is not a multiple of four".to_string());
    }
    let mut out = Vec::with_capacity(digits.len() / 4 * 3);
    let groups = digits.len() / 4;
    for (index, group) in digits.chunks_exact(4).enumerate() {
        let padding = group.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 || (padding > 0 && index + 1 != groups) {
            return Err("padding in the wrong place".to_string());
        }
        let mut bits = 0u32;
        for byte in &group[..4 - padding] {
            let Some(value) = digit(*byte) else {
                return Err(format!("the byte {byte:#04x} is not a base64 digit"));
            };
            bits = (bits << 6) | value;
        }
        match padding {
            0 => out.extend_from_slice(&[(bits >> 16) as u8, (bits >> 8) as u8, bits as u8]),
            1 => {
                // Three digits hold two bytes and two spare bits.
                if bits & 0b11 != 0 {
                    return Err("bits left over at the end".to_string());
                }
                out.extend_from_slice(&[(bits >> 10) as u8, (bits >> 2) as u8]);
            }
            _ => {
                // Two digits hold one byte and four spare bits.
                if bits & 0b1111 != 0 {
                    return Err("bits left over at the end".to_string());
                }
                out.push((bits >> 4) as u8);
            }
        }
    }
    Ok(out)
}

/// Encodes bytes as padded base64 in lines of sixty digits, the way the
/// contents API sends a file. Only tests need it, to build what the decoder
/// must read.
#[cfg(test)]
pub fn encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut digits = String::new();
    for chunk in bytes.chunks(3) {
        let bits = chunk
            .iter()
            .fold(0u32, |bits, byte| (bits << 8) | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for position in 0..4 {
            if position <= chunk.len() {
                digits.push(ALPHABET[((bits >> (18 - 6 * position)) & 63) as usize] as char);
            } else {
                digits.push('=');
            }
        }
    }
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && index.is_multiple_of(60) {
            out.push('\n');
        }
        out.push(digit);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_vectors_of_rfc_4648_decode() {
        for (encoded, plain) in [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg==", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ] {
            assert_eq!(decode(encoded).unwrap(), plain.as_bytes(), "{encoded}");
        }
    }

    #[test]
    fn every_byte_value_and_every_length_round_trips() {
        // The digits 62 and 63 and each kind of padding.
        assert_eq!(decode("//79/A==").unwrap(), [0xff, 0xfe, 0xfd, 0xfc]);
        assert_eq!(decode("+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&all)).unwrap(), all);
        // A fixed pseudo-random sequence, cut at every length up to 200.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..200)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        for length in 0..=noise.len() {
            let encoded = encode(&noise[..length]);
            assert_eq!(decode(&encoded).unwrap(), &noise[..length], "{length}");
        }
    }

    #[test]
    fn line_breaks_are_skipped_and_nothing_else_is() {
        assert_eq!(decode("Zm9v\nYmFy\n").unwrap(), b"foobar");
        assert_eq!(decode("Zm9v\r\nYmFy\r\n").unwrap(), b"foobar");
        assert_eq!(decode("Zm\n9vYg=\n=").unwrap(), b"foob");
        assert_eq!(decode("\n").unwrap(), b"");
        for bad in [
            "Zm9 ",
            "Zm9\t",
            "Zm9.",
            "Zm9-",
            "Zm9_",
            "Zm9v YmFy",
            "Zm9\u{e9}",
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn malformed_text_is_rejected() {
        for bad in [
            // The length is not a multiple of four.
            "Z", "Zg", "Zg=", "Zm9vY", // Padding where it cannot be.
            "====", "Z===", "=Zg=", "Zg==Zm9v", "Zm8=Zm9v", "Zg=v",
            // Bits left over in the last digit: "Zh==" is not how "f" is written.
            "Zh==", "Zm9=",
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }
}
