//! The parser of the scripting language: Lua 5.4 syntax.
//!
//! The parser accepts everything Lua's grammar accepts. What Prio does not
//! support (`goto`, variadic functions, `<close>`) is parsed and then
//! rejected by the checker, so that the message can say what is unsupported
//! rather than report a syntax error.

use super::ast::*;
use super::lexer::{Tok, Token, lex};
use crate::diag::Diagnostic;
use crate::source::Span;

/// Parses the code in `text[start..end]` as a chunk.
pub fn parse_chunk(text: &str, start: usize, end: usize) -> Result<Block, Diagnostic> {
    parse_chunk_in(text, start, end, 0)
}

pub(crate) fn parse_chunk_in(
    text: &str,
    start: usize,
    end: usize,
    source: u32,
) -> Result<Block, Diagnostic> {
    let mut tokens = lex(text, start, end).map_err(|mut diagnostic| {
        diagnostic.span.source = source;
        diagnostic
    })?;
    for token in &mut tokens {
        token.span.source = source;
    }
    let mut parser = Parser {
        tokens,
        at: 0,
        depth: 0,
    };
    let block = parser.block()?;
    if parser.tok() != &Tok::Eof {
        return Err(parser.unexpected("a statement"));
    }
    Ok(block)
}

/// Nesting depth at which the parser gives up, to keep its own recursion
/// bounded.
const MAX_DEPTH: usize = 200;

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    depth: usize,
}

type Parsed<T> = Result<T, Diagnostic>;

const UNARY_PRIORITY: u8 = 12;

fn binary_op(tok: &Tok) -> Option<(BinOp, u8, u8)> {
    Some(match tok {
        Tok::Or => (BinOp::Or, 1, 1),
        Tok::And => (BinOp::And, 2, 2),
        Tok::Lt => (BinOp::Lt, 3, 3),
        Tok::Gt => (BinOp::Gt, 3, 3),
        Tok::Le => (BinOp::Le, 3, 3),
        Tok::Ge => (BinOp::Ge, 3, 3),
        Tok::NotEq => (BinOp::Ne, 3, 3),
        Tok::EqEq => (BinOp::Eq, 3, 3),
        Tok::Pipe => (BinOp::BOr, 4, 4),
        Tok::Tilde => (BinOp::BXor, 5, 5),
        Tok::Amp => (BinOp::BAnd, 6, 6),
        Tok::Shl => (BinOp::Shl, 7, 7),
        Tok::Shr => (BinOp::Shr, 7, 7),
        Tok::DDot => (BinOp::Concat, 9, 8),
        Tok::Plus => (BinOp::Add, 10, 10),
        Tok::Minus => (BinOp::Sub, 10, 10),
        Tok::Star => (BinOp::Mul, 11, 11),
        Tok::Slash => (BinOp::Div, 11, 11),
        Tok::DSlash => (BinOp::IDiv, 11, 11),
        Tok::Percent => (BinOp::Mod, 11, 11),
        Tok::Caret => (BinOp::Pow, 14, 13),
        _ => return None,
    })
}

impl Parser {
    fn tok(&self) -> &Tok {
        &self.tokens[self.at].tok
    }

    fn span(&self) -> Span {
        self.tokens[self.at].span
    }

    fn previous_span(&self) -> Span {
        self.tokens[self.at.saturating_sub(1)].span
    }

    fn advance(&mut self) -> Token {
        let token = self.tokens[self.at].clone();
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        token
    }

