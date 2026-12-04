//! Extractors: what the index derives from the text of a document.
//!
//! An extractor reads text and reports the structure it finds, as elements
//! with a kind, a name and a line. It never executes anything, and what it
//! reads is data: nothing in a document tells an extractor what to do.
//!
//! Every extractor says one of three things about a document: what it found,
//! that the document is not of a kind it reads, or that it tried and failed
//! and why. The index records which, so that "nothing was found" and "nobody
//! looked" stay different facts.

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use serde_json::{Value as Json, json};

use super::structured::{self, Format};
use crate::modules::core::markdown_outline;

/// The extractors and their versions. A version changes when the extractor
/// would report something else for the same text; stored extracts of another
/// version are then out of date and `index.rebuild` replaces them.
pub const EXTRACTORS: &[(&str, u32)] = &[
    ("text", 1),
    ("markdown", 1),
    ("structured", 1),
    ("rust", 1),
    ("prio", 5),
];

/// The most elements one extractor records for one document. A document
/// with more is recorded up to here, and the extract says how many were left
/// out.
pub const MAX_ELEMENTS: usize = 5_000;

/// The longest scalar the `structured` extractor records whole.
pub const MAX_VALUE_CHARS: usize = 400;

/// One thing an extractor found.
#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    /// What it is: `heading`, `link`, `key`, `rust.fn`, `prio.record`, …
    pub kind: String,
    pub name: Option<String>,
    /// One-based line in the document, where the extractor knows it.
    pub line: Option<u32>,
    pub data: Json,
}

/// What an extractor says about a document.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// It read the document. `note` says what it left out, if anything.
    Ok {
        elements: Vec<Element>,
        note: Option<String>,
    },
    /// The document is not of a kind this extractor reads.
    NotApplicable,
    /// It is of that kind and could not be read as one.
    Failed(String),
}

impl Outcome {
    /// The status an index records.
    pub fn status(&self) -> &'static str {
        match self {
            Outcome::Ok { .. } => "ok",
            Outcome::NotApplicable => "not-applicable",
            Outcome::Failed(_) => "failed",
        }
    }
}

/// An extractor's result for one document.
#[derive(Debug, Clone, PartialEq)]
pub struct Extract {
    pub extractor: &'static str,
    pub version: u32,
    pub outcome: Outcome,
}

/// What the bytes of a document are to the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Text: valid UTF-8 without a zero byte.
    Text(String),
    /// Anything else. The index records that the document exists, its size
    /// and its hash, and that nothing was read from it.
    Binary,
}

/// Classifies the bytes of a document.
pub fn body(bytes: Vec<u8>) -> Body {
    if bytes.contains(&0) {
        return Body::Binary;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Body::Text(text),
        Err(_) => Body::Binary,
    }
}

/// The version of an extractor, or `None` when there is no such extractor.
pub fn version_of(extractor: &str) -> Option<(&'static str, u32)> {
    EXTRACTORS
        .iter()
        .find(|(name, _)| *name == extractor)
        .copied()
}

fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Runs one extractor on the text of a document. `None` when there is no
/// extractor of that name.
pub fn extract(extractor: &str, path: &str, text: &str) -> Option<Extract> {
    let (name, version) = version_of(extractor)?;
    let kind = extension(path);
    let outcome = match name {
        // The text itself is what this one contributes: the index stores it
        // and searches it. There is no structure to report.
        "text" => Outcome::Ok {
            elements: Vec::new(),
            note: None,
        },
        "markdown" => match kind.as_str() {
            "md" | "markdown" => markdown(text),
            _ => Outcome::NotApplicable,
        },
        "structured" => match kind.as_str() {
            "json" => keys(Format::Json, text),
            "yaml" | "yml" => keys(Format::Yaml, text),
            "toml" => keys(Format::Toml, text),
            _ => Outcome::NotApplicable,
        },
        "rust" => match kind.as_str() {
            "rs" => rust(text),
            _ => Outcome::NotApplicable,
        },
        "prio" => match kind.as_str() {
            "prio" => prio(path, text),
            _ => Outcome::NotApplicable,
        },
        _ => return None,
    };
    Some(Extract {
        extractor: name,
        version,
        outcome,
    })
}

/// Cuts a list of elements at the limit and says so.
fn bounded(mut elements: Vec<Element>, what: &str) -> Outcome {
    let found = elements.len();
    let note = (found > MAX_ELEMENTS).then(|| {
        elements.truncate(MAX_ELEMENTS);
        format!("the first {MAX_ELEMENTS} of {found} {what} were recorded")
    });
    Outcome::Ok { elements, note }
}

// ----- markdown ---------------------------------------------------------

fn markdown(text: &str) -> Outcome {
    let outline = markdown_outline(text);
    let line = |item: &Json| item["line"].as_u64().map(|line| line as u32);
    let mut elements = Vec::new();
    for heading in outline["headings"].as_array().into_iter().flatten() {
        elements.push(Element {
            kind: "heading".to_string(),
            name: heading["text"].as_str().map(str::to_string),
            line: line(heading),
            data: json!({ "level": heading["level"], "anchor": heading["anchor"] }),
        });
    }
    for link in outline["links"].as_array().into_iter().flatten() {
        elements.push(Element {
            kind: "link".to_string(),
            name: link["target"].as_str().map(str::to_string),
            line: line(link),
            data: json!({ "text": link["text"], "image": link["image"] }),
        });
    }
    // Headings and links each come in document order; together, by line.
    elements.sort_by_key(|element| element.line);
    bounded(elements, "headings and links")
}

// ----- structured -------------------------------------------------------

fn keys(format: Format, text: &str) -> Outcome {
    let found = match structured::leaves(format, text, MAX_ELEMENTS, MAX_VALUE_CHARS) {
        Ok(found) => found,
        Err(message) => return Outcome::Failed(message),
    };
    let note = (found.total > found.leaves.len()).then(|| {
        format!(
            "the first {} of {} values were recorded",
            found.leaves.len(),
            found.total
        )
    });
    let elements = found
        .leaves
        .into_iter()
        .map(|leaf| Element {
            kind: "key".to_string(),
            name: Some(leaf.path),
            line: leaf.line,
            data: if leaf.truncated {
                json!({ "value": leaf.value, "truncated": true })
            } else {
                json!({ "value": leaf.value })
            },
        })
        .collect();
    Outcome::Ok { elements, note }
}

