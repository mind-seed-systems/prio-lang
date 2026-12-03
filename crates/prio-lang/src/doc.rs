//! The Prio document format.
//!
//! A `.prio` file is a line-oriented document: a title, header fields, and
//! sections introduced by `## kind name`. Fields are `key: value` lines. The
//! format is described in `docs/spec/document.md`; this module turns text
//! into a [`Document`] and never executes anything.

use crate::diag::Diagnostic;
use crate::source::{SourceFile, Span};
use crate::types::{Type, parse_type};

/// The current version of the document format and language.
pub const LANGUAGE_VERSION: &str = "0.0.3";

/// The format revision that introduces local function imports.
pub const IMPORT_LANGUAGE_VERSION: &str = "0.0.4";

/// The previous heading-based format, with the same grammar and semantics.
pub const LEGACY_LANGUAGE_VERSION: &str = "0.0.1";

const LANGUAGE_VERSION_LABELS: [&str; 5] = [
    IMPORT_LANGUAGE_VERSION,
    LANGUAGE_VERSION,
    LEGACY_LANGUAGE_VERSION,
    "0.3",
    "0.1",
];

/// What a section declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SectionKind {
    Record,
    Schema,
    Index,
    Subagent,
    Script,
    Import,
    Export,
}

impl SectionKind {
    pub const ALL: [SectionKind; 7] = [
        SectionKind::Record,
        SectionKind::Schema,
        SectionKind::Index,
        SectionKind::Subagent,
        SectionKind::Script,
        SectionKind::Import,
        SectionKind::Export,
    ];

    pub fn parse(text: &str) -> Option<SectionKind> {
        SectionKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SectionKind::Record => "record",
            SectionKind::Schema => "schema",
            SectionKind::Index => "index",
            SectionKind::Subagent => "subagent",
            SectionKind::Script => "script",
            SectionKind::Import => "import",
            SectionKind::Export => "export",
        }
    }
}

/// A piece of text with its position.
#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    pub text: String,
    pub span: Span,
}

/// A reference to a record: `@id` or `@namespace/id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub namespace: Option<String>,
    pub id: String,
}

/// How a value is laid out in the file. Formatting keeps the layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// On the field's line.
    Inline,
    /// A fenced block below the field.
    Block { lang: String, fence: usize },
    /// A `- item` list below the field.
    Bullets,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ValueKind {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Ref(Reference),
    List(Vec<Value>),
    Record(Vec<(Ident, Value)>),
    /// A schema type; only fields of `schema` sections hold one.
    Type(Type),
}

/// A field value.
#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    pub kind: ValueKind,
    pub span: Span,
    /// The source text of an unquoted scalar.
    pub raw: Option<String>,
    pub layout: Layout,
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            ValueKind::Str(text) => Some(text),
            _ => None,
        }
    }

    /// The value as text: a string, or the source text of an unquoted scalar
    /// (so that `0.1` stays `0.1` rather than becoming a float).
    pub fn as_text(&self) -> Option<&str> {
        match (&self.kind, &self.raw) {
            (ValueKind::Str(text), _) => Some(text),
            (
                ValueKind::Null | ValueKind::Bool(_) | ValueKind::Int(_) | ValueKind::Float(_),
                Some(raw),
            ) => Some(raw),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match &self.kind {
            ValueKind::List(items) => Some(items),
            _ => None,
        }
    }

    /// What kind of value this is, for messages.
    pub fn describe(&self) -> &'static str {
        match &self.kind {
            ValueKind::Null => "null",
            ValueKind::Bool(_) => "a boolean",
            ValueKind::Int(_) => "an integer",
            ValueKind::Float(_) => "a float",
            ValueKind::Str(_) => "a string",
            ValueKind::Ref(_) => "a reference",
            ValueKind::List(_) => "a list",
            ValueKind::Record(_) => "a record",
            ValueKind::Type(_) => "a type",
        }
    }
}

/// A `key: value` line with the comment lines above it.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub key: Ident,
    pub value: Value,
    pub comments: Vec<String>,
}

/// The code of a `script` section.
#[derive(Debug, Clone, PartialEq)]
pub struct Code {
    pub lang: String,
    /// The code itself, without the fence lines.
    pub span: Span,
    pub fence: usize,
    pub comments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub kind: SectionKind,
    pub name: Ident,
    /// `## record id : Schema`.
    pub schema: Option<Ident>,
    pub fields: Vec<Field>,
    pub code: Option<Code>,
    /// A code block was written but could not be the code of the section,
    /// which was reported. The section then has no code, and says so once.
    pub code_rejected: bool,
    pub comments: Vec<String>,
    /// The heading line.
    pub span: Span,
}

impl Section {
    pub fn field(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.key.text == key)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Document {
    pub title: String,
    pub title_span: Span,
    /// Comment lines above the title.
    pub comments: Vec<String>,
    pub fields: Vec<Field>,
    pub sections: Vec<Section>,
    /// Comment lines after the last field or section.
    pub trailing: Vec<String>,
}

impl Document {
    pub fn field(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.key.text == key)
    }

