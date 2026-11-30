//! Reading structured text: JSON, YAML and TOML, as the values a program sees.
//!
//! All three become JSON values, with the mapping the host interface
//! documents. The readers are strict where a lenient reading would change
//! what a document says: a key written twice, a number with no JSON form and
//! a second YAML document in the same text are errors, not choices made on
//! the author's behalf.
//!
//! Each reader can also report where the scalars of a document are, which is
//! what the `structured` extractor records.
//!
//! The text is someone else's. Every cost here is bounded by the size of the
//! text or by a stated limit: how deeply values nest, how many values a text
//! may describe, how many scalars are recorded and how long the path and the
//! value of a recorded scalar may be.

use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle, Tag};
use serde_json::{Map, Number, Value as Json};
use toml::de::{DeTable, DeValue};

/// How deeply values may nest.
pub const MAX_DEPTH: usize = 128;

/// How many values one text may hold, counting what YAML aliases repeat. A
/// YAML text of a few lines can describe billions of values through aliases;
/// the reader stops long before that.
pub const MAX_VALUES: usize = 1_000_000;

/// How many bytes of text aliases may add to a YAML text, counting the copies
/// kept for them. The count of values does not bound memory by itself: one
/// long string is one value, and every alias to it repeats all of its bytes.
pub const MAX_ALIAS_BYTES: usize = 16 << 20;

/// The longest path a scalar is recorded with, in characters. A longer one
/// is cut and ends in `…`.
pub const MAX_PATH_CHARS: usize = 1_000;

/// The three kinds of structured text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Yaml,
    Toml,
}

/// A scalar and where it was written: its path from the root, and the line.
#[derive(Debug, Clone, PartialEq)]
pub struct Leaf {
    /// For example `jobs.verify.steps[0].uses`.
    pub path: String,
    /// One-based; `None` where the reader does not know it.
    pub line: Option<u32>,
    /// The scalar. A string longer than the limit asked for is cut.
    pub value: Json,
    /// Whether `value` is the beginning of a longer string.
    pub truncated: bool,
}

/// The scalars of a text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Leaves {
    /// The first scalars, in the order they were written, up to the number
    /// asked for.
    pub leaves: Vec<Leaf>,
    /// How many scalars the text has.
    pub total: usize,
}

/// Records the scalars a reader meets, with their paths.
///
/// A path is kept as its steps, each rendered once and cut to the longest a
/// path may be. Writing out the path of a scalar then costs no more than
/// that length, however long the keys above it are and however many scalars
/// share them.
struct Recorder {
    /// How many scalars to record. Zero: none, and no path is kept.
    limit: usize,
    /// The longest string value recorded whole, in characters.
    value_chars: usize,
    /// The rendered steps, and whether each is an index.
    path: Vec<(String, bool)>,
    found: Leaves,
}

fn cut(text: &str, max_chars: usize) -> Option<&str> {
    if text.len() <= max_chars {
        return None;
    }
    text.char_indices()
        .nth(max_chars)
        .map(|(end, _)| &text[..end])
}

impl Recorder {
    fn new(limit: usize, value_chars: usize) -> Recorder {
        Recorder {
            limit,
            value_chars,
            path: Vec::new(),
            found: Leaves::default(),
        }
    }

    /// A reader that records nothing.
    fn none() -> Recorder {
        Recorder::new(0, 0)
    }

    fn enter_key(&mut self, key: &str) {
        if self.limit == 0 {
            return;
        }
        // Plain when it reads as a name, quoted otherwise, so that a path
        // can be told apart from its keys.
        let short = cut(key, MAX_PATH_CHARS).unwrap_or(key);
        let plain = !short.is_empty()
            && short
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
        let rendered = if plain {
            short.to_string()
        } else {
            Json::String(short.to_string()).to_string()
        };
        self.path.push((rendered, false));
    }

    fn enter_index(&mut self, index: usize) {
        if self.limit > 0 {
            self.path.push((format!("[{index}]"), true));
        }
    }

    fn leave(&mut self) {
        if self.limit > 0 {
            self.path.pop();
        }
    }

    fn path_text(&self) -> String {
        let mut text = String::new();
        for (step, index) in &self.path {
            if !index && !text.is_empty() {
                text.push('.');
            }
            text.push_str(step);
            if text.len() > MAX_PATH_CHARS * 4 {
                break;
            }
        }
        match cut(&text, MAX_PATH_CHARS) {
            Some(start) => format!("{start}…"),
            None => text,
        }
    }

    /// A scalar at the current path.
    fn leaf(&mut self, line: Option<u32>, value: &Json) {
        self.found.total += 1;
        if self.found.leaves.len() >= self.limit {
            return;
        }
        let (value, truncated) = match value {
            Json::String(text) => match cut(text, self.value_chars) {
                Some(start) => (Json::String(start.to_string()), true),
                None => (value.clone(), false),
            },
            other => (other.clone(), false),
        };
        self.found.leaves.push(Leaf {
            path: self.path_text(),
            line,
            value,
            truncated,
        });
    }

