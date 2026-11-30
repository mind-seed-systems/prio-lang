//! PostgreSQL `numeric` values as exact decimal text.
//!
//! A `numeric` crosses the boundary as a string, because neither of Prio's
//! number types holds `12.50` exactly. The conversion here is between that
//! text and the wire form of the type: a sign, a display scale, and digits in
//! base 10 000 with a weight, as `numeric_send` and `numeric_recv` define it.
//! It is exact for every value the type can hold, however many digits.

use prio_lang::check::is_decimal;

/// Decimal digits in one digit of the wire form.
const GROUP: usize = 4;
const BASE: u16 = 10_000;

const POSITIVE: u16 = 0x0000;
const NEGATIVE: u16 = 0x4000;
const NOT_A_NUMBER: u16 = 0xC000;
const POSITIVE_INFINITY: u16 = 0xD000;
const NEGATIVE_INFINITY: u16 = 0xF000;

/// The largest display scale the type has.
const MAX_SCALE: usize = 0x3FFF;

/// The text PostgreSQL prints for a `numeric` in wire form: all digits, the
/// display scale preserved, no exponent.
pub fn to_text(raw: &[u8]) -> Result<String, &'static str> {
    const MALFORMED: &str = "malformed numeric value";
    let field = |index: usize| -> Option<u16> {
        let bytes = raw.get(index * 2..index * 2 + 2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    };
    let (Some(count), Some(weight), Some(sign), Some(scale)) =
        (field(0), field(1), field(2), field(3))
    else {
        return Err(MALFORMED);
    };
    let count = count as usize;
    if raw.len() != (4 + count) * 2 {
        return Err(MALFORMED);
    }
    match sign {
        NOT_A_NUMBER => return Ok("NaN".to_string()),
        POSITIVE_INFINITY => return Ok("Infinity".to_string()),
        NEGATIVE_INFINITY => return Ok("-Infinity".to_string()),
        POSITIVE | NEGATIVE => {}
        _ => return Err(MALFORMED),
    }
    let weight = weight as i16 as i64;
    let scale = scale as usize;
    if scale > MAX_SCALE {
        return Err(MALFORMED);
    }
    // The digit at a position, where position 0 is the most significant one
    // sent. Positions outside what was sent hold zero.
    let digit = |position: i64| -> Result<u16, &'static str> {
        if position < 0 || position >= count as i64 {
            return Ok(0);
        }
        match field(4 + position as usize) {
            Some(digit) if digit < BASE => Ok(digit),
            _ => Err(MALFORMED),
        }
    };
    let mut text = String::with_capacity(count * GROUP + scale + 2);
    if sign == NEGATIVE {
        text.push('-');
    }
    if weight < 0 {
        text.push('0');
    } else {
        for position in 0..=weight {
            let digit = digit(position)?;
            if position == 0 {
                text.push_str(&digit.to_string());
            } else {
                text.push_str(&format!("{digit:04}"));
            }
        }
    }
    if scale > 0 {
        text.push('.');
        let mut position = weight + 1;
        let mut remaining = scale;
        while remaining > 0 {
            let group = format!("{:04}", digit(position)?);
            let take = remaining.min(GROUP);
            text.push_str(&group[..take]);
            remaining -= take;
            position += 1;
        }
    }
    Ok(text)
}

