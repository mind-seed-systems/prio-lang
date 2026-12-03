//! Checking scripts: name resolution, the rules of the supported subset and
//! lowering to the checked representation.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use prio_rt::api::{self, HostFn};
use prio_rt::stdlib::{self, ANY_ARGS, BuiltinDef, Constant};

use crate::diag::Diagnostic;
use crate::doc::{Document, SectionKind};
use crate::hir::*;
use crate::lua::ast;
use crate::lua::parser::parse_chunk_in;

use super::imports;
use crate::source::{SourceFile, Span};

/// Library namespaces: tables in Lua, fixed names in Prio.
const LIBRARY_NAMESPACES: [&str; 3] = ["string", "table", "math"];

/// Lua globals a program might reach for, and why Prio does not have them.
const UNAVAILABLE: [(&str, &str); 19] = [
    ("setmetatable", "metatables are not supported"),
    ("getmetatable", "metatables are not supported"),
    (
        "require",
        "use document imports with a locked package; scripts cannot load modules dynamically",
    ),
    ("load", "code is never built from text at run time"),
    ("loadstring", "code is never built from text at run time"),
    ("loadfile", "code is never built from text at run time"),
    ("dofile", "code is never built from text at run time"),
    ("coroutine", "coroutines are not supported"),
    ("io", "a program reaches files only through its host"),
    (
        "os",
        "a program reaches the system only through its host; use clock.now() for time",
    ),
    ("debug", "the debug library is not supported"),
    (
        "package",
        "use document imports with a locked package; scripts cannot load modules dynamically",
    ),
    ("utf8", "the utf8 library is not supported"),
    ("next", "use pairs() to traverse a table"),
    ("collectgarbage", "memory is managed by reference counting"),
    ("unpack", "use table.unpack"),
    ("_G", "there is no table of globals"),
    ("_ENV", "there is no environment table"),
    ("xpcall", "use pcall"),
];

struct FuncCtx {
    id: FuncId,
    scopes: Vec<Vec<(String, VarId)>>,
    loops: u32,
    free: Vec<VarId>,
}

struct Lower<'a> {
    diags: &'a mut Vec<Diagnostic>,
    vars: Vec<Var>,
    funcs: Vec<Func>,
    stack: Vec<FuncCtx>,
    host_uses: Vec<HostUse>,
    /// Top-level `function name` declarations, by the position of the name.
    hoisted: HashMap<u32, (VarId, FuncId)>,
    /// Literal initialisers of module variables.
    initial: HashMap<VarId, Literal>,
    /// Repeated top-level declarations, already reported.
    duplicates: Vec<u32>,
    imports: BTreeMap<String, Arc<BTreeMap<String, VarId>>>,
}

/// One independently parsed script module in dependency order. A module's
/// import bindings name the source indices of earlier modules.
pub struct ScriptInput<'a> {
    pub file: &'a SourceFile,
    pub document: &'a Document,
    pub source: u32,
    pub library: bool,
    pub bindings: BTreeMap<String, u32>,
}

pub(super) fn reserved_import_alias(name: &str) -> bool {
    Lower::is_namespace(name)
        || stdlib::builtin(name).is_some()
        || UNAVAILABLE.iter().any(|(reserved, _)| *reserved == name)
}

fn library_statement(statement: &ast::Stmt) -> bool {
    match &statement.kind {
        ast::StmtKind::Function { path, method, .. } => path.len() == 1 && method.is_none(),
        ast::StmtKind::LocalFunction { .. } => true,
        ast::StmtKind::Local { names, exprs } if names.len() == 1 && exprs.len() == 1 => {
            names[0].1 == Some(ast::Attrib::Const)
                && matches!(
                    exprs[0].kind,
                    ast::ExprKind::Nil
                        | ast::ExprKind::True
                        | ast::ExprKind::False
                        | ast::ExprKind::Int(_)
                        | ast::ExprKind::Float(_)
                        | ast::ExprKind::Str(_)
                )
        }
        _ => false,
    }
}