    /// Every scalar of a finished value, at the current path. `scalars` is
    /// how many it has, when the caller knows.
    fn value(&mut self, value: &Json, line: Option<u32>, scalars: Option<usize>) {
        if let Some(scalars) = scalars
            && self.found.leaves.len() >= self.limit
        {
            self.found.total += scalars;
            return;
        }
        match value {
            Json::Object(fields) => {
                for (key, field) in fields {
                    self.enter_key(key);
                    self.value(field, line, None);
                    self.leave();
                }
            }
            Json::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.enter_index(index);
                    self.value(item, line, None);
                    self.leave();
                }
            }
            scalar => self.leaf(line, scalar),
        }
    }
}

// ----- JSON -------------------------------------------------------------

/// JSON text.
pub fn parse_json(text: &str) -> Result<Json, String> {
    // The parser refuses values nested more than 128 deep by itself.
    serde_json::from_str(text).map_err(|e| e.to_string())
}

// ----- TOML -------------------------------------------------------------

/// The lines of a text, to turn an offset into a line number without
/// counting from the start each time.
struct Lines {
    /// The offset just after each line break.
    starts: Vec<usize>,
}

impl Lines {
    fn of(text: &str) -> Lines {
        Lines {
            starts: text
                .bytes()
                .enumerate()
                .filter(|(_, byte)| *byte == b'\n')
                .map(|(offset, _)| offset + 1)
                .collect(),
        }
    }

    /// The one-based line an offset is on.
    fn line(&self, offset: usize) -> u32 {
        self.starts.partition_point(|start| *start <= offset) as u32 + 1
    }
}

fn toml_value(
    lines: &Lines,
    value: &DeValue<'_>,
    offset: usize,
    recorder: &mut Recorder,
    depth: usize,
) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err(format!("values nest more than {MAX_DEPTH} deep"));
    }
    let scalar = match value {
        DeValue::String(string) => Json::String(string.to_string()),
        DeValue::Boolean(boolean) => Json::Bool(*boolean),
        DeValue::Integer(integer) => {
            let number = i64::from_str_radix(integer.as_str(), integer.radix()).map_err(|_| {
                format!(
                    "line {}: the integer {integer} does not fit 64 bits",
                    lines.line(offset)
                )
            })?;
            Json::Number(number.into())
        }
        DeValue::Float(float) => {
            let number = float
                .as_str()
                .parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .ok_or_else(|| {
                    format!(
                        "line {}: the number {float} is not finite and has no JSON form",
                        lines.line(offset)
                    )
                })?;
            Json::Number(number)
        }
        // A date or a time is text to a program, in the form it was written.
        DeValue::Datetime(datetime) => Json::String(datetime.to_string()),
        DeValue::Array(array) => {
            let mut items = Vec::new();
            for (index, item) in array.iter().enumerate() {
                recorder.enter_index(index);
                items.push(toml_value(
                    lines,
                    item.get_ref(),
                    item.span().start,
                    recorder,
                    depth + 1,
                )?);
                recorder.leave();
            }
            return Ok(Json::Array(items));
        }
        DeValue::Table(table) => return toml_table(lines, table, recorder, depth + 1),
    };
    recorder.leaf(Some(lines.line(offset)), &scalar);
    Ok(scalar)
}

fn toml_table(
    lines: &Lines,
    table: &DeTable<'_>,
    recorder: &mut Recorder,
    depth: usize,
) -> Result<Json, String> {
    let mut fields = Map::new();
    for (key, value) in table.iter() {
        recorder.enter_key(key.get_ref());
        let json = toml_value(lines, value.get_ref(), value.span().start, recorder, depth)?;
        recorder.leave();
        fields.insert(key.get_ref().to_string(), json);
    }
    Ok(Json::Object(fields))
}

fn read_toml(text: &str, recorder: &mut Recorder) -> Result<Json, String> {
    let lines = Lines::of(text);
    let table = DeTable::parse(text).map_err(|error| match error.span() {
        Some(span) => format!("line {}: {}", lines.line(span.start), error.message()),
        None => error.message().to_string(),
    })?;
    toml_table(&lines, table.get_ref(), recorder, 0)
}

/// TOML text. A date or a time becomes a string.
pub fn parse_toml(text: &str) -> Result<Json, String> {
    read_toml(text, &mut Recorder::none())
}

// ----- YAML -------------------------------------------------------------