// ----- rust -------------------------------------------------------------
//
// The items of a Rust file, read from its tokens. Nothing here recurses: a
// parser that follows the grammar of expressions and types descends once for
// every level of nesting, and nesting is something a file chooses. The
// lexer below keeps its own stack, and so does the scan of items.

fn is_punct(token: Option<&TokenTree>, c: char) -> bool {
    matches!(token, Some(TokenTree::Punct(punct)) if punct.as_char() == c)
}

fn ident_of(token: Option<&TokenTree>) -> Option<String> {
    match token {
        Some(TokenTree::Ident(ident)) => Some(ident.to_string()),
        _ => None,
    }
}

fn group_of(token: Option<&TokenTree>, delimiter: Delimiter) -> Option<&proc_macro2::Group> {
    match token {
        Some(TokenTree::Group(group)) if group.delimiter() == delimiter => Some(group),
        _ => None,
    }
}

fn line_of(token: &TokenTree) -> u32 {
    token.span().start().line as u32
}

/// Follows `<` and `>` through a run of tokens, to tell the tokens inside
/// generic arguments from the ones outside. The `>` of `->` and of `=>` is
/// not a bracket.
#[derive(Default)]
struct Angles {
    depth: usize,
    /// The previous token was a `-` or `=` joined to this one.
    arrow: bool,
}

impl Angles {
    /// Takes the next token and says whether it is outside all angle
    /// brackets (after taking it into account).
    fn outside(&mut self, token: &TokenTree) -> bool {
        let arrow = std::mem::take(&mut self.arrow);
        if let TokenTree::Punct(punct) = token {
            match punct.as_char() {
                '<' => {
                    self.depth += 1;
                    return false;
                }
                '>' if !arrow => {
                    let was_inside = self.depth > 0;
                    self.depth = self.depth.saturating_sub(1);
                    return !was_inside;
                }
                '-' | '=' if punct.spacing() == Spacing::Joint => self.arrow = true,
                _ => {}
            }
        }
        self.depth == 0
    }
}

/// The index after the generic parameters that begin at `start` with `<`:
/// after the `>` that closes them, or the end when nothing does.
fn past_generics(tokens: &[TokenTree], start: usize) -> usize {
    let mut angles = Angles::default();
    for (index, token) in tokens.iter().enumerate().skip(start) {
        angles.outside(token);
        if angles.depth == 0 {
            return index + 1;
        }
    }
    tokens.len()
}

/// How many parts a comma-separated list has, not counting empty ones.
/// With `generics`, a comma inside `<…>` does not separate.
fn parts(tokens: TokenStream, generics: bool) -> usize {
    let mut count = 0;
    let mut filled = false;
    let mut angles = Angles::default();
    for token in tokens {
        let outside = !generics || angles.outside(&token);
        if outside && is_punct(Some(&token), ',') {
            count += usize::from(filled);
            filled = false;
        } else {
            filled = true;
        }
    }
    count + usize::from(filled)
}

/// Whether `#[…]` names the attribute `test`, by itself or at the end of a
/// path: `#[test]`, `#[tokio::test]`. `#[cfg(test)]` is the attribute `cfg`.
fn is_test_attribute(attribute: &proc_macro2::Group) -> bool {
    let mut last = None;
    for token in attribute.stream() {
        match token {
            TokenTree::Ident(ident) => last = Some(ident.to_string()),
            TokenTree::Punct(punct) if punct.as_char() == ':' => {}
            _ => break,
        }
    }
    last.as_deref() == Some("test")
}

/// The path a run of tokens names, without generic arguments: `fmt::Display`
/// for `fmt::Display`, `Vec` for `Vec<T>`, `Point` for `&'a mut Point`.
/// What is not a path (a tuple, a slice, a function pointer) reads as `_`.
fn path_of(tokens: &[TokenTree]) -> String {
    let mut names: Vec<String> = Vec::new();
    let mut angles = Angles::default();
    let mut index = 0;
    // What may stand in front of the path of a type.
    while index < tokens.len() {
        match &tokens[index] {
            TokenTree::Punct(punct) if punct.as_char() == '&' => index += 1,
            TokenTree::Punct(punct) if punct.as_char() == '\'' => index += 2,
            TokenTree::Ident(ident) if ident == "mut" || ident == "dyn" => index += 1,
            _ => break,
        }
    }
    for token in tokens.iter().skip(index) {
        if !angles.outside(token) {
            continue;
        }
        match token {
            TokenTree::Ident(ident) => names.push(ident.to_string()),
            TokenTree::Punct(punct) if matches!(punct.as_char(), ':' | '>') => {}
            _ => return "_".to_string(),
        }
    }
    const NOT_A_PATH: &[&str] = &["fn", "impl", "for", "unsafe", "extern"];
    match names.first() {
        Some(first) if !NOT_A_PATH.contains(&first.as_str()) => names.join("::"),
        _ => "_".to_string(),
    }
}

