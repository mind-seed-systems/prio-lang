//! Code generation: a checked module becomes one Rust source file.
//!
//! Every Prio function becomes one Rust function. Control flow is Rust
//! control flow; operations are calls into `prio_rt`. A function that captures
//! variables of an enclosing function receives them through an explicit
//! environment tuple. Nothing here interprets the program at run time.
//!
//! The output is a pure function of the checked module and the build
//! information: the same inputs give the same text.

use std::collections::{HashMap, HashSet};

use prio_rt::api::INTERFACE_VERSION;

use crate::check::{Checked, Subagent};
use crate::hir::*;
use crate::lua::ast::{BinOp, UnOp};
use crate::source::{SourceFile, Span};

/// What identifies a build. It is embedded in the program.
pub struct BuildInfo<'a> {
    pub build_key: &'a str,
    pub compiler_version: &'a str,
    pub source_hash: &'a str,
}

/// What a region of generated code corresponds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapKind {
    Statement,
    /// The declaration of a local variable.
    Local(String),
    /// An assignment to a local variable.
    Assignment(String),
    Function(String),
    ModuleVariable(String),
}

/// Links a region of the generated Rust to the Prio source it came from.
/// Lines and columns are one-based; the end column is exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    pub line_start: u32,
    pub col_start: u32,
    pub line_end: u32,
    pub col_end: u32,
    pub span: Span,
    pub kind: MapKind,
}

pub struct Generated {
    pub rust: String,
    pub map: Vec<MapEntry>,
}

/// Generates the program for one subagent of a checked document.
pub fn generate(
    file: &SourceFile,
    checked: &Checked,
    agent: &Subagent,
    info: &BuildInfo<'_>,
) -> Generated {
    generate_with_sources(file, &[], checked, agent, info)
}

pub fn generate_with_sources(
    file: &SourceFile,
    libraries: &[SourceFile],
    checked: &Checked,
    agent: &Subagent,
    info: &BuildInfo<'_>,
) -> Generated {
    let mut generator = Gen::new(file, libraries, &checked.module);
    generator.prelude(checked, agent, info);
    generator.module_struct();
    for id in 1..checked.module.funcs.len() as FuncId {
        generator.function(id);
    }
    generator.init();
    generator.entry(agent);
    generator.tables(info);
    Generated {
        rust: generator.w.finish(),
        map: generator.map,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Storage {
    /// A Rust local of type `Value`.
    Plain,
    /// A Rust local of type `Var`: shared with closures and assigned.
    Cell,
    /// A field of the module struct.
    ModuleCell,
    /// A module constant; uses are the literal itself.
    ModuleLiteral,
    /// The name of a static function; it has no storage.
    Static(FuncId),
}

struct Writer {
    lines: Vec<String>,
    indent: usize,
}

/// Characters that end a line for some reader of the generated file.
fn is_line_break(c: char) -> bool {
    c.is_control() || matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}')
}

/// What a line becomes if it would have held a line break. Generated code is
/// built from escaped literals and sanitised identifiers, so this never
/// happens; if a defect ever made it happen, the build must fail rather than
/// let text from a document read as code.
const BROKEN_LINE: &str =
    "compile_error!(\"prio: internal error: a generated line contained a line break\");";

impl Writer {
    /// Appends one line of code.
    fn line(&mut self, text: &str) -> u32 {
        let text = if text.chars().any(is_line_break) {
            BROKEN_LINE
        } else {
            text
        };
        self.lines
            .push(format!("{}{}", "    ".repeat(self.indent), text));
        self.lines.len() as u32
    }

    /// Appends a comment. Its text may come from the document or from the
    /// name of the file, so every character that could end the comment is
    /// replaced before it is written.
    fn comment(&mut self, text: &str) -> u32 {
        let clean: String = text
            .chars()
            .map(|c| if is_line_break(c) { ' ' } else { c })
            .collect();
        self.line(&format!("// {clean}"))
    }

    fn blank(&mut self) {
        self.lines.push(String::new());
    }

    /// The number the next line will have.
    fn next(&self) -> u32 {
        self.lines.len() as u32 + 1
    }

    fn reserve(&mut self) -> usize {
        self.lines.push(String::new());
        self.lines.len() - 1
    }

    fn patch(&mut self, index: usize, text: String) {
        self.lines[index] = if text.chars().any(is_line_break) {
            BROKEN_LINE.to_string()
        } else {
            text
        };
    }

    fn column(&self) -> u32 {
        self.indent as u32 * 4 + 1
    }

    fn finish(self) -> String {
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }
}

#[derive(Default)]
struct FnState {
    id: FuncId,
    temps: u32,
    uses_g: bool,
    last_comment_line: (u32, u32),
}

struct Gen<'a> {
    file: &'a SourceFile,
    libraries: &'a [SourceFile],
    m: &'a Module,
    w: Writer,
    map: Vec<MapEntry>,
    var_names: Vec<String>,
    func_names: Vec<String>,
    spans: Vec<SpanKey>,
    span_ids: HashMap<SpanKey, u32>,
    f: FnState,
}

/// Whether an expression may supply any number of values: a call, unless it
/// is to a library function that always returns exactly one.
fn open_ended(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Call(call) => !matches!(&call.callee, Callee::Builtin(def) if def.single),
        _ => false,
    }
}

/// Whether a body ends with a statement that never continues.
fn ends_by_leaving(body: &[Stmt]) -> bool {
    match body.last() {
        Some(Stmt::Return { .. }) => true,
        Some(Stmt::Call(call)) => {
            matches!(&call.callee, Callee::Builtin(def) if def.name == "error")
        }
        _ => false,
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A Rust byte-string literal.
fn bytes_literal(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 3);
    out.push_str("b\"");
    for &b in bytes {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            other => out.push_str(&format!("\\x{other:02x}")),
        }
    }
    out.push('"');
    out
}

/// A Rust string literal.
/// Line, column, and the descriptions of the left and right operands.
type SpanKey = (u32, u32, u32, String, String);

/// A field name as an error message shows it: up to the first zero byte, as
/// Lua prints it.
fn field_name(name: &[u8]) -> String {
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).into_owned()
}

fn string_literal(text: &str) -> String {
    format!("{text:?}")
}

fn float_literal(f: f64) -> String {
    if f.is_nan() {
        "f64::NAN".to_string()
    } else if f == f64::INFINITY {
        "f64::INFINITY".to_string()
    } else if f == f64::NEG_INFINITY {
        "f64::NEG_INFINITY".to_string()
    } else {
        format!("{f:?}f64")
    }
}

fn int_literal(i: i64) -> String {
    if i == i64::MIN {
        "i64::MIN".to_string()
    } else {
        format!("{i}")
    }
}

