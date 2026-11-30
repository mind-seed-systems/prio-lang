//! The `string` library.
//!
//! Strings are byte strings; positions count bytes from 1 and negative
//! positions count from the end, as in Lua.

use std::cell::Cell;
use std::rc::Rc;

use super::lpat::{Capture, Matcher, find_plain, no_specials};
use super::{arg_error, check_int, check_str, opt_int, type_error};
use crate::fault::Fault;
use crate::num;
use crate::ops;
use crate::rt::Rt;
use crate::value::{Multi, PResult, Str, Value, arg};

fn text(bytes: Vec<u8>) -> Value {
    Value::Str(Str::from_vec(bytes))
}

/// A start position: clipped to `1..`.
fn start_position(pos: i64, len: usize) -> usize {
    if pos > 0 {
        pos as usize
    } else if pos == 0 || pos < -(len as i64) {
        1
    } else {
        (len as i64 + pos + 1) as usize
    }
}

/// An end position: clipped to `0..=len`.
fn end_position(pos: i64, len: usize) -> usize {
    if pos > len as i64 {
        len
    } else if pos >= 0 {
        pos as usize
    } else if pos < -(len as i64) {
        0
    } else {
        (len as i64 + pos + 1) as usize
    }
}

pub fn string_len(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "len")?;
    Ok(Value::Int(s.len() as i64).into())
}

pub fn string_sub(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "sub")?;
    let start = start_position(check_int(rt, span, args, 1, "sub")?, s.len());
    let end = end_position(opt_int(rt, span, args, 2, "sub", -1)?, s.len());
    if start <= end {
        Ok(Value::bytes(&s[start - 1..end]).into())
    } else {
        Ok(Value::bytes(b"").into())
    }
}

pub fn string_upper(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "upper")?;
    Ok(text(s.to_ascii_uppercase()).into())
}

pub fn string_lower(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "lower")?;
    Ok(text(s.to_ascii_lowercase()).into())
}

/// Longest string a library function builds.
const MAX_STRING: usize = 1 << 30;

pub fn string_rep(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "rep")?;
    let count = check_int(rt, span, args, 1, "rep")?;
    let separator = match args.get(2) {
        None | Some(Value::Nil) => Vec::new(),
        Some(_) => check_str(rt, span, args, 2, "rep")?,
    };
    if count <= 0 {
        return Ok(Value::bytes(b"").into());
    }
    let count = count as usize;
    let total = s
        .len()
        .checked_mul(count)
        .and_then(|n| n.checked_add(separator.len().checked_mul(count - 1)?));
    match total {
        Some(total) if total <= MAX_STRING => {
            let mut out = Vec::with_capacity(total);
            for i in 0..count {
                if i > 0 {
                    out.extend_from_slice(&separator);
                }
                out.extend_from_slice(&s);
            }
            Ok(text(out).into())
        }
        _ => Err(rt.error(span, "resulting string too large")),
    }
}

pub fn string_reverse(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let mut s = check_str(rt, span, args, 0, "reverse")?;
    s.reverse();
    Ok(text(s).into())
}

pub fn string_byte(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let s = check_str(rt, span, args, 0, "byte")?;
    let first = opt_int(rt, span, args, 1, "byte", 1)?;
    let start = start_position(first, s.len());
    let end = end_position(opt_int(rt, span, args, 2, "byte", start as i64)?, s.len());
    if start > end {
        return Ok(Multi::Zero);
    }
    Ok(Multi::from_vec(
        s[start - 1..end]
            .iter()
            .map(|b| Value::Int(*b as i64))
            .collect(),
    ))
}

pub fn string_char(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let mut out = Vec::with_capacity(args.len());
    for index in 0..args.len() {
        let code = check_int(rt, span, args, index, "char")?;
        if !(0..=255).contains(&code) {
            return Err(arg_error(rt, span, index, "char", "value out of range"));
        }
        out.push(code as u8);
    }
    Ok(text(out).into())
}

// ----- patterns ---------------------------------------------------------

fn pattern_error(rt: &Rt, span: u32, message: String) -> Fault {
    rt.error(span, message)
}