/// The trait and the type of an `impl`, from the tokens between `impl` and
/// its body.
fn impl_header(header: &[TokenTree]) -> (Option<String>, String) {
    let mut start = 0;
    // The generic parameters of the impl itself.
    if is_punct(header.first(), '<') {
        start = past_generics(header, 0);
    }
    while start < header.len()
        && (is_punct(header.get(start), '!')
            || ident_of(header.get(start)).as_deref() == Some("const"))
    {
        start += 1;
    }
    let mut angles = Angles::default();
    let mut separator = None;
    let mut end = header.len();
    for index in start..header.len() {
        if !angles.outside(&header[index]) {
            continue;
        }
        match ident_of(header.get(index)).as_deref() {
            // `for<'a>` begins a higher-ranked type; `for` alone separates
            // the trait from the type.
            Some("for") if separator.is_none() && !is_punct(header.get(index + 1), '<') => {
                separator = Some(index);
            }
            Some("where") => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    match separator {
        Some(at) => (
            Some(path_of(&header[start..at])),
            path_of(&header[at + 1..end]),
        ),
        None => (None, path_of(&header[start..end])),
    }
}

/// How deeply modules, `impl`s and traits are followed into each other.
/// Scopes nested more deeply are not read, and the extract says so.
pub const MAX_SCOPE_DEPTH: usize = 64;

/// The longest name an item is recorded with, in characters. A longer one
/// is cut and ends in `…`.
pub const MAX_NAME_CHARS: usize = 1_000;

/// A scope whose items are being read: the file, a module, or the body of
/// an `impl` or a `trait`.
struct RustFrame {
    /// In the body of an `impl` or a `trait` only functions are recorded.
    members: bool,
    tokens: Vec<TokenTree>,
    /// The next token to read.
    index: usize,
}

/// A scope found inside the one being read.
struct RustChild {
    name: String,
    members: bool,
    tokens: Vec<TokenTree>,
}

#[derive(Default)]
struct RustItems {
    /// The first items of the file, in its order.
    elements: Vec<Element>,
    /// How many items the file has.
    found: usize,
    /// The names of the scopes around the one being read, outermost first.
    scopes: Vec<String>,
    /// Scopes that were not entered because they nest too deeply.
    skipped: usize,
}

fn capped(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

impl RustItems {
    /// Records an item of the scope being read. Beyond the limit items are
    /// counted and nothing else: no name is built for them.
    fn add(&mut self, kind: &str, name: &str, line: u32, data: Json) {
        self.found += 1;
        if self.elements.len() >= MAX_ELEMENTS {
            return;
        }
        let mut full = String::new();
        for scope in &self.scopes {
            full.push_str(scope);
            full.push_str("::");
            if full.len() > MAX_NAME_CHARS * 4 {
                break;
            }
        }
        full.push_str(&capped(name, MAX_NAME_CHARS));
        self.elements.push(Element {
            kind: format!("rust.{kind}"),
            name: Some(capped(&full, MAX_NAME_CHARS)),
            line: Some(line),
            data,
        });
    }

    /// The index after the end of an item that ends with `;`.
    fn past_semicolon(tokens: &[TokenTree], mut index: usize) -> usize {
        while index < tokens.len() {
            index += 1;
            if is_punct(tokens.get(index - 1), ';') {
                break;
            }
        }
        index
    }

    /// The index of the body of an item: the first `{…}` outside generic
    /// arguments, or of the `;` that ends an item without a body.
    fn body(tokens: &[TokenTree], mut index: usize) -> usize {
        let mut angles = Angles::default();
        while index < tokens.len() {
            let token = &tokens[index];
            let outside = angles.outside(token);
            if is_punct(Some(token), ';')
                || (outside && group_of(Some(token), Delimiter::Brace).is_some())
            {
                break;
            }
            index += 1;
        }
        index
    }

    fn child(name: &str, members: bool, body: &proc_macro2::Group) -> Option<RustChild> {
        Some(RustChild {
            name: capped(name, MAX_NAME_CHARS),
            members,
            tokens: body.stream().into_iter().collect(),
        })
    }

    /// Reads the item that begins at `index`. Returns where the next item
    /// begins, which is always further on, and the scope to read before it,
    /// if the item has one.
    fn item(
        &mut self,
        tokens: &[TokenTree],
        mut index: usize,
        members: bool,
    ) -> (usize, Option<RustChild>) {
        // Attributes.
        let mut test = false;
        loop {
            if !is_punct(tokens.get(index), '#') {
                break;
            }
            let inner = usize::from(is_punct(tokens.get(index + 1), '!'));
            match group_of(tokens.get(index + 1 + inner), Delimiter::Bracket) {
                Some(attribute) => {
                    test |= inner == 0 && is_test_attribute(attribute);
                    index += 2 + inner;
                }
                None => break,
            }
        }
        // Visibility.
        let mut visibility = String::new();
        if ident_of(tokens.get(index)).as_deref() == Some("pub") {
            index += 1;
            visibility.push_str("pub");
            if let Some(restriction) = group_of(tokens.get(index), Delimiter::Parenthesis) {
                let inside: Vec<TokenTree> = restriction.stream().into_iter().collect();
                let first = ident_of(inside.first());
                if matches!(first.as_deref(), Some("crate" | "super" | "self" | "in")) {
                    let path = if first.as_deref() == Some("in") {
                        format!("in {}", path_of(&inside[1..]))
                    } else {
                        path_of(&inside)
                    };
                    visibility = capped(&format!("pub({path})"), MAX_NAME_CHARS);
                    index += 1;
                }
            }
        }
        // Qualifiers in front of the keyword that says what the item is.
        let (mut is_async, mut is_unsafe) = (false, false);
        let keyword = loop {
            let Some(word) = ident_of(tokens.get(index)) else {
                break None;
            };
            match word.as_str() {
                "default" | "safe" => index += 1,
                "async" => {
                    is_async = true;
                    index += 1;
                }
                "unsafe" => {
                    is_unsafe = true;
                    index += 1;
                }
                "extern" => {
                    index += 1;
                    if matches!(tokens.get(index), Some(TokenTree::Literal(_))) {
                        index += 1;
                    }
                }
                // `const fn` and its kin; `const NAME` is an item.
                "const"
                    if matches!(
                        ident_of(tokens.get(index + 1)).as_deref(),
                        Some("fn" | "unsafe" | "async" | "extern")
                    ) =>
                {
                    index += 1;
                }
                _ => break Some(word),
            }
        };
        let Some(keyword) = keyword else {
            // Not an item this scan knows: a block of foreign items, or
            // tokens that are no item at all. It ends at its body or at its
            // semicolon.
            return (Self::body(tokens, index) + 1, None);
        };
        let at = index;
        let name = ident_of(tokens.get(index + 1));
        let line = tokens.get(index + 1).map(line_of).unwrap_or(0);
        match (keyword.as_str(), name) {
            ("fn", Some(name)) => {
                let body = Self::body(tokens, index + 2);
                // The parameters are the first `(…)` of the item, outside
                // generic arguments.
                let mut angles = Angles::default();
                let mut parameters = 0;
                for token in &tokens[(index + 2).min(body)..body] {
                    let outside = angles.outside(token);
                    if let Some(list) = group_of(Some(token), Delimiter::Parenthesis)
                        && outside
                    {
                        parameters = parts(list.stream(), true);
                        break;
                    }
                }
                self.add(
                    "fn",
                    &name,
                    line,
                    json!({
                        "visibility": visibility,
                        "test": test,
                        "async": is_async,
                        "unsafe": is_unsafe,
                        "parameters": parameters,
                    }),
                );
                (body + 1, None)
            }
            (kind @ ("struct" | "union"), Some(name)) if !members => {
                // Generic parameters, then a tuple of fields, or a where
                // clause and a body, or nothing.
                let mut next = index + 2;
                if is_punct(tokens.get(next), '<') {
                    next = past_generics(tokens, next);
                }
                let (fields, end) = match group_of(tokens.get(next), Delimiter::Parenthesis) {
                    Some(tuple) => (
                        parts(tuple.stream(), true),
                        Self::past_semicolon(tokens, next),
                    ),
                    None => {
                        let body = Self::body(tokens, next);
                        let fields = group_of(tokens.get(body), Delimiter::Brace)
                            .map(|fields| parts(fields.stream(), true))
                            .unwrap_or(0);
                        (fields, body + 1)
                    }
                };
                let data = if kind == "struct" {
                    json!({ "visibility": visibility, "fields": fields })
                } else {
                    json!({ "visibility": visibility })
                };
                self.add(kind, &name, line, data);
                (end, None)
            }
            ("enum", Some(name)) if !members => {
                let body = Self::body(tokens, index + 2);
                let variants = group_of(tokens.get(body), Delimiter::Brace)
                    // A discriminant may hold `<`; a variant holds no generic
                    // arguments outside its own brackets.
                    .map(|variants| parts(variants.stream(), false))
                    .unwrap_or(0);
                self.add(
                    "enum",
                    &name,
                    line,
                    json!({ "visibility": visibility, "variants": variants }),
                );
                (body + 1, None)
            }
            ("trait", Some(name)) if !members => {
                self.add(
                    "trait",
                    &name,
                    line,
                    json!({ "visibility": visibility, "unsafe": is_unsafe }),
                );
                let body = Self::body(tokens, index + 2);
                let child = group_of(tokens.get(body), Delimiter::Brace)
                    .and_then(|items| Self::child(&name, true, items));
                (body + 1, child)
            }
            ("impl", _) if !members => {
                let body = Self::body(tokens, index + 1);
                let (of, subject) = impl_header(&tokens[(index + 1).min(body)..body]);
                let name = match &of {
                    Some(of) => format!("{of} for {subject}"),
                    None => subject.clone(),
                };
                self.add(
                    "impl",
                    &name,
                    line_of(&tokens[at]),
                    json!({
                        "type": capped(&subject, MAX_NAME_CHARS),
                        "trait": of.as_deref().map(|of| capped(of, MAX_NAME_CHARS)),
                        "unsafe": is_unsafe,
                    }),
                );
                let child = group_of(tokens.get(body), Delimiter::Brace)
                    .and_then(|items| Self::child(&subject, true, items));
                (body + 1, child)
            }
            ("mod", Some(name)) if !members => {
                let body = group_of(tokens.get(index + 2), Delimiter::Brace);
                self.add(
                    "mod",
                    &name,
                    line,
                    json!({ "visibility": visibility, "inline": body.is_some() }),
                );
                let child = body.and_then(|items| Self::child(&name, false, items));
                (index + 3, child)
            }
            (kind @ ("type" | "const"), Some(name)) => {
                if !members {
                    self.add(kind, &name, line, json!({ "visibility": visibility }));
                }
                (Self::past_semicolon(tokens, index), None)
            }
            ("static", Some(first)) => {
                // `static mut NAME`.
                let (name, line) = if first == "mut" {
                    (
                        ident_of(tokens.get(index + 2)).unwrap_or_default(),
                        tokens.get(index + 2).map(line_of).unwrap_or(0),
                    )
                } else {
                    (first, line)
                };
                if !members {
                    self.add("static", &name, line, json!({ "visibility": visibility }));
                }
                (Self::past_semicolon(tokens, index), None)
            }
            ("macro_rules", _) if is_punct(tokens.get(index + 1), '!') => {
                if let Some(TokenTree::Ident(name)) = tokens.get(index + 2) {
                    self.add(
                        "macro",
                        &name.to_string(),
                        name.span().start().line as u32,
                        json!({}),
                    );
                }
                // `macro_rules! name { … }`, or `( … );`.
                (Self::body(tokens, index + 3) + 1, None)
            }
            ("use", _) => (Self::past_semicolon(tokens, index), None),
            _ => {
                // The call of a macro, an item this scan does not name, or
                // tokens that are no item. Whatever it is ends at its body
                // or at its semicolon. At least one token is taken, so the
                // scan always moves on.
                (Self::body(tokens, index + 1) + 1, None)
            }
        }
    }
}

fn rust(text: &str) -> Outcome {
    let outcome = match text.parse::<TokenStream>() {
        Ok(stream) => {
            let mut found = RustItems::default();
            // The scopes being read, innermost last. An item's scope is read
            // before the items after it, which keeps the order of the file.
            let mut stack = vec![RustFrame {
                members: false,
                tokens: stream.into_iter().collect(),
                index: 0,
            }];
            while let Some(frame) = stack.last_mut() {
                if frame.index >= frame.tokens.len() {
                    stack.pop();
                    found.scopes.pop();
                    continue;
                }
                let (next, child) = found.item(&frame.tokens, frame.index, frame.members);
                // Whatever the tokens were, the scan moved on.
                frame.index = next.max(frame.index + 1);
                if let Some(child) = child {
                    if stack.len() > MAX_SCOPE_DEPTH {
                        found.skipped += 1;
                    } else {
                        found.scopes.push(child.name);
                        stack.push(RustFrame {
                            members: child.members,
                            tokens: child.tokens,
                            index: 0,
                        });
                    }
                }
            }
            let mut notes = Vec::new();
            if found.found > found.elements.len() {
                notes.push(format!(
                    "the first {} of {} items were recorded",
                    found.elements.len(),
                    found.found
                ));
            }
            if found.skipped > 0 {
                notes.push(format!(
                    "what is nested more than {MAX_SCOPE_DEPTH} scopes deep was not read"
                ));
            }
            Outcome::Ok {
                elements: found.elements,
                note: (!notes.is_empty()).then(|| notes.join("; ")),
            }
        }
        Err(error) => Outcome::Failed(format!(
            "line {}: the text does not divide into the tokens of Rust",
            error.span().start().line
        )),
    };
    // The lexer remembers every text it was given, to answer for the lines
    // of its tokens. All lines were read above; an index reads many files.
    proc_macro2::extra::invalidate_current_thread_spans();
    outcome
}

// ----- prio -------------------------------------------------------------

fn prio(path: &str, text: &str) -> Outcome {
    let name = path.rsplit('/').next().unwrap_or(path);
    let file = match prio_lang::SourceFile::load(name, text.as_bytes()) {
        Ok(file) => file,
        Err(error) => return Outcome::Failed(error.to_string()),
    };
    // A document found in indexed content was written by anyone. The
    // frontend bounds the nesting it follows on a stack made for that.
    let (checked, diagnostics) =
        prio_lang::with_deep_stack(|| prio_lang::check::inspect_document(&file));
    let errors: Vec<&prio_lang::Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.is_error())
        .collect();
    let Some(checked) = checked.filter(|_| errors.is_empty()) else {
        let first = errors
            .first()
            .map(|diagnostic| {
                format!(
                    ": line {}: {} [{}]",
                    file.line_col(diagnostic.span.start).0,
                    diagnostic.message,
                    diagnostic.code
                )
            })
            .unwrap_or_default();
        return Outcome::Failed(format!(
            "the document has {} error{}{first}",
            errors.len(),
            if errors.len() == 1 { "" } else { "s" }
        ));
    };
    let line = |span: prio_lang::source::Span| Some(file.line_col(span.start).0);
    let mut elements = vec![Element {
        kind: "prio.document".to_string(),
        name: Some(checked.namespace.clone()),
        line: line(checked.document.title_span),
        data: json!({ "title": checked.title, "language": checked.language_version }),
    }];
    let mut omitted = 0usize;
    for section in &checked.document.sections {
        if elements.len() >= MAX_ELEMENTS {
            omitted += 1;
            continue;
        }
        let kind = section.kind.as_str();
        let data = match section.kind {
            prio_lang::doc::SectionKind::Record => json!({
                "schema": section.schema.as_ref().map(|schema| schema.text.clone()),
                "fields": section.fields.len(),
            }),
            prio_lang::doc::SectionKind::Schema => json!({ "fields": section.fields.len() }),
            prio_lang::doc::SectionKind::Subagent => match checked.subagent(&section.name.text) {
                Some(agent) => json!({
                    "version": agent.version,
                    "purpose": agent.purpose,
                    "entry": agent.entry,
                    "capabilities": agent.capabilities,
                }),
                None => json!({}),
            },
            prio_lang::doc::SectionKind::Index => {
                match checked
                    .indexes
                    .iter()
                    .find(|index| index.name == section.name.text)
                {
                    Some(index) => json!({ "source": index.source }),
                    None => json!({}),
                }
            }
            prio_lang::doc::SectionKind::Script => json!({}),
            prio_lang::doc::SectionKind::Import | prio_lang::doc::SectionKind::Export => {
                Json::Object(
                    section
                        .fields
                        .iter()
                        .map(|field| {
                            let data =
                                prio_lang::data::from_value(&field.value, &checked.namespace);
                            (
                                field.key.text.clone(),
                                serde_json::from_str(&data.to_json()).expect("Prio data is JSON"),
                            )
                        })
                        .collect(),
                )
            }
        };
        elements.push(Element {
            kind: format!("prio.{kind}"),
            name: Some(section.name.text.clone()),
            line: line(section.span),
            data,
        });
        if section.kind == prio_lang::doc::SectionKind::Record {
            prio_references(
                section,
                &checked.namespace,
                &file,
                &mut elements,
                &mut omitted,
            );
        }
    }
    Outcome::Ok {
        elements,
        note: (omitted > 0)
            .then(|| format!("{omitted} section or reference facts were not indexed")),
    }
}

/// The checked AST distinguishes a reference from text containing `@`.
fn prio_references(
    section: &prio_lang::doc::Section,
    namespace: &str,
    file: &prio_lang::SourceFile,
    elements: &mut Vec<Element>,
    omitted: &mut usize,
) {
    use prio_lang::doc::ValueKind;

    let mut waiting: Vec<_> = section
        .fields
        .iter()
        .rev()
        .map(|field| &field.value)
        .collect();
    while let Some(value) = waiting.pop() {
        match &value.kind {
            ValueKind::Ref(reference) => {
                if elements.len() < MAX_ELEMENTS {
                    elements.push(Element {
                        kind: "prio.reference".to_string(),
                        name: Some(file.slice(value.span).to_string()),
                        line: Some(file.line_col(value.span.start).0),
                        data: json!({
                            "record": section.name.text,
                            "namespace": reference.namespace.as_deref().unwrap_or(namespace),
                            "target": reference.id,
                        }),
                    });
                } else {
                    *omitted += 1;
                }
            }
            ValueKind::List(list) => waiting.extend(list.iter().rev()),
            ValueKind::Record(fields) => waiting.extend(fields.iter().rev().map(|(_, item)| item)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(extractor: &str, path: &str, text: &str) -> Vec<Element> {
        match extract(extractor, path, text).unwrap().outcome {
            Outcome::Ok { elements, note } => {
                assert_eq!(note, None);
                elements
            }
            other => panic!("{extractor} on {path}: {other:?}"),
        }
    }

    fn summary(elements: &[Element]) -> Vec<(String, String, u32)> {
        elements
            .iter()
            .map(|element| {
                (
                    element.kind.clone(),
                    element.name.clone().unwrap_or_default(),
                    element.line.unwrap_or(0),
                )
            })
            .collect()
    }

    fn row(kind: &str, name: &str, line: u32) -> (String, String, u32) {
        (kind.to_string(), name.to_string(), line)
    }

    #[test]
    fn bytes_are_text_or_they_are_not() {
        assert_eq!(body(b"plain\n".to_vec()), Body::Text("plain\n".to_string()));
        assert_eq!(
            body("caf\u{e9}".as_bytes().to_vec()),
            Body::Text("café".to_string())
        );
        assert_eq!(body(Vec::new()), Body::Text(String::new()));
        assert_eq!(body(vec![0xff, 0xfe, 0x00]), Body::Binary);
        assert_eq!(body(b"text with a \0 byte".to_vec()), Body::Binary);
        assert_eq!(body(vec![0xc3, 0x28]), Body::Binary);
    }

    #[test]
    fn an_extractor_reads_the_kinds_of_document_it_knows() {
        assert!(extract("telepathy", "a.md", "").is_none());
        let status =
            |extractor: &str, path: &str| extract(extractor, path, "").unwrap().outcome.status();
        assert_eq!(status("text", "anything.bin"), "ok");
        assert_eq!(status("markdown", "README.md"), "ok");
        assert_eq!(status("markdown", "docs/GUIDE.MD"), "ok");
        assert_eq!(status("markdown", "main.rs"), "not-applicable");
        assert_eq!(status("structured", "a.json"), "failed");
        assert_eq!(status("structured", "a.yml"), "ok");
        assert_eq!(status("structured", "Cargo.toml"), "ok");
        assert_eq!(status("structured", "notes.md"), "not-applicable");
        assert_eq!(status("rust", "src/lib.rs"), "ok");
        assert_eq!(status("rust", "lib.py"), "not-applicable");
        assert_eq!(status("prio", "a.prio"), "failed");
        assert_eq!(status("prio", "a.md"), "not-applicable");
        // A name that is only an extension has none.
        assert_eq!(status("structured", ".json"), "not-applicable");
        assert_eq!(status("structured", "dir.json/file"), "not-applicable");
    }

    #[test]
    fn markdown_gives_headings_and_links_in_order() {
        let elements = ok(
            "markdown",
            "README.md",
            "# Title\n\nSee [the spec](docs/spec.md).\n\n## Second part\n\n```\n# not a heading\n```\n\n![logo](logo.png)\n",
        );
        assert_eq!(
            summary(&elements),
            [
                row("heading", "Title", 1),
                row("link", "docs/spec.md", 3),
                row("heading", "Second part", 5),
                row("link", "logo.png", 11),
            ]
        );
        assert_eq!(elements[0].data, json!({"level": 1, "anchor": "title"}));
        assert_eq!(elements[3].data, json!({"text": "logo", "image": true}));
    }

    #[test]
    fn structured_text_gives_its_scalars_by_path() {
        let workflow = "name: verify\non:\n  pull_request:\njobs:\n  verify:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@v4\n";
        let elements = ok("structured", ".github/workflows/ci.yml", workflow);
        assert_eq!(
            summary(&elements),
            [
                row("key", "name", 1),
                row("key", "on.pull_request", 3),
                row("key", "jobs.verify.runs-on", 6),
                row("key", "jobs.verify.steps[0].uses", 8),
            ]
        );
        assert_eq!(elements[1].data, json!({"value": null}));
        assert_eq!(elements[3].data, json!({"value": "actions/checkout@v4"}));

        let manifest = ok(
            "structured",
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n",
        );
        assert_eq!(
            summary(&manifest),
            [
                row("key", "package.name", 2),
                row("key", "package.version", 3),
                row("key", "dependencies.serde.version", 6),
                row("key", "dependencies.serde.features[0]", 6),
            ]
        );
        let package = ok(
            "structured",
            "package.json",
            "{\"name\": \"x\", \"private\": true}",
        );
        assert_eq!(
            summary(&package),
            [row("key", "name", 0), row("key", "private", 0)]
        );

        // A document that does not parse is a failure with its reason, not
        // an empty result.
        let failed = extract("structured", "bad.yaml", "a: [1, 2\n").unwrap();
        assert!(
            matches!(failed.outcome, Outcome::Failed(ref m) if m.contains("line")),
            "{failed:?}"
        );
    }

    #[test]
    fn long_values_and_long_documents_are_cut_and_say_so() {
        let long = "x".repeat(MAX_VALUE_CHARS + 50);
        let elements = ok("structured", "a.json", &format!("{{\"k\": \"{long}\"}}"));
        assert_eq!(elements[0].data["truncated"], json!(true));
        assert_eq!(
            elements[0].data["value"].as_str().unwrap().chars().count(),
            MAX_VALUE_CHARS
        );
        let many: Vec<String> = (0..MAX_ELEMENTS + 10).map(|n| n.to_string()).collect();
        let extract = extract("structured", "a.json", &format!("[{}]", many.join(","))).unwrap();
        match extract.outcome {
            Outcome::Ok { elements, note } => {
                assert_eq!(elements.len(), MAX_ELEMENTS);
                assert_eq!(
                    note.as_deref(),
                    Some("the first 5000 of 5010 values were recorded")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rust_gives_the_items_a_file_declares() {
        let source = r#"//! A module.
use std::fmt;

pub const LIMIT: usize = 10;
static COUNTER: u32 = 0;

pub struct Point {
    pub x: i32,
    y: i32,
}

pub(crate) enum Shape {
    Circle,
    Square,
}

pub trait Area {
    fn area(&self) -> f64;
    fn name(&self) -> String {
        String::new()
    }
}

impl Area for Point {
    fn area(&self) -> f64 {
        0.0
    }
}

impl Point {
    pub fn new(x: i32, y: i32) -> Point {
        Point { x, y }
    }
    pub(super) async fn load() {}
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "point")
    }
}

macro_rules! twice {
    ($e:expr) => { $e; $e };
}

pub mod geometry;

type Pair = (i32, i32);

unsafe fn raw() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_has_no_area() {}

    #[tokio::test]
    async fn loads() {}

    fn helper() {}
}
"#;
        let elements = ok("rust", "src/lib.rs", source);
        assert_eq!(
            summary(&elements),
            [
                row("rust.const", "LIMIT", 4),
                row("rust.static", "COUNTER", 5),
                row("rust.struct", "Point", 7),
                row("rust.enum", "Shape", 12),
                row("rust.trait", "Area", 17),
                row("rust.fn", "Area::area", 18),
                row("rust.fn", "Area::name", 19),
                row("rust.impl", "Area for Point", 24),
                row("rust.fn", "Point::area", 25),
                row("rust.impl", "Point", 30),
                row("rust.fn", "Point::new", 31),
                row("rust.fn", "Point::load", 34),
                row("rust.impl", "fmt::Display for Point", 37),
                row("rust.fn", "Point::fmt", 38),
                row("rust.macro", "twice", 43),
                row("rust.mod", "geometry", 47),
                row("rust.type", "Pair", 49),
                row("rust.fn", "raw", 51),
                row("rust.mod", "tests", 54),
                row("rust.fn", "tests::a_point_has_no_area", 58),
                row("rust.fn", "tests::loads", 61),
                row("rust.fn", "tests::helper", 63),
            ]
        );
        let data = |name: &str| {
            &elements
                .iter()
                .find(|element| element.name.as_deref() == Some(name))
                .unwrap()
                .data
        };
        assert_eq!(data("Point")["visibility"], json!("pub"));
        assert_eq!(data("Point")["fields"], json!(2));
        assert_eq!(data("Shape")["visibility"], json!("pub(crate)"));
        assert_eq!(data("COUNTER")["visibility"], json!(""));
        assert_eq!(data("Point::load")["visibility"], json!("pub(super)"));
        assert_eq!(data("Point::load")["async"], json!(true));
        assert_eq!(data("raw")["unsafe"], json!(true));
        assert_eq!(data("Point::new")["parameters"], json!(2));
        assert_eq!(data("tests::a_point_has_no_area")["test"], json!(true));
        assert_eq!(data("tests::loads")["test"], json!(true));
        assert_eq!(data("tests::helper")["test"], json!(false));
        assert_eq!(data("geometry")["inline"], json!(false));
        assert_eq!(data("tests")["inline"], json!(true));
        assert_eq!(
            data("fmt::Display for Point"),
            &json!({"type": "Point", "trait": "fmt::Display", "unsafe": false})
        );

        // The items are read from the tokens: a body that is not valid Rust
        // does not hide the function around it.
        let odd = ok("rust", "odd.rs", "fn main() {\n    let x = ;\n}\n");
        assert_eq!(summary(&odd), [row("rust.fn", "main", 1)]);
        // Text that is not even tokens is a failure, with the line.
        let failed = extract("rust", "broken.rs", "fn main() {\n    let x = (;\n}\n").unwrap();
        assert!(
            matches!(failed.outcome, Outcome::Failed(ref m) if m.starts_with("line ")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_prio_document_gives_what_it_declares_and_runs_nothing() {
        let document = "# Knowledge\n\nprio: 0.0.1\nnamespace: example.notes\n\n## schema Note\ntitle: string\n\n## record note.one : Note\ntitle: First\n\n## index docs\nsource: fs\nroot: ./docs\n\n## subagent worker\nversion: 1.2.3\npurpose: Works\nentry: main\ncapabilities: [clock]\n\n## script main\n```lua\nfunction main()\n  return clock.now()\nend\n```\n";
        let elements = ok("prio", "notes/knowledge.prio", document);
        assert_eq!(
            summary(&elements),
            [
                row("prio.document", "example.notes", 1),
                row("prio.schema", "Note", 6),
                row("prio.record", "note.one", 9),
                row("prio.index", "docs", 12),
                row("prio.subagent", "worker", 16),
                row("prio.script", "main", 22),
            ]
        );
        assert_eq!(
            elements[0].data,
            json!({"title": "Knowledge", "language": "0.0.1"})
        );
        assert_eq!(elements[2].data, json!({"schema": "Note", "fields": 1}));
        assert_eq!(elements[3].data, json!({"source": "fs"}));
        assert_eq!(
            elements[4].data,
            json!({"version": "1.2.3", "purpose": "Works", "entry": "main", "capabilities": ["clock"]})
        );

        // A document with errors is a failure that says the first of them.
        let failed = extract(
            "prio",
            "bad.prio",
            "# T\n\nprio: 0.0.1\nnamespace: a.b\n\n## record r\nfree prose\n",
        )
        .unwrap();
        match failed.outcome {
            Outcome::Failed(message) => {
                assert!(
                    message.starts_with("the document has 1 error: line 7: "),
                    "{message}"
                );
                assert!(message.ends_with("[P0005]"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        // Deep nesting in a document someone else wrote is an error, not a
        // crash of the host.
        let deep = format!(
            "# T\n\nprio: 0.0.1\nnamespace: a.b\n\n## script s\n```lua\nlocal x = {}1{}\n```\n",
            "(".repeat(5000),
            ")".repeat(5000)
        );
        let failed = extract("prio", "deep.prio", &deep).unwrap();
        assert!(
            matches!(failed.outcome, Outcome::Failed(ref m) if m.contains("P1012")),
            "{failed:?}"
        );
    }
}

#[cfg(test)]
mod rust_tests {
    use super::*;

    fn items(source: &str) -> Vec<(String, String, u32, Json)> {
        match extract("rust", "lib.rs", source).unwrap().outcome {
            Outcome::Ok { elements, .. } => elements
                .into_iter()
                .map(|e| {
                    (
                        e.kind,
                        e.name.unwrap_or_default(),
                        e.line.unwrap_or(0),
                        e.data,
                    )
                })
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    fn names(source: &str) -> Vec<String> {
        items(source)
            .into_iter()
            .map(|(kind, name, _, _)| format!("{kind} {name}"))
            .collect()
    }

    #[test]
    fn headers_with_generics_and_where_clauses() {
        let source = r#"
impl<T: Clone, const N: usize> Buffer<T, N> {
    pub const fn new() -> Self { todo!() }
}
impl<'a, T> Iterator for Iter<'a, T> where T: 'a { fn next(&mut self) -> Option<&'a T> { None } }
impl<F> Handler for F where F: for<'a> Fn(&'a str) -> bool {}
impl<T> From<Vec<T>> for Stack<T> {}
unsafe impl Send for Raw {}
impl !Sync for Raw {}
impl Trait for (A, B) {}
impl<T> Trait for [T] {}
impl Trait for &'static str {}
impl Trait for dyn Other {}
impl crate::deep::Trait for other::Type {}
impl Trait for fn(u8) -> u8 {}
"#;
        assert_eq!(
            names(source),
            [
                "rust.impl Buffer",
                "rust.fn Buffer::new",
                "rust.impl Iterator for Iter",
                "rust.fn Iter::next",
                "rust.impl Handler for F",
                "rust.impl From for Stack",
                "rust.impl Send for Raw",
                "rust.impl Sync for Raw",
                "rust.impl Trait for _",
                "rust.impl Trait for _",
                "rust.impl Trait for str",
                "rust.impl Trait for Other",
                "rust.impl crate::deep::Trait for other::Type",
                "rust.impl Trait for _",
            ]
        );
        let found = items(source);
        assert_eq!(found[6].3["unsafe"], json!(true));
        assert_eq!(
            found[0].3,
            json!({"type": "Buffer", "trait": null, "unsafe": false})
        );
    }

    #[test]
    fn the_shapes_of_items() {
        let source = r#"
pub struct Unit;
pub struct Tuple<T>(pub T, u8) where T: Copy;
struct Named<K, V> where K: Fn(u32) -> V { map: HashMap<K, V>, count: usize }
struct Sized<const N: usize = { 3 }> { a: [u8; N] }
pub union Bits { a: u32, b: f32 }
enum Flags { A = 1 << 0, B = 1 << 1, C(Vec<u8>, u8), D { x: Map<K, V> }, }
pub(in crate::a::b) fn narrow() {}
pub(crate) const unsafe extern "C" fn many(a: Map<K, V>, b: impl Fn(u8, u8) -> u8, c: [u8; 2],) {}
fn none() {}
fn generic<T: Into<String>, U>(value: T, other: U) -> Vec<(T, U)> where T: Clone { vec![] }
const ANSWER: bool = 1 < 2;
const _: () = { let _block = 1; };
static mut COUNTER: u32 = 0;
type Table = HashMap<String, Vec<u8>>;
extern "C" { fn foreign(a: u8); }
extern crate alloc;
use std::{fmt, io};
macro_rules! bracketed { [$e:expr] => { $e }; }
lazy_static! { static ref X: u8 = 1; }
thread_local!(static Y: u8 = 2);
fn after_macros() {}
trait Shape: Debug + Into<String> where Self: Sized { const SIDES: u8; type Unit; fn area(&self) -> f64; fn name(&self) -> String { String::new() } }
mod outer { pub mod inner { pub fn deep() {} } fn shallow() {} }
"#;
        let found = items(source);
        let rows: Vec<String> = found
            .iter()
            .map(|(kind, name, _, _)| format!("{kind} {name}"))
            .collect();
        assert_eq!(
            rows,
            [
                "rust.struct Unit",
                "rust.struct Tuple",
                "rust.struct Named",
                "rust.struct Sized",
                "rust.union Bits",
                "rust.enum Flags",
                "rust.fn narrow",
                "rust.fn many",
                "rust.fn none",
                "rust.fn generic",
                "rust.const ANSWER",
                "rust.const _",
                "rust.static COUNTER",
                "rust.type Table",
                "rust.macro bracketed",
                "rust.fn after_macros",
                "rust.trait Shape",
                "rust.fn Shape::area",
                "rust.fn Shape::name",
                "rust.mod outer",
                "rust.mod outer::inner",
                "rust.fn outer::inner::deep",
                "rust.fn outer::shallow",
            ]
        );
        let data = |name: &str| &found.iter().find(|(_, n, _, _)| n == name).unwrap().3;
        assert_eq!(data("Unit")["fields"], json!(0));
        assert_eq!(data("Tuple")["fields"], json!(2));
        assert_eq!(data("Named")["fields"], json!(2));
        assert_eq!(data("Sized")["fields"], json!(1));
        assert_eq!(data("Flags")["variants"], json!(4));
        assert_eq!(data("narrow")["visibility"], json!("pub(in crate::a::b)"));
        assert_eq!(
            data("many"),
            &json!({"visibility": "pub(crate)", "test": false, "async": false, "unsafe": true, "parameters": 3})
        );
        assert_eq!(data("none")["parameters"], json!(0));
        assert_eq!(data("generic")["parameters"], json!(2));
        assert_eq!(data("Shape::area")["parameters"], json!(1));
        assert_eq!(data("outer::inner")["visibility"], json!("pub"));
    }

    #[test]
    fn nesting_costs_no_stack() {
        // Each of these makes a parser that follows the grammar descend once
        // per level. A file may be a megabyte of nothing else.
        let depth = 100_000;
        let cases = [
            format!("fn f() {{ {}1{} }}", "(".repeat(depth), ")".repeat(depth)),
            format!("fn f() {{ let x = {}y; }}", "&".repeat(depth)),
            format!("fn f() {{ let x = {}y; }}", "!".repeat(depth)),
            format!("type T = {}u8{};", "Vec<".repeat(depth), ">".repeat(depth)),
            format!("fn f() {{ {} }}", "if a {} else ".repeat(depth) + "{}"),
            format!("fn f() {}{}", "{".repeat(depth), "}".repeat(depth)),
            format!("fn f(){} {{}}", " -> Vec<".repeat(depth)),
        ];
        for (index, source) in cases.iter().enumerate() {
            let outcome = extract("rust", "deep.rs", source).unwrap().outcome;
            match outcome {
                Outcome::Ok { elements, note } => {
                    assert_eq!(elements.len(), 1, "case {index}");
                    assert_eq!(note, None, "case {index}");
                }
                other => panic!("case {index}: {other:?}"),
            }
        }
        // Unbalanced nesting is a failure, not a crash.
        let open = format!("fn f() {{ {}", "(".repeat(depth));
        assert_eq!(
            extract("rust", "open.rs", &open).unwrap().outcome.status(),
            "failed"
        );
    }

    #[test]
    fn scopes_are_followed_to_a_stated_depth() {
        let nest = |depth: usize| {
            format!(
                "{}fn innermost() {{}}{}",
                "mod m {".repeat(depth),
                "}".repeat(depth)
            )
        };
        // As deep as allowed: every module and the function inside the last.
        let found = items(&nest(MAX_SCOPE_DEPTH));
        assert_eq!(found.len(), MAX_SCOPE_DEPTH + 1);
        assert!(found[MAX_SCOPE_DEPTH].1.ends_with("::m::innermost"));
        // Deeper: the module that is one too deep is named and not entered,
        // and the extract says that something was left unread. Nothing
        // grows with the depth of the nest.
        match extract("rust", "deep.rs", &nest(50_000)).unwrap().outcome {
            Outcome::Ok { elements, note } => {
                assert_eq!(elements.len(), MAX_SCOPE_DEPTH + 1);
                assert!(elements.iter().all(|e| e.kind == "rust.mod"));
                assert_eq!(
                    note.as_deref(),
                    Some("what is nested more than 64 scopes deep was not read")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_names_and_many_items_cost_no_more_than_the_text() {
        // One very long module name above very many functions. If every
        // function's path were written out in full, this megabyte of text
        // would cost tens of gigabytes.
        let name = "m".repeat(400_000);
        let functions = 60_000;
        let source = format!("mod {name} {{ {} }}", "fn a(){}".repeat(functions));
        match extract("rust", "long.rs", &source).unwrap().outcome {
            Outcome::Ok { elements, note } => {
                assert_eq!(elements.len(), MAX_ELEMENTS);
                assert_eq!(
                    note,
                    Some(format!(
                        "the first {MAX_ELEMENTS} of {} items were recorded",
                        functions + 1
                    ))
                );
                for element in &elements {
                    let name = element.name.as_deref().unwrap();
                    assert_eq!(name.chars().count(), MAX_NAME_CHARS + 1);
                    assert!(name.ends_with('…'));
                }
            }
            other => panic!("{other:?}"),
        }
        // Items that do not end are read once, not once per item.
        let endless = "fn a ".repeat(200_000);
        assert_eq!(names(&endless), ["rust.fn a"]);
        let unparenthesised = "fn a {} ".repeat(100_000);
        assert_eq!(names(&unparenthesised).len(), MAX_ELEMENTS);
    }

    #[test]
    fn tokens_that_are_no_items_do_not_stop_the_scan() {
        // Each stray run ends at a semicolon or a block; what follows is read.
        let source = "?? ; + - ; struct A; 1 2 3 { } fn b() {} ; ; #[x] #![y] pub(crate) mod c; pub pub fn lost() {} fn d() {}";
        assert_eq!(
            names(source),
            ["rust.struct A", "rust.fn b", "rust.mod c", "rust.fn d"]
        );
        assert!(names("").is_empty());
        assert!(names("// only a comment\n").is_empty());
        assert!(names("fn").is_empty());
        assert!(names("pub").is_empty());
        assert!(names("impl").len() == 1);
    }
}
