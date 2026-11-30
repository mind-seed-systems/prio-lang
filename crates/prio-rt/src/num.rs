//! Number formatting and parsing, following Lua 5.4.
//!
//! Prio differs from Lua in one place here: a NaN always prints as `nan`,
//! never as `-nan`, so that output does not depend on the sign bit of a NaN.

use crate::table::float_to_int_exact;
use crate::value::Value;

/// C's `%.<precision>g` for a finite or non-finite float.
pub fn format_g(f: f64, precision: usize, alternate: bool) -> String {
    if f.is_nan() {
        return "nan".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let precision = precision.max(1);
    let scientific = format!("{:.*e}", precision - 1, f);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if exponent < -4 || exponent >= precision as i32 {
        let mantissa = if alternate {
            mantissa.to_string()
        } else {
            strip_zeros(mantissa)
        };
        format!(
            "{}e{}{:02}",
            mantissa,
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        )
    } else {
        let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
        let fixed = format!("{:.*}", decimals, f);
        if alternate {
            fixed
        } else {
            strip_zeros(&fixed)
        }
    }
}

fn strip_zeros(text: &str) -> String {
    if !text.contains('.') {
        return text.to_string();
    }
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// C's `%.<precision>e`.
pub fn format_e(f: f64, precision: usize, upper: bool) -> String {
    if f.is_nan() {
        return if upper { "NAN" } else { "nan" }.to_string();
    }
    if f.is_infinite() {
        let text = if f > 0.0 { "inf" } else { "-inf" };
        return if upper {
            text.to_uppercase()
        } else {
            text.to_string()
        };
    }
    let scientific = format!("{:.*e}", precision, f);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let text = format!(
        "{}e{}{:02}",
        mantissa,
        if exponent < 0 { '-' } else { '+' },
        exponent.abs()
    );
    if upper { text.to_uppercase() } else { text }
}

/// C's `%.<precision>f`.
pub fn format_f(f: f64, precision: usize) -> String {
    if f.is_nan() {
        return "nan".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    format!("{:.*}", precision, f)
}

/// How `tostring` and `..` render a float: `%.14g`, with `.0` appended when
/// the result would otherwise read as an integer.
pub fn float_to_string(f: f64) -> String {
    let mut text = format_g(f, 14, false);
    if text.bytes().all(|b| b == b'-' || b.is_ascii_digit()) {
        text.push_str(".0");
    }
    text
}

fn trim(bytes: &[u8]) -> &[u8] {
    let is_space = |b: &u8| matches!(*b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = bytes
        .iter()
        .position(|b| !is_space(b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_space(b))
        .map(|p| p + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn hex_digit(b: u8) -> Option<u32> {
    (b as char).to_digit(16)
}

fn parse_integer(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.len() > 2 && digits[0] == b'0' && (digits[1] == b'x' || digits[1] == b'X') {
        // Hexadecimal integers wrap around modulo 2^64.
        let mut value: u64 = 0;
        for &b in &digits[2..] {
            value = value.wrapping_mul(16).wrapping_add(hex_digit(b)? as u64);
        }
        let value = value as i64;
        return Some(if negative {
            value.wrapping_neg()
        } else {
            value
        });
    }
    if digits.is_empty() {
        return None;
    }
    let mut value: u64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        let digit = (b - b'0') as u64;
        value = value.checked_mul(10)?.checked_add(digit)?;
        let limit = if negative {
            1u64 << 63
        } else {
            (1u64 << 63) - 1
        };
        if value > limit {
            return None;
        }
    }
    Some(if negative {
        (value as i64).wrapping_neg()
    } else {
        value as i64
    })
}

fn parse_hex_float(text: &[u8]) -> Option<f64> {
    let (negative, rest) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if rest.len() < 3 || rest[0] != b'0' || (rest[1] != b'x' && rest[1] != b'X') {
        return None;
    }
    let mut mantissa = 0.0f64;
    let mut exponent = 0i32;
    let mut any_digit = false;
    let mut seen_dot = false;
    let mut pos = 2;
    while pos < rest.len() {
        let b = rest[pos];
        if b == b'.' && !seen_dot {
            seen_dot = true;
        } else if let Some(digit) = hex_digit(b) {
            mantissa = mantissa * 16.0 + digit as f64;
            any_digit = true;
            if seen_dot {
                exponent -= 4;
            }
        } else {
            break;
        }
        pos += 1;
    }
    if !any_digit {
        return None;
    }
    if pos < rest.len() {
        if rest[pos] != b'p' && rest[pos] != b'P' {
            return None;
        }
        let digits = std::str::from_utf8(&rest[pos + 1..]).ok()?;
        if digits.is_empty()
            || !digits
                .trim_start_matches(['+', '-'])
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let digits = digits.strip_prefix('+').unwrap_or(digits);
        exponent = exponent.saturating_add(digits.parse::<i32>().ok()?);
    }
    let value = mantissa * 2.0f64.powi(exponent.clamp(-2200, 2200));
    Some(if negative { -value } else { value })
}

fn parse_float(text: &[u8]) -> Option<f64> {
    // Spelled-out infinities and NaNs are not numerals.
    if text.iter().any(|b| matches!(b, b'n' | b'N' | b'i' | b'I')) {
        return None;
    }
    if text.iter().any(|b| matches!(b, b'x' | b'X')) {
        return parse_hex_float(text);
    }
    if !text.iter().any(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse::<f64>().ok()
}

/// Converts a numeral to a number: an integer when it denotes one that fits,
/// otherwise a float. Surrounding whitespace is ignored.
pub fn parse_number(text: &[u8]) -> Option<Value> {
    let text = trim(text);
    if text.is_empty() {
        return None;
    }
    if let Some(i) = parse_integer(text) {
        return Some(Value::Int(i));
    }
    parse_float(text).map(Value::Float)
}

/// `tonumber(text, base)` for a base from 2 to 36. The result wraps around.
pub fn parse_in_base(text: &[u8], base: u32) -> Option<i64> {
    let text = trim(text);
    let (negative, digits) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for &b in digits {
        let digit = (b as char).to_digit(36)?;
        if digit >= base {
            return None;
        }
        value = value.wrapping_mul(base as i64).wrapping_add(digit as i64);
    }
    Some(if negative {
        value.wrapping_neg()
    } else {
        value
    })
}

/// The integer a number denotes, when it denotes one exactly.
pub fn to_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Int(i) => Some(*i),
        Value::Float(f) => float_to_int_exact(*f),
        _ => None,
    }
}

/// A number as a float.
pub fn to_float(value: &Value) -> Option<f64> {
    match value {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_like_lua() {
        let cases: &[(f64, &str)] = &[
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (0.1, "0.1"),
            (2.75, "2.75"),
            (1e15, "1e+15"),
            (1e14, "1e+14"),
            (123456789012345.0, "1.2345678901234e+14"),
            (12345678901234.0, "12345678901234.0"),
            (1e100, "1e+100"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (2.5e-10, "2.5e-10"),
            (1.0 / 3.0, "0.33333333333333"),
            (100.0, "100.0"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (9007199254740993.0, "9.007199254741e+15"),
        ];
        for (value, expected) in cases {
            assert_eq!(&float_to_string(*value), expected, "{value:?}");
        }
    }

    #[test]
    fn format_specifiers_match_c() {
        assert_eq!(format_g(0.5, 6, false), "0.5");
        assert_eq!(format_g(1234567.0, 6, false), "1.23457e+06");
        assert_eq!(format_g(100000.0, 6, false), "100000");
        assert_eq!(format_g(0.0, 6, false), "0");
        assert_eq!(format_e(1234.5, 2, false), "1.23e+03");
        assert_eq!(format_e(0.0, 3, true), "0.000E+00");
        assert_eq!(format_f(2.675, 2), "2.67");
        assert_eq!(format_f(1.0, 0), "1");
    }

    #[test]
    fn numerals_convert_like_lua() {
        let int = |t: &str| match parse_number(t.as_bytes()) {
            Some(Value::Int(i)) => Some(i),
            _ => None,
        };
        let float = |t: &str| match parse_number(t.as_bytes()) {
            Some(Value::Float(f)) => Some(f),
            _ => None,
        };
        assert_eq!(int("42"), Some(42));
        assert_eq!(int("  -7  "), Some(-7));
        assert_eq!(int("0x10"), Some(16));
        assert_eq!(int("0xffffffffffffffff"), Some(-1));
        assert_eq!(int("9223372036854775807"), Some(i64::MAX));
        assert_eq!(int("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(float("9223372036854775808"), Some(9223372036854775808.0));
        assert_eq!(float("1e2"), Some(100.0));
        assert_eq!(float(".5"), Some(0.5));
        assert_eq!(float("5."), Some(5.0));
        assert_eq!(float("0x.8"), Some(0.5));
        assert_eq!(float("0x1p4"), Some(16.0));
        assert_eq!(float("0xA.8p1"), Some(21.0));
        for bad in [
            "", " ", "abc", "1e", "0x", "inf", "nan", "1 2", "--1", "1_0", "0x1p",
        ] {
            assert!(parse_number(bad.as_bytes()).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn bases_convert() {
        assert_eq!(parse_in_base(b"ff", 16), Some(255));
        assert_eq!(parse_in_base(b"-101", 2), Some(-5));
        assert_eq!(parse_in_base(b"zz", 36), Some(1295));
        assert_eq!(parse_in_base(b"8", 8), None);
        assert_eq!(parse_in_base(b"", 10), None);
    }
}