impl<'a> Gen<'a> {
    fn source(&self, id: u32) -> &'a SourceFile {
        if id == 0 {
            self.file
        } else {
            &self.libraries[id as usize - 1]
        }
    }

    fn new(file: &'a SourceFile, libraries: &'a [SourceFile], m: &'a Module) -> Gen<'a> {
        fn unique_name(
            counts: &mut HashMap<String, u32>,
            used: &mut HashSet<String>,
            base: String,
        ) -> String {
            let count = counts.entry(base.clone()).or_default();
            loop {
                *count += 1;
                let candidate = if *count == 1 {
                    base.clone()
                } else {
                    format!("{base}_{count}")
                };
                if used.insert(candidate.clone()) {
                    return candidate;
                }
            }
        }
        // Names are unique across the module, so that no generated binding
        // ever shadows another.
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut var_names = Vec::with_capacity(m.vars.len());
        let mut used_vars = HashSet::new();
        for var in &m.vars {
            let base = sanitize(&var.name);
            let ignorable = matches!(var.kind, VarKind::Param | VarKind::LoopVar) && !var.used;
            let prefix = match (var.module, base.starts_with('_') || ignorable) {
                (true, _) => "m_",
                (false, true) => "_v_",
                (false, false) => "v_",
            };
            var_names.push(unique_name(
                &mut counts,
                &mut used_vars,
                format!("{prefix}{base}"),
            ));
        }
        let mut func_counts: HashMap<String, u32> = HashMap::new();
        let mut used_functions = HashSet::new();
        let mut func_names = Vec::with_capacity(m.funcs.len());
        for func in &m.funcs {
            let base = sanitize(&func.name);
            let name = if func.is_static {
                unique_name(&mut func_counts, &mut used_functions, format!("p_{base}"))
            } else if func.var.is_some() {
                format!("c_{}_{}", base, func.id)
            } else {
                format!("c_anon_{}", func.id)
            };
            func_names.push(name);
        }
        Gen {
            file,
            libraries,
            m,
            w: Writer {
                lines: Vec::new(),
                indent: 0,
            },
            map: Vec::new(),
            var_names,
            func_names,
            spans: vec![(0, 0, 0, String::new(), String::new())],
            span_ids: HashMap::new(),
            f: FnState::default(),
        }
    }

    // ----- tables -------------------------------------------------------

    fn sp(&mut self, span: Span, hint: &str) -> u32 {
        self.sp2(span, hint, "")
    }

    /// A span for a binary operation: `left` and `right` describe its
    /// operands.
    fn sp2(&mut self, span: Span, left: &str, right: &str) -> u32 {
        let (line, col) = self.source(span.source).line_col(span.start);
        let key = (span.source, line, col, left.to_string(), right.to_string());
        if let Some(id) = self.span_ids.get(&key) {
            return *id;
        }
        let id = self.spans.len() as u32;
        self.spans.push(key.clone());
        self.span_ids.insert(key, id);
        id
    }

    fn storage(&self, var: VarId) -> Storage {
        let info = self.m.var(var);
        if let Some(function) = self.m.static_function(var)
            && !info.assigned
        {
            return Storage::Static(function);
        }
        if info.module {
            return if info.literal.is_some() {
                Storage::ModuleLiteral
            } else {
                Storage::ModuleCell
            };
        }
        if info.captured && (info.assigned || info.kind == VarKind::Function) {
            Storage::Cell
        } else {
            Storage::Plain
        }
    }

    /// The enclosing locals a closure receives in its environment.
    fn captures(&self, func: FuncId) -> Vec<VarId> {
        self.m
            .func(func)
            .free_vars
            .iter()
            .copied()
            .filter(|var| !matches!(self.storage(*var), Storage::Static(_)))
            .collect()
    }

    fn mark(&mut self, line: u32, col: u32, len: usize, span: Span, kind: MapKind) {
        self.map.push(MapEntry {
            line_start: line,
            col_start: col,
            line_end: line,
            col_end: col + len as u32,
            span,
            kind,
        });
    }

    // ----- file layout --------------------------------------------------

    fn prelude(&mut self, checked: &Checked, agent: &Subagent, info: &BuildInfo<'_>) {
        let w = &mut self.w;
        w.comment(&format!(
            "Generated by prio {} from {}. Do not edit: rebuild from the source.",
            info.compiler_version, self.file.name
        ));
        w.comment(&format!("Source sha256: {}", info.source_hash));
        w.comment(&format!(
            "Subagent: {}/{} {} (entry point: {})",
            checked.namespace, agent.name, agent.version, agent.entry
        ));
        w.comment(&format!("Build: {}", info.build_key));
        w.line("#![forbid(unsafe_code)]");
        w.line("#![allow(unused_imports, unused_parens, unused_braces, non_snake_case)]");
        w.blank();
        w.line("use std::rc::Rc;");
        w.blank();
        w.line("use prio_rt::{Multi, PResult, Rt, Value, Var, hostlib, ops, stdlib};");
        w.blank();
    }

    fn module_struct(&mut self) {
        self.w.line(
            "/// The module's variables: the locals declared at the top level of the scripts.",
        );
        self.w.line("struct Module {");
        self.w.indent += 1;
        for (id, var) in self.m.vars.iter().enumerate() {
            if var.module && self.storage(id as VarId) == Storage::ModuleCell {
                let name = self.var_names[id].clone();
                let column = self.w.column();
                let line = self.w.line(&format!("{name}: Var,"));
                self.mark(
                    line,
                    column,
                    name.len(),
                    var.span,
                    MapKind::ModuleVariable(var.name.clone()),
                );
            }
        }
        self.w.indent -= 1;
        self.w.line("}");
        self.w.blank();
    }

    fn comment_for(&mut self, span: Span) {
        let file = self.source(span.source);
        let (line, _) = file.line_col(span.start);
        let location = (span.source, line);
        if location == self.f.last_comment_line {
            return;
        }
        self.f.last_comment_line = location;
        let text: String = file.line_text(line).trim().chars().take(100).collect();
        self.w.comment(&format!("{}:{}: {}", file.name, line, text));
    }

    fn function(&mut self, id: FuncId) {
        let m = self.m;
        let func = m.func(id);
        let file = self.source(func.span.source);
        let (line, _) = file.line_col(func.span.start);
        self.f = FnState {
            id,
            ..FnState::default()
        };
        self.w
            .comment(&format!("function {} ({}:{})", func.name, file.name, line));
        let signature = self.w.reserve();
        let signature_line = signature as u32 + 1;
        self.w.indent += 1;
        self.w.line(&format!("let _frame = rt.enter({id}, cs)?;"));
        let mut params = String::new();
        if func.is_static {
            for (index, param) in func.params.iter().enumerate() {
                let name = self.var_names[*param as usize].clone();
                let info = m.var(*param);
                match self.storage(*param) {
                    Storage::Cell => {
                        params.push_str(&format!(", a{index}: Value"));
                        self.w.line(&format!("let {name} = Var::new(a{index});"));
                    }
                    _ => {
                        let mutable = if info.assigned { "mut " } else { "" };
                        params.push_str(&format!(", {mutable}{name}: Value"));
                    }
                }
            }
        } else {
            let captures = self.captures(id);
            if !captures.is_empty() {
                let names: Vec<String> = captures
                    .iter()
                    .map(|v| self.var_names[*v as usize].clone())
                    .collect();
                let pattern = if names.len() == 1 {
                    format!("({},)", names[0])
                } else {
                    format!("({})", names.join(", "))
                };
                self.w.line(&format!("let {pattern} = env;"));
            }
            for (index, param) in func.params.iter().enumerate() {
                let name = self.var_names[*param as usize].clone();
                let info = m.var(*param);
                if !info.used && !info.captured && !info.assigned {
                    continue;
                }
                match self.storage(*param) {
                    Storage::Cell => self.w.line(&format!(
                        "let {name} = Var::new(prio_rt::arg(args, {index}));"
                    )),
                    _ => {
                        let mutable = if info.assigned { "mut " } else { "" };
                        self.w.line(&format!(
                            "let {mutable}{name} = prio_rt::arg(args, {index});"
                        ))
                    }
                };
            }
        }
        self.block(&func.body);
        if !ends_by_leaving(&func.body) {
            self.w.line("Ok(Multi::Zero)");
        }
        self.w.indent -= 1;
        self.w.line("}");
        self.w.blank();
        let g = if self.f.uses_g { "g" } else { "_g" };
        let name = self.func_names[id as usize].clone();
        let text = if func.is_static {
            format!("fn {name}(rt: &Rt, {g}: &Rc<Module>, cs: u32{params}) -> PResult {{")
        } else {
            let captures = self.captures(id);
            let types: Vec<&str> = captures
                .iter()
                .map(|v| {
                    if self.storage(*v) == Storage::Cell {
                        "Var"
                    } else {
                        "Value"
                    }
                })
                .collect();
            let env_type = match types.len() {
                0 => "()".to_string(),
                1 => format!("({},)", types[0]),
                _ => format!("({})", types.join(", ")),
            };
            let env = if captures.is_empty() { "_env" } else { "env" };
            let uses_args = func.params.iter().any(|p| {
                let info = m.var(*p);
                info.used || info.captured || info.assigned
            });
            let args = if uses_args { "args" } else { "_args" };
            format!(
                "fn {name}(rt: &Rt, {g}: &Rc<Module>, cs: u32, {env}: &{env_type}, {args}: &[Value]) -> PResult {{"
            )
        };
        self.w.patch(signature, text);
        if let Some(var) = func.var {
            self.mark(
                signature_line,
                4,
                name.len(),
                m.var(var).span,
                MapKind::Function(func.name.clone()),
            );
        }
    }

    fn init(&mut self) {
        let m = self.m;
        self.f = FnState::default();
        self.w
            .line("/// Runs the top-level statements of the scripts, in order.");
        self.w
            .line("fn init(rt: &Rt) -> Result<Rc<Module>, prio_rt::Fault> {");
        self.w.indent += 1;
        self.w.line("let g = &Rc::new(Module {");
        self.w.indent += 1;
        for (id, var) in m.vars.iter().enumerate() {
            if var.module && self.storage(id as VarId) == Storage::ModuleCell {
                let name = self.var_names[id].clone();
                self.w.line(&format!("{name}: Var::new(Value::Nil),"));
            }
        }
        self.w.indent -= 1;
        self.w.line("});");
        self.w.line("let _frame = rt.enter(0, 0)?;");
        self.block(&m.func(ROOT).body);
        self.w.line("Ok(g.clone())");
        self.w.indent -= 1;
        self.w.line("}");
        self.w.blank();
    }

    fn entry(&mut self, agent: &Subagent) {
        let m = self.m;
        self.w
            .line("/// Initialises the module and calls the entry point with the run's input.");
        match agent.entry_func {
            Some(entry) => {
                let name = self.func_names[entry as usize].clone();
                let takes_input = !m.func(entry).params.is_empty();
                let input = if takes_input { "input" } else { "_input" };
                self.w
                    .line(&format!("fn entry(rt: &Rt, {input}: Value) -> PResult {{"));
                self.w.line("    let g = init(rt)?;");
                if takes_input {
                    self.w.line(&format!("    {name}(rt, &g, 0, input)"));
                } else {
                    self.w.line(&format!("    {name}(rt, &g, 0)"));
                }
                self.w.line("}");
            }
            None => {
                self.w.line("fn entry(rt: &Rt, _input: Value) -> PResult {");
                self.w.line("    init(rt)?;");
                self.w.line("    Ok(Multi::Zero)");
                self.w.line("}");
            }
        }
        self.w.blank();
        self.w.line("fn main() -> std::process::ExitCode {");
        self.w.line("    prio_rt::run(&META, entry)");
        self.w.line("}");
        self.w.blank();
    }

    fn tables(&mut self, info: &BuildInfo<'_>) {
        let m = self.m;
        let w = &mut self.w;
        w.line(&format!(
            "static FILES: [&str; {}] = [{}];",
            self.libraries.len() + 1,
            std::iter::once(self.file)
                .chain(self.libraries)
                .map(|file| string_literal(&file.name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        w.blank();
        w.line("/// Source positions, by the index operations pass to the runtime.");
        w.line(&format!(
            "static SPANS: [prio_rt::SpanInfo; {}] = [",
            self.spans.len()
        ));
        for (file, line, col, hint, hint2) in &self.spans {
            w.line(&format!(
                "    prio_rt::SpanInfo {{ file: {file}, line: {}, col: {}, hint: {}, hint2: {} }},",
                line,
                col,
                string_literal(hint),
                string_literal(hint2)
            ));
        }
        w.line("];");
        w.blank();
        w.line(&format!(
            "static FUNCS: [prio_rt::FuncInfo; {}] = [",
            m.funcs.len()
        ));
        for func in &m.funcs {
            w.line(&format!(
                "    prio_rt::FuncInfo {{ name: {}, span: 0 }},",
                string_literal(&func.name)
            ));
        }
        w.line("];");
        w.blank();
        w.line("static META: prio_rt::Meta = prio_rt::Meta {");
        w.line("    files: &FILES,");
        w.line("    spans: &SPANS,");
        w.line("    funcs: &FUNCS,");
        w.line(&format!("    build: {},", string_literal(info.build_key)));
        w.line(&format!(
            "    interface: {},",
            string_literal(INTERFACE_VERSION)
        ));
        w.line("};");
    }

    // ----- expressions --------------------------------------------------

    fn temp(&mut self) -> String {
        self.f.temps += 1;
        format!("t{}", self.f.temps)
    }

    fn literal(literal: &Literal) -> String {
        match literal {
            Literal::Nil => "Value::Nil".to_string(),
            Literal::Bool(b) => format!("Value::Bool({b})"),
            Literal::Int(i) => format!("Value::Int({})", int_literal(*i)),
            Literal::Float(f) => format!("Value::Float({})", float_literal(*f)),
            Literal::Str(s) => format!("prio_rt::lit({})", bytes_literal(s)),
        }
    }

    /// A Rust expression of type `Value` for reading a variable.
    fn read(&mut self, var: VarId) -> String {
        let name = self.var_names[var as usize].clone();
        match self.storage(var) {
            Storage::Plain => format!("{name}.clone()"),
            Storage::Cell => format!("{name}.get()"),
            Storage::ModuleCell => {
                self.f.uses_g = true;
                format!("g.{name}.get()")
            }
            Storage::ModuleLiteral => match &self.m.var(var).literal {
                Some(literal) => Self::literal(literal),
                None => "Value::Nil".to_string(),
            },
            Storage::Static(function) => self.static_value(function),
        }
    }

    /// A static function as a first-class value.
    fn static_value(&mut self, function: FuncId) -> String {
        self.f.uses_g = true;
        let func = self.m.func(function);
        let args: String = (0..func.params.len())
            .map(|i| format!(", prio_rt::arg(args, {i})"))
            .collect();
        let args_name = if func.params.is_empty() {
            "_args"
        } else {
            "args"
        };
        // One value for the run: a function is equal to itself.
        format!(
            "rt.module_function({}, || {{ let g = g.clone(); Value::func({}, move |rt, {}| {}(rt, &g, rt.take_call_span(){})) }})",
            function,
            string_literal(&func.name),
            args_name,
            self.func_names[function as usize],
            args
        )
    }

    fn closure_value(&mut self, function: FuncId) -> String {
        self.f.uses_g = true;
        let captures = self.captures(function);
        let items: Vec<String> = captures
            .iter()
            .map(|v| format!("{}.clone()", self.var_names[*v as usize]))
            .collect();
        let env = match items.len() {
            0 => "()".to_string(),
            1 => format!("({},)", items[0]),
            _ => format!("({})", items.join(", ")),
        };
        format!(
            "({{ let env = {}; let g = g.clone(); Value::func({}, move |rt, args| {}(rt, &g, rt.take_call_span(), &env, args)) }})",
            env,
            string_literal(&self.m.func(function).name),
            self.func_names[function as usize]
        )
    }

    /// How an expression reads in an error message, for the operations that
    /// say what they were applied to. The descriptions are Lua's: a variable
    /// is a `local` or an `upvalue`, an indexed value is a `field`, named
    /// when the key is a string literal.
    fn hint(&self, expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Paren(inner) if !inner.is_multi() => self.hint(inner),
            ExprKind::Index(_, key) => match &key.kind {
                ExprKind::Str(name) => format!("field '{}'", field_name(name)),
                // Lua reads small integer literals with an instruction of
                // their own, and says so.
                ExprKind::Int(index) if (0..=255).contains(index) => {
                    "field 'integer index'".to_string()
                }
                _ => "field '?'".to_string(),
            },
            ExprKind::Var(var) => {
                let info = self.m.var(*var);
                // As in Lua: a variable of an enclosing function, or of the
                // module when read inside a function, is an upvalue.
                if info.func != self.f.id {
                    format!("upvalue '{}'", info.name)
                } else {
                    format!("local '{}'", info.name)
                }
            }
            ExprKind::Field(_, name) => format!("field '{}'", field_name(name)),
            // The result of a call has no name, whatever was called.
            _ => String::new(),
        }
    }

    /// A Rust expression of type `&Value`.
    fn operand(&mut self, expr: &Expr) -> String {
        if let ExprKind::Var(var) = &expr.kind
            && self.storage(*var) == Storage::Plain
        {
            return format!("&{}", self.var_names[*var as usize]);
        }
        format!("&{}", self.expr(expr))
    }

    /// A Rust expression of type `Value`.
    fn expr(&mut self, expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Nil => "Value::Nil".to_string(),
            ExprKind::Bool(b) => format!("Value::Bool({b})"),
            ExprKind::Int(i) => format!("Value::Int({})", int_literal(*i)),
            ExprKind::Float(f) => format!("Value::Float({})", float_literal(*f)),
            ExprKind::Str(s) => format!("prio_rt::lit({})", bytes_literal(s)),
            ExprKind::Var(var) => self.read(*var),
            ExprKind::Builtin(def) => format!("rt.library_function({})", string_literal(def.name)),
            ExprKind::Closure(function) => self.closure_value(*function),
            ExprKind::Index(object, key) => {
                let hint = self.hint(object);
                let span = self.sp(expr.span, &hint);
                format!(
                    "ops::index(rt, {}, {}, {})?",
                    self.operand(object),
                    self.operand(key),
                    span
                )
            }
            ExprKind::Field(object, name) => {
                let hint = self.hint(object);
                let span = self.sp(expr.span, &hint);
                format!(
                    "ops::field(rt, {}, {}, {})?",
                    self.operand(object),
                    bytes_literal(name),
                    span
                )
            }
            ExprKind::Call(call) => format!("{}?.first()", self.call_result(call)),
            ExprKind::Paren(inner) => self.expr(inner),
            ExprKind::Binary(op, left, right) => self.binary(*op, left, right, expr.span),
            ExprKind::Unary(op, operand) => {
                let span = self.sp(expr.span, &self.hint(operand));
                match op {
                    UnOp::Neg => format!("ops::unm(rt, {}, {})?", self.operand(operand), span),
                    UnOp::Len => format!("ops::len(rt, {}, {})?", self.operand(operand), span),
                    UnOp::BNot => format!("ops::bnot(rt, {}, {})?", self.operand(operand), span),
                    UnOp::Not => format!("Value::Bool(!{})", self.cond(operand)),
                }
            }
            ExprKind::Table(items) => self.table(items, expr.span),
        }
    }

    fn binary(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> String {
        let function = match op {
            BinOp::Add => "add",
            BinOp::Sub => "sub",
            BinOp::Mul => "mul",
            BinOp::Div => "div",
            BinOp::IDiv => "idiv",
            BinOp::Mod => "modulo",
            BinOp::Pow => "pow",
            BinOp::Concat => "concat",
            BinOp::BAnd => "band",
            BinOp::BOr => "bor",
            BinOp::BXor => "bxor",
            BinOp::Shl => "shl",
            BinOp::Shr => "shr",
            BinOp::And => {
                let left = self.expr(left);
                let right = self.expr(right);
                return format!("({{ let l = {left}; if l.truthy() {{ {right} }} else {{ l }} }})");
            }
            BinOp::Or => {
                let left = self.expr(left);
                let right = self.expr(right);
                return format!("({{ let l = {left}; if l.truthy() {{ l }} else {{ {right} }} }})");
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let whole = Expr {
                    kind: ExprKind::Binary(op, Box::new(left.clone()), Box::new(right.clone())),
                    span,
                };
                return format!("Value::Bool({})", self.cond(&whole));
            }
        };
        let id = self.sp2(span, &self.hint(left), &self.hint(right));
        format!(
            "ops::{}(rt, {}, {}, {})?",
            function,
            self.operand(left),
            self.operand(right),
            id
        )
    }

    /// A Rust expression of type `bool`: the truth of a Prio expression.
    fn cond(&mut self, expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Nil => "false".to_string(),
            ExprKind::Paren(inner) if !inner.is_multi() => self.cond(inner),
            ExprKind::Unary(UnOp::Not, operand) => format!("!{}", self.cond_atom(operand)),
            ExprKind::Binary(op, left, right) => {
                let comparison = match op {
                    BinOp::Eq => {
                        return format!("ops::eq({}, {})", self.operand(left), self.operand(right));
                    }
                    BinOp::Ne => {
                        return format!(
                            "!ops::eq({}, {})",
                            self.operand(left),
                            self.operand(right)
                        );
                    }
                    BinOp::And => return format!("({} && {})", self.cond(left), self.cond(right)),
                    BinOp::Or => return format!("({} || {})", self.cond(left), self.cond(right)),
                    BinOp::Lt => "lt",
                    BinOp::Le => "le",
                    BinOp::Gt => "gt",
                    BinOp::Ge => "ge",
                    _ => return format!("{}.truthy()", self.expr(expr)),
                };
                let id = self.sp(expr.span, "");
                format!(
                    "ops::{}(rt, {}, {}, {})?",
                    comparison,
                    self.operand(left),
                    self.operand(right),
                    id
                )
            }
            ExprKind::Var(var) if self.storage(*var) == Storage::Plain => {
                format!("{}.truthy()", self.var_names[*var as usize])
            }
            _ => format!("{}.truthy()", self.expr(expr)),
        }
    }

    /// A condition that can follow `!` without changing its meaning.
    fn cond_atom(&mut self, expr: &Expr) -> String {
        let text = self.cond(expr);
        if text.starts_with('(') || !text.contains(' ') {
            text
        } else {
            format!("({text})")
        }
    }

    fn table(&mut self, items: &[TableItem], span: Span) -> String {
        if items.is_empty() {
            return "Value::new_table()".to_string();
        }
        let mut code = String::from("({ let mut t = prio_rt::Table::new(); ");
        let mut position = 0i64;
        for (index, item) in items.iter().enumerate() {
            match item {
                TableItem::Positional(value) => {
                    position += 1;
                    if index == items.len() - 1 && open_ended(value) {
                        code.push_str(&format!(
                            "ops::init_tail(&mut t, {}, {}); ",
                            position,
                            self.multi(value)
                        ));
                    } else {
                        code.push_str(&format!("t.set_int({}, {}); ", position, self.expr(value)));
                    }
                }
                TableItem::Named(name, value) => {
                    code.push_str(&format!(
                        "t.set_str({}, {}); ",
                        bytes_literal(name),
                        self.expr(value)
                    ));
                }
                TableItem::Keyed(key, value) => {
                    let id = self.sp(span, "");
                    let key = self.expr(key);
                    let value = self.expr(value);
                    code.push_str(&format!(
                        "ops::init_key(rt, &mut t, {key}, {value}, {id})?; "
                    ));
                }
            }
        }
        code.push_str("Value::table(t) })");
        code
    }

    /// A Rust expression of type `Multi`: every value of an expression.
    fn multi(&mut self, expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Call(call) => format!("{}?", self.call_result(call)),
            _ => format!("Multi::One({})", self.expr(expr)),
        }
    }

    /// A Rust expression of type `&[Value]`: the arguments of a call.
    fn args(&mut self, args: &[Expr]) -> String {
        let Some((last, fixed)) = args.split_last() else {
            return "&[]".to_string();
        };
        if !open_ended(last) {
            let list: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
            return format!("&[{}]", list.join(", "));
        }
        let list: Vec<String> = fixed.iter().map(|a| self.expr(a)).collect();
        let tail = self.multi(last);
        format!(
            "&({{ let mut a = vec![{}]; ({}).append_to(&mut a); a }})",
            list.join(", "),
            tail
        )
    }

    /// A Rust expression of type `PResult`: a call, not yet checked with `?`.
    fn call_result(&mut self, call: &Call) -> String {
        match &call.callee {
            Callee::Builtin(def) => {
                let id = self.sp(call.span, "");
                format!(
                    "stdlib::{}(rt, {}, {})",
                    def.rust,
                    self.args(&call.args),
                    id
                )
            }
            Callee::Host(function) => {
                let id = self.sp(call.span, "");
                let args = self.args(&call.args);
                match function.wrapper {
                    Some(wrapper) => format!("hostlib::{wrapper}(rt, {args}, {id})"),
                    None => format!(
                        "rt.host_call({}, {}, {})",
                        string_literal(function.name),
                        args,
                        id
                    ),
                }
            }
            Callee::Method(object, name) => {
                let hint = self.hint(object);
                let id = self.sp(call.span, &hint);
                let object = self.operand(object);
                format!(
                    "ops::method(rt, {}, {}, {}, {})",
                    object,
                    bytes_literal(name),
                    self.args(&call.args),
                    id
                )
            }
            Callee::Value(callee) => {
                if let ExprKind::Var(var) = &callee.kind
                    && let Storage::Static(function) = self.storage(*var)
                {
                    return self.static_call(function, &call.args, call.span);
                }
                let hint = self.hint(callee);
                let id = self.sp(call.span, &hint);
                let callee = self.operand(callee);
                format!("rt.call({}, {}, {})", callee, self.args(&call.args), id)
            }
        }
    }

    /// A direct call of a static function: its parameters receive exactly
    /// the values Lua's adjustment rules give them.
    fn static_call(&mut self, function: FuncId, args: &[Expr], span: Span) -> String {
        self.f.uses_g = true;
        let count = self.m.func(function).params.len();
        let id = self.sp(span, "");
        let name = self.func_names[function as usize].clone();
        let open_ended = args.last().is_some_and(open_ended);
        if !open_ended && args.len() <= count {
            let mut list: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
            list.resize(count, "Value::Nil".to_string());
            let list: String = list.iter().map(|a| format!(", {a}")).collect();
            return format!("{name}(rt, g, {id}{list})");
        }
        let fixed = if open_ended {
            args.len() - 1
        } else {
            args.len()
        };
        let mut code = String::from("({ ");
        let mut values = Vec::new();
        for (index, arg) in args[..fixed].iter().enumerate() {
            let value = self.expr(arg);
            if index < count {
                code.push_str(&format!("let a{index} = {value}; "));
                values.push(format!("a{index}"));
            } else {
                // Arguments beyond the parameters are evaluated and dropped.
                code.push_str(&format!("let _ = {value}; "));
            }
        }
        if open_ended {
            let tail = self.multi(&args[fixed]);
            if fixed < count {
                code.push_str(&format!("let m = {tail}; "));
                for offset in 0..count - fixed {
                    values.push(format!("m.get({offset})"));
                }
            } else {
                code.push_str(&format!("let _ = {tail}; "));
            }
        }
        values.resize(count, "Value::Nil".to_string());
        let list: String = values.iter().map(|a| format!(", {a}")).collect();
        code.push_str(&format!("{name}(rt, g, {id}{list}) }})"));
        code
    }

    // ----- statements ---------------------------------------------------

    fn block(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    fn braced(&mut self, head: &str, stmts: &[Stmt]) {
        self.w.line(&format!("{head} {{"));
        self.w.indent += 1;
        self.block(stmts);
        self.w.indent -= 1;
    }

    fn stmt_span(stmt: &Stmt) -> Span {
        match stmt {
            Stmt::Local { span, .. }
            | Stmt::Assign { span, .. }
            | Stmt::While { span, .. }
            | Stmt::Repeat { span, .. }
            | Stmt::If { span, .. }
            | Stmt::NumFor { span, .. }
            | Stmt::ForIpairs { span, .. }
            | Stmt::ForPairs { span, .. }
            | Stmt::ForIter { span, .. }
            | Stmt::FuncDecl { span, .. }
            | Stmt::Return { span, .. }
            | Stmt::Break { span } => *span,
            Stmt::Call(call) => call.span,
            Stmt::Do(body) => body.first().map(Self::stmt_span).unwrap_or_default(),
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        let span = Self::stmt_span(stmt);
        if span != Span::default() {
            self.comment_for(span);
        }
        let first = self.w.next();
        self.stmt_inner(stmt);
        let last = self.w.next() - 1;
        if last >= first && span != Span::default() {
            let width = self.w.lines[last as usize - 1].chars().count() as u32;
            self.map.push(MapEntry {
                line_start: first,
                col_start: 1,
                line_end: last,
                col_end: width + 1,
                span,
                kind: MapKind::Statement,
            });
        }
    }

    /// Emits `let` lines for a list of expressions and returns `want` Rust
    /// expressions for their values, following Lua's adjustment: the last
    /// expression may supply several values, missing ones are `nil`, extra
    /// ones are evaluated and dropped. With `force`, every value is held in a
    /// temporary, so that all expressions are evaluated before the caller
    /// stores anything.
    fn values(&mut self, exprs: &[Expr], want: usize, force: bool) -> Vec<String> {
        let open_ended = exprs.last().is_some_and(open_ended);
        if !force && exprs.len() == want {
            // One value from each expression: a trailing call gives its first.
            return exprs.iter().map(|e| self.expr(e)).collect();
        }
        let fixed = if open_ended {
            exprs.len() - 1
        } else {
            exprs.len()
        };
        let mut values = Vec::new();
        for (index, expr) in exprs[..fixed].iter().enumerate() {
            let value = self.expr(expr);
            if index < want {
                let temp = self.temp();
                self.w.line(&format!("let {temp} = {value};"));
                values.push(temp);
            } else {
                self.w.line(&format!("let _ = {value};"));
            }
        }
        if open_ended {
            let tail = self.multi(&exprs[fixed]);
            if fixed < want {
                let temp = self.temp();
                self.w.line(&format!("let {temp} = {tail};"));
                for offset in 0..want - fixed {
                    values.push(format!("{temp}.get({offset})"));
                }
            } else {
                self.w.line(&format!("let _ = {tail};"));
            }
        }
        values.resize(want, "Value::Nil".to_string());
        values
    }

    /// Declares a variable with a value.
    fn declare(&mut self, var: VarId, value: &str) {
        let name = self.var_names[var as usize].clone();
        let info = self.m.var(var);
        match self.storage(var) {
            Storage::Plain => {
                let prefix = if info.assigned { "let mut " } else { "let " };
                let column = self.w.column() + prefix.len() as u32;
                let line = self.w.line(&format!("{prefix}{name} = {value};"));
                self.mark(
                    line,
                    column,
                    name.len(),
                    info.span,
                    MapKind::Local(info.name.clone()),
                );
            }
            Storage::Cell => {
                self.w.line(&format!("let {name} = Var::new({value});"));
            }
            Storage::ModuleCell => {
                self.f.uses_g = true;
                self.w.line(&format!("g.{name}.set({value});"));
            }
            Storage::ModuleLiteral | Storage::Static(_) => {}
        }
    }

    fn store(&mut self, var: VarId, value: &str, span: Span) {
        let name = self.var_names[var as usize].clone();
        match self.storage(var) {
            Storage::Plain => {
                let column = self.w.column();
                let line = self.w.line(&format!("{name} = {value};"));
                let var_name = self.m.var(var).name.clone();
                self.mark(
                    line,
                    column,
                    name.len(),
                    span,
                    MapKind::Assignment(var_name),
                );
            }
            Storage::Cell => {
                self.w.line(&format!("{name}.set({value});"));
            }
            Storage::ModuleCell => {
                self.f.uses_g = true;
                self.w.line(&format!("g.{name}.set({value});"));
            }
            Storage::ModuleLiteral | Storage::Static(_) => {}
        }
    }

    /// Binds a loop variable to a Rust expression inside the loop body.
    fn bind_loop_var(&mut self, var: VarId, value: &str) {
        let info = self.m.var(var);
        if !info.used && !info.captured && !info.assigned {
            return;
        }
        self.declare(var, value);
    }

    fn stmt_inner(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Local { vars, exprs, .. } => {
                let values = self.values(exprs, vars.len(), false);
                for (var, value) in vars.iter().zip(values) {
                    self.declare(*var, &value);
                }
            }
            Stmt::Assign { targets, exprs, .. } => self.assign(targets, exprs),
            Stmt::Call(call) => {
                if let Callee::Builtin(def) = &call.callee
                    && def.name == "error"
                {
                    let id = self.sp(call.span, "");
                    let args = self.args(&call.args);
                    self.w
                        .line(&format!("return Err(stdlib::raise(rt, {args}, {id}));"));
                } else {
                    let code = self.call_result(call);
                    self.w.line(&format!("{code}?;"));
                }
            }
            Stmt::Do(body) => {
                self.w.line("{");
                self.w.indent += 1;
                self.block(body);
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::While { cond, body, .. } => {
                if matches!(cond.kind, ExprKind::Bool(true)) {
                    self.braced("loop", body);
                } else {
                    let cond = self.cond(cond);
                    self.braced(&format!("while {cond}"), body);
                }
                self.w.line("}");
            }
            Stmt::Repeat { body, cond, .. } => {
                self.braced("loop", body);
                self.w.indent += 1;
                let cond = self.cond(cond);
                self.w.line(&format!("if {cond} {{"));
                self.w.line("    break;");
                self.w.line("}");
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::If {
                arms, otherwise, ..
            } => {
                for (index, (cond, body)) in arms.iter().enumerate() {
                    let cond = self.cond(cond);
                    let head = if index == 0 {
                        format!("if {cond}")
                    } else {
                        format!("}} else if {cond}")
                    };
                    self.braced(&head, body);
                }
                if let Some(body) = otherwise {
                    self.braced("} else", body);
                }
                self.w.line("}");
            }
            Stmt::NumFor {
                var,
                start,
                limit,
                step,
                body,
                span,
            } => {
                let id = self.sp(*span, "");
                let start = self.operand(start);
                let limit = self.operand(limit);
                let step = match step {
                    Some(step) => self.operand(step),
                    None => "&Value::Int(1)".to_string(),
                };
                let info = self.m.var(*var);
                let name = self.var_names[*var as usize].clone();
                let direct = self.storage(*var) == Storage::Plain;
                let (pattern, bind) = if !info.used && !info.captured && !info.assigned {
                    ("_".to_string(), None)
                } else if direct {
                    (
                        format!("{}{}", if info.assigned { "mut " } else { "" }, name),
                        None,
                    )
                } else {
                    let temp = self.temp();
                    (temp.clone(), Some(temp))
                };
                self.w.line(&format!(
                    "for {pattern} in ops::for_loop(rt, {start}, {limit}, {step}, {id})? {{"
                ));
                self.w.indent += 1;
                if let Some(temp) = bind {
                    self.declare(*var, &temp);
                }
                self.block(body);
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::ForIpairs {
                index,
                value,
                subject,
                body,
                span,
            } => {
                let id = self.sp(*span, &self.hint(subject));
                let table = self.temp();
                let counter = self.temp();
                let item = self.temp();
                let subject = self.expr(subject);
                self.w.line("{");
                self.w.indent += 1;
                self.w.line(&format!("let {table} = {subject};"));
                self.w.line(&format!("let mut {counter}: i64 = 0;"));
                self.w.line("loop {");
                self.w.indent += 1;
                self.w.line(&format!("{counter} += 1;"));
                self.w.line(&format!(
                    "let {item} = ops::index(rt, &{table}, &Value::Int({counter}), {id})?;"
                ));
                self.w.line(&format!("if {item}.is_nil() {{"));
                self.w.line("    break;");
                self.w.line("}");
                self.bind_loop_var(*index, &format!("Value::Int({counter})"));
                if let Some(value) = value {
                    self.bind_loop_var(*value, &item);
                }
                self.block(body);
                self.w.indent -= 1;
                self.w.line("}");
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::ForPairs {
                key,
                value,
                subject,
                body,
                span,
            } => {
                let id = self.sp(*span, &self.hint(subject));
                let table = self.temp();
                let each = self.temp();
                let item = self.temp();
                let subject = self.expr(subject);
                self.w.line("{");
                self.w.indent += 1;
                self.w.line(&format!("let {table} = {subject};"));
                self.w.line(&format!(
                    "for {each} in stdlib::pairs_keys(rt, &{table}, {id})? {{"
                ));
                self.w.indent += 1;
                // The key may have been removed since the traversal began.
                self.w.line(&format!(
                    "let {item} = ops::index(rt, &{table}, &{each}, {id})?;"
                ));
                self.w.line(&format!("if {item}.is_nil() {{"));
                self.w.line("    continue;");
                self.w.line("}");
                self.bind_loop_var(*key, &each);
                if let Some(value) = value {
                    self.bind_loop_var(*value, &item);
                }
                self.block(body);
                self.w.indent -= 1;
                self.w.line("}");
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::ForIter {
                vars,
                exprs,
                body,
                span,
            } => {
                let id = self.sp(*span, "");
                self.w.line("{");
                self.w.indent += 1;
                let triple = self.values(exprs, 3, true);
                let function = self.temp();
                let state = self.temp();
                let control = self.temp();
                let results = self.temp();
                let first = self.temp();
                self.w.line(&format!("let {function} = {};", triple[0]));
                self.w.line(&format!("let {state} = {};", triple[1]));
                self.w.line(&format!("let mut {control} = {};", triple[2]));
                self.w.line("loop {");
                self.w.indent += 1;
                self.w.line(&format!(
                    "let {results} = rt.call(&{function}, &[{state}.clone(), {control}.clone()], {id})?;"
                ));
                self.w.line(&format!("let {first} = {results}.get(0);"));
                self.w.line(&format!("if {first}.is_nil() {{"));
                self.w.line("    break;");
                self.w.line("}");
                self.w.line(&format!("{control} = {first}.clone();"));
                for (position, var) in vars.iter().enumerate() {
                    let value = if position == 0 {
                        first.clone()
                    } else {
                        format!("{results}.get({position})")
                    };
                    self.bind_loop_var(*var, &value);
                }
                self.block(body);
                self.w.indent -= 1;
                self.w.line("}");
                self.w.indent -= 1;
                self.w.line("}");
            }
            Stmt::FuncDecl { var, func, .. } => {
                let name = self.var_names[*var as usize].clone();
                match self.storage(*var) {
                    Storage::Static(_) => {}
                    Storage::Cell => {
                        // The function may refer to itself: the variable
                        // exists before the closure that it will hold.
                        self.w.line(&format!("let {name} = Var::new(Value::Nil);"));
                        let closure = self.closure_value(*func);
                        self.w.line(&format!("{name}.set({closure});"));
                    }
                    _ => {
                        let closure = self.closure_value(*func);
                        self.declare(*var, &closure);
                    }
                }
            }
            Stmt::Return { exprs, .. } => self.return_stmt(exprs),
            Stmt::Break { .. } => {
                self.w.line("break;");
            }
        }
    }

    fn return_stmt(&mut self, exprs: &[Expr]) {
        let code = match exprs {
            [] => "Ok(Multi::Zero)".to_string(),
            [only] => match &only.kind {
                ExprKind::Call(call) => self.call_result(call),
                _ => format!("Ok(Multi::One({}))", self.expr(only)),
            },
            [fixed @ .., last] if open_ended(last) => {
                let list: Vec<String> = fixed.iter().map(|e| self.expr(e)).collect();
                let tail = self.multi(last);
                format!(
                    "Ok(Multi::from_vec({{ let mut a = vec![{}]; ({}).append_to(&mut a); a }}))",
                    list.join(", "),
                    tail
                )
            }
            many => {
                let list: Vec<String> = many.iter().map(|e| self.expr(e)).collect();
                format!("Ok(Multi::Many(vec![{}]))", list.join(", "))
            }
        };
        self.w.line(&format!("return {code};"));
    }

    fn assign(&mut self, targets: &[Target], exprs: &[Expr]) {
        if let ([target], [value]) = (targets, exprs) {
            match target {
                Target::Var(var, span) => {
                    let value = self.expr(value);
                    self.store(*var, &value, *span);
                }
                Target::Index(object, key, span) => {
                    let hint = self.hint(object);
                    let id = self.sp(*span, &hint);
                    let object = self.operand(object);
                    let key = self.expr(key);
                    let value = self.expr(value);
                    self.w.line(&format!(
                        "ops::set_index(rt, {object}, {key}, {value}, {id})?;"
                    ));
                }
                Target::Field(object, name, span) => {
                    let hint = self.hint(object);
                    let id = self.sp(*span, &hint);
                    let object = self.operand(object);
                    let value = self.expr(value);
                    self.w.line(&format!(
                        "ops::set_field(rt, {}, {}, {}, {})?;",
                        object,
                        bytes_literal(name),
                        value,
                        id
                    ));
                }
            }
            return;
        }
        // Several targets or values: evaluate what the targets refer to, then
        // every value, and only then store, left to right.
        enum Place {
            Var(VarId, Span),
            Index(String, String, u32),
            Field(String, Vec<u8>, u32),
        }
        let mut places = Vec::new();
        for target in targets {
            match target {
                Target::Var(var, span) => places.push(Place::Var(*var, *span)),
                Target::Index(object, key, span) => {
                    let hint = self.hint(object);
                    let id = self.sp(*span, &hint);
                    let object_temp = self.temp();
                    let key_temp = self.temp();
                    let object = self.expr(object);
                    self.w.line(&format!("let {object_temp} = {object};"));
                    let key = self.expr(key);
                    self.w.line(&format!("let {key_temp} = {key};"));
                    places.push(Place::Index(object_temp, key_temp, id));
                }
                Target::Field(object, name, span) => {
                    let hint = self.hint(object);
                    let id = self.sp(*span, &hint);
                    let object_temp = self.temp();
                    let object = self.expr(object);
                    self.w.line(&format!("let {object_temp} = {object};"));
                    places.push(Place::Field(object_temp, name.clone(), id));
                }
            }
        }
        let values = self.values(exprs, targets.len(), true);
        for (place, value) in places.into_iter().zip(values) {
            match place {
                Place::Var(var, span) => self.store(var, &value, span),
                Place::Index(object, key, id) => {
                    self.w.line(&format!(
                        "ops::set_index(rt, &{object}, {key}, {value}, {id})?;"
                    ));
                }
                Place::Field(object, name, id) => {
                    self.w.line(&format!(
                        "ops::set_field(rt, &{}, {}, {}, {})?;",
                        object,
                        bytes_literal(&name),
                        value,
                        id
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::check;

    fn generate_named(name: &str, code: &str) -> String {
        let text = format!(
            "# T\nprio: 0.0.1\nnamespace: t\n## subagent a\nversion: 0.1.0\npurpose: p\nentry: main\n## script s\n```lua\n{code}\n```\n"
        );
        let file = SourceFile::new(name, text);
        let (checked, diagnostics) = check(&file);
        let checked = checked.unwrap_or_else(|| panic!("{diagnostics:?}"));
        let info = BuildInfo {
            build_key: "key",
            compiler_version: "0",
            source_hash: "hash",
        };
        generate(&file, &checked, &checked.subagents[0], &info).rust
    }

    fn assert_nothing_injected(rust: &str) {
        for line in rust.lines() {
            let code = line.trim_start();
            if code.contains("injected") {
                // The text may appear in a comment, or escaped inside a
                // string literal. It may never start or continue code.
                assert!(
                    code.starts_with("//") || code.starts_with("static FILES"),
                    "text from outside reached code: {line}"
                );
            }
        }
    }

    #[test]
    fn a_file_name_cannot_end_a_comment() {
        // The name of a file is no more under the author's control than its
        // content. One that holds a line break must stay inside the comment.
        let hostile = "x.prio\nfn injected() {}\npub mod also_injected { //";
        let rust = generate_named(hostile, "function main()\n  return 1\nend");
        assert_nothing_injected(&rust);
        assert!(rust.contains("// Generated by prio 0 from x.prio fn injected() {} pub mod"));
        // In the one place the name is data, it is an escaped literal.
        assert!(rust.contains(
            r#"static FILES: [&str; 1] = ["x.prio\nfn injected() {}\npub mod also_injected { //"];"#
        ));
    }

    #[test]
    fn no_line_separator_survives_in_a_comment() {
        for separator in [
            '\r', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
        ] {
            let name = format!("x.prio{separator}fn injected() {{}}");
            let rust = generate_named(&name, "function main()\n  return 1\nend");
            assert_nothing_injected(&rust);
            assert!(
                !rust.contains(separator),
                "U+{:04X} was written raw",
                separator as u32
            );
        }
    }

    #[test]
    fn source_text_quoted_in_comments_cannot_end_them() {
        // The line of source shown above each statement is text, too.
        let code = "function main()\n  local a = 1 -- \u{2028}fn injected() {}\u{0085}still a comment\n  return a\nend";
        let rust = generate_named("x.prio", code);
        assert_nothing_injected(&rust);
        assert!(!rust.contains('\u{2028}') && !rust.contains('\u{0085}'));
    }

    #[test]
    fn strings_of_the_program_are_escaped_literals() {
        let code =
            "function main()\n  return \"\\\"; fn injected() {} //\\n\" .. '*/ injected'\nend";
        let rust = generate_named("x.prio", code);
        for line in rust.lines().filter(|line| line.contains("injected")) {
            let code = line.trim_start();
            assert!(
                code.starts_with("//")
                    || code.contains(r#"prio_rt::lit(b"\"; fn injected() {} //\n")"#),
                "{line}"
            );
        }
        assert!(rust.contains(r#"prio_rt::lit(b"*/ injected")"#));
    }

    #[test]
    fn a_line_break_in_generated_code_fails_the_build() {
        // Nothing produces such a line. If a defect ever did, the result
        // must not compile, rather than compile to something else.
        let mut writer = Writer {
            lines: Vec::new(),
            indent: 1,
        };
        writer.line("let a = 1;\nlet b = 2;");
        writer.comment("note\nfn injected() {}");
        let reserved = writer.reserve();
        writer.patch(reserved, "fn f() {\r}".to_string());
        assert_eq!(writer.lines[0], format!("    {BROKEN_LINE}"));
        assert_eq!(writer.lines[1], "    // note fn injected() {}");
        assert_eq!(writer.lines[2], BROKEN_LINE);
    }
}
