//! Values between Prio and PostgreSQL.
//!
//! A parameter is converted to the type the server reports for it, and a
//! result value according to the type of its column, as the table in the
//! host interface specification says. Nothing is guessed: a value that does
//! not fit its type is refused, and a type that has no Prio form is named.
//!
//! | PostgreSQL | From Prio | To Prio |
//! | --- | --- | --- |
//! | `boolean` | boolean | boolean |
//! | `smallint`, `integer`, `bigint` | integer in range | integer |
//! | `real`, `double precision` | integer or float | float |
//! | `numeric` | integer, or a string holding a decimal | string |
//! | `text`, `varchar`, `name` | string | string |
//! | `json`, `jsonb` | any value | the value |
//! | `timestamptz` | RFC 3339 string | RFC 3339 string in UTC |
//! | `timestamp` | `YYYY-MM-DDTHH:MM:SS[.ffffff]` | the same form |
//! | `date` | `YYYY-MM-DD` | `YYYY-MM-DD` |
//! | `uuid` | string | string |
//! | arrays of the above | list | list |
//! | `NULL` | `nil` | absent |

use std::error::Error;

use bytes::BytesMut;
use postgres::types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use postgres::{Column, Row};
use serde_json::{Map, Number, Value as Json};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};
use uuid::Uuid;

use super::numeric;
use crate::error::HostError;

/// The key that marks a host handle at the boundary. A record with this key
/// has no encoding, so data may not hold it.
const RESERVED_KEY: &str = "$prio";

/// How deeply a JSON value may be nested, in either direction. The host
/// protocol has a limit of its own; this one is below it wherever the value
/// stands in a message, so that a value the database holds can be read back.
const MAX_JSON_DEPTH: usize = 100;

/// The years the timestamp and date forms can write.
const YEARS: std::ops::RangeInclusive<i32> = 1..=9999;

type Wire<T> = Result<T, Box<dyn Error + Sync + Send>>;

/// A PostgreSQL type that has a Prio form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scalar {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Numeric,
    Text,
    Json,
    Timestamptz,
    Timestamp,
    Date,
    Uuid,
}

fn scalar(ty: &Type) -> Option<Scalar> {
    Some(match *ty {
        Type::BOOL => Scalar::Bool,
        Type::INT2 => Scalar::Int2,
        Type::INT4 => Scalar::Int4,
        Type::INT8 => Scalar::Int8,
        Type::FLOAT4 => Scalar::Float4,
        Type::FLOAT8 => Scalar::Float8,
        Type::NUMERIC => Scalar::Numeric,
        Type::TEXT | Type::VARCHAR | Type::NAME => Scalar::Text,
        Type::JSON | Type::JSONB => Scalar::Json,
        Type::TIMESTAMPTZ => Scalar::Timestamptz,
        Type::TIMESTAMP => Scalar::Timestamp,
        Type::DATE => Scalar::Date,
        Type::UUID => Scalar::Uuid,
        _ => return None,
    })
}

/// The element type of a one-dimensional array type whose elements have a
/// Prio form.
fn list_of(ty: &Type) -> Option<(&Type, Scalar)> {
    // `int2vector` and `oidvector` look like arrays to the client library.
    // They are not array types and are not listed in the specification.
    if *ty == Type::INT2_VECTOR || *ty == Type::OID_VECTOR {
        return None;
    }
    match ty.kind() {
        Kind::Array(element) => scalar(element).map(|scalar| (element, scalar)),
        _ => None,
    }
}

/// Whether values of a type can cross the boundary at all.
fn supported(ty: &Type) -> bool {
    scalar(ty).is_some() || list_of(ty).is_some()
}

/// The name of a type as SQL writes it.
pub fn type_name(ty: &Type) -> String {
    let name = match *ty {
        Type::BOOL => "boolean",
        Type::INT2 => "smallint",
        Type::INT4 => "integer",
        Type::INT8 => "bigint",
        Type::FLOAT4 => "real",
        Type::FLOAT8 => "double precision",
        Type::TIMESTAMPTZ => "timestamptz",
        Type::BPCHAR => "character",
        _ => match ty.kind() {
            Kind::Array(element) if *ty != Type::INT2_VECTOR && *ty != Type::OID_VECTOR => {
                return format!("{}[]", type_name(element));
            }
            _ => ty.name(),
        },
    };
    name.to_string()
}

/// Text for an error message: a long value is cut short.
fn shown(text: &str) -> String {
    const LIMIT: usize = 48;
    if text.chars().count() <= LIMIT {
        format!("{text:?}")
    } else {
        let head: String = text.chars().take(LIMIT).collect();
        format!("{head:?}…")
    }
}

fn is_handle(fields: &Map<String, Json>) -> bool {
    fields.contains_key(RESERVED_KEY)
}

/// What a value is, for an error message.
fn describe(value: &Json) -> String {
    match value {
        Json::Null => "nil".to_string(),
        Json::Bool(_) => "a boolean".to_string(),
        Json::Number(number) if number.is_f64() => format!("the float {number}"),
        Json::Number(number) => format!("the integer {number}"),
        Json::String(text) => format!("the string {}", shown(text)),
        Json::Array(_) => "a list".to_string(),
        Json::Object(fields) if is_handle(fields) => "a host handle".to_string(),
        Json::Object(_) => "a record".to_string(),
    }
}