/// What a plain YAML scalar is, by the core schema of YAML 1.2. `yes`, `no`,
/// `on` and `off` are strings there, which is what keeps the `on:` of a
/// workflow file a key named `on`.
fn plain_scalar(text: &str) -> Result<Json, String> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Json::Null),
        "true" | "True" | "TRUE" => return Ok(Json::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Json::Bool(false)),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" | "-.inf" | "-.Inf" | "-.INF"
        | ".nan" | ".NaN" | ".NAN" => {
            return Err(format!(
                "the number {text} is not finite and has no JSON form"
            ));
        }
        _ => {}
    }
    let (sign, digits) = match text.as_bytes()[0] {
        b'-' => (-1i128, &text[1..]),
        b'+' => (1, &text[1..]),
        _ => (1, text),
    };
    let integer = if let Some(hex) = digits.strip_prefix("0x") {
        (sign == 1 && !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| i128::from_str_radix(hex, 16).ok())
            .flatten()
    } else if let Some(octal) = digits.strip_prefix("0o") {
        (sign == 1 && !octal.is_empty() && octal.bytes().all(|b| (b'0'..=b'7').contains(&b)))
            .then(|| i128::from_str_radix(octal, 8).ok())
            .flatten()
    } else if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        digits.parse::<i128>().ok().map(|value| sign * value)
    } else {
        None
    };
    if let Some(integer) = integer {
        return Ok(match i64::try_from(integer) {
            Ok(value) => Json::Number(value.into()),
            // Beyond 64 bits an integer arrives as a float, as in JSON.
            Err(_) => Number::from_f64(integer as f64)
                .map(Json::Number)
                .unwrap_or_else(|| Json::String(text.to_string())),
        });
    }
    if is_yaml_float(digits)
        && let Ok(value) = text.parse::<f64>()
        && let Some(number) = Number::from_f64(value)
    {
        return Ok(Json::Number(number));
    }
    Ok(Json::String(text.to_string()))
}

/// `[0-9]+(\.[0-9]*)?([eE][-+]?[0-9]+)?` or `\.[0-9]+([eE][-+]?[0-9]+)?`,
/// with a fraction or an exponent: the floats of the core schema.
fn is_yaml_float(text: &str) -> bool {
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            (digits(whole) && (fraction.is_empty() || digits(fraction)))
                || (whole.is_empty() && digits(fraction))
        }
        None => digits(mantissa) && exponent.is_some(),
    };
    let exponent_ok = match exponent {
        Some(exponent) => {
            digits(exponent.trim_start_matches(['-', '+'])) && {
                let signs = exponent.len() - exponent.trim_start_matches(['-', '+']).len();
                signs <= 1
            }
        }
        None => true,
    };
    mantissa_ok && exponent_ok
}
/// A collection being built.
struct Open {
    kind: OpenKind,
    /// The anchor of the collection, or 0.
    anchor: usize,
    /// How many values it holds so far, itself included.
    size: usize,
    /// How many of them are scalars.
    scalars: usize,
    /// How many bytes of text its keys and scalars hold so far.
    bytes: usize,
    /// How deeply collections nest inside it so far.
    inner_depth: usize,
}

enum OpenKind {
    Sequence(Vec<Json>),
    /// The fields, and the key that waits for its value.
    Mapping(Map<String, Json>, Option<String>),
}

/// A finished value that carries an anchor, with what an alias to it adds.
struct Anchored {
    value: Json,
    part: Part,
}

struct YamlBuilder<'r> {
    stack: Vec<Open>,
    anchors: HashMap<usize, Anchored>,
    recorder: &'r mut Recorder,
    values: usize,
    /// Bytes of text in the values built so far, counting every copy.
    bytes: usize,
    /// How many bytes that may come to: the text, and what aliases add.
    bytes_allowed: usize,
    root: Option<Json>,
    documents: usize,
}

