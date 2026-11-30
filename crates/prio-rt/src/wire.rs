//! The value encoding of the host protocol: JSON, with fixed rules for the
//! values JSON cannot express directly.
//!
//! | Prio value | JSON |
//! | --- | --- |
//! | `nil` | `null` |
//! | boolean | `true`, `false` |
//! | integer | number without fraction or exponent |
//! | float | number with a fraction or an exponent; must be finite |
//! | string | string; must be valid UTF-8 |
//! | table used as a list | array; missing positions are `null` |
//! | table used as a record | object, keys in insertion order |
//! | host handle | `{"$prio":"handle","class":…,"id":…}` |
//!
//! A table with no entries encodes as `[]`. A function, a non-finite float, a
//! string that is not UTF-8 and a table that is both list and record have no
//! encoding: sending one is an error at the boundary.

use crate::table::Table;
use crate::value::{Str, Value};

const MAX_DEPTH: usize = 128;
/// A sparse list may be at most this many times longer than its entry count.
const SPARSE_FACTOR: i64 = 4;
const SPARSE_SLACK: i64 = 64;

/// Appends the JSON form of text.
pub fn encode_text(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends the JSON form of a byte string, which must be valid UTF-8.
pub fn encode_str(bytes: &[u8], out: &mut String) -> Result<(), String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            encode_text(text, out);
            Ok(())
        }
        Err(_) => Err("string is not valid UTF-8".to_string()),
    }
}

/// Appends the JSON form of a value.
pub fn encode(value: &Value, out: &mut String) -> Result<(), String> {
    encode_at(value, out, 0)
}

fn encode_at(value: &Value, out: &mut String, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("value is nested too deeply (is a table part of itself?)".to_string());
    }
    match value {
        Value::Nil => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Float(f) => {
            if !f.is_finite() {
                return Err("a non-finite number has no encoding".to_string());
            }
            out.push_str(&format!("{f:?}"));
        }
        Value::Str(s) => encode_str(s.as_bytes(), out)?,
        Value::Table(t) => encode_table(&t.borrow(), out, depth)?,
        Value::Func(_) => return Err("a function has no encoding".to_string()),
        Value::Handle(h) => {
            out.push_str("{\"$prio\":\"handle\",\"class\":");
            encode_text(&h.class, out);
            out.push_str(&format!(",\"id\":{}}}", h.id));
        }
    }
    Ok(())
}

fn encode_table(table: &Table, out: &mut String, depth: usize) -> Result<(), String> {
    if table.hash_len() == 0 {
        out.push('[');
        for (i, item) in table.seq().iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            encode_at(item, out, depth + 1)?;
        }
        out.push(']');
        return Ok(());
    }
    let all_strings = table
        .hash_entries()
        .all(|(k, _)| matches!(k, Value::Str(_)));
    if all_strings && table.seq_len() == 0 {
        out.push('{');
        for (i, (key, item)) in table.hash_entries().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if let Value::Str(key) = key {
                if key.as_bytes() == b"$prio" {
                    return Err("the key '$prio' is reserved".to_string());
                }
                encode_str(key.as_bytes(), out).map_err(|e| format!("record key: {e}"))?;
            }
            out.push(':');
            encode_at(item, out, depth + 1)?;
        }
        out.push('}');
        return Ok(());
    }
    let mut max = table.seq_len() as i64;
    for (key, _) in table.hash_entries() {
        match key {
            Value::Int(i) if *i > 0 => max = max.max(*i),
            _ => {
                return Err("a table that is both a list and a record has no encoding".to_string());
            }
        }
    }
    let count = (table.seq_len() + table.hash_len()) as i64;
    if max
        > count
            .saturating_mul(SPARSE_FACTOR)
            .saturating_add(SPARSE_SLACK)
    {
        return Err("list is too sparse to encode".to_string());
    }
    out.push('[');
    for i in 1..=max {
        if i > 1 {
            out.push(',');
        }
        encode_at(&table.get_int(i), out, depth + 1)?;
    }
    out.push(']');
    Ok(())
}

/// Parses one JSON value. Trailing whitespace is allowed, anything else is an
/// error.
pub fn decode(bytes: &[u8]) -> Result<Value, String> {
    decode_message(bytes).map(|(value, _)| value)
}