    /// Validates the version before a reader interprets or rewrites the document.
    pub fn language_version(&self) -> Result<&'static str, Diagnostic> {
        let Some(field) = self.field("prio") else {
            return Err(Diagnostic::error(
                "P0020",
                self.title_span,
                format!(
                    "the document does not state its language version; add 'prio: {LANGUAGE_VERSION}'"
                ),
            ));
        };
        let message = match field.value.as_text() {
            Some(version) => {
                if let Some(label) = LANGUAGE_VERSION_LABELS
                    .into_iter()
                    .find(|&label| label == version)
                {
                    return Ok(label);
                }
                format!(
                    "unsupported language version '{version}'; this toolchain reads {IMPORT_LANGUAGE_VERSION}, {LANGUAGE_VERSION} and {LEGACY_LANGUAGE_VERSION} and the short aliases of the latter two"
                )
            }
            None => format!("'prio' must be the language version, for example {LANGUAGE_VERSION}"),
        };
        Err(Diagnostic::error("P0020", field.value.span, message))
    }

    pub fn namespace(&self) -> Option<&str> {
        self.field("namespace")
            .and_then(|field| field.value.as_text())
    }

    pub fn sections_of(&self, kind: SectionKind) -> impl Iterator<Item = &Section> {
        self.sections
            .iter()
            .filter(move |section| section.kind == kind)
    }
}

// ----- names ------------------------------------------------------------

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// A key: a letter or underscore, then letters, digits, `_` and `-`.
pub fn is_key(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(is_name_start) && chars.all(is_name_char)
}

/// A name: one or more dot-separated parts. The first part is a key; later
/// parts may also start with a digit.
pub fn is_name(text: &str) -> bool {
    let mut parts = text.split('.');
    parts.next().is_some_and(is_key)
        && parts.all(|part| !part.is_empty() && part.chars().all(is_name_char))
}

// ----- strings ----------------------------------------------------------

/// Whether a string can be written without quotes on a field line.
pub fn is_bare_safe(text: &str) -> bool {
    if text.is_empty() || text != text.trim() || text.contains(['\n', '\r', '\t']) {
        return false;
    }
    if text.chars().any(char::is_control) {
        return false;
    }
    if text.starts_with(['"', '[', '{', '@', '`', '>', '#'])
        || text == "-"
        || text.starts_with("- ")
    {
        return false;
    }
    matches!(classify(text), Ok(ValueKind::Str(_)))
}

/// Whether a string can be written without quotes inside `[...]` or `{...}`.
fn is_item_safe(text: &str) -> bool {
    is_bare_safe(text) && !text.contains([',', ']', '}', '[', '{', ':'])
}

/// The quoted form of a string.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Reads a quoted string at the start of `text`. Returns the string and the
/// number of bytes read, or a message and the offset it applies to.
pub fn unquote(text: &str) -> Result<(String, usize), (String, usize)> {
    let mut chars = text.char_indices();
    if chars.next().map(|(_, c)| c) != Some('"') {
        return Err(("expected '\"'".to_string(), 0));
    }
    let mut out = String::new();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Ok((out, at + 1)),
            '\\' => match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, 'n')) => out.push('\n'),
                Some((_, 'r')) => out.push('\r'),
                Some((_, 't')) => out.push('\t'),
                Some((_, 'u')) => {
                    if chars.next().map(|(_, c)| c) != Some('{') {
                        return Err(("expected '{' after '\\u'".to_string(), at));
                    }
                    let mut code = 0u32;
                    let mut digits = 0;
                    loop {
                        match chars.next() {
                            Some((_, '}')) => break,
                            Some((_, c)) if c.is_ascii_hexdigit() && digits < 6 => {
                                code = code * 16 + c.to_digit(16).unwrap_or(0);
                                digits += 1;
                            }
                            _ => return Err(("malformed '\\u{...}' escape".to_string(), at)),
                        }
                    }
                    match (digits, char::from_u32(code)) {
                        (1.., Some(c)) => out.push(c),
                        _ => {
                            return Err((
                                "'\\u{...}' is not a Unicode scalar value".to_string(),
                                at,
                            ));
                        }
                    }
                }
                _ => {
                    return Err((
                        "unknown escape; use \\\\, \\\", \\n, \\r, \\t or \\u{...}".to_string(),
                        at,
                    ));
                }
            },
            c => out.push(c),
        }
    }
    Err(("unterminated string".to_string(), text.len()))
}

/// The type of an unquoted scalar, from its spelling alone.
fn classify(text: &str) -> Result<ValueKind, String> {
    match text {
        "null" => return Ok(ValueKind::Null),
        "true" => return Ok(ValueKind::Bool(true)),
        "false" => return Ok(ValueKind::Bool(false)),
        _ => {}
    }
    let digits = text.strip_prefix('-').unwrap_or(text);
    let is_integer = |part: &str| {
        part == "0"
            || (!part.is_empty()
                && !part.starts_with('0')
                && part.bytes().all(|b| b.is_ascii_digit()))
    };
    if is_integer(digits) {
        return text
            .parse::<i64>()
            .map(ValueKind::Int)
            .map_err(|_| "integer out of range; quote it to keep it as text".to_string());
    }
    if let Some((whole, rest)) = digits.split_once('.')
        && is_integer(whole)
    {
        let (fraction, exponent) = match rest.split_once(['e', 'E']) {
            Some((fraction, exponent)) => (fraction, Some(exponent)),
            None => (rest, None),
        };
        let fraction_ok = !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit());
        let exponent_ok = exponent.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit())
        });
        if fraction_ok && exponent_ok {
            return match text.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(ValueKind::Float(f)),
                _ => Err("float out of range; quote it to keep it as text".to_string()),
            };
        }
    }
    Ok(ValueKind::Str(text.to_string()))
}