/// Each document gets a fresh lexical scope and shares the program's symbol
/// arena. Explicit import edges bind to existing function variables by ID.
pub(super) fn check_scripts(inputs: &[ScriptInput<'_>], diags: &mut Vec<Diagnostic>) -> Module {
    let mut lower = Lower {
        diags,
        vars: Vec::new(),
        funcs: vec![Func {
            id: ROOT,
            name: "main chunk".to_string(),
            span: Span::default(),
            params: Vec::new(),
            body: Vec::new(),
            parent: None,
            free_vars: Vec::new(),
            is_static: true,
            var: None,
        }],
        stack: vec![FuncCtx {
            id: ROOT,
            scopes: vec![Vec::new()],
            loops: 0,
            free: Vec::new(),
        }],
        host_uses: Vec::new(),
        hoisted: HashMap::new(),
        initial: HashMap::new(),
        duplicates: Vec::new(),
        imports: BTreeMap::new(),
    };
    let mut body = Vec::new();
    let mut exports = BTreeMap::<u32, Arc<BTreeMap<String, VarId>>>::new();
    for input in inputs {
        let start = lower.vars.len();
        let mut chunks = Vec::new();
        for section in input.document.sections_of(SectionKind::Script) {
            let Some(code) = &section.code else {
                if !section.code_rejected {
                    lower.error(
                        "P2000",
                        section.span.in_source(input.source),
                        format!(
                            "script '{}' has no code; add a ```lua block",
                            section.name.text
                        ),
                    );
                }
                continue;
            };
            match parse_chunk_in(
                &input.file.text,
                code.span.start as usize,
                code.span.end as usize,
                input.source,
            ) {
                Ok(block) => chunks.push(block),
                Err(diagnostic) => lower.diags.push(diagnostic),
            }
        }
        lower.stack[0].scopes[0].clear();
        lower.hoisted.clear();
        lower.duplicates.clear();
        lower.imports = input
            .bindings
            .iter()
            .filter_map(|(alias, source)| {
                exports
                    .get(source)
                    .map(|vars| (alias.clone(), Arc::clone(vars)))
            })
            .collect();
        for chunk in &chunks {
            lower.hoist(chunk);
        }
        for chunk in &chunks {
            for stmt in &chunk.stmts {
                if input.library && !library_statement(stmt) {
                    lower.error("P2034", stmt.span,
                        "library top-level code must be a function declaration or an immutable scalar literal binding");
                } else {
                    lower.stmt(stmt, &mut body);
                }
            }
        }
        let diag_start = lower.diags.len();
        let names = imports::exports(input.document, input.library, lower.diags);
        for diagnostic in &mut lower.diags[diag_start..] {
            diagnostic.span.source = input.source;
        }
        let mut public = BTreeMap::new();
        for (name, span) in names {
            let var = lower.hoisted.values().find_map(|&(id, _)| {
                let var = &lower.vars[id as usize];
                (var.name == name).then_some(id)
            });
            match var {
                Some(id) => {
                    public.insert(name.to_string(), id);
                }
                None => lower.error(
                    "P0032",
                    span.in_source(input.source),
                    format!(
                        "export '{name}' must name a function declared with 'function {name}(...)'"
                    ),
                ),
            }
        }
        if input.library {
            for var in lower.vars[start..]
                .iter()
                .filter(|var| var.module && var.assigned)
            {
                lower.diags.push(Diagnostic::error(
                    "P2034",
                    var.span,
                    "an importable library cannot reassign a module binding",
                ));
            }
        }
        lower.imports.clear();
        exports.insert(input.source, Arc::new(public));
    }
    lower.funcs[ROOT as usize].body = body;
    lower.finish()
}

impl Lower<'_> {
    fn error(&mut self, code: &'static str, span: Span, message: impl Into<String>) {
        self.diags.push(Diagnostic::error(code, span, message));
    }

    fn ctx(&mut self) -> &mut FuncCtx {
        self.stack.last_mut().expect("a function context")
    }

    fn at_module_level(&self) -> bool {
        self.stack.len() == 1 && self.stack[0].scopes.len() == 1
    }

    fn declare(&mut self, name: &str, span: Span, kind: VarKind) -> VarId {
        if self.imports.contains_key(name) {
            self.error("P2033", span, format!("'{name}' is reserved by an import"));
        }
        let id = self.vars.len() as VarId;
        let module = self.at_module_level();
        let func = self.ctx().id;
        self.vars.push(Var {
            name: name.to_string(),
            span,
            kind,
            func,
            module,
            assigned: false,
            used: false,
            captured: false,
            constant: false,
            function: None,
            literal: None,
        });
        self.ctx()
            .scopes
            .last_mut()
            .expect("a scope")
            .push((name.to_string(), id));
        id
    }

    fn resolve(&mut self, name: &str) -> Option<VarId> {
        let innermost = self.stack.len() - 1;
        for depth in (0..self.stack.len()).rev() {
            let found = self.stack[depth].scopes.iter().rev().find_map(|scope| {
                scope
                    .iter()
                    .rev()
                    .find(|(n, _)| n == name)
                    .map(|(_, id)| *id)
            });
            if let Some(id) = found {
                if !self.vars[id as usize].module {
                    for inner in depth + 1..=innermost {
                        if !self.stack[inner].free.contains(&id) {
                            self.stack[inner].free.push(id);
                        }
                    }
                }
                return Some(id);
            }
        }
        None
    }

    fn is_namespace(name: &str) -> bool {
        LIBRARY_NAMESPACES.contains(&name) || api::host_namespaces().contains(&name)
    }

    fn unknown_name(&mut self, name: &str, span: Span, assigning: bool) {
        if self.imports.contains_key(name) {
            self.error(
                "P2033",
                span,
                format!("'{name}' is an import alias; select an exported function with '.'"),
            );
        } else if let Some((_, reason)) = UNAVAILABLE.iter().find(|(n, _)| *n == name) {
            self.error(
                "P2010",
                span,
                format!("'{name}' is not available in Prio: {reason}"),
            );
        } else if Self::is_namespace(name) {
            self.error(
                "P2003",
                span,
                format!(
                    "'{name}' is a namespace, not a value; call its functions as {name}.name(...)"
                ),
            );
        } else {
            let diagnostic =
                Diagnostic::error("P2001", span, format!("undeclared variable '{name}'"));
            self.diags.push(if assigning {
                diagnostic.note("Prio has no implicit globals; declare the variable with 'local'")
            } else {
                diagnostic
                    .note("a name must be declared with 'local' or 'function' before it is used")
            });
        }
    }

    // ----- declarations -------------------------------------------------

    fn hoist(&mut self, chunk: &ast::Block) {
        for stmt in &chunk.stmts {
            let ast::StmtKind::Function {
                path,
                method: None,
                func,
            } = &stmt.kind
            else {
                continue;
            };
            if path.len() != 1 {
                continue;
            }
            let name = &path[0];
            let existing = self.stack[0].scopes[0].iter().any(|(n, _)| n == &name.text);
            if existing {
                self.error(
                    "P2020",
                    name.span,
                    format!("function '{}' is declared more than once", name.text),
                );
                self.duplicates.push(name.span.start);
                continue;
            }
            let var = self.declare(&name.text, name.span, VarKind::Function);
            let id = self.new_func(&name.text, func.span, Some(var));
            self.vars[var as usize].function = Some(id);
            self.hoisted.insert(name.span.start, (var, id));
        }
    }

    fn new_func(&mut self, name: &str, span: Span, var: Option<VarId>) -> FuncId {
        let id = self.funcs.len() as FuncId;
        self.funcs.push(Func {
            id,
            name: name.to_string(),
            span,
            params: Vec::new(),
            body: Vec::new(),
            parent: None,
            free_vars: Vec::new(),
            is_static: false,
            var,
        });
        id
    }

    /// Lowers a function body into the function `id`.
    fn function(&mut self, id: FuncId, func: &ast::FuncBody, with_self: Option<Span>) {
        if func.is_vararg {
            self.error(
                "P2011",
                func.span,
                "variadic functions ('...') are not supported by Prio; pass a table instead",
            );
        }
        let parent = self.ctx().id;
        self.stack.push(FuncCtx {
            id,
            scopes: vec![Vec::new()],
            loops: 0,
            free: Vec::new(),
        });
        let mut params = Vec::new();
        if let Some(span) = with_self {
            params.push(self.declare("self", span, VarKind::Param));
        }
        for param in &func.params {
            params.push(self.declare(&param.text, param.span, VarKind::Param));
        }
        let mut body = Vec::new();
        for stmt in &func.body.stmts {
            self.stmt(stmt, &mut body);
        }
        let ctx = self.stack.pop().expect("the function context");
        let target = &mut self.funcs[id as usize];
        target.params = params;
        target.body = body;
        target.parent = Some(parent);
        target.free_vars = ctx.free;
    }

    fn closure(&mut self, name: &str, func: &ast::FuncBody, with_self: Option<Span>) -> Expr {
        let id = self.new_func(name, func.span, None);
        self.function(id, func, with_self);
        Expr {
            kind: ExprKind::Closure(id),
            span: func.span,
        }
    }

    // ----- statements ---------------------------------------------------

    fn block(&mut self, block: &ast::Block) -> Vec<Stmt> {
        self.ctx().scopes.push(Vec::new());
        let mut out = Vec::new();
        for stmt in &block.stmts {
            self.stmt(stmt, &mut out);
        }
        self.ctx().scopes.pop();
        out
    }

    fn loop_body(&mut self, block: &ast::Block) -> Vec<Stmt> {
        self.ctx().loops += 1;
        let body = self.block(block);
        self.ctx().loops -= 1;
        body
    }

    fn stmt(&mut self, stmt: &ast::Stmt, out: &mut Vec<Stmt>) {
        let span = stmt.span;
        match &stmt.kind {
            ast::StmtKind::Local { names, exprs } => {
                let values: Vec<Expr> = exprs.iter().map(|e| self.expr(e)).collect();
                let single_literal = match (names.len(), values.as_slice()) {
                    (1, [value]) => literal_of(value),
                    (1, []) => Some(Literal::Nil),
                    _ => None,
                };
                let mut vars = Vec::new();
                for (name, attrib) in names {
                    if *attrib == Some(ast::Attrib::Close) {
                        self.error(
                            "P2013",
                            name.span,
                            "to-be-closed variables ('<close>') are not supported by Prio",
                        );
                    }
                    let var = self.declare(&name.text, name.span, VarKind::Local);
                    self.vars[var as usize].constant = *attrib == Some(ast::Attrib::Const);
                    vars.push(var);
                }
                if let (Some(literal), [var]) = (single_literal, vars.as_slice())
                    && self.vars[*var as usize].module
                {
                    self.initial.insert(*var, literal);
                }
                out.push(Stmt::Local {
                    vars,
                    exprs: values,
                    span,
                });
            }
            ast::StmtKind::Assign { targets, exprs } => {
                let targets: Vec<Target> = targets.iter().filter_map(|t| self.target(t)).collect();
                let exprs = exprs.iter().map(|e| self.expr(e)).collect();
                out.push(Stmt::Assign {
                    targets,
                    exprs,
                    span,
                });
            }
            ast::StmtKind::Call(call) => {
                if let ExprKind::Call(call) = self.expr(call).kind {
                    out.push(Stmt::Call(*call));
                }
            }
            ast::StmtKind::Do(body) => out.push(Stmt::Do(self.block(body))),
            ast::StmtKind::While { cond, body } => {
                let cond = self.expr(cond);
                let body = self.loop_body(body);
                out.push(Stmt::While { cond, body, span });
            }
            ast::StmtKind::Repeat { body, cond } => {
                // The condition sees the locals of the body.
                self.ctx().loops += 1;
                self.ctx().scopes.push(Vec::new());
                let mut lowered = Vec::new();
                for stmt in &body.stmts {
                    self.stmt(stmt, &mut lowered);
                }
                let cond = self.expr(cond);
                self.ctx().scopes.pop();
                self.ctx().loops -= 1;
                out.push(Stmt::Repeat {
                    body: lowered,
                    cond,
                    span,
                });
            }
            ast::StmtKind::If { arms, otherwise } => {
                let arms = arms
                    .iter()
                    .map(|(cond, body)| {
                        let cond = self.expr(cond);
                        (cond, self.block(body))
                    })
                    .collect();
                let otherwise = otherwise.as_ref().map(|body| self.block(body));
                out.push(Stmt::If {
                    arms,
                    otherwise,
                    span,
                });
            }
            ast::StmtKind::NumFor {
                var,
                start,
                limit,
                step,
                body,
            } => {
                let start = self.expr(start);
                let limit = self.expr(limit);
                let step = step.as_ref().map(|e| self.expr(e));
                self.ctx().scopes.push(Vec::new());
                let var = self.declare(&var.text, var.span, VarKind::LoopVar);
                let body = self.loop_body(body);
                self.ctx().scopes.pop();
                out.push(Stmt::NumFor {
                    var,
                    start,
                    limit,
                    step,
                    body,
                    span,
                });
            }
            ast::StmtKind::GenFor { names, exprs, body } => {
                self.generic_for(names, exprs, body, span, out)
            }
            ast::StmtKind::Function { path, method, func } => {
                self.function_stmt(path, method.as_ref(), func, span, out)
            }
            ast::StmtKind::LocalFunction { name, func } => {
                let var = self.declare(&name.text, name.span, VarKind::Function);
                let id = self.new_func(&name.text, func.span, Some(var));
                self.vars[var as usize].function = Some(id);
                self.function(id, func, None);
                out.push(Stmt::FuncDecl {
                    var,
                    func: id,
                    span,
                });
            }
            ast::StmtKind::Return(exprs) => {
                if self.stack.len() == 1 {
                    self.error("P2016", span, "'return' outside a function");
                }
                let exprs = exprs.iter().map(|e| self.expr(e)).collect();
                out.push(Stmt::Return { exprs, span });
            }
            ast::StmtKind::Break => {
                if self.ctx().loops == 0 {
                    self.error("P2014", span, "'break' outside a loop");
                } else {
                    out.push(Stmt::Break { span });
                }
            }
            ast::StmtKind::Goto(_) | ast::StmtKind::Label(_) => {
                self.error("P2012", span, "'goto' and labels are not supported by Prio");
            }
        }
    }

    /// Recognises `pairs(x)` and `ipairs(x)` used directly as the iterator
    /// of a `for`, when the name is the library function.
    fn direct_iteration<'e>(
        &mut self,
        exprs: &'e [ast::Expr],
        function: &str,
    ) -> Option<&'e ast::Expr> {
        let [only] = exprs else { return None };
        let ast::ExprKind::Call(callee, args) = &only.kind else {
            return None;
        };
        let ast::ExprKind::Name(name) = &callee.kind else {
            return None;
        };
        let [subject] = args.as_slice() else {
            return None;
        };
        if name != function || subject.is_multi() {
            return None;
        }
        // A local variable with the same name is something else.
        let shadowed = self.stack.iter().any(|ctx| {
            ctx.scopes
                .iter()
                .any(|scope| scope.iter().any(|(n, _)| n == function))
        });
        if shadowed { None } else { Some(subject) }
    }

    fn generic_for(
        &mut self,
        names: &[ast::Name],
        exprs: &[ast::Expr],
        body: &ast::Block,
        span: Span,
        out: &mut Vec<Stmt>,
    ) {
        let direct = if names.len() <= 2 {
            match self.direct_iteration(exprs, "ipairs") {
                Some(subject) => Some((true, subject)),
                None => self
                    .direct_iteration(exprs, "pairs")
                    .map(|subject| (false, subject)),
            }
        } else {
            None
        };
        if let Some((is_ipairs, subject)) = direct {
            let subject = self.expr(subject);
            self.ctx().scopes.push(Vec::new());
            let first = self.declare(&names[0].text, names[0].span, VarKind::LoopVar);
            let second = names
                .get(1)
                .map(|name| self.declare(&name.text, name.span, VarKind::LoopVar));
            let body = self.loop_body(body);
            self.ctx().scopes.pop();
            out.push(if is_ipairs {
                Stmt::ForIpairs {
                    index: first,
                    value: second,
                    subject,
                    body,
                    span,
                }
            } else {
                Stmt::ForPairs {
                    key: first,
                    value: second,
                    subject,
                    body,
                    span,
                }
            });
            return;
        }
        let exprs = exprs.iter().map(|e| self.expr(e)).collect();
        self.ctx().scopes.push(Vec::new());
        let vars = names
            .iter()
            .map(|name| self.declare(&name.text, name.span, VarKind::LoopVar))
            .collect();
        let body = self.loop_body(body);
        self.ctx().scopes.pop();
        out.push(Stmt::ForIter {
            vars,
            exprs,
            body,
            span,
        });
    }

    fn function_stmt(
        &mut self,
        path: &[ast::Name],
        method: Option<&ast::Name>,
        func: &ast::FuncBody,
        span: Span,
        out: &mut Vec<Stmt>,
    ) {
        let first = &path[0];
        if path.len() == 1 && method.is_none() {
            if let Some((var, id)) = self.hoisted.get(&first.span.start).copied() {
                self.function(id, func, None);
                out.push(Stmt::FuncDecl {
                    var,
                    func: id,
                    span,
                });
                return;
            }
            if self.duplicates.contains(&first.span.start) {
                // Check the body all the same; the declaration itself is void.
                self.closure(&first.text, func, None);
                return;
            }
            // A nested `function name` assigns to a variable in scope.
            let Some(var) = self.resolve(&first.text) else {
                let diagnostic = Diagnostic::error(
                    "P2001",
                    first.span,
                    format!("undeclared variable '{}'", first.text),
                )
                .note("inside a block, declare a function with 'local function'");
                self.diags.push(diagnostic);
                self.closure(&first.text, func, None);
                return;
            };
            if !self.assignable(var, first.span) {
                self.closure(&first.text, func, None);
                return;
            }
            self.vars[var as usize].assigned = true;
            let closure = self.closure(&first.text, func, None);
            out.push(Stmt::Assign {
                targets: vec![Target::Var(var, first.span)],
                exprs: vec![closure],
                span,
            });
            return;
        }
        // `function a.b.c()` and `function a.b:m()` assign to a field.
        let mut object = self.name_expr(&first.text, first.span);
        let (key, holders) = match method {
            Some(method) => (method, &path[1..]),
            None => (&path[path.len() - 1], &path[1..path.len() - 1]),
        };
        for holder in holders {
            object = Expr {
                span: object.span.to(holder.span),
                kind: ExprKind::Field(Box::new(object), holder.text.clone().into_bytes()),
            };
        }
        let full_name: Vec<&str> = path.iter().map(|n| n.text.as_str()).collect();
        let display = match method {
            Some(method) => format!("{}:{}", full_name.join("."), method.text),
            None => full_name.join("."),
        };
        let closure = self.closure(&display, func, method.map(|m| m.span));
        out.push(Stmt::Assign {
            targets: vec![Target::Field(
                object,
                key.text.clone().into_bytes(),
                key.span,
            )],
            exprs: vec![closure],
            span,
        });
    }

    fn assignable(&mut self, var: VarId, span: Span) -> bool {
        let info = &self.vars[var as usize];
        let name = info.name.clone();
        if info.constant {
            self.error("P2015", span, format!("cannot assign to constant '{name}'"));
            return false;
        }
        if info.module
            && info.kind == VarKind::Function
            && self.hoisted.values().any(|(v, _)| *v == var)
        {
            self.error(
                "P2021",
                span,
                format!("cannot assign to function '{name}'; a function declared with 'function {name}' is fixed"),
            );
            return false;
        }
        true
    }

    fn target(&mut self, target: &ast::Expr) -> Option<Target> {
        match &target.kind {
            ast::ExprKind::Name(name) => match self.resolve(name) {
                Some(var) => {
                    if !self.assignable(var, target.span) {
                        return None;
                    }
                    self.vars[var as usize].assigned = true;
                    Some(Target::Var(var, target.span))
                }
                None => {
                    self.unknown_name(name, target.span, true);
                    None
                }
            },
            ast::ExprKind::Index(object, key) => {
                let object = self.expr(object);
                let key = self.expr(key);
                Some(Target::Index(object, key, target.span))
            }
            ast::ExprKind::Field(object, name) => {
                if let ast::ExprKind::Name(namespace) = &object.kind
                    && self.resolve(namespace).is_none()
                    && Self::is_namespace(namespace)
                {
                    self.error(
                        "P2003",
                        target.span,
                        format!(
                            "cannot assign to '{}.{}': library namespaces are fixed",
                            namespace, name.text
                        ),
                    );
                    return None;
                }
                let object = self.expr(object);
                Some(Target::Field(
                    object,
                    name.text.clone().into_bytes(),
                    target.span,
                ))
            }
            _ => None,
        }
    }

    // ----- expressions --------------------------------------------------

    fn name_expr(&mut self, name: &str, span: Span) -> Expr {
        if let Some(var) = self.resolve(name) {
            self.vars[var as usize].used = true;
            return Expr {
                kind: ExprKind::Var(var),
                span,
            };
        }
        if let Some(def) = stdlib::builtin(name) {
            return Expr {
                kind: ExprKind::Builtin(def),
                span,
            };
        }
        self.unknown_name(name, span, false);
        Expr {
            kind: ExprKind::Nil,
            span,
        }
    }

    /// `namespace.member` where the namespace is a library or host
    /// namespace that no variable shadows.
    fn namespace_member(&mut self, object: &ast::Expr, member: &ast::Name) -> Option<Member> {
        let ast::ExprKind::Name(namespace) = &object.kind else {
            return None;
        };
        if let Some(exports) = self.imports.get(namespace) {
            if let Some(&id) = exports.get(&member.text) {
                self.vars[id as usize].used = true;
                return Some(Member::Import(id));
            }
            self.error(
                "P2033",
                object.span.to(member.span),
                format!("'{}' does not export function '{}'", namespace, member.text),
            );
            return Some(Member::Unknown);
        }
        if !Self::is_namespace(namespace) || self.resolve(namespace).is_some() {
            return None;
        }
        let full = format!("{}.{}", namespace, member.text);
        if let Some(def) = stdlib::builtin(&full) {
            return Some(Member::Builtin(def));
        }
        if let Some((_, constant)) = stdlib::CONSTANTS.iter().find(|(name, _)| *name == full) {
            return Some(Member::Constant(*constant));
        }
        if let Some(function) = api::host_function(&full) {
            return Some(Member::Host(function));
        }
        let kind = if LIBRARY_NAMESPACES.contains(&namespace.as_str()) {
            "a library function Prio supports"
        } else {
            "a host function"
        };
        self.error(
            "P2002",
            object.span.to(member.span),
            format!("'{full}' is not {kind}"),
        );
        Some(Member::Unknown)
    }

    fn expr(&mut self, expr: &ast::Expr) -> Expr {
        let span = expr.span;
        let kind = match &expr.kind {
            ast::ExprKind::Nil => ExprKind::Nil,
            ast::ExprKind::True => ExprKind::Bool(true),
            ast::ExprKind::False => ExprKind::Bool(false),
            ast::ExprKind::Int(i) => ExprKind::Int(*i),
            ast::ExprKind::Float(f) => ExprKind::Float(*f),
            ast::ExprKind::Str(s) => ExprKind::Str(s.clone()),
            ast::ExprKind::Vararg => {
                self.error(
                    "P2011",
                    span,
                    "variadic functions ('...') are not supported by Prio; pass a table instead",
                );
                ExprKind::Nil
            }
            ast::ExprKind::Name(name) => return self.name_expr(name, span),
            ast::ExprKind::Index(object, key) => {
                let object = self.expr(object);
                let key = self.expr(key);
                ExprKind::Index(Box::new(object), Box::new(key))
            }
            ast::ExprKind::Field(object, name) => match self.namespace_member(object, name) {
                Some(Member::Builtin(def)) => ExprKind::Builtin(def),
                Some(Member::Constant(Constant::Int(i))) => ExprKind::Int(i),
                Some(Member::Constant(Constant::Float(f))) => ExprKind::Float(f),
                Some(Member::Host(function)) => {
                    self.error(
                        "P2004",
                        span,
                        format!(
                            "host function '{}' can only be called; it cannot be stored or passed",
                            function.name
                        ),
                    );
                    ExprKind::Nil
                }
                Some(Member::Import(id)) => ExprKind::Var(id),
                Some(Member::Unknown) => ExprKind::Nil,
                None => {
                    let object = self.expr(object);
                    ExprKind::Field(Box::new(object), name.text.clone().into_bytes())
                }
            },
            ast::ExprKind::Call(callee, args) => return self.call(callee, args, span),
            ast::ExprKind::Method(object, name, args) => {
                if let ast::ExprKind::Name(namespace) = &object.kind
                    && Self::is_namespace(namespace)
                    && self.resolve(namespace).is_none()
                {
                    self.error(
                        "P2003",
                        span,
                        format!(
                            "'{namespace}' is a namespace; write {namespace}.{}(...)",
                            name.text
                        ),
                    );
                    return Expr {
                        kind: ExprKind::Nil,
                        span,
                    };
                }
                let object = self.expr(object);
                let args = args.iter().map(|a| self.expr(a)).collect();
                ExprKind::Call(Box::new(Call {
                    callee: Callee::Method(object, name.text.clone().into_bytes()),
                    args,
                    span,
                }))
            }
            ast::ExprKind::Function(func) => return self.closure("anonymous function", func, None),
            ast::ExprKind::Binary(op, left, right) => {
                let left = self.expr(left);
                let right = self.expr(right);
                ExprKind::Binary(*op, Box::new(left), Box::new(right))
            }
            ast::ExprKind::Unary(op, operand) => {
                let operand = self.expr(operand);
                ExprKind::Unary(*op, Box::new(operand))
            }
            ast::ExprKind::Table(items) => ExprKind::Table(
                items
                    .iter()
                    .map(|item| match item {
                        ast::TableItem::Positional(value) => {
                            TableItem::Positional(self.expr(value))
                        }
                        ast::TableItem::Named(name, value) => {
                            TableItem::Named(name.text.clone().into_bytes(), self.expr(value))
                        }
                        ast::TableItem::Keyed(key, value) => {
                            let key = self.expr(key);
                            TableItem::Keyed(key, self.expr(value))
                        }
                    })
                    .collect(),
            ),
            ast::ExprKind::Paren(inner) => {
                let inner = self.expr(inner);
                if inner.is_multi() {
                    ExprKind::Paren(Box::new(inner))
                } else {
                    return inner;
                }
            }
        };
        Expr { kind, span }
    }

    fn check_arity(
        &mut self,
        name: &str,
        min: u8,
        max: u8,
        args: &[Expr],
        span: Span,
        code: &'static str,
    ) {
        let open_ended = args.last().is_some_and(Expr::is_multi);
        let fixed = if open_ended {
            args.len() - 1
        } else {
            args.len()
        };
        if !open_ended && fixed < min as usize {
            let plural = if min == 1 { "" } else { "s" };
            self.error(
                code,
                span,
                format!("'{name}' needs at least {min} argument{plural} but gets {fixed}"),
            );
        } else if max != ANY_ARGS && fixed > max as usize {
            let plural = if max == 1 { "" } else { "s" };
            self.error(
                code,
                span,
                format!(
                    "'{name}' takes at most {max} argument{plural} but gets {}",
                    args.len()
                ),
            );
        }
    }

    fn call(&mut self, callee: &ast::Expr, args: &[ast::Expr], span: Span) -> Expr {
        let target = match &callee.kind {
            ast::ExprKind::Name(name) if self.resolve(name).is_none() => {
                stdlib::builtin(name).map(Member::Builtin)
            }
            ast::ExprKind::Field(object, member) => self.namespace_member(object, member),
            _ => None,
        };
        let callee = match target {
            Some(Member::Builtin(def)) => Callee::Builtin(def),
            Some(Member::Host(function)) => Callee::Host(function),
            Some(Member::Constant(_)) => {
                self.error("P2005", callee.span, "a number cannot be called");
                Callee::Value(Expr {
                    kind: ExprKind::Nil,
                    span: callee.span,
                })
            }
            Some(Member::Import(id)) => Callee::Value(Expr {
                kind: ExprKind::Var(id),
                span: callee.span,
            }),
            Some(Member::Unknown) => Callee::Value(Expr {
                kind: ExprKind::Nil,
                span: callee.span,
            }),
            None => Callee::Value(self.expr(callee)),
        };
        let args: Vec<Expr> = args.iter().map(|a| self.expr(a)).collect();
        match &callee {
            Callee::Builtin(def) => {
                self.check_arity(def.name, def.min_args, def.max_args, &args, span, "P2031")
            }
            Callee::Host(function) => {
                self.check_arity(
                    function.name,
                    function.min_args,
                    function.max_args,
                    &args,
                    span,
                    "P2032",
                );
                let subject = match args.first().map(|a| &a.kind) {
                    Some(ExprKind::Str(text)) => String::from_utf8(text.clone()).ok(),
                    _ => None,
                };
                let func = self.ctx().id;
                self.host_uses.push(HostUse {
                    function,
                    span,
                    func,
                    subject,
                });
            }
            _ => {}
        }
        Expr {
            kind: ExprKind::Call(Box::new(Call { callee, args, span })),
            span,
        }
    }

    // ----- whole-module analysis ----------------------------------------

    fn finish(mut self) -> Module {
        // A module variable that holds a literal and is never assigned is a
        // constant: its uses become the literal.
        for (var, literal) in std::mem::take(&mut self.initial) {
            if !self.vars[var as usize].assigned {
                self.vars[var as usize].literal = Some(literal);
            }
        }
        // A named function is static when it is never reassigned and every
        // enclosing local it refers to names a static function. Start from
        // the candidates and remove until nothing changes.
        let named: Vec<FuncId> = self
            .funcs
            .iter()
            .filter(|func| {
                func.var
                    .is_some_and(|var| !self.vars[var as usize].assigned)
            })
            .map(|func| func.id)
            .collect();
        for id in &named {
            self.funcs[*id as usize].is_static = true;
        }
        loop {
            let mut changed = false;
            for id in &named {
                let func = &self.funcs[*id as usize];
                if !func.is_static {
                    continue;
                }
                let captures_local =
                    func.free_vars
                        .iter()
                        .any(|var| match self.vars[*var as usize].function {
                            Some(function) => {
                                !self.funcs[function as usize].is_static
                                    || self.vars[*var as usize].assigned
                            }
                            None => true,
                        });
                if captures_local {
                    self.funcs[*id as usize].is_static = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // What the remaining closures capture must live in shared storage
        // when it is also assigned.
        for index in 0..self.funcs.len() {
            if self.funcs[index].is_static {
                continue;
            }
            for var in self.funcs[index].free_vars.clone() {
                let names_static = self.vars[var as usize]
                    .function
                    .is_some_and(|function| self.funcs[function as usize].is_static);
                if !names_static {
                    self.vars[var as usize].captured = true;
                }
            }
        }
        Module {
            vars: self.vars,
            funcs: self.funcs,
            host_uses: self.host_uses,
        }
    }
}

enum Member {
    Builtin(&'static BuiltinDef),
    Constant(Constant),
    Host(&'static HostFn),
    Import(VarId),
    Unknown,
}

fn literal_of(expr: &Expr) -> Option<Literal> {
    Some(match &expr.kind {
        ExprKind::Nil => Literal::Nil,
        ExprKind::Bool(b) => Literal::Bool(*b),
        ExprKind::Int(i) => Literal::Int(*i),
        ExprKind::Float(f) => Literal::Float(*f),
        ExprKind::Str(s) => Literal::Str(s.clone()),
        _ => return None,
    })
}

/// Parses and checks a script given as bare code. For tests.
#[cfg(test)]
pub(crate) fn check_code(code: &str) -> (Module, Vec<Diagnostic>) {
    let text = format!("# T\nprio: 0.0.1\nnamespace: t\n## script main\n```lua\n{code}\n```\n");
    let file = SourceFile::new("t.prio", text);
    let (document, mut diags) = crate::doc::parse_document(&file);
    let input = ScriptInput {
        file: &file,
        document: &document,
        source: 0,
        library: false,
        bindings: BTreeMap::new(),
    };
    let module = check_scripts(&[input], &mut diags);
    (module, diags)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(code: &str) -> Vec<&'static str> {
        check_code(code).1.iter().map(|d| d.code).collect()
    }

    fn module(code: &str) -> Module {
        let (module, diags) = check_code(code);
        assert!(diags.is_empty(), "{diags:?}");
        module
    }

    fn func<'m>(module: &'m Module, name: &str) -> &'m Func {
        module.funcs.iter().find(|f| f.name == name).unwrap()
    }

    fn var<'m>(module: &'m Module, name: &str) -> &'m Var {
        module.vars.iter().find(|v| v.name == name).unwrap()
    }

    #[test]
    fn names_must_be_declared() {
        assert_eq!(codes("x = 1"), ["P2001"]);
        assert_eq!(codes("local y = x"), ["P2001"]);
        assert_eq!(codes("local x = 1 x = 2 print(x)"), Vec::<&str>::new());
        assert_eq!(codes("local function f() function g() end end"), ["P2001"]);
        assert_eq!(codes("setmetatable({}, {})"), ["P2010"]);
        assert_eq!(codes("local s = string"), ["P2003"]);
        assert_eq!(codes("local f = string.nope"), ["P2002"]);
        assert_eq!(codes("local f = db.connect"), ["P2004"]);
        assert_eq!(codes("string.len = nil"), ["P2003"]);
    }

    #[test]
    fn top_level_functions_are_visible_everywhere() {
        let m = module("function a() return b() end\nfunction b() return 1 end");
        assert!(func(&m, "a").is_static);
        assert!(func(&m, "b").is_static);
        assert_eq!(codes("function a() end\nfunction a() end"), ["P2020"]);
        assert_eq!(codes("function a() end\na = nil"), ["P2021"]);
    }

    #[test]
    fn unsupported_constructs_are_named() {
        assert_eq!(codes("local function f(...) end"), ["P2011"]);
        assert_eq!(codes("goto done ::done::"), ["P2012", "P2012"]);
        assert_eq!(codes("local x <close> = nil"), ["P2013"]);
        assert_eq!(codes("break"), ["P2014"]);
        assert_eq!(codes("local x <const> = 1 x = 2"), ["P2015"]);
        assert_eq!(codes("return 1"), ["P2016"]);
        assert_eq!(
            codes("while true do local function f() break end end"),
            ["P2014"]
        );
    }

    #[test]
    fn arity_of_library_and_host_calls_is_checked() {
        assert_eq!(codes("string.sub('x')"), ["P2031"]);
        assert_eq!(codes("type()"), ["P2031"]);
        assert_eq!(codes("string.len('a', 'b')"), ["P2031"]);
        assert_eq!(
            codes("local function f() return 'a', 1 end string.sub(f())"),
            Vec::<&str>::new()
        );
        assert_eq!(codes("db.connect()"), ["P2032"]);
        assert_eq!(codes("print(1, 2, 3)"), Vec::<&str>::new());
    }

    #[test]
    fn captures_decide_what_is_static() {
        let m = module(
            "local limit = 10\nlocal count = 0\nfunction bump() count = count + 1 return count < limit end\nfunction outer(n)\n  local function helper(x) return x + 1 end\n  local function adder(x) return x + n end\n  return helper(n) + adder(n)\nend",
        );
        // Module variables are reached through the module, not captured.
        assert!(func(&m, "bump").is_static);
        assert!(func(&m, "helper").is_static);
        assert!(!func(&m, "adder").is_static);
        assert_eq!(var(&m, "limit").literal, Some(Literal::Int(10)));
        assert_eq!(var(&m, "count").literal, None);
        assert!(var(&m, "n").captured);
        assert!(!var(&m, "helper").captured);
    }

    #[test]
    fn a_function_that_uses_a_closure_is_a_closure() {
        let m = module(
            "function outer(n)\n  local function adder(x) return x + n end\n  local function twice(x) return adder(adder(x)) end\n  return twice(1)\nend",
        );
        assert!(!func(&m, "adder").is_static);
        assert!(!func(&m, "twice").is_static);
        assert!(var(&m, "adder").captured);
    }

    #[test]
    fn reassigned_functions_are_values() {
        let m = module("local function f() return 1 end\nf = function() return 2 end\nprint(f())");
        assert!(!func(&m, "f").is_static);
    }

    #[test]
    fn iteration_forms_are_recognised() {
        let m = module(
            "local t = {}\nfor i, v in ipairs(t) do end\nfor k in pairs(t) do end\nfor a, b, c in pairs(t) do end\nlocal function pairs(x) return x end\nfor k in pairs(t) do end",
        );
        let kinds: Vec<&str> = m.funcs[0]
            .body
            .iter()
            .filter_map(|s| match s {
                Stmt::ForIpairs { .. } => Some("ipairs"),
                Stmt::ForPairs { .. } => Some("pairs"),
                Stmt::ForIter { .. } => Some("iter"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["ipairs", "pairs", "iter", "iter"]);
    }

    #[test]
    fn host_uses_are_collected_with_their_subject() {
        let m = module("local c = db.connect('main')\nc:query('select 1')\ngithub.repos(c)");
        assert_eq!(m.host_uses.len(), 2);
        assert_eq!(m.host_uses[0].function.name, "db.connect");
        assert_eq!(m.host_uses[0].subject.as_deref(), Some("main"));
        assert_eq!(m.host_uses[1].subject, None);
    }
}