fn capture_value(subject: &[u8], capture: Capture) -> Value {
    match capture {
        Capture::Text(start, end) => Value::bytes(&subject[start..end]),
        Capture::Position(position) => Value::Int(position as i64),
    }
}

fn find_or_match(rt: &Rt, args: &[Value], span: u32, find: bool) -> PResult {
    let name = if find { "find" } else { "match" };
    let subject = check_str(rt, span, args, 0, name)?;
    let pattern = check_str(rt, span, args, 1, name)?;
    let init = start_position(opt_int(rt, span, args, 2, name, 1)?, subject.len()) - 1;
    if init > subject.len() {
        return Ok(Multi::One(Value::Nil));
    }
    if find && (arg(args, 3).truthy() || no_specials(&pattern)) {
        return Ok(match find_plain(&subject[init..], &pattern) {
            Some(offset) => Multi::Many(vec![
                Value::Int((init + offset + 1) as i64),
                Value::Int((init + offset + pattern.len()) as i64),
            ]),
            None => Multi::One(Value::Nil),
        });
    }
    let (anchored, pattern_start) = if pattern.first() == Some(&b'^') {
        (true, 1)
    } else {
        (false, 0)
    };
    let mut matcher = Matcher::new(&subject, &pattern);
    let mut start = init;
    loop {
        let matched = matcher
            .match_at(start, pattern_start)
            .map_err(|m| pattern_error(rt, span, m))?;
        if let Some(end) = matched {
            let captures = matcher
                .captures(start, end, !find)
                .map_err(|m| pattern_error(rt, span, m))?;
            let mut out = Vec::with_capacity(captures.len() + 2);
            if find {
                out.push(Value::Int(start as i64 + 1));
                out.push(Value::Int(end as i64));
            }
            out.extend(captures.into_iter().map(|c| capture_value(&subject, c)));
            return Ok(Multi::from_vec(out));
        }
        start += 1;
        if anchored || start > subject.len() {
            return Ok(Multi::One(Value::Nil));
        }
    }
}

pub fn string_find(rt: &Rt, args: &[Value], span: u32) -> PResult {
    find_or_match(rt, args, span, true)
}

pub fn string_match(rt: &Rt, args: &[Value], span: u32) -> PResult {
    find_or_match(rt, args, span, false)
}

/// `string.gmatch(s, pattern [, init])`: an iterator over successive matches.
/// A leading `^` is not an anchor here.
pub fn string_gmatch(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let subject = Rc::new(check_str(rt, span, args, 0, "gmatch")?);
    let pattern = Rc::new(check_str(rt, span, args, 1, "gmatch")?);
    let init = start_position(opt_int(rt, span, args, 2, "gmatch", 1)?, subject.len()) - 1;
    let position = Rc::new(Cell::new(init.min(subject.len() + 1)));
    let last_end = Rc::new(Cell::new(usize::MAX));
    let iterator = Value::native("gmatch iterator", move |rt, _| {
        let span = rt.take_call_span();
        let mut matcher = Matcher::new(&subject, &pattern);
        let mut start = position.get();
        while start <= subject.len() {
            let matched = matcher
                .match_at(start, 0)
                .map_err(|m| pattern_error(rt, span, m))?;
            if let Some(end) = matched
                && end != last_end.get()
            {
                position.set(end);
                last_end.set(end);
                let captures = matcher
                    .captures(start, end, true)
                    .map_err(|m| pattern_error(rt, span, m))?;
                return Ok(Multi::from_vec(
                    captures
                        .into_iter()
                        .map(|c| capture_value(&subject, c))
                        .collect(),
                ));
            }
            start += 1;
        }
        position.set(subject.len() + 1);
        Ok(Multi::One(Value::Nil))
    });
    Ok(Multi::One(iterator))
}