// ----- inline values ----------------------------------------------------

/// How deeply lists and inline records may nest. Everything that reads a
/// value afterwards follows its nesting, so the bound is set where values
/// are made.
pub const MAX_VALUE_DEPTH: usize = 64;

struct Inline<'a> {
    text: &'a str,
    pos: usize,
    /// Offset of `text` in the file.
    base: usize,
    /// How many lists and records the position is inside of.
    depth: usize,
}

type Parsed<T> = Result<T, Diagnostic>;

impl Inline<'_> {
    fn span(&self, start: usize, end: usize) -> Span {
        Span::new(self.base + start, self.base + end)
    }

    fn error(&self, code: &'static str, at: usize, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(
            code,
            self.span(at, (at + 1).min(self.text.len()).max(at)),
            message,
        )
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn skip_ws(&mut self) {
        while self.peek() == Some(' ') {
            self.pos += 1;
        }
    }

    /// Reads a list or a record, which is one level deeper than where it is
    /// written.
    fn nested(&mut self, read: fn(&mut Self) -> Parsed<Value>) -> Parsed<Value> {
        if self.depth >= MAX_VALUE_DEPTH {
            return Err(self.error(
                "P0109",
                self.pos,
                format!("lists and records nest at most {MAX_VALUE_DEPTH} deep"),
            ));
        }
        self.depth += 1;
        let value = read(self);
        self.depth -= 1;
        value
    }

    /// A value that is an element of a list or a record.
    fn item(&mut self) -> Parsed<Value> {
        self.skip_ws();
        let start = self.pos;
        match self.peek() {
            Some('"') => self.quoted(),
            Some('[') => self.nested(Self::list),
            Some('{') => self.nested(Self::record),
            Some('@') => self.reference(),
            _ => {
                while let Some(c) = self.peek() {
                    if matches!(c, ',' | ']' | '}') {
                        break;
                    }
                    // Unquoted text inside a list or a record holds none of
                    // these. Otherwise a forgotten comma would turn two
                    // fields into one string without a word.
                    if matches!(c, '[' | '{' | ':') {
                        return Err(self.error(
                            "P0105",
                            self.pos,
                            format!(
                                "unexpected '{c}': a ',' is missing before it, or the text needs quotes"
                            ),
                        ));
                    }
                    self.pos += c.len_utf8();
                }
                let raw = self.text[start..self.pos].trim_end();
                if raw.is_empty() {
                    return Err(self.error("P0101", start, "expected a value"));
                }
                self.scalar(raw, start)
            }
        }
    }

    fn scalar(&self, raw: &str, start: usize) -> Parsed<Value> {
        let span = self.span(start, start + raw.len());
        match classify(raw) {
            Ok(kind) => Ok(Value {
                kind,
                span,
                raw: Some(raw.to_string()),
                layout: Layout::Inline,
            }),
            Err(message) => Err(Diagnostic::error("P0102", span, message)),
        }
    }

    fn quoted(&mut self) -> Parsed<Value> {
        let start = self.pos;
        match unquote(&self.text[start..]) {
            Ok((text, used)) => {
                self.pos += used;
                Ok(Value {
                    kind: ValueKind::Str(text),
                    span: self.span(start, self.pos),
                    raw: None,
                    layout: Layout::Inline,
                })
            }
            Err((message, at)) => Err(self.error("P0103", start + at, message)),
        }
    }

    fn reference(&mut self) -> Parsed<Value> {
        let start = self.pos;
        self.pos += 1;
        let begin = self.pos;
        while let Some(c) = self.peek() {
            if is_name_char(c) || c == '.' || c == '/' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let path = &self.text[begin..self.pos];
        let (namespace, id) = match path.split_once('/') {
            Some((namespace, id)) => (Some(namespace), id),
            None => (None, path),
        };
        if !is_name(id) || namespace.is_some_and(|n| !is_name(n)) {
            return Err(self.error(
                "P0104",
                start,
                "malformed reference; write '@id' or '@namespace/id'",
            ));
        }
        Ok(Value {
            kind: ValueKind::Ref(Reference {
                namespace: namespace.map(str::to_string),
                id: id.to_string(),
            }),
            span: self.span(start, self.pos),
            raw: None,
            layout: Layout::Inline,
        })
    }

    fn list(&mut self) -> Parsed<Value> {
        let start = self.pos;
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.pos += 1;
        } else {
            loop {
                items.push(self.item()?);
                self.skip_ws();
                match self.peek() {
                    Some(',') => self.pos += 1,
                    Some(']') => {
                        self.pos += 1;
                        break;
                    }
                    _ => return Err(self.error("P0105", self.pos, "expected ',' or ']' in list")),
                }
            }
        }
        Ok(Value {
            kind: ValueKind::List(items),
            span: self.span(start, self.pos),
            raw: None,
            layout: Layout::Inline,
        })
    }

    fn record(&mut self) -> Parsed<Value> {
        let start = self.pos;
        self.pos += 1;
        let mut fields: Vec<(Ident, Value)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.pos += 1;
        } else {
            loop {
                self.skip_ws();
                let key_start = self.pos;
                let key = if self.peek() == Some('"') {
                    match unquote(&self.text[key_start..]) {
                        Ok((text, used)) => {
                            self.pos += used;
                            text
                        }
                        Err((message, at)) => {
                            return Err(self.error("P0103", key_start + at, message));
                        }
                    }
                } else {
                    while self.peek().is_some_and(is_name_char) {
                        self.pos += 1;
                    }
                    let key = &self.text[key_start..self.pos];
                    if !is_key(key) {
                        return Err(self.error("P0106", key_start, "expected a key in record"));
                    }
                    key.to_string()
                };
                let key_span = self.span(key_start, self.pos);
                self.skip_ws();
                if self.peek() != Some(':') {
                    return Err(self.error("P0106", self.pos, "expected ':' after the key"));
                }
                self.pos += 1;
                if fields.iter().any(|(existing, _)| existing.text == key) {
                    return Err(Diagnostic::error(
                        "P0010",
                        key_span,
                        format!("duplicate key '{key}'"),
                    ));
                }
                let value = self.item()?;
                fields.push((
                    Ident {
                        text: key,
                        span: key_span,
                    },
                    value,
                ));
                self.skip_ws();
                match self.peek() {
                    Some(',') => self.pos += 1,
                    Some('}') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        return Err(self.error("P0105", self.pos, "expected ',' or '}' in record"));
                    }
                }
            }
        }
        Ok(Value {
            kind: ValueKind::Record(fields),
            span: self.span(start, self.pos),
            raw: None,
            layout: Layout::Inline,
        })
    }
}