    fn check(&self, tok: &Tok) -> bool {
        self.tok() == tok
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.check(tok) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn unexpected(&self, expected: &str) -> Diagnostic {
        Diagnostic::error(
            "P1010",
            self.span(),
            format!("expected {} but found {}", expected, self.tok().describe()),
        )
    }

    fn expect(&mut self, tok: &Tok, expected: &str) -> Parsed<Token> {
        if self.check(tok) {
            Ok(self.advance())
        } else {
            Err(self.unexpected(expected))
        }
    }

    /// Expects the token that closes a construct opened at `open`.
    fn expect_close(&mut self, tok: &Tok, what: &str, opener: &str, open: Span) -> Parsed<Token> {
        if self.check(tok) {
            Ok(self.advance())
        } else {
            Err(Diagnostic::error(
                "P1011",
                self.span(),
                format!(
                    "expected {} to close '{}' but found {}",
                    what,
                    opener,
                    self.tok().describe()
                ),
            )
            .note(format!("the '{opener}' is at byte offset {}", open.start)))
        }
    }

    fn name(&mut self) -> Parsed<Name> {
        match self.tok().clone() {
            Tok::Name(text) => {
                let span = self.advance().span;
                Ok(Name { text, span })
            }
            _ => Err(self.unexpected("a name")),
        }
    }

    fn enter(&mut self) -> Parsed<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Diagnostic::error(
                "P1012",
                self.span(),
                "code is nested too deeply",
            ));
        }
        Ok(())
    }

    fn block_ends(&self) -> bool {
        matches!(
            self.tok(),
            Tok::Eof | Tok::End | Tok::Else | Tok::Elseif | Tok::Until
        )
    }

    fn block(&mut self) -> Parsed<Block> {
        self.enter()?;
        let start = self.span();
        let mut stmts = Vec::new();
        while !self.block_ends() {
            if self.check(&Tok::Return) {
                stmts.push(self.return_stmt()?);
                break;
            }
            if self.eat(&Tok::Semi) {
                continue;
            }
            stmts.push(self.statement()?);
        }
        self.depth -= 1;
        let span = match (stmts.first(), stmts.last()) {
            (Some(first), Some(last)) => first.span.to(last.span),
            _ => Span {
                end: start.start,
                ..start
            },
        };
        Ok(Block { stmts, span })
    }

    fn return_stmt(&mut self) -> Parsed<Stmt> {
        let start = self.advance().span;
        let mut exprs = Vec::new();
        if !self.block_ends() && !self.check(&Tok::Semi) {
            exprs = self.expr_list()?;
        }
        self.eat(&Tok::Semi);
        if !self.block_ends() {
            return Err(Diagnostic::error(
                "P1013",
                self.span(),
                "'return' must be the last statement of its block",
            ));
        }
        Ok(Stmt {
            kind: StmtKind::Return(exprs),
            span: start.to(self.previous_span()),
        })
    }

    fn statement(&mut self) -> Parsed<Stmt> {
        let start = self.span();
        let kind = match self.tok() {
            Tok::If => self.if_stmt()?,
            Tok::While => {
                self.advance();
                let cond = self.expr()?;
                self.expect(&Tok::Do, "'do'")?;
                let body = self.block()?;
                self.expect_close(&Tok::End, "'end'", "while", start)?;
                StmtKind::While { cond, body }
            }
            Tok::Do => {
                self.advance();
                let body = self.block()?;
                self.expect_close(&Tok::End, "'end'", "do", start)?;
                StmtKind::Do(body)
            }
            Tok::For => self.for_stmt()?,
            Tok::Repeat => {
                self.advance();
                let body = self.block()?;
                self.expect_close(&Tok::Until, "'until'", "repeat", start)?;
                let cond = self.expr()?;
                StmtKind::Repeat { body, cond }
            }
            Tok::Function => {
                self.advance();
                let mut path = vec![self.name()?];
                let mut method = None;
                loop {
                    if self.eat(&Tok::Dot) {
                        path.push(self.name()?);
                    } else if self.eat(&Tok::Colon) {
                        method = Some(self.name()?);
                        break;
                    } else {
                        break;
                    }
                }
                let func = self.func_body(start)?;
                StmtKind::Function { path, method, func }
            }
            Tok::Local => {
                self.advance();
                if self.eat(&Tok::Function) {
                    let name = self.name()?;
                    let func = self.func_body(start)?;
                    StmtKind::LocalFunction { name, func }
                } else {
                    let mut names = Vec::new();
                    loop {
                        let name = self.name()?;
                        let attrib = if self.eat(&Tok::Lt) {
                            let attrib = self.name()?;
                            self.expect(&Tok::Gt, "'>'")?;
                            match attrib.text.as_str() {
                                "const" => Some(Attrib::Const),
                                "close" => Some(Attrib::Close),
                                other => {
                                    return Err(Diagnostic::error(
                                        "P1014",
                                        attrib.span,
                                        format!("unknown attribute '{other}'"),
                                    ));
                                }
                            }
                        } else {
                            None
                        };
                        names.push((name, attrib));
                        if !self.eat(&Tok::Comma) {
                            break;
                        }
                    }
                    let exprs = if self.eat(&Tok::Assign) {
                        self.expr_list()?
                    } else {
                        Vec::new()
                    };
                    StmtKind::Local { names, exprs }
                }
            }
            Tok::DColon => {
                self.advance();
                let name = self.name()?;
                self.expect(&Tok::DColon, "'::'")?;
                StmtKind::Label(name)
            }
            Tok::Break => {
                self.advance();
                StmtKind::Break
            }
            Tok::Goto => {
                self.advance();
                StmtKind::Goto(self.name()?)
            }
            _ => self.expr_stmt()?,
        };
        Ok(Stmt {
            kind,
            span: start.to(self.previous_span()),
        })
    }

    fn if_stmt(&mut self) -> Parsed<StmtKind> {
        let start = self.advance().span;
        let mut arms = Vec::new();
        let cond = self.expr()?;
        self.expect(&Tok::Then, "'then'")?;
        arms.push((cond, self.block()?));
        let mut otherwise = None;
        loop {
            if self.eat(&Tok::Elseif) {
                let cond = self.expr()?;
                self.expect(&Tok::Then, "'then'")?;
                arms.push((cond, self.block()?));
            } else if self.eat(&Tok::Else) {
                otherwise = Some(self.block()?);
                self.expect_close(&Tok::End, "'end'", "if", start)?;
                break;
            } else {
                self.expect_close(&Tok::End, "'end'", "if", start)?;
                break;
            }
        }
        Ok(StmtKind::If { arms, otherwise })
    }

    fn for_stmt(&mut self) -> Parsed<StmtKind> {
        let start = self.advance().span;
        let first = self.name()?;
        if self.eat(&Tok::Assign) {
            let begin = self.expr()?;
            self.expect(&Tok::Comma, "','")?;
            let limit = self.expr()?;
            let step = if self.eat(&Tok::Comma) {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            self.expect(&Tok::Do, "'do'")?;
            let body = self.block()?;
            self.expect_close(&Tok::End, "'end'", "for", start)?;
            return Ok(StmtKind::NumFor {
                var: first,
                start: begin,
                limit,
                step,
                body,
            });
        }
        let mut names = vec![first];
        while self.eat(&Tok::Comma) {
            names.push(self.name()?);
        }
        self.expect(&Tok::In, "'=' or 'in'")?;
        let exprs = self.expr_list()?;
        self.expect(&Tok::Do, "'do'")?;
        let body = self.block()?;
        self.expect_close(&Tok::End, "'end'", "for", start)?;
        Ok(StmtKind::GenFor { names, exprs, body })
    }

    fn func_body(&mut self, start: Span) -> Parsed<FuncBody> {
        self.expect(&Tok::LParen, "'('")?;
        let mut params = Vec::new();
        let mut is_vararg = false;
        if !self.check(&Tok::RParen) {
            loop {
                if self.eat(&Tok::Ellipsis) {
                    is_vararg = true;
                    break;
                }
                params.push(self.name()?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        self.expect(&Tok::RParen, "')'")?;
        let body = self.block()?;
        self.expect_close(&Tok::End, "'end'", "function", start)?;
        Ok(FuncBody {
            params,
            is_vararg,
            body,
            span: start.to(self.previous_span()),
        })
    }

    fn expr_stmt(&mut self) -> Parsed<StmtKind> {
        let first = self.suffixed_expr()?;
        if self.check(&Tok::Assign) || self.check(&Tok::Comma) {
            let mut targets = vec![first];
            while self.eat(&Tok::Comma) {
                targets.push(self.suffixed_expr()?);
            }
            self.expect(&Tok::Assign, "'='")?;
            let exprs = self.expr_list()?;
            for target in &targets {
                if !matches!(
                    target.kind,
                    ExprKind::Name(_) | ExprKind::Index(..) | ExprKind::Field(..)
                ) {
                    return Err(Diagnostic::error(
                        "P1015",
                        target.span,
                        "cannot assign to this expression",
                    ));
                }
            }
            return Ok(StmtKind::Assign { targets, exprs });
        }
        if !matches!(first.kind, ExprKind::Call(..) | ExprKind::Method(..)) {
            return Err(Diagnostic::error(
                "P1016",
                first.span,
                "an expression is not a statement; expected an assignment or a call",
            ));
        }
        Ok(StmtKind::Call(first))
    }

    fn expr_list(&mut self) -> Parsed<Vec<Expr>> {
        let mut exprs = vec![self.expr()?];
        while self.eat(&Tok::Comma) {
            exprs.push(self.expr()?);
        }
        Ok(exprs)
    }

    fn expr(&mut self) -> Parsed<Expr> {
        self.sub_expr(0)
    }

    fn sub_expr(&mut self, limit: u8) -> Parsed<Expr> {
        self.enter()?;
        let start = self.span();
        let unary = match self.tok() {
            Tok::Not => Some(UnOp::Not),
            Tok::Minus => Some(UnOp::Neg),
            Tok::Tilde => Some(UnOp::BNot),
            Tok::Hash => Some(UnOp::Len),
            _ => None,
        };
        let mut left = match unary {
            Some(op) => {
                self.advance();
                let operand = self.sub_expr(UNARY_PRIORITY)?;
                let span = start.to(operand.span);
                // A negated numeral is a constant. The value is what negating at
                // run time would give; folding only keeps generated code small.
                match (op, &operand.kind) {
                    (UnOp::Neg, ExprKind::Int(i)) => Expr {
                        kind: ExprKind::Int(i.wrapping_neg()),
                        span,
                    },
                    (UnOp::Neg, ExprKind::Float(f)) => Expr {
                        kind: ExprKind::Float(-f),
                        span,
                    },
                    _ => Expr {
                        kind: ExprKind::Unary(op, Box::new(operand)),
                        span,
                    },
                }
            }
            None => self.simple_expr()?,
        };
        while let Some((op, left_priority, right_priority)) = binary_op(self.tok()) {
            if left_priority <= limit {
                break;
            }
            self.advance();
            let right = self.sub_expr(right_priority)?;
            let span = left.span.to(right.span);
            left = Expr {
                kind: ExprKind::Binary(op, Box::new(left), Box::new(right)),
                span,
            };
        }
        self.depth -= 1;
        Ok(left)
    }

    fn simple_expr(&mut self) -> Parsed<Expr> {
        let span = self.span();
        let kind = match self.tok().clone() {
            Tok::Int(i) => ExprKind::Int(i),
            Tok::Float(f) => ExprKind::Float(f),
            Tok::Str(s) => ExprKind::Str(s),
            Tok::Nil => ExprKind::Nil,
            Tok::True => ExprKind::True,
            Tok::False => ExprKind::False,
            Tok::Ellipsis => ExprKind::Vararg,
            Tok::LBrace => return self.table(),
            Tok::Function => {
                self.advance();
                let func = self.func_body(span)?;
                return Ok(Expr {
                    span: func.span,
                    kind: ExprKind::Function(func),
                });
            }
            _ => return self.suffixed_expr(),
        };
        self.advance();
        Ok(Expr { kind, span })
    }

    fn primary_expr(&mut self) -> Parsed<Expr> {
        let span = self.span();
        match self.tok().clone() {
            Tok::Name(text) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Name(text),
                    span,
                })
            }
            Tok::LParen => {
                self.advance();
                let inner = self.expr()?;
                self.expect_close(&Tok::RParen, "')'", "(", span)?;
                Ok(Expr {
                    kind: ExprKind::Paren(Box::new(inner)),
                    span: span.to(self.previous_span()),
                })
            }
            _ => Err(self.unexpected("an expression")),
        }
    }

    fn suffixed_expr(&mut self) -> Parsed<Expr> {
        let mut expr = self.primary_expr()?;
        loop {
            let start = expr.span;
            match self.tok() {
                Tok::Dot => {
                    self.advance();
                    let name = self.name()?;
                    expr = Expr {
                        span: start.to(name.span),
                        kind: ExprKind::Field(Box::new(expr), name),
                    };
                }
                Tok::LBracket => {
                    let open = self.advance().span;
                    let key = self.expr()?;
                    self.expect_close(&Tok::RBracket, "']'", "[", open)?;
                    expr = Expr {
                        span: start.to(self.previous_span()),
                        kind: ExprKind::Index(Box::new(expr), Box::new(key)),
                    };
                }
                Tok::Colon => {
                    self.advance();
                    let name = self.name()?;
                    let args = self.call_args()?;
                    expr = Expr {
                        span: start.to(self.previous_span()),
                        kind: ExprKind::Method(Box::new(expr), name, args),
                    };
                }
                Tok::LParen | Tok::Str(_) | Tok::LBrace => {
                    let args = self.call_args()?;
                    expr = Expr {
                        span: start.to(self.previous_span()),
                        kind: ExprKind::Call(Box::new(expr), args),
                    };
                }
                _ => return Ok(expr),
            }
        }
    }

    fn call_args(&mut self) -> Parsed<Vec<Expr>> {
        match self.tok().clone() {
            Tok::Str(s) => {
                let span = self.advance().span;
                Ok(vec![Expr {
                    kind: ExprKind::Str(s),
                    span,
                }])
            }
            Tok::LBrace => Ok(vec![self.table()?]),
            Tok::LParen => {
                let open = self.advance().span;
                if self.eat(&Tok::RParen) {
                    return Ok(Vec::new());
                }
                let args = self.expr_list()?;
                self.expect_close(&Tok::RParen, "')'", "(", open)?;
                Ok(args)
            }
            _ => Err(self.unexpected("function arguments")),
        }
    }

    fn table(&mut self) -> Parsed<Expr> {
        let open = self.advance().span;
        let mut items = Vec::new();
        while !self.check(&Tok::RBrace) {
            match self.tok().clone() {
                Tok::LBracket => {
                    let bracket = self.advance().span;
                    let key = self.expr()?;
                    self.expect_close(&Tok::RBracket, "']'", "[", bracket)?;
                    self.expect(&Tok::Assign, "'='")?;
                    items.push(TableItem::Keyed(key, self.expr()?));
                }
                Tok::Name(text)
                    if self
                        .tokens
                        .get(self.at + 1)
                        .is_some_and(|t| t.tok == Tok::Assign) =>
                {
                    let span = self.advance().span;
                    self.advance();
                    items.push(TableItem::Named(Name { text, span }, self.expr()?));
                }
                _ => items.push(TableItem::Positional(self.expr()?)),
            }
            if !self.eat(&Tok::Comma) && !self.eat(&Tok::Semi) {
                break;
            }
        }
        self.expect_close(&Tok::RBrace, "'}'", "{", open)?;
        Ok(Expr {
            kind: ExprKind::Table(items),
            span: open.to(self.previous_span()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(code: &str) -> Block {
        parse_chunk(code, 0, code.len()).unwrap()
    }

    fn error(code: &str) -> &'static str {
        parse_chunk(code, 0, code.len()).unwrap_err().code
    }

    /// A compact rendering of an expression that shows how it was grouped.
    fn show(expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Int(i) => i.to_string(),
            ExprKind::Float(f) => format!("{f:?}"),
            ExprKind::Name(n) => n.clone(),
            ExprKind::Str(s) => format!("{:?}", String::from_utf8_lossy(s)),
            ExprKind::Binary(op, l, r) => format!("({} {:?} {})", show(l), op, show(r)),
            ExprKind::Unary(op, e) => format!("({:?} {})", op, show(e)),
            ExprKind::Paren(e) => format!("[{}]", show(e)),
            ExprKind::Call(f, args) => format!(
                "{}({})",
                show(f),
                args.iter().map(show).collect::<Vec<_>>().join(",")
            ),
            ExprKind::Method(o, m, args) => {
                format!(
                    "{}:{}({})",
                    show(o),
                    m.text,
                    args.iter().map(show).collect::<Vec<_>>().join(",")
                )
            }
            ExprKind::Field(o, n) => format!("{}.{}", show(o), n.text),
            ExprKind::Index(o, k) => format!("{}[{}]", show(o), show(k)),
            ExprKind::Table(items) => format!("{{{} items}}", items.len()),
            other => format!("{other:?}"),
        }
    }

    fn expr(code: &str) -> String {
        let block = parse(&format!("return {code}"));
        match &block.stmts[0].kind {
            StmtKind::Return(exprs) => show(&exprs[0]),
            _ => unreachable!(),
        }
    }

    #[test]
    fn precedence_and_associativity() {
        assert_eq!(expr("1 + 2 * 3"), "(1 Add (2 Mul 3))");
        assert_eq!(expr("a or b and c"), "(a Or (b And c))");
        assert_eq!(expr("2 ^ 3 ^ 2"), "(2 Pow (3 Pow 2))");
        assert_eq!(expr("-x ^ 2"), "(Neg (x Pow 2))");
        assert_eq!(expr("2 ^ -3"), "(2 Pow -3)");
        assert_eq!(expr("a .. b .. c"), "(a Concat (b Concat c))");
        assert_eq!(expr("1 .. 2 + 3"), "(1 Concat (2 Add 3))");
        assert_eq!(expr("a < b == c"), "((a Lt b) Eq c)");
        assert_eq!(expr("not a == b"), "((Not a) Eq b)");
        assert_eq!(
            expr("a | b ~ c & d << 1"),
            "(a BOr (b BXor (c BAnd (d Shl 1))))"
        );
        assert_eq!(expr("#t + 1"), "((Len t) Add 1)");
        assert_eq!(expr("-5"), "-5");
        // The numeral does not fit an integer, so it is a float, and stays one.
        assert_eq!(expr("-9223372036854775808"), "-9.223372036854776e18");
        assert_eq!(expr("(f())"), "[f()]");
    }

    #[test]
    fn suffixes_and_calls() {
        assert_eq!(expr("a.b[c]:m(1, 2).d"), "a.b[c]:m(1,2).d");
        assert_eq!(expr("f 'x'"), "f(\"x\")");
        assert_eq!(expr("f{1}"), "f({1 items})");
        assert_eq!(expr("s:upper()"), "s:upper()");
    }

    #[test]
    fn statements() {
        let block = parse(
            "local a <const>, b = 1\nfunction t.x:m(p) return p end\nlocal function f(...) end\nfor i = 1, 10, 2 do end\nfor k, v in pairs(t) do break end\nwhile x do end\nrepeat until y\nif a then elseif b then else end\na.b, c[1] = 1, 2\nf();\n::top:: goto top",
        );
        let kinds: Vec<&str> = block
            .stmts
            .iter()
            .map(|s| match &s.kind {
                StmtKind::Local { .. } => "local",
                StmtKind::Function { .. } => "function",
                StmtKind::LocalFunction { .. } => "local function",
                StmtKind::NumFor { .. } => "numeric for",
                StmtKind::GenFor { .. } => "generic for",
                StmtKind::While { .. } => "while",
                StmtKind::Repeat { .. } => "repeat",
                StmtKind::If { .. } => "if",
                StmtKind::Assign { .. } => "assign",
                StmtKind::Call(_) => "call",
                StmtKind::Label(_) => "label",
                StmtKind::Goto(_) => "goto",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "local",
                "function",
                "local function",
                "numeric for",
                "generic for",
                "while",
                "repeat",
                "if",
                "assign",
                "call",
                "label",
                "goto"
            ]
        );
        match &block.stmts[1].kind {
            StmtKind::Function { path, method, .. } => {
                assert_eq!(path.len(), 2);
                assert_eq!(method.as_ref().unwrap().text, "m");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn syntax_errors() {
        assert_eq!(error("x"), "P1016");
        assert_eq!(error("x +"), "P1016");
        assert_eq!(error("local = 1"), "P1010");
        assert_eq!(error("if x then"), "P1011");
        assert_eq!(error("return 1 x = 2"), "P1013");
        assert_eq!(error("f() = 1"), "P1015");
        assert_eq!(error("local x <konst> = 1"), "P1014");
        assert_eq!(error("x = (1"), "P1011");
        assert_eq!(error("end"), "P1010");
        // Nesting is bounded; the bound is reached long before the stack is.
        assert_eq!(crate::with_deep_stack(|| error(&"(".repeat(300))), "P1012");
        assert_eq!(
            crate::with_deep_stack(|| error(&format!("x = {}", "{".repeat(100_000)))),
            "P1012"
        );
    }
}
