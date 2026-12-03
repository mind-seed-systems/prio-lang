//! The checked representation of a program.
//!
//! The checker turns syntax into this form: every name is resolved to a
//! variable, a library function or a host function, every function knows what
//! it captures, and unsupported constructs are gone. The code generator reads
//! nothing else.

use prio_rt::api::HostFn;
use prio_rt::stdlib::BuiltinDef;

use crate::lua::ast::{BinOp, UnOp};
use crate::source::Span;

pub type VarId = u32;
pub type FuncId = u32;

/// The function that holds the top-level statements of the module.
pub const ROOT: FuncId = 0;

/// How a variable came to exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    Local,
    Param,
    LoopVar,
    /// The name of a `function name` or `local function name` declaration.
    Function,
}

#[derive(Debug, Clone)]
pub struct Var {
    pub name: String,
    pub span: Span,
    pub kind: VarKind,
    /// The function whose body declares the variable.
    pub func: FuncId,
    /// Declared at the top level of the module, so visible to every function.
    pub module: bool,
    /// Assigned somewhere other than its declaration.
    pub assigned: bool,
    /// Read somewhere.
    pub used: bool,
    /// Referenced from a function nested in the declaring one.
    pub captured: bool,
    /// Declared `<const>`.
    pub constant: bool,
    /// The function this variable names, when it names one.
    pub function: Option<FuncId>,
    /// A module variable initialised with a literal and never assigned: uses
    /// of it are replaced by the literal.
    pub literal: Option<Literal>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct Func {
    pub id: FuncId,
    /// The name tracebacks show.
    pub name: String,
    pub span: Span,
    pub params: Vec<VarId>,
    pub body: Vec<Stmt>,
    /// The enclosing function, for all but [`ROOT`].
    pub parent: Option<FuncId>,
    /// Local variables of enclosing functions that the body refers to,
    /// directly or through a nested function.
    pub free_vars: Vec<VarId>,
    /// Compiled to a plain Rust function: it refers to nothing but module
    /// variables, other static functions and its own locals.
    pub is_static: bool,
    /// The variable that names the function, when it has one.
    pub var: Option<VarId>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Local {
        vars: Vec<VarId>,
        exprs: Vec<Expr>,
        span: Span,
    },
    Assign {
        targets: Vec<Target>,
        exprs: Vec<Expr>,
        span: Span,
    },
    Call(Call),
    Do(Vec<Stmt>),
    While {
        cond: Expr,
        body: Vec<Stmt>,
        span: Span,
    },
    Repeat {
        body: Vec<Stmt>,
        cond: Expr,
        span: Span,
    },
    If {
        arms: Vec<(Expr, Vec<Stmt>)>,
        otherwise: Option<Vec<Stmt>>,
        span: Span,
    },
    NumFor {
        var: VarId,
        start: Expr,
        limit: Expr,
        step: Option<Expr>,
        body: Vec<Stmt>,
        span: Span,
    },
    /// `for i, v in ipairs(subject)`.
    ForIpairs {
        index: VarId,
        value: Option<VarId>,
        subject: Expr,
        body: Vec<Stmt>,
        span: Span,
    },
    /// `for k, v in pairs(subject)`.
    ForPairs {
        key: VarId,
        value: Option<VarId>,
        subject: Expr,
        body: Vec<Stmt>,
        span: Span,
    },
    /// The general iterator protocol.
    ForIter {
        vars: Vec<VarId>,
        exprs: Vec<Expr>,
        body: Vec<Stmt>,
        span: Span,
    },
    /// The point where a named function comes into existence. For a static
    /// function this does nothing at run time.
    FuncDecl {
        var: VarId,
        func: FuncId,
        span: Span,
    },
    Return {
        exprs: Vec<Expr>,
        span: Span,
    },
    Break {
        span: Span,
    },
}

#[derive(Debug, Clone)]
pub enum Target {
    Var(VarId, Span),
    Index(Expr, Expr, Span),
    Field(Expr, Vec<u8>, Span),
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum TableItem {
    Positional(Expr),
    Named(Vec<u8>, Expr),
    Keyed(Expr, Expr),
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
    Var(VarId),
    /// A library function used as a value.
    Builtin(&'static BuiltinDef),
    /// An anonymous function, or a named one that is not static.
    Closure(FuncId),
    Index(Box<Expr>, Box<Expr>),
    Field(Box<Expr>, Vec<u8>),
    Call(Box<Call>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Table(Vec<TableItem>),
    /// A parenthesised expression: at most one value.
    Paren(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct Call {
    pub callee: Callee,
    pub args: Vec<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub enum Callee {
    Builtin(&'static BuiltinDef),
    Host(&'static HostFn),
    /// `object:name(...)`.
    Method(Expr, Vec<u8>),
    /// Any other callee. A variable that names a static function is called
    /// directly by the generated code.
    Value(Expr),
}

impl Expr {
    /// Whether the expression can produce several values.
    pub fn is_multi(&self) -> bool {
        matches!(self.kind, ExprKind::Call(_))
    }
}

/// A use of a host function.
#[derive(Debug, Clone)]
pub struct HostUse {
    pub function: &'static HostFn,
    pub span: Span,
    /// The function whose body makes the call.
    pub func: FuncId,
    /// The first argument, when it is a string literal: the connection name
    /// of `db.connect`, the repository of a `github` call.
    pub subject: Option<String>,
}

/// A checked module: the scripts of one document.
#[derive(Debug, Clone, Default)]
pub struct Module {
    pub vars: Vec<Var>,
    pub funcs: Vec<Func>,
    pub host_uses: Vec<HostUse>,
}

impl Module {
    pub fn var(&self, id: VarId) -> &Var {
        &self.vars[id as usize]
    }

    pub fn func(&self, id: FuncId) -> &Func {
        &self.funcs[id as usize]
    }

    /// The static function a variable names, if it names one.
    pub fn static_function(&self, var: VarId) -> Option<FuncId> {
        let function = self.var(var).function?;
        if self.func(function).is_static {
            Some(function)
        } else {
            None
        }
    }

    /// A module-level function by name.
    pub fn module_function(&self, name: &str) -> Option<FuncId> {
        self.vars
            .iter()
            .find(|var| var.module && var.name == name && var.function.is_some())
            .and_then(|var| var.function)
    }
}

/// Calls `visit` for every expression in the statements, nested ones
/// included. The bodies of functions declared or created there are other
/// functions and are not entered.
fn each_expr<'a>(stmts: &'a [Stmt], visit: &mut dyn FnMut(&'a Expr)) {
    fn expr<'a>(e: &'a Expr, visit: &mut dyn FnMut(&'a Expr)) {
        visit(e);
        match &e.kind {
            ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
                expr(a, visit);
                expr(b, visit);
            }
            ExprKind::Field(a, _) | ExprKind::Unary(_, a) | ExprKind::Paren(a) => expr(a, visit),
            ExprKind::Call(call) => call_exprs(call, visit),
            ExprKind::Table(items) => {
                for item in items {
                    match item {
                        TableItem::Positional(v) | TableItem::Named(_, v) => expr(v, visit),
                        TableItem::Keyed(k, v) => {
                            expr(k, visit);
                            expr(v, visit);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    fn call_exprs<'a>(call: &'a Call, visit: &mut dyn FnMut(&'a Expr)) {
        match &call.callee {
            Callee::Method(object, _) | Callee::Value(object) => expr(object, visit),
            Callee::Builtin(_) | Callee::Host(_) => {}
        }
        for arg in &call.args {
            expr(arg, visit);
        }
    }
    for stmt in stmts {
        match stmt {
            Stmt::Local { exprs, .. } | Stmt::Return { exprs, .. } => {
                exprs.iter().for_each(|e| expr(e, visit))
            }
            Stmt::Assign { targets, exprs, .. } => {
                for target in targets {
                    match target {
                        Target::Var(..) => {}
                        Target::Index(a, b, _) => {
                            expr(a, visit);
                            expr(b, visit);
                        }
                        Target::Field(a, _, _) => expr(a, visit),
                    }
                }
                exprs.iter().for_each(|e| expr(e, visit));
            }
            Stmt::Call(call) => call_exprs(call, visit),
            Stmt::Do(body) => each_expr(body, visit),
            Stmt::While { cond, body, .. } | Stmt::Repeat { body, cond, .. } => {
                expr(cond, visit);
                each_expr(body, visit);
            }
            Stmt::If {
                arms, otherwise, ..
            } => {
                for (cond, body) in arms {
                    expr(cond, visit);
                    each_expr(body, visit);
                }
                if let Some(body) = otherwise {
                    each_expr(body, visit);
                }
            }
            Stmt::NumFor {
                start,
                limit,
                step,
                body,
                ..
            } => {
                expr(start, visit);
                expr(limit, visit);
                if let Some(step) = step {
                    expr(step, visit);
                }
                each_expr(body, visit);
            }
            Stmt::ForIpairs { subject, body, .. } | Stmt::ForPairs { subject, body, .. } => {
                expr(subject, visit);
                each_expr(body, visit);
            }
            Stmt::ForIter { exprs, body, .. } => {
                exprs.iter().for_each(|e| expr(e, visit));
                each_expr(body, visit);
            }
            // A declaration makes a function; it does not call it.
            Stmt::FuncDecl { .. } | Stmt::Break { .. } => {}
        }
    }
}

pub struct Reachability {
    reached: Vec<bool>,
    predecessor: Vec<Option<(FuncId, Span)>>,
}

impl Reachability {
    pub fn contains(&self, func: FuncId) -> bool {
        self.reached[func as usize]
    }

    pub fn reference_path(&self, mut func: FuncId) -> Vec<Span> {
        let mut path = Vec::new();
        while let Some((parent, span)) = self.predecessor[func as usize] {
            path.push(span);
            func = parent;
        }
        path.reverse();
        path
    }
}

impl Module {
    /// The functions that can run when `entry` is called: the module's
    /// top-level statements, the entry point, and every function either of
    /// them can come to hold.
    ///
    /// A function is counted as soon as code that can run mentions it: calls
    /// it, creates it, or uses its name as a value. That is more than what
    /// will be called, never less. A value can reach a call only after some
    /// code that runs has named the function it is, so a function that is
    /// not counted cannot run.
    pub fn reachable(&self, entry: FuncId) -> Reachability {
        let mut graph = Reachability {
            reached: vec![false; self.funcs.len()],
            predecessor: vec![None; self.funcs.len()],
        };
        let mut pending = vec![ROOT, entry];
        for id in &pending {
            graph.reached[*id as usize] = true;
        }
        while let Some(id) = pending.pop() {
            each_expr(&self.funcs[id as usize].body, &mut |e| {
                let function = match &e.kind {
                    ExprKind::Var(var) => self.var(*var).function,
                    ExprKind::Closure(function) => Some(*function),
                    _ => None,
                };
                if let Some(function) = function
                    && !std::mem::replace(&mut graph.reached[function as usize], true)
                {
                    graph.predecessor[function as usize] = Some((id, e.span));
                    pending.push(function);
                }
            });
        }
        graph
    }
}