fn expand_replacement(
    rt: &Rt,
    span: u32,
    matcher: &Matcher<'_>,
    subject: &[u8],
    replacement: &[u8],
    (start, end): (usize, usize),
    out: &mut Vec<u8>,
) -> Result<(), Fault> {
    let mut i = 0;
    while i < replacement.len() {
        let b = replacement[i];
        if b != b'%' {
            out.push(b);
            i += 1;
            continue;
        }
        i += 1;
        match replacement.get(i) {
            Some(b'%') => out.push(b'%'),
            Some(b'0') => out.extend_from_slice(&subject[start..end]),
            Some(digit @ b'1'..=b'9') => {
                let capture = matcher
                    .get_capture((digit - b'1') as usize, start, end)
                    .map_err(|m| pattern_error(rt, span, m))?;
                out.extend_from_slice(&ops::display(&capture_value(subject, capture)));
            }
            _ => return Err(rt.error(span, "invalid use of '%' in replacement string")),
        }
        i += 1;
    }
    Ok(())
}

/// `string.gsub(s, pattern, replacement [, n])`. The replacement is a string
/// (with `%0`–`%9` and `%%`), a table indexed by the first capture, or a
/// function called with the captures.
pub fn string_gsub(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let subject = check_str(rt, span, args, 0, "gsub")?;
    let pattern = check_str(rt, span, args, 1, "gsub")?;
    let replacement = arg(args, 2);
    let replacement_text = match &replacement {
        Value::Str(_) | Value::Int(_) | Value::Float(_) => ops::string_bytes(&replacement),
        Value::Table(_) | Value::Func(_) => None,
        _ => {
            return Err(type_error(
                rt,
                span,
                args,
                2,
                "gsub",
                "string/function/table",
            ));
        }
    };
    let limit = opt_int(rt, span, args, 3, "gsub", subject.len() as i64 + 1)?;
    let (anchored, pattern_start) = if pattern.first() == Some(&b'^') {
        (true, 1)
    } else {
        (false, 0)
    };
    let mut matcher = Matcher::new(&subject, &pattern);
    let mut out = Vec::with_capacity(subject.len());
    let mut position = 0usize;
    let mut last_end = usize::MAX;
    let mut count = 0i64;
    while count < limit {
        let matched = matcher
            .match_at(position, pattern_start)
            .map_err(|m| pattern_error(rt, span, m))?;
        match matched {
            Some(end) if end != last_end => {
                count += 1;
                match &replacement_text {
                    Some(template) => {
                        expand_replacement(
                            rt,
                            span,
                            &matcher,
                            &subject,
                            template,
                            (position, end),
                            &mut out,
                        )?;
                    }
                    None => {
                        let captures = matcher
                            .captures(position, end, true)
                            .map_err(|m| pattern_error(rt, span, m))?;
                        let values: Vec<Value> = captures
                            .into_iter()
                            .map(|c| capture_value(&subject, c))
                            .collect();
                        let result = match &replacement {
                            Value::Table(t) => t.borrow().get(&values[0]),
                            callee => rt.call_from_library(callee, &values, span)?.first(),
                        };
                        if !result.truthy() {
                            out.extend_from_slice(&subject[position..end]);
                        } else {
                            match ops::string_bytes(&result) {
                                Some(bytes) => out.extend_from_slice(&bytes),
                                None => {
                                    return Err(rt.error(
                                        span,
                                        format!(
                                            "invalid replacement value (a {})",
                                            result.type_name()
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
                position = end;
                last_end = end;
            }
            _ => {
                if position < subject.len() {
                    out.push(subject[position]);
                    position += 1;
                } else {
                    break;
                }
            }
        }
        if anchored {
            break;
        }
    }
    if position < subject.len() {
        out.extend_from_slice(&subject[position..]);
    }
    Ok(Multi::Many(vec![text(out), Value::Int(count)]))
}

// ----- format -----------------------------------------------------------

struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alternate: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

fn pad(spec: &Spec, sign: &str, body: String, numeric: bool) -> Vec<u8> {
    let length = sign.len() + body.len();
    let mut out = Vec::with_capacity(spec.width.max(length));
    if length >= spec.width {
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(body.as_bytes());
    } else if spec.left {
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(body.as_bytes());
        out.resize(spec.width, b' ');
    } else if spec.zero && numeric {
        out.extend_from_slice(sign.as_bytes());
        out.resize(spec.width - body.len(), b'0');
        out.extend_from_slice(body.as_bytes());
    } else {
        out.resize(spec.width - length, b' ');
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(body.as_bytes());
    }
    out
}

fn sign_of(spec: &Spec, negative: bool) -> &'static str {
    if negative {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    }
}

fn apply_precision(digits: String, precision: Option<usize>) -> String {
    match precision {
        Some(precision) if digits.len() < precision => {
            format!("{}{}", "0".repeat(precision - digits.len()), digits)
        }
        Some(0) if digits == "0" => String::new(),
        _ => digits,
    }
}

fn hex_float(f: f64, upper: bool) -> String {
    let text = if f.is_nan() {
        "nan".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "inf" } else { "-inf" }.to_string()
    } else {
        let bits = f.to_bits();
        let sign = if bits >> 63 == 1 { "-" } else { "" };
        let exponent = ((bits >> 52) & 0x7ff) as i64;
        let mantissa = bits & ((1u64 << 52) - 1);
        if exponent == 0 && mantissa == 0 {
            format!("{sign}0x0p+0")
        } else {
            let (lead, exponent) = if exponent == 0 {
                (0, -1022)
            } else {
                (1, exponent - 1023)
            };
            let digits = format!("{mantissa:013x}");
            let digits = digits.trim_end_matches('0');
            let point = if digits.is_empty() { "" } else { "." };
            format!(
                "{sign}0x{lead}{point}{digits}p{}{}",
                if exponent < 0 { '-' } else { '+' },
                exponent.abs()
            )
        }
    };
    if upper { text.to_uppercase() } else { text }
}

fn quote(rt: &Rt, span: u32, value: &Value, out: &mut Vec<u8>) -> Result<(), Fault> {
    match value {
        Value::Str(s) => {
            let bytes = s.as_bytes();
            out.push(b'"');
            for (i, &b) in bytes.iter().enumerate() {
                match b {
                    b'"' | b'\\' => {
                        out.push(b'\\');
                        out.push(b);
                    }
                    b'\n' => out.extend_from_slice(b"\\\n"),
                    b if b.is_ascii_control() => {
                        let next_is_digit = bytes.get(i + 1).is_some_and(|n| n.is_ascii_digit());
                        if next_is_digit {
                            out.extend_from_slice(format!("\\{b:03}").as_bytes());
                        } else {
                            out.extend_from_slice(format!("\\{b}").as_bytes());
                        }
                    }
                    b => out.push(b),
                }
            }
            out.push(b'"');
        }
        Value::Int(i) => {
            if *i == i64::MIN {
                out.extend_from_slice(b"0x8000000000000000");
            } else {
                out.extend_from_slice(i.to_string().as_bytes());
            }
        }
        Value::Float(f) => {
            let text = if f.is_nan() {
                "(0/0)".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 { "1e9999" } else { "-1e9999" }.to_string()
            } else if let Some(i) = crate::table::float_to_int_exact(*f) {
                format!("{i}.0")
            } else {
                hex_float(*f, false)
            };
            out.extend_from_slice(text.as_bytes());
        }
        Value::Nil | Value::Bool(_) => out.extend_from_slice(&ops::display(value)),
        _ => return Err(rt.error(span, "bad argument to 'format' (value has no literal form)")),
    }
    Ok(())
}

pub fn string_format(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let format = check_str(rt, span, args, 0, "format")?;
    let mut out = Vec::with_capacity(format.len() + 16);
    let mut next_arg = 1usize;
    let mut i = 0;
    while i < format.len() {
        let b = format[i];
        i += 1;
        if b != b'%' {
            out.push(b);
            continue;
        }
        if format.get(i) == Some(&b'%') {
            out.push(b'%');
            i += 1;
            continue;
        }
        let mut spec = Spec {
            left: false,
            plus: false,
            space: false,
            alternate: false,
            zero: false,
            width: 0,
            precision: None,
        };
        while let Some(flag) = format.get(i) {
            match flag {
                b'-' => spec.left = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.alternate = true,
                b'0' => spec.zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut digits = 0;
        while let Some(d @ b'0'..=b'9') = format.get(i) {
            spec.width = spec.width * 10 + (d - b'0') as usize;
            digits += 1;
            i += 1;
        }
        if digits > 2 {
            return Err(rt.error(span, "invalid format string to 'format'"));
        }
        if format.get(i) == Some(&b'.') {
            i += 1;
            let mut precision = 0;
            let mut digits = 0;
            while let Some(d @ b'0'..=b'9') = format.get(i) {
                precision = precision * 10 + (d - b'0') as usize;
                digits += 1;
                i += 1;
            }
            if digits > 2 {
                return Err(rt.error(span, "invalid format string to 'format'"));
            }
            spec.precision = Some(precision);
        }
        let Some(&conversion) = format.get(i) else {
            return Err(rt.error(span, "invalid conversion '%' to 'format'"));
        };
        i += 1;
        let index = next_arg;
        next_arg += 1;
        if conversion != b'%' && index >= args.len() {
            return Err(arg_error(rt, span, index, "format", "no value"));
        }
        match conversion {
            b'd' | b'i' => {
                let value = check_int(rt, span, args, index, "format")?;
                let digits = apply_precision(value.unsigned_abs().to_string(), spec.precision);
                let numeric = spec.precision.is_none();
                out.extend_from_slice(&pad(&spec, sign_of(&spec, value < 0), digits, numeric));
            }
            b'u' => {
                let value = check_int(rt, span, args, index, "format")?;
                let digits = apply_precision((value as u64).to_string(), spec.precision);
                out.extend_from_slice(&pad(&spec, "", digits, spec.precision.is_none()));
            }
            b'o' | b'x' | b'X' => {
                let value = check_int(rt, span, args, index, "format")? as u64;
                let digits = match conversion {
                    b'o' => format!("{value:o}"),
                    b'x' => format!("{value:x}"),
                    _ => format!("{value:X}"),
                };
                let digits = apply_precision(digits, spec.precision);
                let prefix = match conversion {
                    b'x' if spec.alternate && value != 0 => "0x",
                    b'X' if spec.alternate && value != 0 => "0X",
                    b'o' if spec.alternate && !digits.starts_with('0') => "0",
                    _ => "",
                };
                out.extend_from_slice(&pad(&spec, prefix, digits, spec.precision.is_none()));
            }
            b'c' => {
                let value = check_int(rt, span, args, index, "format")?;
                let body = [value as u8];
                let width = spec.width.max(1);
                if spec.left {
                    out.extend_from_slice(&body);
                    out.resize(out.len() + width - 1, b' ');
                } else {
                    out.resize(out.len() + width - 1, b' ');
                    out.extend_from_slice(&body);
                }
            }
            b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b'a' | b'A' => {
                let value = super::check_num(rt, span, args, index, "format")?;
                let magnitude = value.abs();
                let precision = spec.precision.unwrap_or(6);
                let body = match conversion {
                    b'e' => num::format_e(magnitude, precision, false),
                    b'E' => num::format_e(magnitude, precision, true),
                    b'f' | b'F' => num::format_f(magnitude, precision),
                    b'g' => num::format_g(magnitude, precision, spec.alternate),
                    b'G' => num::format_g(magnitude, precision, spec.alternate).to_uppercase(),
                    b'a' => hex_float(magnitude, false),
                    _ => hex_float(magnitude, true),
                };
                let negative = value.is_sign_negative() && !value.is_nan();
                out.extend_from_slice(&pad(
                    &spec,
                    sign_of(&spec, negative),
                    body,
                    value.is_finite(),
                ));
            }
            b's' => {
                let mut body = ops::display(&arg(args, index));
                if let Some(precision) = spec.precision {
                    body.truncate(precision);
                }
                if body.len() >= spec.width {
                    out.extend_from_slice(&body);
                } else if spec.left {
                    out.extend_from_slice(&body);
                    out.resize(out.len() + spec.width - body.len(), b' ');
                } else {
                    out.resize(out.len() + spec.width - body.len(), b' ');
                    out.extend_from_slice(&body);
                }
            }
            b'q' => quote(rt, span, &arg(args, index), &mut out)?,
            other => {
                return Err(rt.error(
                    span,
                    format!("invalid conversion '%{}' to 'format'", other as char),
                ));
            }
        }
    }
    Ok(text(out).into())
}