// ----- timestamps and dates -------------------------------------------------

/// Why a text is not the date or time it should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeProblem {
    /// Not in the form at all.
    Form,
    /// In the form, but no such day or time of day exists.
    Calendar,
    /// A fraction of a second finer than a microsecond.
    TooFine,
    /// Outside the years the forms can write.
    Range,
}

impl TimeProblem {
    fn note(self) -> &'static str {
        match self {
            TimeProblem::Form => "",
            TimeProblem::Calendar => "there is no such date or time of day",
            TimeProblem::TooFine => {
                "PostgreSQL keeps microseconds, and a finer fraction is not rounded for you"
            }
            TimeProblem::Range => "the years 0001 to 9999 can be written",
        }
    }
}

/// A fixed number of decimal digits.
fn digits(bytes: Option<&[u8]>) -> Result<u32, TimeProblem> {
    let bytes = bytes.ok_or(TimeProblem::Form)?;
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(TimeProblem::Form);
    }
    Ok(bytes
        .iter()
        .fold(0, |value, byte| value * 10 + u32::from(byte - b'0')))
}

fn separator(bytes: &[u8], at: usize, expected: u8) -> Result<(), TimeProblem> {
    if bytes.get(at) == Some(&expected) {
        Ok(())
    } else {
        Err(TimeProblem::Form)
    }
}

/// `YYYY-MM-DD` at the start of a text, and what follows it.
fn date_prefix(text: &str) -> Result<(Date, &str), TimeProblem> {
    let bytes = text.as_bytes();
    let year = digits(bytes.get(0..4))?;
    separator(bytes, 4, b'-')?;
    let month = digits(bytes.get(5..7))?;
    separator(bytes, 7, b'-')?;
    let day = digits(bytes.get(8..10))?;
    if year == 0 {
        return Err(TimeProblem::Range);
    }
    let month = Month::try_from(month as u8).map_err(|_| TimeProblem::Calendar)?;
    let date = Date::from_calendar_date(year as i32, month, day as u8)
        .map_err(|_| TimeProblem::Calendar)?;
    // The ten bytes read are ASCII, so the rest starts at a character.
    Ok((date, &text[10..]))
}

/// `HH:MM:SS[.fraction]` at the start of a text, and what follows it.
fn time_prefix(text: &str) -> Result<(Time, &str), TimeProblem> {
    let bytes = text.as_bytes();
    let hour = digits(bytes.get(0..2))?;
    separator(bytes, 2, b':')?;
    let minute = digits(bytes.get(3..5))?;
    separator(bytes, 5, b':')?;
    let second = digits(bytes.get(6..8))?;
    let mut rest = &text[8..];
    let mut microsecond = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let length = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if length == 0 {
            return Err(TimeProblem::Form);
        }
        let (fraction, after) = fraction.split_at(length);
        if fraction.bytes().skip(6).any(|digit| digit != b'0') {
            return Err(TimeProblem::TooFine);
        }
        microsecond = fraction
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(6)
            .fold(0, |value, digit| value * 10 + u32::from(digit - b'0'));
        rest = after;
    }
    let time = Time::from_hms_micro(hour as u8, minute as u8, second as u8, microsecond)
        .map_err(|_| TimeProblem::Calendar)?;
    Ok((time, rest))
}

/// `Z` or `±HH:MM`.
fn offset(text: &str) -> Result<UtcOffset, TimeProblem> {
    if text == "Z" {
        return Ok(UtcOffset::UTC);
    }
    let bytes = text.as_bytes();
    let sign = match bytes.first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return Err(TimeProblem::Form),
    };
    if bytes.len() != 6 {
        return Err(TimeProblem::Form);
    }
    let hours = digits(bytes.get(1..3))?;
    separator(bytes, 3, b':')?;
    let minutes = digits(bytes.get(4..6))?;
    if hours > 23 || minutes > 59 {
        return Err(TimeProblem::Calendar);
    }
    UtcOffset::from_hms(sign * hours as i8, sign * minutes as i8, 0)
        .map_err(|_| TimeProblem::Calendar)
}

