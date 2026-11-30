//! The lexer of the scripting language. It follows the lexical conventions
//! of Lua 5.4.

use crate::diag::Diagnostic;
use crate::source::Span;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Name(String),
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
    // Keywords
    And,
    Break,
    Do,
    Else,
    Elseif,
    End,
    False,
    For,
    Function,
    Goto,
    If,
    In,
    Local,
    Nil,
    Not,
    Or,
    Repeat,
    Return,
    Then,
    True,
    Until,
    While,
    // Symbols
    Plus,
    Minus,
    Star,
    Slash,
    DSlash,
    Percent,
    Caret,
    Hash,
    Amp,
    Tilde,
    Pipe,
    Shl,
    Shr,
    EqEq,
    NotEq,
    Le,
    Ge,
    Lt,
    Gt,
    Assign,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    DColon,
    Semi,
    Colon,
    Comma,
    Dot,
    DDot,
    Ellipsis,
    Eof,
}

impl Tok {
    /// How the token reads in a message.
    pub fn describe(&self) -> String {
        match self {
            Tok::Name(name) => format!("'{name}'"),
            Tok::Int(_) | Tok::Float(_) => "a number".to_string(),
            Tok::Str(_) => "a string".to_string(),
            Tok::Eof => "the end of the code".to_string(),
            other => format!("'{}'", other.spelling()),
        }
    }

    fn spelling(&self) -> &'static str {
        match self {
            Tok::And => "and",
            Tok::Break => "break",
            Tok::Do => "do",
            Tok::Else => "else",
            Tok::Elseif => "elseif",
            Tok::End => "end",
            Tok::False => "false",
            Tok::For => "for",
            Tok::Function => "function",
            Tok::Goto => "goto",
            Tok::If => "if",
            Tok::In => "in",
            Tok::Local => "local",
            Tok::Nil => "nil",
            Tok::Not => "not",
            Tok::Or => "or",
            Tok::Repeat => "repeat",
            Tok::Return => "return",
            Tok::Then => "then",
            Tok::True => "true",
            Tok::Until => "until",
            Tok::While => "while",
            Tok::Plus => "+",
            Tok::Minus => "-",
            Tok::Star => "*",
            Tok::Slash => "/",
            Tok::DSlash => "//",
            Tok::Percent => "%",
            Tok::Caret => "^",
            Tok::Hash => "#",
            Tok::Amp => "&",
            Tok::Tilde => "~",
            Tok::Pipe => "|",
            Tok::Shl => "<<",
            Tok::Shr => ">>",
            Tok::EqEq => "==",
            Tok::NotEq => "~=",
            Tok::Le => "<=",
            Tok::Ge => ">=",
            Tok::Lt => "<",
            Tok::Gt => ">",
            Tok::Assign => "=",
            Tok::LParen => "(",
            Tok::RParen => ")",
            Tok::LBrace => "{",
            Tok::RBrace => "}",
            Tok::LBracket => "[",
            Tok::RBracket => "]",
            Tok::DColon => "::",
            Tok::Semi => ";",
            Tok::Colon => ":",
            Tok::Comma => ",",
            Tok::Dot => ".",
            Tok::DDot => "..",
            Tok::Ellipsis => "...",
            Tok::Name(_) | Tok::Int(_) | Tok::Float(_) | Tok::Str(_) | Tok::Eof => "",
        }
    }
}