/// The wire form of a decimal written as `[-]digits[.digits]`. The number of
/// digits after the point becomes the display scale, so `12.50` stays
/// `12.50`.
pub fn from_text(text: &str) -> Result<Vec<u8>, String> {
    if !is_decimal(text) {
        return Err(
            "a decimal is written as digits with an optional '-' in front and an optional fraction"
                .to_string(),
        );
    }
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let whole = whole.trim_start_matches('0');
    if fraction.len() > MAX_SCALE {
        return Err(format!(
            "a numeric has at most {MAX_SCALE} digits after the decimal point"
        ));
    }
    // Digits in groups of four, aligned at the decimal point.
    let mut padded = String::with_capacity(whole.len() + fraction.len() + 2 * GROUP);
    for _ in 0..(GROUP - whole.len() % GROUP) % GROUP {
        padded.push('0');
    }
    padded.push_str(whole);
    let whole_groups = padded.len() / GROUP;
    padded.push_str(fraction);
    while !padded.len().is_multiple_of(GROUP) {
        padded.push('0');
    }
    let mut digits: Vec<u16> = padded
        .as_bytes()
        .chunks(GROUP)
        .map(|group| {
            group
                .iter()
                .fold(0u16, |value, byte| value * 10 + u16::from(byte - b'0'))
        })
        .collect();
    let mut weight = whole_groups as i64 - 1;
    let leading = digits.iter().take_while(|digit| **digit == 0).count();
    digits.drain(..leading);
    weight -= leading as i64;
    while digits.last() == Some(&0) {
        digits.pop();
    }
    let zero = digits.is_empty();
    if zero {
        weight = 0;
    }
    let (Ok(count), Ok(weight)) = (i16::try_from(digits.len()), i16::try_from(weight)) else {
        return Err("the number has more digits than a numeric can hold".to_string());
    };
    let mut raw = Vec::with_capacity((4 + digits.len()) * 2);
    raw.extend_from_slice(&count.to_be_bytes());
    raw.extend_from_slice(&weight.to_be_bytes());
    // Zero has no sign.
    let sign = if negative && !zero {
        NEGATIVE
    } else {
        POSITIVE
    };
    raw.extend_from_slice(&sign.to_be_bytes());
    raw.extend_from_slice(&(fraction.len() as u16).to_be_bytes());
    for digit in digits {
        raw.extend_from_slice(&digit.to_be_bytes());
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(count: u16, weight: i16, sign: u16, scale: u16, digits: &[u16]) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&count.to_be_bytes());
        raw.extend_from_slice(&weight.to_be_bytes());
        raw.extend_from_slice(&sign.to_be_bytes());
        raw.extend_from_slice(&scale.to_be_bytes());
        for digit in digits {
            raw.extend_from_slice(&digit.to_be_bytes());
        }
        raw
    }

    #[test]
    fn the_wire_form_is_the_one_postgresql_defines() {
        // 3950.123456 is three digits of base 10 000 with weight 0, scale 6.
        let raw = from_text("3950.123456").unwrap();
        assert_eq!(
            raw,
            [
                0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x0F, 0x6E, 0x04, 0xD2, 0x15, 0xE0
            ]
        );
        assert_eq!(to_text(&raw).unwrap(), "3950.123456");
        assert_eq!(from_text("0").unwrap(), wire(0, 0, POSITIVE, 0, &[]));
        assert_eq!(from_text("-0.00").unwrap(), wire(0, 0, POSITIVE, 2, &[]));
        assert_eq!(from_text("1").unwrap(), wire(1, 0, POSITIVE, 0, &[1]));
        assert_eq!(from_text("10000").unwrap(), wire(1, 1, POSITIVE, 0, &[1]));
        assert_eq!(
            from_text("-12.50").unwrap(),
            wire(2, 0, NEGATIVE, 2, &[12, 5000])
        );
        assert_eq!(
            from_text("0.00001234").unwrap(),
            wire(1, -2, POSITIVE, 8, &[1234])
        );
        assert_eq!(from_text("0.5").unwrap(), wire(1, -1, POSITIVE, 1, &[5000]));
    }

    #[test]
    fn text_is_what_postgresql_prints() {
        // Digits the server did not send are zeros, before and after the point.
        assert_eq!(to_text(&wire(1, 1, POSITIVE, 0, &[1])).unwrap(), "10000");
        assert_eq!(
            to_text(&wire(1, 2, NEGATIVE, 2, &[7])).unwrap(),
            "-700000000.00"
        );
        assert_eq!(
            to_text(&wire(1, -2, POSITIVE, 8, &[1234])).unwrap(),
            "0.00001234"
        );
        assert_eq!(
            to_text(&wire(1, -2, POSITIVE, 10, &[1234])).unwrap(),
            "0.0000123400"
        );
        assert_eq!(to_text(&wire(0, 0, POSITIVE, 0, &[])).unwrap(), "0");
        assert_eq!(to_text(&wire(0, 0, POSITIVE, 3, &[])).unwrap(), "0.000");
        // The display scale cuts within a group of four digits.
        assert_eq!(
            to_text(&wire(2, 0, POSITIVE, 1, &[12, 5000])).unwrap(),
            "12.5"
        );
        assert_eq!(
            to_text(&wire(2, 0, POSITIVE, 2, &[12, 5000])).unwrap(),
            "12.50"
        );
        assert_eq!(
            to_text(&wire(2, 0, POSITIVE, 6, &[12, 5000])).unwrap(),
            "12.500000"
        );
        // Only the first group loses its leading zeros.
        assert_eq!(
            to_text(&wire(3, 2, POSITIVE, 0, &[1, 2, 3])).unwrap(),
            "100020003"
        );
        assert_eq!(to_text(&wire(0, 0, NOT_A_NUMBER, 0, &[])).unwrap(), "NaN");
        assert_eq!(
            to_text(&wire(0, 0, POSITIVE_INFINITY, 0, &[])).unwrap(),
            "Infinity"
        );
        assert_eq!(
            to_text(&wire(0, 0, NEGATIVE_INFINITY, 0, &[])).unwrap(),
            "-Infinity"
        );
    }

    #[test]
    fn every_digit_survives_both_ways() {
        for text in [
            "0",
            "7",
            "12.50",
            "-12.50",
            "0.1",
            "0.0001",
            "0.00010",
            "9999",
            "10000",
            "10000.0001",
            "99999999.99999999",
            "123456789012345678901234567890.123456789012345678901234567890",
            "-79228162514264337593543950336.0000000000000000000000000000001",
            "1000000000000000000000000000000000000000000000000",
            "0.000000000000000000000000000000000000000000000001",
        ] {
            assert_eq!(to_text(&from_text(text).unwrap()).unwrap(), text, "{text}");
        }
        // Leading zeros are not digits of the number; a zero has no sign.
        assert_eq!(to_text(&from_text("007.50").unwrap()).unwrap(), "7.50");
        assert_eq!(to_text(&from_text("-0").unwrap()).unwrap(), "0");
        assert_eq!(to_text(&from_text("-0.000").unwrap()).unwrap(), "0.000");
        // Every length of whole part and fraction, around the group size.
        for whole in 1..=9 {
            for fraction in 0..=9 {
                let mut text = "123456789"[..whole].to_string();
                if fraction > 0 {
                    text.push('.');
                    text.push_str(&"987654321"[..fraction]);
                }
                assert_eq!(to_text(&from_text(&text).unwrap()).unwrap(), text);
                let negative = format!("-{text}");
                assert_eq!(to_text(&from_text(&negative).unwrap()).unwrap(), negative);
            }
        }
    }

    #[test]
    fn text_that_is_not_a_decimal_is_refused() {
        for text in [
            "", "-", ".", "1.", ".5", "+1", "1e3", "1,5", " 1", "1 ", "NaN", "Infinity", "0x10",
            "١٢",
        ] {
            assert!(from_text(text).is_err(), "{text:?}");
        }
        let too_precise = format!("0.{}", "1".repeat(MAX_SCALE + 1));
        assert!(from_text(&too_precise).unwrap_err().contains("at most"));
        assert!(from_text(&format!("0.{}", "1".repeat(MAX_SCALE))).is_ok());
        let too_large = "1".repeat(4 * (i16::MAX as usize + 2));
        assert!(from_text(&too_large).unwrap_err().contains("more digits"));
    }

    #[test]
    fn malformed_wire_values_are_errors() {
        assert!(to_text(&[]).is_err());
        assert!(to_text(&[0, 0, 0, 0, 0, 0, 0]).is_err());
        // One digit announced, none sent; and the reverse.
        assert!(to_text(&wire(1, 0, POSITIVE, 0, &[])).is_err());
        assert!(to_text(&wire(0, 0, POSITIVE, 0, &[1])).is_err());
        assert!(to_text(&wire(1, 0, POSITIVE, 0, &[10_000])).is_err());
        assert!(to_text(&wire(1, 0, 0x8000, 0, &[1])).is_err());
        assert!(to_text(&wire(1, 0, POSITIVE, 0x4000, &[1])).is_err());
    }
}
