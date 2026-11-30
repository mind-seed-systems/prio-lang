//! Schema types: the shapes values must have where they cross a boundary.
//!
//! ```text
//! type    := postfix ('|' postfix)*
//! postfix := primary '?'*
//! primary := 'string' | 'integer' | 'float' | 'number' | 'boolean'
//!          | 'timestamp' | 'decimal' | 'any' | 'null'
//!          | '[' type ']'            list of
//!          | '{' type '}'            record with any keys, values of
//!          | '"' text '"'            exactly this string
//!          | '(' type ')'
//!          | Name                    another schema
//! ```

use crate::source::Span;

/// A schema type.
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    String,
    Integer,
    Float,
    /// An integer or a float.
    Number,
    Boolean,
    /// A string holding an RFC 3339 timestamp.
    Timestamp,
    /// A string holding an exact decimal number.
    Decimal,
    Any,
    Null,
    List(Box<Type>),
    Map(Box<Type>),
    /// A string with exactly this content.
    Literal(String),
    /// A schema, by name.
    Named(String),
    /// The type, or absent.
    Optional(Box<Type>),
    Union(Vec<Type>),
}

impl Type {
    /// Whether a field of this type may be absent.
    pub fn is_optional(&self) -> bool {
        match self {
            Type::Optional(_) | Type::Any | Type::Null => true,
            Type::Union(members) => members.iter().any(Type::is_optional),
            _ => false,
        }
    }

    /// Schema names this type refers to.
    pub fn named(&self, out: &mut Vec<String>) {
        match self {
            Type::Named(name) => out.push(name.clone()),
            Type::List(inner) | Type::Map(inner) | Type::Optional(inner) => inner.named(out),
            Type::Union(members) => members.iter().for_each(|m| m.named(out)),
            _ => {}
        }
    }

    /// The canonical spelling.
    pub fn render(&self) -> String {
        match self {
            Type::String => "string".to_string(),
            Type::Integer => "integer".to_string(),
            Type::Float => "float".to_string(),
            Type::Number => "number".to_string(),
            Type::Boolean => "boolean".to_string(),
            Type::Timestamp => "timestamp".to_string(),
            Type::Decimal => "decimal".to_string(),
            Type::Any => "any".to_string(),
            Type::Null => "null".to_string(),
            Type::List(inner) => format!("[{}]", inner.render()),
            Type::Map(inner) => format!("{{{}}}", inner.render()),
            Type::Literal(text) => crate::doc::quote(text),
            Type::Named(name) => name.clone(),
            Type::Optional(inner) => match **inner {
                Type::Union(_) => format!("({})?", inner.render()),
                _ => format!("{}?", inner.render()),
            },
            Type::Union(members) => members
                .iter()
                .map(Type::render)
                .collect::<Vec<_>>()
                .join(" | "),
        }
    }
}

/// A problem in a type expression: a message and where it is, as a byte
/// offset into the text that was parsed.
pub type TypeError = (String, usize);

/// Parses a type expression.
pub fn parse_type(text: &str) -> Result<Type, TypeError> {
    let mut parser = Parser {
        text,
        pos: 0,
        depth: 0,
    };
    let parsed = parser.union()?;
    parser.skip_ws();
    if parser.pos != text.len() {
        return Err(("unexpected text after the type".to_string(), parser.pos));
    }
    Ok(parsed)
}