/// Parses the value text of a field line.
fn parse_inline(text: &str, base: usize) -> Parsed<Value> {
    let trimmed = text.trim_end();
    let mut inline = Inline {
        text: trimmed,
        pos: 0,
        base,
        depth: 0,
    };
    let structured = matches!(inline.peek(), Some('"' | '[' | '{' | '@'));
    if !structured {
        return inline.scalar(trimmed, 0);
    }
    let value = inline.item()?;
    if inline.pos != trimmed.len() {
        return Err(inline.error("P0107", inline.pos, "unexpected text after the value"));
    }
    Ok(value)
}

// ----- lines ------------------------------------------------------------

struct Line<'a> {
    text: &'a str,
    start: usize,
}

impl Line<'_> {
    fn span(&self) -> Span {
        Span::new(self.start, self.start + self.text.len())
    }

    fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// The length and info word of a fence opening.
    fn fence(&self) -> Option<(usize, &str)> {
        let ticks = self.text.bytes().take_while(|b| *b == b'`').count();
        if ticks < 3 {
            return None;
        }
        let info = self.text[ticks..].trim();
        if info.contains('`') || info.contains(' ') {
            return None;
        }
        Some((ticks, info))
    }
}

/// Parses a document. The result is as complete as the errors allow.
pub fn parse_document(file: &SourceFile) -> (Document, Vec<Diagnostic>) {
    let mut lines = Vec::new();
    let mut offset = 0;
    for text in file.text.split('\n') {
        lines.push(Line {
            text,
            start: offset,
        });
        offset += text.len() + 1;
    }
    if file.text.ends_with('\n') {
        lines.pop();
    }
    let mut parser = DocParser {
        text: &file.text,
        lines,
        at: 0,
        document: Document::default(),
        diagnostics: Vec::new(),
        comments: Vec::new(),
    };
    parser.run();
    (parser.document, parser.diagnostics)
}

struct DocParser<'a> {
    text: &'a str,
    lines: Vec<Line<'a>>,
    at: usize,
    document: Document,
    diagnostics: Vec<Diagnostic>,
    comments: Vec<String>,
}