fn keyword(name: &str) -> Option<Tok> {
    Some(match name {
        "and" => Tok::And,
        "break" => Tok::Break,
        "do" => Tok::Do,
        "else" => Tok::Else,
        "elseif" => Tok::Elseif,
        "end" => Tok::End,
        "false" => Tok::False,
        "for" => Tok::For,
        "function" => Tok::Function,
        "goto" => Tok::Goto,
        "if" => Tok::If,
        "in" => Tok::In,
        "local" => Tok::Local,
        "nil" => Tok::Nil,
        "not" => Tok::Not,
        "or" => Tok::Or,
        "repeat" => Tok::Repeat,
        "return" => Tok::Return,
        "then" => Tok::Then,
        "true" => Tok::True,
        "until" => Tok::Until,
        "while" => Tok::While,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub tok: Tok,
    pub span: Span,
}

/// Turns the code in `text[start..end]` into tokens. Spans are offsets into
/// `text`, so they are positions in the whole file.
pub fn lex(text: &str, start: usize, end: usize) -> Result<Vec<Token>, Diagnostic> {
    let mut lexer = Lexer {
        bytes: text.as_bytes(),
        pos: start,
        end,
    };
    let mut tokens = Vec::new();
    loop {
        let token = lexer.next()?;
        let done = token.tok == Tok::Eof;
        tokens.push(token);
        if done {
            return Ok(tokens);
        }
    }
}

struct Lexer<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
}

type Lexed<T> = Result<T, Diagnostic>;

impl Lexer<'_> {
    fn peek(&self) -> u8 {
        if self.pos < self.end {
            self.bytes[self.pos]
        } else {
            0
        }
    }

    fn peek_at(&self, ahead: usize) -> u8 {
        if self.pos + ahead < self.end {
            self.bytes[self.pos + ahead]
        } else {
            0
        }
    }

    fn error<T>(&self, code: &'static str, start: usize, message: impl Into<String>) -> Lexed<T> {
        Err(Diagnostic::error(
            code,
            Span::new(start, self.pos.max(start + 1).min(self.end.max(start + 1))),
            message,
        ))
    }

    /// The level of a long bracket opening at the current `[`, if there is
    /// one: `[[` is level 0, `[=[` level 1, and so on.
    fn long_bracket_level(&self) -> Option<usize> {
        let mut ahead = 1;
        while self.peek_at(ahead) == b'=' {
            ahead += 1;
        }
        if self.peek_at(ahead) == b'[' {
            Some(ahead - 1)
        } else {
            None
        }
    }

    fn long_string(&mut self, level: usize, start: usize, what: &str) -> Lexed<Vec<u8>> {
        self.pos += level + 2;
        if self.peek() == b'\n' {
            self.pos += 1;
        }
        let content = self.pos;
        while self.pos < self.end {
            if self.bytes[self.pos] == b']' {
                let mut ahead = 1;
                while self.peek_at(ahead) == b'=' {
                    ahead += 1;
                }
                if ahead - 1 == level && self.peek_at(ahead) == b']' {
                    let text = self.bytes[content..self.pos].to_vec();
                    self.pos += level + 2;
                    return Ok(text);
                }
            }
            self.pos += 1;
        }
        self.pos = start + level + 2;
        self.error("P1002", start, format!("unfinished long {what}"))
    }

    fn skip_trivia(&mut self) -> Lexed<()> {
        loop {
            match self.peek() {
                b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c if self.pos < self.end => self.pos += 1,
                b'-' if self.peek_at(1) == b'-' => {
                    let start = self.pos;
                    self.pos += 2;
                    if self.peek() == b'['
                        && let Some(level) = self.long_bracket_level()
                    {
                        self.long_string(level, start, "comment")?;
                        continue;
                    }
                    while self.pos < self.end && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn next(&mut self) -> Lexed<Token> {
        self.skip_trivia()?;
        let start = self.pos;
        if self.pos >= self.end {
            return Ok(Token {
                tok: Tok::Eof,
                span: Span::new(self.end, self.end),
            });
        }
        let c = self.peek();
        let tok = match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while matches!(self.peek(), b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_') {
                    self.pos += 1;
                }
                let name = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("");
                keyword(name).unwrap_or_else(|| Tok::Name(name.to_string()))
            }
            b'0'..=b'9' => self.number(start)?,
            b'.' if self.peek_at(1).is_ascii_digit() => self.number(start)?,
            b'"' | b'\'' => Tok::Str(self.short_string(start)?),
            b'[' => match self.long_bracket_level() {
                Some(level) => Tok::Str(self.long_string(level, start, "string")?),
                None => {
                    self.pos += 1;
                    Tok::LBracket
                }
            },
            _ => {
                let (tok, length) = match (c, self.peek_at(1), self.peek_at(2)) {
                    (b'.', b'.', b'.') => (Tok::Ellipsis, 3),
                    (b'.', b'.', _) => (Tok::DDot, 2),
                    (b'.', _, _) => (Tok::Dot, 1),
                    (b'/', b'/', _) => (Tok::DSlash, 2),
                    (b'/', _, _) => (Tok::Slash, 1),
                    (b'<', b'<', _) => (Tok::Shl, 2),
                    (b'<', b'=', _) => (Tok::Le, 2),
                    (b'<', _, _) => (Tok::Lt, 1),
                    (b'>', b'>', _) => (Tok::Shr, 2),
                    (b'>', b'=', _) => (Tok::Ge, 2),
                    (b'>', _, _) => (Tok::Gt, 1),
                    (b'=', b'=', _) => (Tok::EqEq, 2),
                    (b'=', _, _) => (Tok::Assign, 1),
                    (b'~', b'=', _) => (Tok::NotEq, 2),
                    (b'~', _, _) => (Tok::Tilde, 1),
                    (b':', b':', _) => (Tok::DColon, 2),
                    (b':', _, _) => (Tok::Colon, 1),
                    (b'+', _, _) => (Tok::Plus, 1),
                    (b'-', _, _) => (Tok::Minus, 1),
                    (b'*', _, _) => (Tok::Star, 1),
                    (b'%', _, _) => (Tok::Percent, 1),
                    (b'^', _, _) => (Tok::Caret, 1),
                    (b'#', _, _) => (Tok::Hash, 1),
                    (b'&', _, _) => (Tok::Amp, 1),
                    (b'|', _, _) => (Tok::Pipe, 1),
                    (b'(', _, _) => (Tok::LParen, 1),
                    (b')', _, _) => (Tok::RParen, 1),
                    (b'{', _, _) => (Tok::LBrace, 1),
                    (b'}', _, _) => (Tok::RBrace, 1),
                    (b']', _, _) => (Tok::RBracket, 1),
                    (b';', _, _) => (Tok::Semi, 1),
                    (b',', _, _) => (Tok::Comma, 1),
                    _ => {
                        // Step over the whole character so that the span is valid.
                        self.pos += 1;
                        while self.pos < self.end && (self.bytes[self.pos] & 0xC0) == 0x80 {
                            self.pos += 1;
                        }
                        return self.error("P1001", start, "unexpected character");
                    }
                };
                self.pos += length;
                tok
            }
        };
        Ok(Token {
            tok,
            span: Span::new(start, self.pos),
        })
    }

    fn number(&mut self, start: usize) -> Lexed<Tok> {
        let hex = self.peek() == b'0' && matches!(self.peek_at(1), b'x' | b'X');
        if hex {
            self.pos += 2;
        }
        loop {
            let c = self.peek();
            let exponent = if hex {
                matches!(c, b'p' | b'P')
            } else {
                matches!(c, b'e' | b'E')
            };
            if exponent {
                self.pos += 1;
                if matches!(self.peek(), b'+' | b'-') {
                    self.pos += 1;
                }
            } else if c.is_ascii_hexdigit() || c == b'.' || c.is_ascii_alphanumeric() || c == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        match prio_rt::num::parse_number(&self.bytes[start..self.pos]) {
            Some(prio_rt::Value::Int(i)) => Ok(Tok::Int(i)),
            Some(prio_rt::Value::Float(f)) => Ok(Tok::Float(f)),
            _ => self.error("P1003", start, "malformed number"),
        }
    }

    fn short_string(&mut self, start: usize) -> Lexed<Vec<u8>> {
        let quote = self.peek();
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            if self.pos >= self.end {
                return self.error("P1002", start, "unfinished string");
            }
            let c = self.bytes[self.pos];
            if c == quote {
                self.pos += 1;
                return Ok(out);
            }
            if c == b'\n' {
                return self.error("P1002", start, "unfinished string");
            }
            if c != b'\\' {
                out.push(c);
                self.pos += 1;
                continue;
            }
            let escape_start = self.pos;
            self.pos += 1;
            let e = self.peek();
            self.pos += 1;
            match e {
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'v' => out.push(0x0b),
                b'\\' => out.push(b'\\'),
                b'"' => out.push(b'"'),
                b'\'' => out.push(b'\''),
                b'\n' => out.push(b'\n'),
                b'x' => {
                    let mut value = 0u32;
                    for _ in 0..2 {
                        match (self.peek() as char).to_digit(16) {
                            Some(digit) => {
                                value = value * 16 + digit;
                                self.pos += 1;
                            }
                            None => {
                                return self.error(
                                    "P1004",
                                    escape_start,
                                    "hexadecimal digit expected",
                                );
                            }
                        }
                    }
                    out.push(value as u8);
                }
                b'z' => {
                    while self.pos < self.end
                        && matches!(
                            self.bytes[self.pos],
                            b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c
                        )
                    {
                        self.pos += 1;
                    }
                }
                b'0'..=b'9' => {
                    let mut value = (e - b'0') as u32;
                    for _ in 0..2 {
                        if self.peek().is_ascii_digit() {
                            value = value * 10 + (self.peek() - b'0') as u32;
                            self.pos += 1;
                        }
                    }
                    if value > 255 {
                        return self.error("P1004", escape_start, "decimal escape too large");
                    }
                    out.push(value as u8);
                }
                b'u' => {
                    if self.peek() != b'{' {
                        return self.error("P1004", escape_start, "missing '{' in \\u{xxxx}");
                    }
                    self.pos += 1;
                    let mut value = 0u32;
                    let mut digits = 0;
                    while let Some(digit) = (self.peek() as char).to_digit(16) {
                        value = match value.checked_mul(16).and_then(|v| v.checked_add(digit)) {
                            Some(v) if v <= 0x7FFF_FFFF => v,
                            _ => return self.error("P1004", escape_start, "UTF-8 value too large"),
                        };
                        digits += 1;
                        self.pos += 1;
                    }
                    if digits == 0 {
                        return self.error("P1004", escape_start, "hexadecimal digit expected");
                    }
                    if self.peek() != b'}' {
                        return self.error("P1004", escape_start, "missing '}' in \\u{xxxx}");
                    }
                    self.pos += 1;
                    utf8_extended(value, &mut out);
                }
                _ => return self.error("P1004", escape_start, "invalid escape sequence"),
            }
        }
    }
}

/// Encodes a code point up to 2^31 in UTF-8, using the original (up to six
/// byte) scheme for values beyond Unicode, as Lua does.
fn utf8_extended(value: u32, out: &mut Vec<u8>) {
    if value < 0x80 {
        out.push(value as u8);
        return;
    }
    let mut buffer = [0u8; 6];
    let mut count = 0;
    let mut value = value;
    let mut first_limit = 0x3f;
    loop {
        buffer[count] = 0x80 | (value & 0x3f) as u8;
        count += 1;
        value >>= 6;
        first_limit >>= 1;
        if value <= first_limit {
            break;
        }
    }
    let lead = ((!first_limit as u8) << 1) | value as u8;
    out.push(lead);
    for index in (0..count).rev() {
        out.push(buffer[index]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(code: &str) -> Vec<Tok> {
        lex(code, 0, code.len())
            .unwrap()
            .into_iter()
            .map(|t| t.tok)
            .collect()
    }

    #[test]
    fn names_keywords_and_symbols() {
        assert_eq!(
            toks("local x = a.b:c(1) -- note\nreturn x // 2 ~= 3 .. ..."),
            vec![
                Tok::Local,
                Tok::Name("x".into()),
                Tok::Assign,
                Tok::Name("a".into()),
                Tok::Dot,
                Tok::Name("b".into()),
                Tok::Colon,
                Tok::Name("c".into()),
                Tok::LParen,
                Tok::Int(1),
                Tok::RParen,
                Tok::Return,
                Tok::Name("x".into()),
                Tok::DSlash,
                Tok::Int(2),
                Tok::NotEq,
                Tok::Int(3),
                Tok::DDot,
                Tok::Ellipsis,
                Tok::Eof,
            ]
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(
            toks("3 0x10 3.0 .5 1e2 0xA.8p1 9223372036854775808 0xffffffffffffffff"),
            vec![
                Tok::Int(3),
                Tok::Int(16),
                Tok::Float(3.0),
                Tok::Float(0.5),
                Tok::Float(100.0),
                Tok::Float(21.0),
                Tok::Float(9223372036854775808.0),
                Tok::Int(-1),
                Tok::Eof,
            ]
        );
        assert_eq!(lex("3x", 0, 2).unwrap_err().code, "P1003");
        assert_eq!(lex("1..2", 0, 4).unwrap_err().code, "P1003");
    }

    #[test]
    fn strings_and_escapes() {
        assert_eq!(
            toks(
                r#"'a\n\65\x41\u{e9}\z
               b' "q\"" [[
long]] [==[a]]b]==]"#
            ),
            vec![
                Tok::Str(b"a\nAA\xc3\xa9b".to_vec()),
                Tok::Str(b"q\"".to_vec()),
                Tok::Str(b"long".to_vec()),
                Tok::Str(b"a]]b".to_vec()),
                Tok::Eof,
            ]
        );
        assert_eq!(lex("'abc", 0, 4).unwrap_err().code, "P1002");
        assert_eq!(lex("'\\q'", 0, 4).unwrap_err().code, "P1004");
        assert_eq!(lex("'\\300'", 0, 6).unwrap_err().code, "P1004");
        assert_eq!(lex("[[abc", 0, 5).unwrap_err().code, "P1002");
    }

    #[test]
    fn comments_and_ranges() {
        assert_eq!(
            toks("--[[ long\ncomment ]] x --[==[ a ]] b ]==] y"),
            vec![Tok::Name("x".into()), Tok::Name("y".into()), Tok::Eof]
        );
        let code = "skip local x skip";
        let tokens = lex(code, 5, 12).unwrap();
        assert_eq!(tokens[0].tok, Tok::Local);
        assert_eq!(tokens[1].span, Span::new(11, 12));
        assert_eq!(lex("é", 0, 2).unwrap_err().code, "P1001");
    }

    #[test]
    fn extended_utf8() {
        let mut out = Vec::new();
        utf8_extended(0xe9, &mut out);
        utf8_extended(0x20ac, &mut out);
        utf8_extended(0x1f600, &mut out);
        assert_eq!(out, "é€😀".as_bytes());
        let mut big = Vec::new();
        utf8_extended(0x7fff_ffff, &mut big);
        assert_eq!(big, [0xfd, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf]);
    }
}