fn parse_date(text: &str) -> Result<Date, TimeProblem> {
    match date_prefix(text)? {
        (date, "") => Ok(date),
        _ => Err(TimeProblem::Form),
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.ffffff]`, with nothing after it.
fn parse_timestamp(text: &str) -> Result<PrimitiveDateTime, TimeProblem> {
    let (date, rest) = date_prefix(text)?;
    let rest = rest.strip_prefix('T').ok_or(TimeProblem::Form)?;
    match time_prefix(rest)? {
        (time, "") => Ok(PrimitiveDateTime::new(date, time)),
        _ => Err(TimeProblem::Form),
    }
}

/// An RFC 3339 timestamp, as the instant in UTC.
fn parse_timestamptz(text: &str) -> Result<OffsetDateTime, TimeProblem> {
    let (date, rest) = date_prefix(text)?;
    let rest = rest.strip_prefix('T').ok_or(TimeProblem::Form)?;
    let (time, rest) = time_prefix(rest)?;
    let offset = offset(rest)?;
    let instant = PrimitiveDateTime::new(date, time)
        .assume_offset(offset)
        .checked_to_offset(UtcOffset::UTC)
        .ok_or(TimeProblem::Range)?;
    if !YEARS.contains(&instant.year()) {
        return Err(TimeProblem::Range);
    }
    Ok(instant)
}

fn date_text(date: Date) -> Result<String, String> {
    if !YEARS.contains(&date.year()) {
        return Err("it is outside the years 0001 to 9999".to_string());
    }
    Ok(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    ))
}

/// `YYYY-MM-DDTHH:MM:SS`, followed by six digits of fraction unless the
/// fraction is zero.
fn timestamp_text(date: Date, time: Time) -> Result<String, String> {
    let mut text = date_text(date)?;
    text.push_str(&format!(
        "T{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    ));
    if time.microsecond() != 0 {
        text.push_str(&format!(".{:06}", time.microsecond()));
    }
    Ok(text)
}

// ----- JSON ------------------------------------------------------------------

/// Whether a JSON value can cross the boundary as data, and so be stored as
/// `json` or `jsonb` and read back: no record in it has the reserved key,
/// and it is not nested beyond the limit. The error says why not.
pub fn check_data(value: &Json) -> Result<(), String> {
    check_json(value, 0)
}

/// Whether a JSON value can cross the boundary as data: no record in it has
/// the reserved key, and it is not nested beyond the limit.
fn check_json(value: &Json, depth: usize) -> Result<(), String> {
    if depth > MAX_JSON_DEPTH {
        return Err(format!(
            "it is nested more than {MAX_JSON_DEPTH} levels deep"
        ));
    }
    match value {
        Json::Array(items) => items
            .iter()
            .try_for_each(|item| check_json(item, depth + 1)),
        Json::Object(fields) => {
            if is_handle(fields) {
                return Err(format!(
                    "a record in it has the key '{RESERVED_KEY}', which is reserved for host handles"
                ));
            }
            fields
                .values()
                .try_for_each(|item| check_json(item, depth + 1))
        }
        _ => Ok(()),
    }
}

// ----- parameters ------------------------------------------------------------

/// A parameter converted for the type the server expects.
#[derive(Debug, Clone, PartialEq)]
pub struct Param(Sent);

#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    /// The wire form of a `numeric`.
    Numeric(Vec<u8>),
    Text(String),
    Json(Json),
    Timestamptz(OffsetDateTime),
    Timestamp(PrimitiveDateTime),
    Date(Date),
    Uuid(Uuid),
    List(Vec<Param>),
}

impl Param {
    /// SQL `NULL`, whatever the type.
    pub const NULL: Param = Param(Sent::Null);
}

impl ToSql for Param {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Wire<IsNull> {
        match &self.0 {
            Sent::Null => Ok(IsNull::Yes),
            Sent::Bool(value) => value.to_sql(ty, out),
            Sent::Int2(value) => value.to_sql(ty, out),
            Sent::Int4(value) => value.to_sql(ty, out),
            Sent::Int8(value) => value.to_sql(ty, out),
            Sent::Float4(value) => value.to_sql(ty, out),
            Sent::Float8(value) => value.to_sql(ty, out),
            Sent::Numeric(raw) => {
                out.extend_from_slice(raw);
                Ok(IsNull::No)
            }
            Sent::Text(value) => value.as_str().to_sql(ty, out),
            Sent::Json(value) => value.to_sql(ty, out),
            Sent::Timestamptz(value) => value.to_sql(ty, out),
            Sent::Timestamp(value) => value.to_sql(ty, out),
            Sent::Date(value) => value.to_sql(ty, out),
            Sent::Uuid(value) => value.to_sql(ty, out),
            Sent::List(items) => match ty.kind() {
                Kind::Array(_) => items.to_sql(ty, out),
                _ => Err(format!("a list was converted for the type {}", type_name(ty)).into()),
            },
        }
    }

    /// The conversion chose the form for the type already.
    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// What a value must be to become a parameter of a type.
fn expected(scalar: Scalar) -> &'static str {
    match scalar {
        Scalar::Bool => "a boolean",
        Scalar::Int2 => "an integer from -32768 to 32767",
        Scalar::Int4 => "an integer from -2147483648 to 2147483647",
        Scalar::Int8 => "an integer",
        Scalar::Float4 | Scalar::Float8 => "a number",
        Scalar::Numeric => "an integer, or a string holding a decimal such as \"12.50\"",
        Scalar::Text => "a string",
        Scalar::Json => "a value without host handles",
        Scalar::Timestamptz => {
            "a string holding an RFC 3339 timestamp such as \"2026-01-02T03:04:05Z\""
        }
        Scalar::Timestamp => {
            "a string holding a timestamp without a zone such as \"2026-01-02T03:04:05\""
        }
        Scalar::Date => "a string holding a date such as \"2026-01-02\"",
        Scalar::Uuid => "a string holding a UUID in the form xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx",
    }
}

/// Converts one value that is not `null`. The error is a note that says more
/// than "it is not what the type takes", or nothing.
fn send(scalar: Scalar, value: &Json) -> Result<Sent, String> {
    let unfit = || Err(String::new());
    let integer = |low: i64, high: i64| -> Result<i64, String> {
        match value {
            Json::Number(number) => match number.as_i64() {
                Some(integer) if (low..=high).contains(&integer) => Ok(integer),
                _ => Err(String::new()),
            },
            _ => Err(String::new()),
        }
    };
    let time = |problem: TimeProblem| problem.note().to_string();
    match (scalar, value) {
        (Scalar::Bool, Json::Bool(value)) => Ok(Sent::Bool(*value)),
        (Scalar::Int2, _) => {
            integer(i16::MIN.into(), i16::MAX.into()).map(|value| Sent::Int2(value as i16))
        }
        (Scalar::Int4, _) => {
            integer(i32::MIN.into(), i32::MAX.into()).map(|value| Sent::Int4(value as i32))
        }
        (Scalar::Int8, _) => integer(i64::MIN, i64::MAX).map(Sent::Int8),
        (Scalar::Float8, Json::Number(number)) => match number.as_f64() {
            Some(float) => Ok(Sent::Float8(float)),
            None => unfit(),
        },
        (Scalar::Float4, Json::Number(number)) => {
            let Some(wide) = number.as_f64() else {
                return unfit();
            };
            let narrow = wide as f32;
            // PostgreSQL refuses these conversions too, rather than store an
            // infinity or a zero that was not sent.
            if narrow.is_infinite() || (narrow == 0.0 && wide != 0.0) {
                return Err("it is outside the range of real".to_string());
            }
            Ok(Sent::Float4(narrow))
        }
        (Scalar::Numeric, Json::Number(number)) if !number.is_f64() => {
            numeric::from_text(&number.to_string()).map(Sent::Numeric)
        }
        (Scalar::Numeric, Json::Number(_)) => {
            Err("a float is not an exact decimal; send the digits as a string".to_string())
        }
        (Scalar::Numeric, Json::String(text)) => numeric::from_text(text).map(Sent::Numeric),
        (Scalar::Text, Json::String(text)) => {
            if text.contains('\0') {
                return Err("PostgreSQL text cannot hold a zero byte".to_string());
            }
            Ok(Sent::Text(text.clone()))
        }
        (Scalar::Json, value) => {
            check_json(value, 0)?;
            Ok(Sent::Json(value.clone()))
        }
        (Scalar::Timestamptz, Json::String(text)) => {
            parse_timestamptz(text).map(Sent::Timestamptz).map_err(time)
        }
        (Scalar::Timestamp, Json::String(text)) => {
            parse_timestamp(text).map(Sent::Timestamp).map_err(time)
        }
        (Scalar::Date, Json::String(text)) => parse_date(text).map(Sent::Date).map_err(time),
        (Scalar::Uuid, Json::String(text)) => {
            // Only the canonical form, in either case: it is the one that
            // comes back.
            match Uuid::try_parse(text) {
                Ok(uuid) if text.len() == 36 => Ok(Sent::Uuid(uuid)),
                _ => unfit(),
            }
        }
        _ => unfit(),
    }
}

fn bad_parameter(position: usize, ty: &Type, message: String) -> HostError {
    HostError::new("db.bad_parameter", message)
        .with("position", position)
        .with("type", type_name(ty))
}

fn refusal(what: &str, ty: &Type, scalar: Scalar, value: &Json, note: &str) -> String {
    let mut message = format!(
        "{what} ({}) must be {}, not {}",
        type_name(ty),
        expected(scalar),
        describe(value)
    );
    if !note.is_empty() {
        message.push_str(": ");
        message.push_str(note);
    }
    message
}

/// Converts a value to the type the server reports for a parameter.
/// `position` counts from 1, as `$1` does. `null` is SQL `NULL` for every
/// type.
pub fn to_param(value: &Json, ty: &Type, position: usize) -> Result<Param, HostError> {
    if value.is_null() {
        return Ok(Param::NULL);
    }
    let what = format!("parameter {position}");
    if let Some(scalar) = scalar(ty) {
        return send(scalar, value)
            .map(Param)
            .map_err(|note| bad_parameter(position, ty, refusal(&what, ty, scalar, value, &note)));
    }
    let Some((element, scalar)) = list_of(ty) else {
        return Err(bad_parameter(
            position,
            ty,
            format!(
                "{what} has the type {name}, which has no Prio form; let the server convert it, for example with ${position}::text::{name}",
                name = type_name(ty)
            ),
        ));
    };
    let items: &[Json] = match value {
        Json::Array(items) => items,
        // An empty table has no shape of its own.
        Json::Object(fields) if fields.is_empty() => &[],
        _ => {
            return Err(bad_parameter(
                position,
                ty,
                format!(
                    "{what} ({}) must be a list, not {}",
                    type_name(ty),
                    describe(value)
                ),
            ));
        }
    };
    let mut list = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if item.is_null() {
            list.push(Param::NULL);
            continue;
        }
        let sent = send(scalar, item).map_err(|note| {
            let what = format!("element {} of parameter {position}", index + 1);
            bad_parameter(position, ty, refusal(&what, element, scalar, item, &note))
        })?;
        list.push(Param(sent));
    }
    Ok(Param(Sent::List(list)))
}

/// Converts the parameters of a statement. The list may be shorter than what
/// the statement declares: the parameters it does not reach are `NULL`. It
/// may not be longer.
pub fn to_params(values: &[Json], types: &[Type]) -> Result<Vec<Param>, HostError> {
    if values.len() > types.len() {
        return Err(HostError::new(
            "db.bad_parameter",
            format!(
                "the statement has {} parameters, but {} values were given",
                types.len(),
                values.len()
            ),
        )
        .with("parameters", types.len())
        .with("given", values.len()));
    }
    types
        .iter()
        .enumerate()
        .map(|(index, ty)| match values.get(index) {
            Some(value) => to_param(value, ty, index + 1),
            None => Ok(Param::NULL),
        })
        .collect()
}

// ----- results ---------------------------------------------------------------

/// The bytes of a result value as the server sent them, or `None` for NULL.
struct Raw<'a>(Option<&'a [u8]>);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Wire<Raw<'a>> {
        Ok(Raw(Some(raw)))
    }

    fn from_sql_null(_: &Type) -> Wire<Raw<'a>> {
        Ok(Raw(None))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// Reads a value with the client library's own conversion.
fn read<'a, T: FromSql<'a>>(ty: &Type, raw: &'a [u8]) -> Result<T, String> {
    T::from_sql(ty, raw).map_err(|error| format!("the host cannot read it ({error})"))
}

/// Converts one value that is not NULL. The error says why the value cannot
/// cross the boundary.
fn receive(scalar: Scalar, ty: &Type, raw: &[u8]) -> Result<Json, String> {
    let float = |value: f64| {
        Number::from_f64(value)
            .map(Json::Number)
            .ok_or_else(|| format!("it is {value}, and a float at the boundary is finite"))
    };
    let out_of_range = |_| "it is infinite or outside the years 0001 to 9999".to_string();
    Ok(match scalar {
        Scalar::Bool => Json::Bool(read(ty, raw)?),
        Scalar::Int2 => Json::from(read::<i16>(ty, raw)?),
        Scalar::Int4 => Json::from(read::<i32>(ty, raw)?),
        Scalar::Int8 => Json::from(read::<i64>(ty, raw)?),
        // Every `real` is a `double precision` with the same value.
        Scalar::Float4 => float(f64::from(read::<f32>(ty, raw)?))?,
        Scalar::Float8 => float(read::<f64>(ty, raw)?)?,
        Scalar::Numeric => Json::String(numeric::to_text(raw)?),
        Scalar::Text => Json::String(
            std::str::from_utf8(raw)
                .map_err(|_| "it is not UTF-8".to_string())?
                .to_string(),
        ),
        Scalar::Json => {
            let value: Json = Json::from_sql(ty, raw)
                .map_err(|error| format!("it is JSON this host cannot hold ({error})"))?;
            check_json(&value, 0)?;
            value
        }
        Scalar::Timestamptz => {
            let instant = OffsetDateTime::from_sql(ty, raw).map_err(out_of_range)?;
            let mut text = timestamp_text(instant.date(), instant.time())?;
            text.push('Z');
            Json::String(text)
        }
        Scalar::Timestamp => {
            let value = PrimitiveDateTime::from_sql(ty, raw).map_err(out_of_range)?;
            Json::String(timestamp_text(value.date(), value.time())?)
        }
        Scalar::Date => Json::String(date_text(Date::from_sql(ty, raw).map_err(out_of_range)?)?),
        Scalar::Uuid => Json::String(read::<Uuid>(ty, raw)?.to_string()),
    })
}

/// Why a result value cannot be delivered.
enum Refused {
    /// The type has no Prio form.
    Type(String),
    /// The type has one, this value does not.
    Value(String),
}

fn decode(ty: &Type, raw: &[u8]) -> Result<Json, Refused> {
    if let Some(scalar) = scalar(ty) {
        return receive(scalar, ty, raw).map_err(Refused::Value);
    }
    let Some((element, scalar)) = list_of(ty) else {
        return Err(Refused::Type(format!(
            "has the type {}, which has no Prio form; cast it in SQL, for example to text",
            type_name(ty)
        )));
    };
    // An array value starts with its number of dimensions.
    let dimensions = raw
        .get(..4)
        .map(|bytes| i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    if dimensions.is_none_or(|count| count > 1) {
        return Err(Refused::Type(format!(
            "holds an array of type {} with more than one dimension, which has no Prio form; unnest it in SQL",
            type_name(ty)
        )));
    }
    let items = Vec::<Raw<'_>>::from_sql(ty, raw)
        .map_err(|error| Refused::Value(format!("the host cannot read the array ({error})")))?;
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| match item.0 {
            None => Ok(Json::Null),
            Some(raw) => receive(scalar, element, raw)
                .map_err(|reason| Refused::Value(format!("in element {}, {reason}", index + 1))),
        })
        .collect::<Result<Vec<Json>, Refused>>()
        .map(Json::Array)
}

fn unsupported_type(column: &Column, problem: String) -> HostError {
    HostError::new(
        "db.unsupported_type",
        format!("column '{}' {problem}", column.name()),
    )
    .with("column", column.name())
    .with("type", type_name(column.type_()))
}

/// Checks what a statement will return, before it runs: every column can be
/// a field of a record, and every column type has a Prio form.
pub fn check_columns(columns: &[Column]) -> Result<(), HostError> {
    for (index, column) in columns.iter().enumerate() {
        let name = column.name();
        if name == RESERVED_KEY {
            return Err(HostError::new(
                "db.unrepresentable",
                format!(
                    "a column is named '{RESERVED_KEY}', which is reserved at the host boundary; give it another name with AS"
                ),
            )
            .with("column", name));
        }
        if columns[..index]
            .iter()
            .any(|earlier| earlier.name() == name)
        {
            return Err(HostError::new(
                "db.duplicate_column",
                format!(
                    "the result has more than one column named '{name}', and a record holds one value per name; name them apart with AS"
                ),
            )
            .with("column", name));
        }
        if !supported(column.type_()) {
            return Err(unsupported_type(
                column,
                format!(
                    "has the type {}, which has no Prio form; cast it in SQL, for example to text",
                    type_name(column.type_())
                ),
            ));
        }
    }
    Ok(())
}

/// The names of the columns of a result, in order.
pub fn column_names(columns: &[Column]) -> Json {
    Json::Array(
        columns
            .iter()
            .map(|column| Json::String(column.name().to_string()))
            .collect(),
    )
}

/// A row as a record keyed by column name. A column that is NULL is absent.
///
/// The columns are checked as [`check_columns`] checks them, for every row
/// given: [`rows_to_json`] is the way to convert many.
pub fn row_to_json(row: &Row) -> Result<Json, HostError> {
    check_columns(row.columns())?;
    record_of(row)
}

/// The record of a row whose columns have been checked.
fn record_of(row: &Row) -> Result<Json, HostError> {
    let mut record = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let raw: Raw<'_> = row.try_get(index).map_err(|error| {
            HostError::new("db.error", format!("cannot read a result row: {error}"))
        })?;
        let Some(raw) = raw.0 else {
            continue;
        };
        let value = decode(column.type_(), raw).map_err(|refused| match refused {
            Refused::Type(problem) => unsupported_type(column, problem),
            Refused::Value(reason) => HostError::new(
                "db.unrepresentable",
                format!(
                    "the value of column '{}' cannot cross the host boundary: {reason}",
                    column.name()
                ),
            )
            .with("column", column.name())
            .with("type", type_name(column.type_())),
        })?;
        record.insert(column.name().to_string(), value);
    }
    Ok(Json::Object(record))
}

/// The result of a query as the host interface defines it:
/// `{columns = [names], rows = [records]}`.
pub fn rows_to_json(columns: &[Column], rows: &[Row]) -> Result<Json, HostError> {
    check_columns(columns)?;
    let rows = rows
        .iter()
        .map(record_of)
        .collect::<Result<Vec<Json>, HostError>>()?;
    let mut result = Map::new();
    result.insert("columns".to_string(), column_names(columns));
    result.insert("rows".to_string(), Json::Array(rows));
    Ok(Json::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sent(value: Json, ty: &Type) -> Result<Sent, HostError> {
        to_param(&value, ty, 1).map(|param| param.0)
    }

    fn note(value: Json, ty: &Type) -> String {
        sent(value, ty).unwrap_err().message
    }

    #[test]
    fn integers_must_be_integers_in_range() {
        assert_eq!(sent(json!(7), &Type::INT2).unwrap(), Sent::Int2(7));
        assert_eq!(
            sent(json!(-32768), &Type::INT2).unwrap(),
            Sent::Int2(i16::MIN)
        );
        assert_eq!(
            sent(json!(2147483647), &Type::INT4).unwrap(),
            Sent::Int4(i32::MAX)
        );
        assert_eq!(
            sent(json!(i64::MIN), &Type::INT8).unwrap(),
            Sent::Int8(i64::MIN)
        );
        let error = sent(json!(32768), &Type::INT2).unwrap_err();
        assert_eq!(error.kind, "db.bad_parameter");
        assert_eq!(error.detail["position"], 1);
        assert_eq!(error.detail["type"], "smallint");
        assert_eq!(
            error.message,
            "parameter 1 (smallint) must be an integer from -32768 to 32767, not the integer 32768"
        );
        assert!(note(json!(2147483648i64), &Type::INT4).contains("not the integer 2147483648"));
        assert!(note(json!(u64::MAX), &Type::INT8).contains("must be an integer"));
        // A float is not an integer, whatever its value.
        assert!(note(json!(1.0), &Type::INT4).contains("not the float 1.0"));
        assert!(note(json!("1"), &Type::INT4).contains("not the string \"1\""));
        assert!(note(json!(true), &Type::INT8).contains("not a boolean"));
    }

    #[test]
    fn floats_take_integers_and_floats() {
        assert_eq!(sent(json!(1), &Type::FLOAT8).unwrap(), Sent::Float8(1.0));
        assert_eq!(sent(json!(1.5), &Type::FLOAT8).unwrap(), Sent::Float8(1.5));
        assert_eq!(sent(json!(1.5), &Type::FLOAT4).unwrap(), Sent::Float4(1.5));
        assert_eq!(sent(json!(0.0), &Type::FLOAT4).unwrap(), Sent::Float4(0.0));
        assert!(note(json!(1e300), &Type::FLOAT4).contains("outside the range of real"));
        assert!(note(json!(1e-300), &Type::FLOAT4).contains("outside the range of real"));
        assert!(note(json!("1.5"), &Type::FLOAT8).contains("must be a number"));
    }

    #[test]
    fn numerics_take_integers_and_decimal_strings() {
        assert_eq!(
            sent(json!(12), &Type::NUMERIC).unwrap(),
            Sent::Numeric(numeric::from_text("12").unwrap())
        );
        assert_eq!(
            sent(json!("12.50"), &Type::NUMERIC).unwrap(),
            Sent::Numeric(numeric::from_text("12.50").unwrap())
        );
        assert!(note(json!(12.5), &Type::NUMERIC).contains("a float is not an exact decimal"));
        assert!(note(json!("12,50"), &Type::NUMERIC).contains("not the string \"12,50\""));
        assert!(note(json!("NaN"), &Type::NUMERIC).contains("a decimal is written as digits"));
    }

    #[test]
    fn text_json_and_uuid() {
        assert_eq!(
            sent(json!("a"), &Type::VARCHAR).unwrap(),
            Sent::Text("a".to_string())
        );
        assert!(note(json!(1), &Type::TEXT).contains("must be a string, not the integer 1"));
        assert!(note(json!("a\0b"), &Type::TEXT).contains("zero byte"));
        assert_eq!(
            sent(json!({"a": [1, 2.5, null]}), &Type::JSONB).unwrap(),
            Sent::Json(json!({"a": [1, 2.5, null]}))
        );
        let handle = json!({"$prio": "handle", "class": "db.conn", "id": 1});
        assert!(note(handle.clone(), &Type::JSON).contains("not a host handle"));
        assert!(note(json!({"deep": [handle]}), &Type::JSONB).contains("reserved"));
        let uuid = "0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b";
        assert_eq!(
            sent(json!(uuid), &Type::UUID).unwrap(),
            Sent::Uuid(Uuid::try_parse(uuid).unwrap())
        );
        assert!(sent(json!(uuid.to_uppercase()), &Type::UUID).is_ok());
        for other in [
            "0b0e7a526f4c4d5e9a3b1c2d3e4f5a6b",
            "{0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b}",
            "0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6",
            "",
        ] {
            assert!(sent(json!(other), &Type::UUID).is_err(), "{other}");
        }
    }

    #[test]
    fn null_is_null_for_every_type() {
        assert_eq!(sent(Json::Null, &Type::INT4).unwrap(), Sent::Null);
        assert_eq!(sent(Json::Null, &Type::INTERVAL).unwrap(), Sent::Null);
        assert_eq!(sent(Json::Null, &Type::INT4_ARRAY).unwrap(), Sent::Null);
    }

    #[test]
    fn lists_become_arrays() {
        assert_eq!(
            sent(json!([1, null, 3]), &Type::INT4_ARRAY).unwrap(),
            Sent::List(vec![
                Param(Sent::Int4(1)),
                Param::NULL,
                Param(Sent::Int4(3))
            ])
        );
        assert_eq!(
            sent(json!([]), &Type::TEXT_ARRAY).unwrap(),
            Sent::List(vec![])
        );
        assert_eq!(
            sent(json!({}), &Type::TEXT_ARRAY).unwrap(),
            Sent::List(vec![])
        );
        let error = sent(json!([1, "x"]), &Type::INT4_ARRAY).unwrap_err();
        assert_eq!(
            error.message,
            "element 2 of parameter 1 (integer) must be an integer from -2147483648 to 2147483647, not the string \"x\""
        );
        assert_eq!(error.detail["type"], "integer[]");
        assert!(note(json!(1), &Type::INT4_ARRAY).contains("(integer[]) must be a list"));
        assert!(note(json!([[1]]), &Type::INT4_ARRAY).contains("not a list"));
        // A list is not a value of a type that is not an array.
        assert!(note(json!([1]), &Type::INT4).contains("not a list"));
        assert!(note(json!([1]), &Type::INT2_VECTOR).contains("has no Prio form"));
    }

    #[test]
    fn types_without_a_prio_form_are_named() {
        let error = to_param(&json!("1 day"), &Type::INTERVAL, 3).unwrap_err();
        assert_eq!(error.kind, "db.bad_parameter");
        assert_eq!(error.detail["position"], 3);
        assert_eq!(error.detail["type"], "interval");
        assert!(
            error.message.contains("$3::text::interval"),
            "{}",
            error.message
        );
        assert_eq!(type_name(&Type::BPCHAR_ARRAY), "character[]");
        assert_eq!(type_name(&Type::FLOAT8), "double precision");
        assert_eq!(type_name(&Type::INT2_VECTOR), "int2vector");
    }

    #[test]
    fn a_statement_takes_no_more_values_than_it_has_parameters() {
        let types = [Type::INT4, Type::TEXT];
        assert_eq!(
            to_params(&[json!(1)], &types).unwrap(),
            [Param(Sent::Int4(1)), Param::NULL]
        );
        assert_eq!(to_params(&[], &[]).unwrap(), []);
        let error = to_params(&[json!(1), json!("a"), json!(2)], &types).unwrap_err();
        assert_eq!(error.kind, "db.bad_parameter");
        assert_eq!(
            error.message,
            "the statement has 2 parameters, but 3 values were given"
        );
    }

    fn timestamptz(text: &str) -> Result<String, TimeProblem> {
        parse_timestamptz(text).map(|instant| {
            let mut text = timestamp_text(instant.date(), instant.time()).unwrap();
            text.push('Z');
            text
        })
    }

    #[test]
    fn timestamps_with_a_zone_become_instants_in_utc() {
        assert_eq!(
            timestamptz("2026-01-02T03:04:05Z").unwrap(),
            "2026-01-02T03:04:05Z"
        );
        assert_eq!(
            timestamptz("2026-01-02T03:04:05+01:00").unwrap(),
            "2026-01-02T02:04:05Z"
        );
        assert_eq!(
            timestamptz("2026-01-01T00:30:00.5-05:30").unwrap(),
            "2026-01-01T06:00:00.500000Z"
        );
        assert_eq!(
            timestamptz("2024-02-29T23:59:59.123456Z").unwrap(),
            "2024-02-29T23:59:59.123456Z"
        );
        assert_eq!(
            timestamptz("2026-01-02T03:04:05.120000000-00:00").unwrap(),
            "2026-01-02T03:04:05.120000Z"
        );
        for (text, problem) in [
            ("2026-01-02T03:04:05", TimeProblem::Form),
            ("2026-01-02 03:04:05Z", TimeProblem::Form),
            ("2026-01-02t03:04:05z", TimeProblem::Form),
            ("2026-01-02T03:04:05+0100", TimeProblem::Form),
            ("2026-01-02T03:04:05.Z", TimeProblem::Form),
            ("2026-01-02T03:04Z", TimeProblem::Form),
            ("26-01-02T03:04:05Z", TimeProblem::Form),
            ("2026-01-02T03:04:05Zx", TimeProblem::Form),
            ("", TimeProblem::Form),
            ("2026-02-29T03:04:05Z", TimeProblem::Calendar),
            ("2026-13-01T03:04:05Z", TimeProblem::Calendar),
            ("2026-01-02T24:00:00Z", TimeProblem::Calendar),
            ("2026-01-02T23:59:60Z", TimeProblem::Calendar),
            ("2026-01-02T03:04:05+24:00", TimeProblem::Calendar),
            ("2026-01-02T03:04:05.1234567Z", TimeProblem::TooFine),
            ("0000-01-02T03:04:05Z", TimeProblem::Range),
            ("0001-01-01T00:00:00+01:00", TimeProblem::Range),
            ("9999-12-31T23:59:59-01:00", TimeProblem::Range),
        ] {
            assert_eq!(timestamptz(text), Err(problem), "{text}");
        }
        assert!(
            note(json!("2026-01-02T03:04:05.1234567Z"), &Type::TIMESTAMPTZ)
                .contains("microseconds")
        );
        assert!(note(json!("2026-02-30T00:00:00Z"), &Type::TIMESTAMPTZ).contains("no such date"));
        assert!(note(json!(1767323045), &Type::TIMESTAMPTZ).contains("RFC 3339"));
    }

    #[test]
    fn timestamps_without_a_zone_and_dates() {
        let stamp = |text: &str| {
            parse_timestamp(text).map(|value| timestamp_text(value.date(), value.time()).unwrap())
        };
        assert_eq!(stamp("2026-01-02T03:04:05").unwrap(), "2026-01-02T03:04:05");
        assert_eq!(
            stamp("2026-01-02T03:04:05.000001").unwrap(),
            "2026-01-02T03:04:05.000001"
        );
        assert_eq!(
            stamp("2026-01-02T03:04:05.5").unwrap(),
            "2026-01-02T03:04:05.500000"
        );
        assert_eq!(stamp("9999-12-31T23:59:59").unwrap(), "9999-12-31T23:59:59");
        assert_eq!(stamp("2026-01-02T03:04:05Z"), Err(TimeProblem::Form));
        assert_eq!(stamp("2026-01-02"), Err(TimeProblem::Form));
        let date = |text: &str| parse_date(text).map(|date| date_text(date).unwrap());
        assert_eq!(date("2026-01-02").unwrap(), "2026-01-02");
        assert_eq!(date("0001-01-01").unwrap(), "0001-01-01");
        assert_eq!(date("2026-1-2"), Err(TimeProblem::Form));
        assert_eq!(date("2026-01-02T00:00:00"), Err(TimeProblem::Form));
        assert_eq!(date("2026-04-31"), Err(TimeProblem::Calendar));
        assert_eq!(date("2026-01-0é"), Err(TimeProblem::Form));
    }

    #[test]
    fn json_from_the_database_must_be_data() {
        assert!(check_json(&json!({"a": [1, {"b": null}]}), 0).is_ok());
        assert!(check_json(&json!({"a": {"$prio": "handle"}}), 0).is_err());
        let mut deep = json!(1);
        for _ in 0..MAX_JSON_DEPTH {
            deep = json!([deep]);
        }
        assert!(check_json(&deep, 0).is_ok());
        assert!(check_json(&json!([deep]), 0).is_err());
    }
}