impl YamlBuilder<'_> {
    /// Accounts for bytes of text that are about to be built or copied.
    fn charge(&mut self, bytes: usize, line: usize) -> Result<(), String> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.bytes_allowed {
            return Err(format!(
                "line {line}: aliases add more than {MAX_ALIAS_BYTES} bytes to the text"
            ));
        }
        Ok(())
    }

    fn count(&mut self, values: usize, line: usize) -> Result<(), String> {
        self.values += values;
        if self.values > MAX_VALUES {
            return Err(format!(
                "line {line}: the text describes more than {MAX_VALUES} values"
            ));
        }
        Ok(())
    }

    /// Refuses a value that would nest collections more deeply than allowed:
    /// `depth` levels of its own, inside the collections that are open. An
    /// alias brings the depth of what it repeats, which is why this is not a
    /// matter of counting the open collections alone.
    fn fits(&self, depth: usize, line: usize) -> Result<(), String> {
        if self.stack.len() + depth > MAX_DEPTH {
            return Err(format!(
                "line {line}: values nest more than {MAX_DEPTH} deep"
            ));
        }
        Ok(())
    }

    /// Moves the recorder to where a value about to be added will be.
    fn enter(&mut self) {
        match self.stack.last().map(|open| &open.kind) {
            Some(OpenKind::Sequence(items)) => self.recorder.enter_index(items.len()),
            Some(OpenKind::Mapping(_, Some(key))) => self.recorder.enter_key(key),
            _ => {}
        }
    }

    fn leave(&mut self) {
        if matches!(
            self.stack.last().map(|open| &open.kind),
            Some(OpenKind::Sequence(..)) | Some(OpenKind::Mapping(_, Some(_)))
        ) {
            self.recorder.leave();
        }
    }

    /// Whether the next value is the key of the mapping on top.
    fn at_key(&self) -> bool {
        matches!(
            self.stack.last().map(|open| &open.kind),
            Some(OpenKind::Mapping(_, None))
        )
    }

    /// Adds a finished value to the collection on top, or makes it the
    /// document.
    fn add(&mut self, value: Json, part: Part, line: usize) -> Result<(), String> {
        let Some(open) = self.stack.last_mut() else {
            self.root = Some(value);
            return Ok(());
        };
        match &mut open.kind {
            OpenKind::Sequence(items) => items.push(value),
            OpenKind::Mapping(fields, key) => match key.take() {
                Some(name) => {
                    if fields.contains_key(&name) {
                        return Err(format!("line {line}: the key '{name}' is written twice"));
                    }
                    fields.insert(name, value);
                }
                None => {
                    let name = match value {
                        Json::String(text) => text,
                        Json::Null => "null".to_string(),
                        Json::Bool(boolean) => boolean.to_string(),
                        Json::Number(number) => number.to_string(),
                        _ => {
                            return Err(format!(
                                "line {line}: a key that is a list or a mapping has no JSON form"
                            ));
                        }
                    };
                    *key = Some(name);
                    // A key is part of its mapping, not a value in it: it
                    // adds its text and nothing else.
                    open.bytes += part.bytes;
                    return Ok(());
                }
            },
        }
        open.size += part.size;
        open.scalars += part.scalars;
        open.bytes += part.bytes;
        open.inner_depth = open.inner_depth.max(part.depth);
        Ok(())
    }

    fn event(&mut self, event: Event<'_>, line: usize) -> Result<(), String> {
        match event {
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => {}
            Event::DocumentStart(_) => {
                self.documents += 1;
                if self.documents > 1 {
                    return Err(format!(
                        "line {line}: the text holds more than one YAML document"
                    ));
                }
            }
            Event::Scalar(text, style, anchor, tag) => {
                self.count(1, line)?;
                self.charge(text.len(), line)?;
                let key = self.at_key();
                let value = scalar_value(&text, style, tag.as_deref(), key)
                    .map_err(|message| format!("line {line}: {message}"))?;
                let part = Part {
                    size: 1,
                    scalars: 1,
                    bytes: text.len(),
                    depth: 0,
                };
                if anchor != 0 {
                    // The copy kept for the aliases to come is paid for.
                    self.charge(part.bytes, line)?;
                    self.anchors.insert(
                        anchor,
                        Anchored {
                            value: value.clone(),
                            part,
                        },
                    );
                }
                if !key {
                    self.enter();
                    self.recorder.leaf(Some(line as u32), &value);
                    self.leave();
                }
                self.add(value, part, line)?;
            }
            Event::Alias(anchor) => {
                // What an alias would repeat is measured, and refused,
                // before anything is copied.
                let part = self
                    .anchors
                    .get(&anchor)
                    .map(|anchored| anchored.part)
                    .ok_or_else(|| {
                        format!("line {line}: an alias to a value that is not complete yet")
                    })?;
                self.fits(part.depth, line)?;
                self.count(part.size, line)?;
                self.charge(part.bytes, line)?;
                let value = self.anchors[&anchor].value.clone();
                if !self.at_key() {
                    self.enter();
                    self.recorder
                        .value(&value, Some(line as u32), Some(part.scalars));
                    self.leave();
                }
                self.add(value, part, line)?;
            }
            Event::SequenceStart(_, tag) | Event::MappingStart(_, tag)
                if tag.as_deref().is_some_and(|tag| !is_core_tag(tag)) =>
            {
                return Err(format!(
                    "line {line}: the tag {} is not supported",
                    tag_text(tag.as_deref())
                ));
            }
            Event::SequenceStart(anchor, _) => {
                self.open(OpenKind::Sequence(Vec::new()), anchor, line)?;
            }
            Event::MappingStart(anchor, _) => {
                self.open(OpenKind::Mapping(Map::new(), None), anchor, line)?;
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let Some(open) = self.stack.pop() else {
                    return Err(format!("line {line}: a collection ends that never began"));
                };
                let value = match open.kind {
                    OpenKind::Sequence(items) => Json::Array(items),
                    OpenKind::Mapping(fields, _) => Json::Object(fields),
                };
                let part = Part {
                    size: open.size,
                    scalars: open.scalars,
                    bytes: open.bytes,
                    depth: open.inner_depth + 1,
                };
                self.leave();
                if open.anchor != 0 {
                    // Keeping a copy for the aliases to come costs as much as
                    // the value is large, and is paid from the same budgets:
                    // otherwise anchors on every level of a nest of large
                    // collections would copy them many times over for free.
                    self.count(part.size, line)?;
                    self.charge(part.bytes, line)?;
                    self.anchors.insert(
                        open.anchor,
                        Anchored {
                            value: value.clone(),
                            part,
                        },
                    );
                }
                self.add(value, part, line)?;
            }
        }
        Ok(())
    }

    fn open(&mut self, kind: OpenKind, anchor: usize, line: usize) -> Result<(), String> {
        if self.at_key() {
            return Err(format!(
                "line {line}: a key that is a list or a mapping has no JSON form"
            ));
        }
        self.fits(1, line)?;
        self.count(1, line)?;
        self.enter();
        self.stack.push(Open {
            kind,
            anchor,
            size: 1,
            scalars: 0,
            bytes: 0,
            inner_depth: 0,
        });
        Ok(())
    }
}