impl DocParser<'_> {
    fn error(&mut self, code: &'static str, span: Span, message: impl Into<String>) {
        self.diagnostics
            .push(Diagnostic::error(code, span, message));
    }

    fn run(&mut self) {
        let mut has_title = false;
        while self.at < self.lines.len() {
            let (text, span, start, blank, fenced) = {
                let line = &self.lines[self.at];
                (
                    line.text,
                    line.span(),
                    line.start,
                    line.is_blank(),
                    line.fence().is_some(),
                )
            };
            if blank {
                self.at += 1;
                continue;
            }
            if let Some(comment) = text.strip_prefix('>') {
                self.comments.push(
                    comment
                        .strip_prefix(' ')
                        .unwrap_or(comment)
                        .trim_end()
                        .to_string(),
                );
                self.at += 1;
                continue;
            }
            if !has_title {
                has_title = true;
                match text.strip_prefix("# ") {
                    Some(title) if !title.trim().is_empty() => {
                        self.document.title = title.trim().to_string();
                        self.document.title_span = span;
                        self.document.comments = std::mem::take(&mut self.comments);
                        self.at += 1;
                        continue;
                    }
                    _ => {
                        self.error(
                            "P0001",
                            span,
                            "a Prio document starts with a title line: '# Title'",
                        );
                        // Keep reading: the line may still be a field or a section.
                    }
                }
            }
            if let Some(rest) = text.strip_prefix("## ") {
                self.section_heading(rest, start + 3, span);
                self.at += 1;
                continue;
            }
            if text.starts_with('#') {
                self.error(
                    "P0003",
                    span,
                    "unexpected heading; a document has one '# Title' and sections start with '## kind name'",
                );
                self.at += 1;
                continue;
            }
            if fenced {
                self.bare_fence();
                continue;
            }
            if text == "-" || text.starts_with("- ") {
                self.error(
                    "P0007",
                    span,
                    "a list item must follow a field that has no value on its line",
                );
                self.at += 1;
                continue;
            }
            self.field_line();
        }
        self.document.trailing = std::mem::take(&mut self.comments);
    }

    fn section_heading(&mut self, rest: &str, base: usize, line_span: Span) {
        let comments = std::mem::take(&mut self.comments);
        let rest = rest.trim_end();
        let kind_len = rest.find(' ').unwrap_or(rest.len());
        let kind_text = &rest[..kind_len];
        let kind_span = Span::new(base, base + kind_len);
        let Some(kind) = SectionKind::parse(kind_text) else {
            self.error(
                "P0004",
                kind_span,
                format!(
                    "unknown section kind '{kind_text}'; expected record, schema, index, subagent or script"
                ),
            );
            // Fields that follow belong to nothing: collect them under a
            // placeholder so that they do not land in the previous section.
            self.document.sections.push(Section {
                kind: SectionKind::Record,
                name: Ident {
                    text: String::new(),
                    span: kind_span,
                },
                schema: None,
                fields: Vec::new(),
                code: None,
                code_rejected: false,
                comments,
                span: line_span,
            });
            return;
        };
        if matches!(kind, SectionKind::Import | SectionKind::Export)
            && self
                .document
                .field("prio")
                .and_then(|field| field.value.as_text())
                != Some(IMPORT_LANGUAGE_VERSION)
        {
            self.error(
                "P0030",
                kind_span,
                format!("{kind_text} sections require 'prio: {IMPORT_LANGUAGE_VERSION}'"),
            );
        }
        let after_kind = &rest[kind_len..];
        let name_start = kind_len + (after_kind.len() - after_kind.trim_start().len());
        let colon = rest[name_start..].find(':').map(|at| name_start + at);
        let name_text = rest[name_start..colon.unwrap_or(rest.len())].trim_end();
        let name_span = Span::new(base + name_start, base + name_start + name_text.len());
        if !is_name(name_text) {
            self.error(
                "P0004",
                if name_text.is_empty() {
                    line_span
                } else {
                    name_span
                },
                format!("a section heading is '## {kind_text} name'; '{name_text}' is not a name"),
            );
        }
        let schema = match colon {
            Some(colon) => {
                let after_colon = &rest[colon + 1..];
                let schema_start = colon + 1 + (after_colon.len() - after_colon.trim_start().len());
                let schema_text = after_colon.trim();
                let schema_span = Span::new(
                    base + schema_start,
                    base + schema_start + schema_text.len().max(1),
                );
                if kind != SectionKind::Record {
                    self.error(
                        "P0004",
                        schema_span,
                        "only a record section names a schema after ':'",
                    );
                    None
                } else if !is_name(schema_text) {
                    self.error("P0004", schema_span, "expected a schema name after ':'");
                    None
                } else {
                    Some(Ident {
                        text: schema_text.to_string(),
                        span: schema_span,
                    })
                }
            }
            None => None,
        };
        let duplicate = self.document.sections.iter().any(|section| {
            section.kind == kind && section.name.text == name_text && !name_text.is_empty()
        });
        if duplicate {
            self.error(
                "P0011",
                name_span,
                format!("duplicate {kind_text} '{name_text}' in this document"),
            );
        }
        self.document.sections.push(Section {
            kind,
            name: Ident {
                text: name_text.to_string(),
                span: name_span,
            },
            schema,
            fields: Vec::new(),
            code: None,
            code_rejected: false,
            comments,
            span: line_span,
        });
    }

    /// Reads a fenced block starting at the current line. Returns the content
    /// span, or `None` (after reporting) when the fence is not closed.
    fn fenced(&mut self) -> Option<(Span, String, usize)> {
        let open = &self.lines[self.at];
        let (ticks, info) = open.fence()?;
        let open_span = open.span();
        let info = info.to_string();
        let content_start = open.start + open.text.len() + 1;
        let mut index = self.at + 1;
        while index < self.lines.len() {
            let line = &self.lines[index];
            let closing = line.text.trim_end();
            if closing.len() == ticks && closing.bytes().all(|b| b == b'`') {
                let content_end = if index == self.at + 1 {
                    content_start
                } else {
                    line.start - 1
                };
                self.at = index + 1;
                return Some((Span::new(content_start, content_end), info, ticks));
            }
            index += 1;
        }
        self.error(
            "P0008",
            open_span,
            format!("this fenced block is never closed; end it with a line of {ticks} backticks"),
        );
        self.at = self.lines.len();
        None
    }

    fn bare_fence(&mut self) {
        let span = self.lines[self.at].span();
        let comments = std::mem::take(&mut self.comments);
        let in_script = self
            .document
            .sections
            .last()
            .is_some_and(|section| section.kind == SectionKind::Script);
        let Some((content, lang, fence)) = self.fenced() else {
            return;
        };
        if !in_script {
            self.error(
                "P0006",
                span,
                "a fenced block must follow a field that has no value on its line, or be the code of a script section",
            );
            return;
        }
        if lang != "lua" {
            self.error(
                "P0006",
                span,
                "the code of a script section is a ```lua block",
            );
            if let Some(section) = self.document.sections.last_mut() {
                section.code_rejected = true;
            }
            return;
        }
        let Some(section) = self.document.sections.last_mut() else {
            return;
        };
        if section.code.is_some() {
            self.diagnostics.push(Diagnostic::error(
                "P0006",
                span,
                "a script section has one code block; start another '## script name' section",
            ));
            return;
        }
        section.code = Some(Code {
            lang,
            span: content,
            fence,
            comments,
        });
    }

    fn field_line(&mut self) {
        let line = &self.lines[self.at];
        let (text, start, span) = (line.text, line.start, line.span());
        let in_schema = self
            .document
            .sections
            .last()
            .is_some_and(|section| section.kind == SectionKind::Schema);
        let key_len = if text.starts_with('*') {
            1
        } else {
            text.char_indices()
                .find(|(_, c)| !is_name_char(*c))
                .map(|(index, _)| index)
                .unwrap_or(text.len())
        };
        let key = &text[..key_len];
        let rest = &text[key_len..];
        let key_span = Span::new(start, start + key_len);
        let key_ok = is_key(key) || (key == "*" && in_schema);
        if !key_ok || !rest.starts_with(':') {
            let message = if text.starts_with([' ', '\t']) {
                "unexpected indentation; fields start at the beginning of the line"
            } else {
                "expected 'key: value', a '## kind name' heading, a '- item' or a '> comment'"
            };
            self.error("P0005", span, message);
            self.at += 1;
            return;
        }
        let after_colon = &rest[1..];
        let comments = std::mem::take(&mut self.comments);
        self.at += 1;
        let value = if after_colon.trim().is_empty() {
            self.block_value(key, key_span)
        } else if !after_colon.starts_with(' ') {
            self.error("P0005", span, "expected a space after ':'");
            None
        } else {
            let leading = after_colon.len() - after_colon.trim_start().len();
            let value_text = &after_colon[leading..];
            let base = start + key_len + 1 + leading;
            if in_schema {
                match parse_type(value_text.trim_end()) {
                    Ok(parsed) => Some(Value {
                        kind: ValueKind::Type(parsed),
                        span: Span::new(base, base + value_text.trim_end().len()),
                        raw: None,
                        layout: Layout::Inline,
                    }),
                    Err((message, at)) => {
                        self.error("P0108", Span::new(base + at, base + at + 1), message);
                        None
                    }
                }
            } else {
                match parse_inline(value_text, base) {
                    Ok(value) => Some(value),
                    Err(diagnostic) => {
                        self.diagnostics.push(diagnostic);
                        None
                    }
                }
            }
        };
        let Some(value) = value else {
            return;
        };
        let field = Field {
            key: Ident {
                text: key.to_string(),
                span: key_span,
            },
            value,
            comments,
        };
        let fields = match self.document.sections.last_mut() {
            Some(section) => &mut section.fields,
            None => &mut self.document.fields,
        };
        if fields
            .iter()
            .any(|existing| existing.key.text == field.key.text)
        {
            self.diagnostics.push(Diagnostic::error(
                "P0010",
                key_span,
                format!("duplicate key '{key}'"),
            ));
            return;
        }
        fields.push(field);
    }

    /// The value of a field whose line ends at the colon: a fenced block or a
    /// bullet list on the following lines.
    fn block_value(&mut self, key: &str, key_span: Span) -> Option<Value> {
        let Some(next) = self.lines.get(self.at) else {
            self.error(
                "P0009",
                key_span,
                format!("field '{key}' has no value; write null or \"\""),
            );
            return None;
        };
        if next.fence().is_some() {
            let start = next.start;
            let (content, lang, fence) = self.fenced()?;
            let text = self.lines_text(content);
            return Some(Value {
                kind: ValueKind::Str(text),
                span: Span::new(start, content.end as usize),
                raw: None,
                layout: Layout::Block { lang, fence },
            });
        }
        if next.text == "-" || next.text.starts_with("- ") {
            let start = next.start;
            let mut end = start;
            let mut items = Vec::new();
            let mut failed = false;
            while let Some(line) = self.lines.get(self.at) {
                let Some(item) =
                    line.text
                        .strip_prefix("- ")
                        .or(if line.text == "-" { Some("") } else { None })
                else {
                    break;
                };
                end = line.start + line.text.len();
                let base = line.start + 2;
                let leading = item.len() - item.trim_start().len();
                self.at += 1;
                if item.trim().is_empty() {
                    self.diagnostics.push(Diagnostic::error(
                        "P0101",
                        Span::new(base.min(end), end),
                        "expected a value after '- '",
                    ));
                    failed = true;
                    continue;
                }
                match parse_inline(&item[leading..], base + leading) {
                    Ok(value) => items.push(value),
                    Err(diagnostic) => {
                        self.diagnostics.push(diagnostic);
                        failed = true;
                    }
                }
            }
            if failed {
                return None;
            }
            return Some(Value {
                kind: ValueKind::List(items),
                span: Span::new(start, end),
                raw: None,
                layout: Layout::Bullets,
            });
        }
        self.error(
            "P0009",
            key_span,
            format!("field '{key}' has no value; write null or \"\""),
        );
        None
    }

    fn lines_text(&self, span: Span) -> String {
        self.text[span.start as usize..span.end as usize].to_string()
    }
}