/// How deeply a type may nest.
pub const MAX_TYPE_DEPTH: usize = 64;

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    /// How many brackets the position is inside of.
    depth: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.text[self.pos..].starts_with(' ') {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn eat(&mut self, c: char) -> bool {
        self.skip_ws();
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn union(&mut self) -> Result<Type, TypeError> {
        let mut members = vec![self.postfix()?];
        while self.eat('|') {
            members.push(self.postfix()?);
        }
        if members.len() == 1 {
            Ok(members.remove(0))
        } else {
            Ok(Type::Union(members))
        }
    }

    fn postfix(&mut self) -> Result<Type, TypeError> {
        let mut parsed = self.primary()?;
        while self.eat('?') {
            if !matches!(parsed, Type::Optional(_)) {
                parsed = Type::Optional(Box::new(parsed));
            }
        }
        Ok(parsed)
    }

    /// The type inside a bracket that was just opened.
    fn inner(&mut self) -> Result<Type, TypeError> {
        if self.depth >= MAX_TYPE_DEPTH {
            return Err((
                format!("a type nests at most {MAX_TYPE_DEPTH} deep"),
                self.pos,
            ));
        }
        self.depth += 1;
        let parsed = self.union();
        self.depth -= 1;
        parsed
    }

    fn primary(&mut self) -> Result<Type, TypeError> {
        self.skip_ws();
        let start = self.pos;
        match self.peek() {
            Some('[') => {
                self.pos += 1;
                let inner = self.inner()?;
                if !self.eat(']') {
                    return Err(("expected ']'".to_string(), self.pos));
                }
                Ok(Type::List(Box::new(inner)))
            }
            Some('{') => {
                self.pos += 1;
                let inner = self.inner()?;
                if !self.eat('}') {
                    return Err(("expected '}'".to_string(), self.pos));
                }
                Ok(Type::Map(Box::new(inner)))
            }
            Some('(') => {
                self.pos += 1;
                let inner = self.inner()?;
                if !self.eat(')') {
                    return Err(("expected ')'".to_string(), self.pos));
                }
                Ok(inner)
            }
            Some('"') => {
                let (literal, used) = crate::doc::unquote(&self.text[self.pos..])
                    .map_err(|(m, at)| (m, self.pos + at))?;
                self.pos += used;
                Ok(Type::Literal(literal))
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(match &self.text[start..self.pos] {
                    "string" => Type::String,
                    "integer" => Type::Integer,
                    "float" => Type::Float,
                    "number" => Type::Number,
                    "boolean" => Type::Boolean,
                    "timestamp" => Type::Timestamp,
                    "decimal" => Type::Decimal,
                    "any" => Type::Any,
                    "null" => Type::Null,
                    name => Type::Named(name.to_string()),
                })
            }
            _ => Err(("expected a type".to_string(), self.pos)),
        }
    }
}

/// A field of a schema.
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaField {
    pub name: String,
    pub ty: Type,
    pub span: Span,
}

/// A named record shape.
#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    pub name: String,
    pub fields: Vec<SchemaField>,
    /// The type of fields the schema does not name, when it allows them.
    pub rest: Option<Type>,
    pub span: Span,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_nest_to_a_stated_depth() {
        let nest = |open: &str, close: &str, depth: usize| {
            format!("{}string{}", open.repeat(depth), close.repeat(depth))
        };
        for (open, close) in [("[", "]"), ("{", "}"), ("(", ")")] {
            assert!(parse_type(&nest(open, close, MAX_TYPE_DEPTH)).is_ok());
            let (message, _) = parse_type(&nest(open, close, MAX_TYPE_DEPTH + 1)).unwrap_err();
            assert_eq!(message, "a type nests at most 64 deep");
            // On an ordinary stack, however far beyond the limit.
            assert!(parse_type(&open.repeat(1_000_000)).is_err());
        }
        // Members of a union do not add up.
        let wide = vec!["[string]"; 1000].join(" | ");
        assert!(parse_type(&wide).is_ok());
    }

    #[test]
    fn types_parse_and_render_canonically() {
        for (source, canonical) in [
            ("string", "string"),
            ("integer?", "integer?"),
            ("[ string ]", "[string]"),
            ("{number}", "{number}"),
            ("\"a\" | \"b\"", "\"a\" | \"b\""),
            ("[Finding]?", "[Finding]?"),
            ("(string | integer)?", "(string | integer)?"),
            ("string??", "string?"),
            ("my.ns-Name", "my.ns-Name"),
        ] {
            assert_eq!(parse_type(source).unwrap().render(), canonical, "{source}");
        }
    }

    #[test]
    fn malformed_types_are_rejected_with_a_position() {
        assert_eq!(parse_type("[string").unwrap_err().1, 7);
        assert_eq!(parse_type("string integer").unwrap_err().1, 7);
        assert!(parse_type("").is_err());
        assert!(parse_type("| string").is_err());
    }

    #[test]
    fn optionality() {
        assert!(parse_type("string?").unwrap().is_optional());
        assert!(parse_type("string | null").unwrap().is_optional());
        assert!(!parse_type("[string?]").unwrap().is_optional());
    }
}