/// What a finished value adds to the collection it goes into: how many
/// values, how many scalars among them, how many bytes of text, and how many
/// levels of nesting.
#[derive(Clone, Copy)]
struct Part {
    size: usize,
    scalars: usize,
    bytes: usize,
    depth: usize,
}

fn is_core_tag(tag: &Tag) -> bool {
    tag.handle == "tag:yaml.org,2002:"
        && matches!(
            tag.suffix.as_str(),
            "str" | "int" | "float" | "bool" | "null" | "seq" | "map"
        )
}

fn tag_text(tag: Option<&Tag>) -> String {
    match tag {
        Some(tag) => format!("{}{}", tag.handle, tag.suffix),
        None => String::new(),
    }
}

fn scalar_value(
    text: &str,
    style: ScalarStyle,
    tag: Option<&Tag>,
    key: bool,
) -> Result<Json, String> {
    if let Some(tag) = tag {
        if !is_core_tag(tag) {
            return Err(format!("the tag {} is not supported", tag_text(Some(tag))));
        }
        if tag.suffix == "str" {
            return Ok(Json::String(text.to_string()));
        }
    }
    // A key is the text that was written: `1:` and `on:` are the keys "1"
    // and "on", whatever a value of the same spelling would be.
    if key || style != ScalarStyle::Plain {
        return Ok(Json::String(text.to_string()));
    }
    plain_scalar(text)
}

fn read_yaml(text: &str, recorder: &mut Recorder) -> Result<Json, String> {
    let mut builder = YamlBuilder {
        stack: Vec::new(),
        anchors: HashMap::new(),
        recorder,
        values: 0,
        bytes: 0,
        // The text's own scalars and keys never come to more than the text.
        bytes_allowed: text.len().saturating_add(MAX_ALIAS_BYTES),
        root: None,
        documents: 0,
    };
    for event in Parser::new_from_str(text) {
        let (event, span) =
            event.map_err(|error| format!("line {}: {}", error.marker().line(), error.info()))?;
        builder.event(event, span.start.line())?;
    }
    Ok(builder.root.unwrap_or(Json::Null))
}

/// YAML text holding one document, read by the core schema of YAML 1.2.
/// An empty text is `null`.
pub fn parse_yaml(text: &str) -> Result<Json, String> {
    read_yaml(text, &mut Recorder::none())
}