/// Parses a message of the host protocol: a JSON object. Also returns how
/// many elements its `values` array has, when it has one.
///
/// A table cannot say that: a list that ends in `null` is the same table as
/// the list without it. For the values a host function returns, the count
/// matters, because returning `nil` and returning nothing are different.
pub fn decode_message(bytes: &[u8]) -> Result<(Value, Option<usize>), String> {
    let mut parser = Parser {
        bytes,
        pos: 0,
        last_array: 0,
        values: None,
    };
    parser.skip_ws();
    let value = parser.value(0)?;
    parser.skip_ws();
    if parser.pos != bytes.len() {
        return Err(format!("unexpected data at byte {}", parser.pos));
    }
    Ok((value, parser.values))
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// How many elements the array that was read last has.
    last_array: usize,
    /// How many elements the `values` array of the outermost object has.
    values: Option<usize>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.peek() {
            self.pos += 1;
        }
    }

    fn fail<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{} at byte {}", what, self.pos))
    }

    fn expect(&mut self, literal: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            self.fail("unexpected token")
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return self.fail("value is nested too deeply");
        }
        match self.peek() {
            Some(b'n') => self.expect(b"null").map(|_| Value::Nil),
            Some(b't') => self.expect(b"true").map(|_| Value::Bool(true)),
            Some(b'f') => self.expect(b"false").map(|_| Value::Bool(false)),
            Some(b'"') => self.string().map(|s| Value::Str(Str::from_vec(s))),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => self.fail("unexpected character"),
            None => self.fail("unexpected end of input"),
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while let Some(b'0'..=b'9') = self.peek() {
                    self.pos += 1;
                }
            }
            _ => return self.fail("malformed number"),
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.fail("malformed number");
            }
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            float = true;
            self.pos += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.fail("malformed number");
            }
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("");
        if !float && let Ok(i) = text.parse::<i64>() {
            return Ok(Value::Int(i));
        }
        match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Float(f)),
            _ => self.fail("number out of range"),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or("truncated \\u escape")?;
        let text = std::str::from_utf8(digits).map_err(|_| "malformed \\u escape")?;
        let code = u32::from_str_radix(text, 16).map_err(|_| "malformed \\u escape")?;
        self.pos += 4;
        Ok(code)
    }

    fn string(&mut self) -> Result<Vec<u8>, String> {
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return self.fail("unterminated string");
            };
            self.pos += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let Some(escape) = self.peek() else {
                        return self.fail("unterminated string");
                    };
                    self.pos += 1;
                    match escape {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut code = self.hex4()?;
                            if (0xD800..0xDC00).contains(&code) {
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&low) {
                                        return self.fail("unpaired surrogate");
                                    }
                                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                } else {
                                    return self.fail("unpaired surrogate");
                                }
                            } else if (0xDC00..0xE000).contains(&code) {
                                return self.fail("unpaired surrogate");
                            }
                            match char::from_u32(code) {
                                Some(c) => {
                                    let mut buffer = [0u8; 4];
                                    out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
                                }
                                None => return self.fail("invalid code point"),
                            }
                        }
                        _ => return self.fail("unknown escape"),
                    }
                }
                0x00..=0x1f => return self.fail("control character in string"),
                _ => out.push(b),
            }
        }
        if std::str::from_utf8(&out).is_err() {
            return self.fail("string is not valid UTF-8");
        }
        Ok(out)
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        self.pos += 1;
        let mut table = Table::new();
        let mut index = 0i64;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.last_array = 0;
            return Ok(Value::table(table));
        }
        loop {
            self.skip_ws();
            let item = self.value(depth + 1)?;
            index += 1;
            table.set_int(index, item);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return self.fail("expected ',' or ']'"),
            }
        }
        self.last_array = index as usize;
        Ok(Value::table(table))
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        self.pos += 1;
        let mut table = Table::new();
        let mut tagged_handle = false;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::table(table));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return self.fail("expected a key");
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return self.fail("expected ':'");
            }
            self.pos += 1;
            self.skip_ws();
            let is_array = self.peek() == Some(b'[');
            let item = self.value(depth + 1)?;
            if depth == 0 && is_array && key == b"values" {
                self.values = Some(self.last_array);
            }
            if key == b"$prio" {
                match &item {
                    Value::Str(s) if s.as_bytes() == b"handle" => tagged_handle = true,
                    _ => return self.fail("unknown '$prio' tag"),
                }
            } else {
                if !table.get_str(&key).is_nil() {
                    return self.fail("duplicate key");
                }
                table.set_str(&key, item);
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return self.fail("expected ',' or '}'"),
            }
        }
        if tagged_handle {
            let class = match table.get_str(b"class") {
                Value::Str(s) => s.to_lossy(),
                _ => return self.fail("handle without a class"),
            };
            let id = match table.get_str(b"id") {
                Value::Int(i) => i,
                _ => return self.fail("handle without an id"),
            };
            return Ok(Value::handle(&class, id));
        }
        Ok(Value::table(table))
    }
}