/// The inline spelling of a value, as the formatter writes it.
pub fn render_inline(value: &Value, top_level: bool) -> String {
    match &value.kind {
        ValueKind::Null => "null".to_string(),
        ValueKind::Bool(b) => b.to_string(),
        ValueKind::Int(i) => i.to_string(),
        ValueKind::Float(_) => value.raw.clone().unwrap_or_else(|| "0.0".to_string()),
        ValueKind::Str(text) => {
            let safe = if top_level {
                is_bare_safe(text)
            } else {
                is_item_safe(text)
            };
            if safe { text.clone() } else { quote(text) }
        }
        ValueKind::Ref(reference) => match &reference.namespace {
            Some(namespace) => format!("@{}/{}", namespace, reference.id),
            None => format!("@{}", reference.id),
        },
        ValueKind::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| render_inline(item, false))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ValueKind::Record(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, item)| {
                    let key = if is_key(&key.text) {
                        key.text.clone()
                    } else {
                        quote(&key.text)
                    };
                    format!("{}: {}", key, render_inline(item, false))
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ValueKind::Type(parsed) => parsed.render(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> (Document, Vec<Diagnostic>) {
        parse_document(&SourceFile::new("t.prio", text.to_string()))
    }

    fn ok(text: &str) -> Document {
        let (document, diagnostics) = parse(text);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        document
    }

    fn codes(text: &str) -> Vec<&'static str> {
        parse(text).1.iter().map(|d| d.code).collect()
    }

    #[test]
    fn header_sections_and_scalars() {
        let document = ok(
            "# Example\n\nprio: 0.0.1\nnamespace: example.docs\n\n> A decision.\n## record decision.one\ntitle: Prio: a language\ncount: 3\nratio: 0.5\nopen: true\nnothing: null\nwhen: 2026-01-02\n",
        );
        assert_eq!(document.title, "Example");
        assert_eq!(
            document.field("prio").unwrap().value.as_text(),
            Some("0.0.1")
        );
        assert_eq!(document.namespace(), Some("example.docs"));
        let record = &document.sections[0];
        assert_eq!(record.kind, SectionKind::Record);
        assert_eq!(record.name.text, "decision.one");
        assert_eq!(record.comments, ["A decision."]);
        assert_eq!(
            record.field("title").unwrap().value.as_str(),
            Some("Prio: a language")
        );
        assert_eq!(record.field("count").unwrap().value.kind, ValueKind::Int(3));
        assert_eq!(
            record.field("ratio").unwrap().value.kind,
            ValueKind::Float(0.5)
        );
        assert_eq!(
            record.field("open").unwrap().value.kind,
            ValueKind::Bool(true)
        );
        assert_eq!(record.field("nothing").unwrap().value.kind, ValueKind::Null);
        assert_eq!(
            record.field("when").unwrap().value.as_str(),
            Some("2026-01-02")
        );
    }

    #[test]
    fn quoted_lists_records_and_references() {
        let document = ok(
            "# T\n## record r : Thing\ntext: \"a \\\"b\\\" \\u{e9}\\n\"\ntags: [one, \"two, three\", 4, [x]]\npoint: {x: 1, \"y z\": @other.ns/item.1}\nsee: @item\n",
        );
        let record = &document.sections[0];
        assert_eq!(record.schema.as_ref().unwrap().text, "Thing");
        assert_eq!(
            record.field("text").unwrap().value.as_str(),
            Some("a \"b\" é\n")
        );
        let tags = record.field("tags").unwrap().value.as_list().unwrap();
        assert_eq!(tags.len(), 4);
        assert_eq!(tags[1].as_str(), Some("two, three"));
        assert_eq!(tags[2].kind, ValueKind::Int(4));
        let ValueKind::Record(point) = &record.field("point").unwrap().value.kind else {
            panic!()
        };
        assert_eq!(point[1].0.text, "y z");
        assert_eq!(
            point[1].1.kind,
            ValueKind::Ref(Reference {
                namespace: Some("other.ns".into()),
                id: "item.1".into()
            })
        );
    }

    #[test]
    fn blocks_bullets_and_code() {
        let document = ok(
            "# T\n## subagent a\npurpose:\n```text\nline one\n\nline: three\n```\ncapabilities:\n- db:main\n- \"x, y\"\n## script main\n> The code.\n```lua\nlocal x = 1\n-- ## not a heading\n```\n",
        );
        let agent = &document.sections[0];
        assert_eq!(
            agent.field("purpose").unwrap().value.as_str(),
            Some("line one\n\nline: three")
        );
        let capabilities = agent
            .field("capabilities")
            .unwrap()
            .value
            .as_list()
            .unwrap();
        assert_eq!(capabilities[0].as_str(), Some("db:main"));
        assert_eq!(capabilities[1].as_str(), Some("x, y"));
        let code = document.sections[1].code.as_ref().unwrap();
        let file = SourceFile::new("t", "# T\n## subagent a\npurpose:\n```text\nline one\n\nline: three\n```\ncapabilities:\n- db:main\n- \"x, y\"\n## script main\n> The code.\n```lua\nlocal x = 1\n-- ## not a heading\n```\n".to_string());
        assert_eq!(file.slice(code.span), "local x = 1\n-- ## not a heading");
        assert_eq!(code.comments, ["The code."]);
    }

    #[test]
    fn empty_block_is_an_empty_string() {
        let document = ok("# T\n## record r\nbody:\n```\n```\n");
        assert_eq!(
            document.sections[0].field("body").unwrap().value.as_str(),
            Some("")
        );
    }

    #[test]
    fn schema_fields_are_types() {
        let document = ok("# T\n## schema Finding\nid: string\ntags: [string]?\n*: any\n");
        let schema = &document.sections[0];
        assert_eq!(
            schema.field("tags").unwrap().value.kind,
            ValueKind::Type(parse_type("[string]?").unwrap())
        );
        assert!(schema.field("*").is_some());
    }

    #[test]
    fn values_nest_to_a_stated_depth() {
        let nest = |depth: usize| format!("# T\nk: {}x{}\n", "[".repeat(depth), "]".repeat(depth));
        assert!(codes(&nest(MAX_VALUE_DEPTH)).is_empty());
        assert_eq!(codes(&nest(MAX_VALUE_DEPTH + 1)), ["P0109"]);
        // Records count like lists, and so does a mixture.
        let records = format!("# T\nk: {}1{}\n", "{a: ".repeat(65), "}".repeat(65));
        assert_eq!(codes(&records), ["P0109"]);
        let mixed = format!("# T\nk: {}1{}\n", "[{a: ".repeat(33), "}]".repeat(33));
        assert_eq!(codes(&mixed), ["P0109"]);
        // Far beyond the limit a value is refused where it crosses it. This
        // test runs on an ordinary stack: nothing follows the nesting down.
        assert_eq!(
            codes(&format!("# T\nk: {}\n", "[".repeat(1_000_000))),
            ["P0109"]
        );
        assert_eq!(
            codes(&format!("# T\nk: {}\n", "{a: ".repeat(1_000_000))),
            ["P0109"]
        );
        // Siblings do not add up: the depth is that of the nest.
        let wide = format!("# T\nk: [{}]\n", "[x], ".repeat(1000) + "[x]");
        assert!(codes(&wide).is_empty());
    }

    #[test]
    fn structural_errors_are_reported_with_codes() {
        assert_eq!(codes("key: v\n"), ["P0001"]);
        assert_eq!(codes("# T\n## thing x\n"), ["P0004"]);
        assert_eq!(codes("# T\n## record\n"), ["P0004"]);
        assert_eq!(codes("# T\n### deeper\n"), ["P0003"]);
        assert_eq!(codes("# T\nplain prose\n"), ["P0005"]);
        assert_eq!(codes("# T\n  key: v\n"), ["P0005"]);
        assert_eq!(codes("# T\nkey:v\n"), ["P0005"]);
        assert_eq!(codes("# T\nkey:\n"), ["P0009"]);
        assert_eq!(codes("# T\n- item\n"), ["P0007"]);
        assert_eq!(codes("# T\n```lua\nx\n```\n"), ["P0006"]);
        assert_eq!(codes("# T\nkey:\n```\nnever closed\n"), ["P0008"]);
        assert_eq!(codes("# T\na: 1\na: 2\n"), ["P0010"]);
        assert_eq!(codes("# T\n## record r\n## record r\n"), ["P0011"]);
        assert_eq!(codes("# T\nk: [a, b\n"), ["P0105"]);
        // Unquoted text inside a list or a record holds no colon and no
        // bracket: a forgotten comma is an error, not a longer string.
        assert_eq!(codes("# T\nk: {a: 1 b: 2}\n"), ["P0105"]);
        assert_eq!(codes("# T\nk: [db:main]\n"), ["P0105"]);
        assert_eq!(codes("# T\nk: [a [b]]\n"), ["P0105"]);
        assert_eq!(codes("# T\nk: [a {b: 1}]\n"), ["P0105"]);
        assert!(codes("# T\nk: [\"db:main\", {a: \"1 b: 2\"}]\n").is_empty());
        // On a field line the same text is one string to the end of the line.
        assert!(codes("# T\nk: db:main and {more} [text]\n").is_empty());
        assert_eq!(codes("# T\nk: \"open\n"), ["P0103"]);
        assert_eq!(codes("# T\nk: \"a\" b\n"), ["P0107"]);
        assert_eq!(codes("# T\nk: @bad/\n"), ["P0104"]);
        assert_eq!(codes("# T\nk: 99999999999999999999\n"), ["P0102"]);
        assert_eq!(codes("# T\n## schema S\nf: [string\n"), ["P0108"]);
        assert_eq!(codes("# T\n*: any\n"), ["P0005"]);
    }

    #[test]
    fn spellings_that_look_like_other_types_need_quotes() {
        for text in [
            "true", "null", "12", "-3", "1.5", "", " x", "a\nb", "[x", "@x", "- x", "> x",
        ] {
            assert!(!is_bare_safe(text), "{text:?}");
        }
        for text in ["2026-01-02", "0.1.0", "1e5", "db:main", "a: b", "01", "x y"] {
            assert!(is_bare_safe(text), "{text:?}");
        }
    }
}