/// Reads a text and reports its scalars: the first `limit` of them with
/// their paths and lines, strings cut to `value_chars` characters, and how
/// many there are in all. JSON gives no lines.
pub fn leaves(
    format: Format,
    text: &str,
    limit: usize,
    value_chars: usize,
) -> Result<Leaves, String> {
    let mut recorder = Recorder::new(limit, value_chars);
    match format {
        Format::Json => {
            let value = parse_json(text)?;
            recorder.value(&value, None, None);
        }
        Format::Yaml => {
            read_yaml(text, &mut recorder)?;
        }
        Format::Toml => {
            read_toml(text, &mut recorder)?;
        }
    }
    Ok(recorder.found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn yaml(text: &str) -> Json {
        parse_yaml(text).unwrap_or_else(|e| panic!("{e}"))
    }

    fn all(format: Format, text: &str) -> Vec<(String, Option<u32>, Json)> {
        leaves(format, text, usize::MAX, usize::MAX)
            .unwrap_or_else(|e| panic!("{e}"))
            .leaves
            .into_iter()
            .map(|leaf| (leaf.path, leaf.line, leaf.value))
            .collect()
    }

    #[test]
    fn yaml_scalars_follow_the_core_schema() {
        assert_eq!(
            yaml(
                "a: 1\nb: -2\nc: 0x1f\nd: 0o17\ne: 1.5\nf: 1e3\ng: .5\nh: true\ni: False\nj: null\nk: ~\nl:\nm: text\nn: '1'\no: \"true\"\np: 1.0\nq: +3\n"
            ),
            json!({
                "a": 1, "b": -2, "c": 31, "d": 15, "e": 1.5, "f": 1000.0, "g": 0.5,
                "h": true, "i": false, "j": null, "k": null, "l": null, "m": "text",
                "n": "1", "o": "true", "p": 1.0, "q": 3
            })
        );
        // What YAML 1.1 read as booleans, and what looks like a number and
        // is not one, are strings.
        assert_eq!(
            yaml(
                "- yes\n- No\n- on\n- off\n- 1.2.3\n- 2026-01-02\n- 0x\n- 1e\n- 08\n- a-b\n- 1_000\n"
            ),
            json!([
                "yes",
                "No",
                "on",
                "off",
                "1.2.3",
                "2026-01-02",
                "0x",
                "1e",
                8,
                "a-b",
                "1_000"
            ])
        );
        // An integer and a float stay distinct, as everywhere at the boundary.
        assert!(yaml("1").is_i64());
        assert!(yaml("1.0").is_f64());
        assert!(yaml("18446744073709551616").is_f64());
        assert_eq!(yaml(""), Json::Null);
        assert_eq!(yaml("# only a comment\n"), Json::Null);
    }

    #[test]
    fn yaml_keys_are_the_text_that_was_written() {
        // The famous one: `on` is a key, not the boolean true.
        assert_eq!(
            yaml("on:\n  push:\n    branches: [main]\n1: one\ntrue: yes\n~: nothing\n"),
            json!({"on": {"push": {"branches": ["main"]}}, "1": "one", "true": "yes", "~": "nothing"})
        );
        // Keys stay in the order they were written.
        let value = yaml("zeta: 1\nalpha: 2\nmid: 3\n");
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["zeta", "alpha", "mid"]);
    }

    #[test]
    fn yaml_text_blocks_and_flow_collections() {
        assert_eq!(
            yaml(
                "run: |\n  echo one\n  echo two\nfolded: >\n  one\n  two\nflow: {a: [1, 2], b: {c: d}}\nempty: []\n"
            ),
            json!({
                "run": "echo one\necho two\n",
                "folded": "one two\n",
                "flow": {"a": [1, 2], "b": {"c": "d"}},
                "empty": []
            })
        );
    }

    #[test]
    fn yaml_aliases_repeat_a_value_within_a_budget() {
        assert_eq!(
            yaml("base: &base {a: 1}\nother: *base\nlist: [*base, &n 5, *n]\n"),
            json!({"base": {"a": 1}, "other": {"a": 1}, "list": [{"a": 1}, 5, 5]})
        );
        // Nine levels of ten aliases each describe a billion values in a few
        // hundred bytes. The reader refuses instead of building them.
        let mut bomb = String::from("a: &a [x, x, x, x, x, x, x, x, x, x]\n");
        let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        for pair in names.windows(2) {
            bomb.push_str(&format!(
                "{0}: &{0} [*{1}, *{1}, *{1}, *{1}, *{1}, *{1}, *{1}, *{1}, *{1}, *{1}]\n",
                pair[1], pair[0]
            ));
        }
        let error = parse_yaml(&bomb).unwrap_err();
        assert!(error.contains("more than 1000000 values"), "{error}");
        // Recording its scalars is refused the same way.
        assert!(leaves(Format::Yaml, &bomb, 10, 10).is_err());
        // An alias to the value it is inside of has nothing to repeat yet.
        let error = parse_yaml("a: &a [*a]\n").unwrap_err();
        assert!(error.contains("not complete yet"), "{error}");
        // The size of a collection includes what aliases put into it, so an
        // alias to that collection is counted in full.
        assert_eq!(
            yaml("a: &a [1, 2, 3]\nb: &b [*a, *a]\nc: [*b, *b]\n")["c"],
            json!([[[1, 2, 3], [1, 2, 3]], [[1, 2, 3], [1, 2, 3]]])
        );
    }

    /// Each line nests the value of the line before it one level deeper, by
    /// alias. No collection is ever open more than one deep while this is
    /// read, and every value is small: only the depth grows.
    fn chain(levels: usize) -> String {
        let mut text = String::from("v0: &v0 [x]\n");
        for level in 1..levels {
            text.push_str(&format!("v{level}: &v{level} [*v{}]\n", level - 1));
        }
        text
    }

    #[test]
    fn an_alias_brings_the_depth_of_what_it_repeats() {
        // v0 is one level deep inside the document's mapping; each further
        // line adds one. The last line that fits makes MAX_DEPTH levels.
        let fits = parse_yaml(&chain(MAX_DEPTH - 1)).unwrap_or_else(|e| panic!("{e}"));
        let mut depth = 0;
        let mut value = &fits[format!("v{}", MAX_DEPTH - 2)];
        while let Some(inner) = value.get(0) {
            depth += 1;
            value = inner;
        }
        assert_eq!(depth, MAX_DEPTH - 1);
        let error = parse_yaml(&chain(MAX_DEPTH)).unwrap_err();
        assert!(error.contains("nest more than"), "{error}");
        // Far beyond the limit, the text is refused at the line that crosses
        // it and nothing deep is ever built.
        let error = parse_yaml(&chain(50_000)).unwrap_err();
        assert!(
            error.starts_with(&format!("line {}: ", MAX_DEPTH)),
            "{error}"
        );
    }

    #[test]
    fn aliases_are_paid_for_in_bytes_as_well_as_values() {
        // One string of a mebibyte is one value. A hundred aliases to it are
        // a hundred values and a hundred mebibytes; they are refused before
        // the copy that would cross the budget is made.
        let long = "x".repeat(1 << 20);
        let aliases = vec!["*a"; 100].join(", ");
        let text = format!("a: &a {long}\nb: [{aliases}]\n");
        let error = parse_yaml(&text).unwrap_err();
        assert!(error.contains("bytes to the text"), "{error}");
        assert!(leaves(Format::Yaml, &text, 10, 10).is_err());
        // The same through keys: an anchored mapping with a long key, which
        // has to be written as an explicit key.
        let text = format!(
            "m: &m\n  ? {long}\n  : 1\nb: [{}]\n",
            vec!["*m"; 100].join(", ")
        );
        assert!(parse_yaml(&text).unwrap_err().contains("bytes to the text"));
        // And through the copies kept for anchors on every level of a nest.
        let mut nest = format!("v0: &v0 [{long}]\n");
        for level in 1..40 {
            nest.push_str(&format!("v{level}: &v{level} [*v{}]\n", level - 1));
        }
        assert!(parse_yaml(&nest).unwrap_err().contains("bytes to the text"));
        // Aliases within the budget are read, and a long text without
        // aliases is never refused for its size.
        let few = format!("a: &a {}\nb: [*a, *a, *a]\n", "y".repeat(1 << 20));
        assert_eq!(parse_yaml(&few).unwrap()["b"].as_array().unwrap().len(), 3);
        let plain = format!("a: {}\nb: {}\n", "z".repeat(10 << 20), "w".repeat(10 << 20));
        assert!(parse_yaml(&plain).is_ok());
    }

    #[test]
    fn yaml_that_has_no_json_form_is_refused() {
        for (text, message) in [
            ("a: 1\na: 2\n", "the key 'a' is written twice"),
            ("---\na: 1\n---\nb: 2\n", "more than one YAML document"),
            ("? [a, b]\n: 1\n", "a key that is a list or a mapping"),
            ("a: .inf\n", "not finite"),
            ("a: .nan\n", "not finite"),
            ("a: !custom 1\n", "the tag !custom is not supported"),
            ("a: !!python/object:os.system x\n", "is not supported"),
            ("a: [1, 2\n", "line"),
            ("a: *nowhere\n", "line"),
        ] {
            let error = parse_yaml(text).unwrap_err();
            assert!(error.contains(message), "{text:?}: {error}");
        }
        // The core tags are allowed; `!!str` makes a string of anything.
        assert_eq!(
            yaml("a: !!str 1\nb: !!int 2\nc: !!seq [x]\n"),
            json!({"a": "1", "b": 2, "c": ["x"]})
        );
        // Exactly as deep as allowed is read; one more is not.
        let nest = |depth: usize| format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        assert!(parse_yaml(&nest(MAX_DEPTH)).is_ok());
        assert!(
            parse_yaml(&nest(MAX_DEPTH + 1))
                .unwrap_err()
                .contains("nest more than")
        );
    }

    #[test]
    fn leaves_say_where_the_scalars_are() {
        assert_eq!(
            all(
                Format::Yaml,
                "name: verify\non:\n  push:\n    branches: [main]\njobs:\n  build:\n    steps:\n      - uses: actions/checkout@v4\n      - run: make\n\"odd key\": 1\n",
            ),
            [
                ("name".to_string(), Some(1), json!("verify")),
                ("on.push.branches[0]".to_string(), Some(4), json!("main")),
                (
                    "jobs.build.steps[0].uses".to_string(),
                    Some(8),
                    json!("actions/checkout@v4")
                ),
                (
                    "jobs.build.steps[1].run".to_string(),
                    Some(9),
                    json!("make")
                ),
                ("\"odd key\"".to_string(), Some(10), json!(1)),
            ]
        );
        // What an alias repeats is recorded where the alias is.
        assert_eq!(
            all(Format::Yaml, "base: &b {x: 1, y: [2]}\ncopy: *b\n"),
            [
                ("base.x".to_string(), Some(1), json!(1)),
                ("base.y[0]".to_string(), Some(1), json!(2)),
                ("copy.x".to_string(), Some(2), json!(1)),
                ("copy.y[0]".to_string(), Some(2), json!(2)),
            ]
        );
    }

    #[test]
    fn toml_becomes_the_same_kind_of_value() {
        let text = "title = \"x\"\ncount = 3\nhex = 0xff\nratio = 0.5\nflag = true\nwhen = 2026-01-02T03:04:05Z\nday = 2026-01-02\nlist = [1, 2]\n\n[package]\nname = \"prio\"\n\n[[bin]]\nname = \"a\"\n\n[[bin]]\nname = \"b\"\n";
        let value = parse_toml(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            value,
            json!({
                "title": "x", "count": 3, "hex": 255, "ratio": 0.5, "flag": true,
                "when": "2026-01-02T03:04:05Z", "day": "2026-01-02", "list": [1, 2],
                "package": {"name": "prio"},
                "bin": [{"name": "a"}, {"name": "b"}]
            })
        );
        // Keys stay in the order they were written.
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys[..3], ["title", "count", "hex"]);
        let found = all(Format::Toml, text);
        let find = |path: &str| found.iter().find(|leaf| leaf.0 == path).unwrap();
        assert_eq!(find("package.name").1, Some(11));
        assert_eq!(find("bin[1].name").1, Some(17));
        assert_eq!(find("list[1]").2, json!(2));

        for (text, message) in [
            ("a = 1\na = 2\n", "line 2"),
            ("a = inf\n", "not finite"),
            ("a = nan\n", "not finite"),
            ("a = 9223372036854775808\n", "does not fit 64 bits"),
            ("a = \n", "line 1"),
        ] {
            let error = parse_toml(text).unwrap_err();
            assert!(error.contains(message), "{text:?}: {error}");
        }
    }

    #[test]
    fn json_is_json() {
        let found = all(Format::Json, "{\"a\": [1, {\"b\": null}], \"c\": \"x\"}");
        let paths: Vec<&str> = found.iter().map(|leaf| leaf.0.as_str()).collect();
        assert_eq!(paths, ["a[0]", "a[1].b", "c"]);
        assert!(found.iter().all(|leaf| leaf.1.is_none()));
        assert!(parse_json("{not json").is_err());
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        assert!(parse_json(&deep).is_err());
    }

    #[test]
    fn recording_is_bounded_by_what_was_asked_for() {
        let text = "a: 1\nb: 2\nc: 3\nd: a long value\n";
        let found = leaves(Format::Yaml, text, 2, 6).unwrap();
        assert_eq!(found.total, 4);
        assert_eq!(found.leaves.len(), 2);
        let found = leaves(Format::Yaml, text, 10, 6).unwrap();
        assert_eq!(found.leaves[3].value, json!("a long"));
        assert!(found.leaves[3].truncated);
        assert!(!found.leaves[0].truncated);
        // What aliases repeat counts, also beyond what is recorded.
        let found = leaves(Format::Yaml, "a: &a [1, 2, 3]\nb: [*a, *a]\n", 4, 10).unwrap();
        assert_eq!(found.total, 9);
        assert_eq!(found.leaves.len(), 4);
        assert_eq!(found.leaves[3].path, "b[0][0]");
    }

    /// One very long key above very many scalars. If every scalar's path
    /// were written out in full, this megabyte of text would cost tens of
    /// gigabytes.
    #[test]
    fn a_long_key_above_many_scalars_costs_no_more_than_the_text() {
        let key = "k".repeat(400_000);
        let items = 100_000;
        for (format, text) in [
            // A key this long has to be written as an explicit key.
            (
                Format::Yaml,
                format!("? {key}\n:\n{}", "  - 1\n".repeat(items)),
            ),
            (
                Format::Json,
                format!("{{\"{key}\": [{}1]}}", "1,".repeat(items - 1)),
            ),
            (
                Format::Toml,
                format!("{key} = [{}1]\n", "1,".repeat(items - 1)),
            ),
        ] {
            let found = leaves(format, &text, 5_000, 400).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(found.total, items, "{format:?}");
            assert_eq!(found.leaves.len(), 5_000, "{format:?}");
            let path = &found.leaves[4_999].path;
            // The path is cut, and says so.
            assert!(path.starts_with("kkkk"), "{format:?}");
            assert!(path.ends_with('…'), "{format:?}");
            assert_eq!(path.chars().count(), MAX_PATH_CHARS + 1, "{format:?}");
        }
        // A short path is whole; a long one keeps its beginning.
        let found = leaves(Format::Json, "{\"a\": {\"b\": [1]}}", 10, 10).unwrap();
        assert_eq!(found.leaves[0].path, "a.b[0]");
    }

    #[test]
    fn lines_are_found_without_counting_from_the_start() {
        let lines = Lines::of("a\nbb\n\nccc");
        let found: Vec<u32> = [0, 1, 2, 3, 4, 5, 6, 8, 100]
            .iter()
            .map(|offset| lines.line(*offset))
            .collect();
        assert_eq!(found, [1, 1, 2, 2, 2, 3, 4, 4, 4]);
        assert_eq!(Lines::of("").line(0), 1);
    }
}