/// The elements of a decoded JSON array, with `nil` where the array held
/// `null`. Trailing `null`s are not represented.
pub fn list_items(table: &Table) -> Vec<Value> {
    let mut max = table.seq_len() as i64;
    for (key, _) in table.hash_entries() {
        if let Value::Int(i) = key
            && *i > max
        {
            max = *i;
        }
    }
    (1..=max).map(|i| table.get_int(i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(json: &str) -> String {
        let value = decode(json.as_bytes()).unwrap();
        let mut out = String::new();
        encode(&value, &mut out).unwrap();
        out
    }

    #[test]
    fn scalars_round_trip() {
        for json in [
            "null",
            "true",
            "false",
            "0",
            "-1",
            "9223372036854775807",
            "-9223372036854775808",
            "1.5",
            "-0.0",
            "1e21",
            "\"\"",
            "\"a\\nb\"",
        ] {
            assert_eq!(round_trip(json), json);
        }
    }

    #[test]
    fn integer_and_float_stay_distinct() {
        assert!(matches!(decode(b"1").unwrap(), Value::Int(1)));
        assert!(matches!(decode(b"1.0").unwrap(), Value::Float(_)));
        assert!(matches!(decode(b"1e0").unwrap(), Value::Float(_)));
        assert_eq!(round_trip("1.0"), "1.0");
        // An integer too large for 64 bits arrives as a float.
        assert!(matches!(
            decode(b"18446744073709551616").unwrap(),
            Value::Float(_)
        ));
    }

    #[test]
    fn lists_keep_positions_of_null() {
        assert_eq!(round_trip("[1,null,3]"), "[1,null,3]");
        let value = decode(b"[1,null,3]").unwrap();
        let Value::Table(t) = value else { panic!() };
        assert_eq!(t.borrow().seq_len(), 1);
        assert_eq!(list_items(&t.borrow()).len(), 3);
    }

    #[test]
    fn records_keep_key_order_and_drop_null_fields() {
        assert_eq!(round_trip("{\"b\":1,\"a\":2}"), "{\"b\":1,\"a\":2}");
        assert_eq!(round_trip("{\"b\":null,\"a\":2}"), "{\"a\":2}");
        assert_eq!(round_trip("{}"), "[]");
    }

    #[test]
    fn strings_decode_escapes_and_surrogates() {
        let value = decode(b"\"\\u00e9\\ud83d\\ude00\\t\"").unwrap();
        let Value::Str(s) = value else { panic!() };
        assert_eq!(s.as_utf8().unwrap(), "é😀\t");
        assert!(decode(b"\"\\ud83d\"").is_err());
        assert!(decode(b"\"\x01\"").is_err());
    }

    #[test]
    fn handles_round_trip() {
        let json = "{\"$prio\":\"handle\",\"class\":\"db.conn\",\"id\":3}";
        assert_eq!(round_trip(json), json);
    }

    #[test]
    fn values_without_an_encoding_are_errors() {
        let mut out = String::new();
        assert!(encode(&Value::Float(f64::NAN), &mut out).is_err());
        assert!(encode(&Value::bytes(&[0xff]), &mut out).is_err());
        assert!(
            encode(
                &Value::func("f", |_, _| Ok(crate::value::Multi::Zero)),
                &mut out
            )
            .is_err()
        );
        let mut mixed = Table::new();
        mixed.push(Value::Int(1));
        mixed.set_str(b"k", Value::Int(2));
        assert!(encode(&Value::table(mixed), &mut out).is_err());
        let mut reserved = Table::new();
        reserved.set_str(b"$prio", Value::Int(1));
        assert!(encode(&Value::table(reserved), &mut out).is_err());
    }

    #[test]
    fn malformed_input_is_rejected() {
        for json in [
            "",
            "[1,]",
            "{\"a\":1,\"a\":2}",
            "01",
            "1.",
            "nul",
            "[1] x",
            "{\"a\"}",
        ] {
            assert!(decode(json.as_bytes()).is_err(), "{json}");
        }
    }
}

#[cfg(test)]
mod message_tests {
    use super::*;

    #[test]
    fn a_message_says_how_many_values_it_carries() {
        let count = |json: &str| decode_message(json.as_bytes()).unwrap().1;
        assert_eq!(count(r#"{"ok":true,"values":[]}"#), Some(0));
        assert_eq!(count(r#"{"ok":true,"values":[null]}"#), Some(1));
        assert_eq!(count(r#"{"ok":true,"values":[1,null,null]}"#), Some(3));
        // Arrays inside the values do not change the count of the values.
        assert_eq!(
            count(r#"{"ok":true,"values":[[1,2,3],{"values":[1,2]},[]]}"#),
            Some(3)
        );
        assert_eq!(count(r#"{"values":[[1,2,3,4]],"ok":true}"#), Some(1));
        // Only the `values` of the message itself count.
        assert_eq!(count(r#"{"ok":false,"error":{"values":[1,2]}}"#), None);
        assert_eq!(count(r#"{"ok":true,"values":"not a list"}"#), None);
        assert_eq!(count("[1,2]"), None);
    }
}
