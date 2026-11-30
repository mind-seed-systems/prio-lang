//! The run context: source metadata, the call stack and the host channel.

use std::cell::{Cell, RefCell};
use std::io::{BufRead, Write};

use crate::fault::{Fault, FaultData, FaultKind, Trace};
use crate::value::{Multi, PResult, Str, Value};
use crate::wire;

/// The guest side of the host protocol this runtime speaks.
pub const PROTOCOL_VERSION: i64 = 1;

/// Deepest allowed nesting of Prio function calls. Exceeding it raises a
/// catchable "stack overflow" error instead of exhausting the native stack.
pub const MAX_CALL_DEPTH: u32 = 10_000;

/// Size of the stack the program runs on. It is reserved, not committed:
/// only the depth a program actually reaches costs memory.
pub const STACK_BYTES: usize = 256 << 20;

/// Marks a call position as "called by a library function". The position
/// still says where in the program the library function was called, which is
/// what a traceback shows.
pub const LIBRARY_CALL: u32 = 1 << 31;

/// Marks a call position as "called with the method syntax `object:name()`".
/// A library function called that way does not count the object among its
/// arguments when it names one in an error, as in Lua.
pub const METHOD_CALL: u32 = 1 << 30;

const SPAN_FLAGS: u32 = LIBRARY_CALL | METHOD_CALL;

/// A source position and, for operations that say what they were applied to,
/// a description of the operand (for example `local 'x'`).
pub struct SpanInfo {
    pub file: u16,
    pub line: u32,
    pub col: u32,
    /// The operand, or the left operand of a binary operation.
    pub hint: &'static str,
    /// The right operand of a binary operation.
    pub hint2: &'static str,
}

/// A function of the program.
pub struct FuncInfo {
    pub name: &'static str,
    pub span: u32,
}

/// What the compiler records about a program for its runtime.
pub struct Meta {
    pub files: &'static [&'static str],
    pub spans: &'static [SpanInfo],
    pub funcs: &'static [FuncInfo],
    /// Identity of the build this executable belongs to.
    pub build: &'static str,
    /// Host interface version the program was checked against.
    pub interface: &'static str,
}

/// The run context. One exists per program run.
pub struct Rt {
    meta: &'static Meta,
    frames: RefCell<Vec<(u32, u32)>>,
    call_span: Cell<u32>,
    channel: RefCell<Channel>,
    /// The values of the module functions, by function, once they were used
    /// as values.
    module_functions: RefCell<Vec<Option<Value>>>,
    /// The values of the library functions that were used as values.
    library_functions: RefCell<Vec<(&'static str, Value)>>,
}

struct Channel {
    input: Box<dyn BufRead>,
    output: Box<dyn Write>,
    closed: bool,
}

/// Marks a function activation. Dropping it leaves the function.
pub struct Frame<'a> {
    rt: &'a Rt,
}

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        self.rt.frames.borrow_mut().pop();
    }
}

impl Rt {
    pub fn new(meta: &'static Meta, input: Box<dyn BufRead>, output: Box<dyn Write>) -> Rt {
        Rt {
            meta,
            frames: RefCell::new(Vec::new()),
            call_span: Cell::new(0),
            channel: RefCell::new(Channel {
                input,
                output,
                closed: false,
            }),
            module_functions: RefCell::new(Vec::new()),
            library_functions: RefCell::new(Vec::new()),
        }
    }

    /// The value of a module function. A function is one object, equal to
    /// itself wherever it is mentioned, so its value is made once: `make`
    /// runs the first time the function is used as a value.
    pub fn module_function(&self, function: u32, make: impl FnOnce() -> Value) -> Value {
        let index = function as usize;
        if let Some(Some(value)) = self.module_functions.borrow().get(index) {
            return value.clone();
        }
        let value = make();
        let mut functions = self.module_functions.borrow_mut();
        if functions.len() <= index {
            functions.resize(index + 1, None);
        }
        functions[index] = Some(value.clone());
        value
    }

    /// The value of a library function, one object for the run like a module
    /// function. `nil` when there is no such function, which checked code
    /// never asks for.
    pub fn library_function(&self, name: &str) -> Value {
        if let Some((_, value)) = self
            .library_functions
            .borrow()
            .iter()
            .find(|(known, _)| *known == name)
        {
            return value.clone();
        }
        match crate::stdlib::builtin(name) {
            Some(def) => {
                let value = crate::stdlib::builtin_value(def);
                self.library_functions
                    .borrow_mut()
                    .push((def.name, value.clone()));
                value
            }
            None => Value::Nil,
        }
    }

    pub fn meta(&self) -> &'static Meta {
        self.meta
    }

    /// Enters a function. `call_span` is where it was called from; it carries
    /// [`LIBRARY_CALL`] when a library function made the call.
    pub fn enter(&self, func: u32, call_span: u32) -> Result<Frame<'_>, Fault> {
        let depth = self.frames.borrow().len() as u32;
        if depth >= MAX_CALL_DEPTH {
            return Err(self.error(call_span, "stack overflow"));
        }
        self.frames.borrow_mut().push((func, call_span));
        Ok(Frame { rt: self })
    }

    /// Records where the next dynamic call happens; the callee reads it with
    /// [`Rt::take_call_span`].
    pub fn set_call_span(&self, span: u32) {
        self.call_span.set(span);
    }

    pub fn take_call_span(&self) -> u32 {
        self.call_span.replace(0)
    }

    fn span(&self, span: u32) -> Option<&'static SpanInfo> {
        self.meta.spans.get((span & !SPAN_FLAGS) as usize)
    }

    /// The description recorded for the operand of a span, or for the left
    /// operand of a binary operation, if any.
    pub fn hint(&self, span: u32) -> &'static str {
        self.span(span).map(|s| s.hint).unwrap_or("")
    }

    /// The description recorded for the right operand of a binary operation.
    pub fn hint2(&self, span: u32) -> &'static str {
        self.span(span).map(|s| s.hint2).unwrap_or("")
    }

    /// `file:line:` for a span, or an empty string when it has no position.
    pub fn position(&self, span: u32) -> String {
        match self.span(span) {
            Some(info) if info.line > 0 => {
                let file = self
                    .meta
                    .files
                    .get(info.file as usize)
                    .copied()
                    .unwrap_or("?");
                format!("{}:{}:", file, info.line)
            }
            _ => String::new(),
        }
    }

    /// The position of the code that called the running function.
    pub fn caller_span(&self) -> u32 {
        match self.frames.borrow().last() {
            // A function that a library function called has no caller in the
            // program: `error(m, 2)` then adds no position, as in Lua.
            Some((_, span)) if span & LIBRARY_CALL == 0 => *span,
            _ => 0,
        }
    }

    fn traceback(&self, span: u32) -> Vec<Trace> {
        let frames = self.frames.borrow();
        let mut out = Vec::with_capacity(frames.len() + 1);
        let mut at = span;
        for (func, call_span) in frames.iter().rev() {
            out.push(self.trace_entry(Some(*func), at));
            at = *call_span;
        }
        out.push(self.trace_entry(None, at));
        out
    }

    fn trace_entry(&self, func: Option<u32>, span: u32) -> Trace {
        let function = match func {
            Some(id) => self
                .meta
                .funcs
                .get(id as usize)
                .map(|f| f.name)
                .unwrap_or("?")
                .to_string(),
            None => "main chunk".to_string(),
        };
        let (file, line) = match self.span(span) {
            Some(info) => (
                self.meta
                    .files
                    .get(info.file as usize)
                    .copied()
                    .unwrap_or("?")
                    .to_string(),
                info.line,
            ),
            None => (String::new(), 0),
        };
        Trace {
            function,
            file,
            line,
        }
    }

    /// A runtime error at a source position. Its value is the string
    /// `file:line: message`.
    pub fn error(&self, span: u32, message: impl AsRef<str>) -> Fault {
        let position = self.position(span);
        let text = if position.is_empty() {
            message.as_ref().to_string()
        } else {
            format!("{} {}", position, message.as_ref())
        };
        self.throw_at(span, Value::string(text))
    }

    /// An error carrying an arbitrary value.
    pub fn throw_at(&self, span: u32, value: Value) -> Fault {
        Box::new(FaultData {
            kind: FaultKind::Error,
            value,
            traceback: self.traceback(span),
        })
    }

    /// Calls a value on behalf of a library function. A library function
    /// called this way has no position in the program to report: `pcall(error,
    /// "m")` raises `m` without a position, as in Lua.
    pub fn call_from_library(&self, callee: &Value, args: &[Value], span: u32) -> PResult {
        match callee {
            Value::Func(f) if f.native => self.call(callee, args, 0),
            _ => self.call(callee, args, span | LIBRARY_CALL),
        }
    }

    /// Calls a value.
    pub fn call(&self, callee: &Value, args: &[Value], span: u32) -> PResult {
        match callee {
            Value::Func(f) => {
                self.set_call_span(span);
                (f.call)(self, args)
            }
            other => {
                let hint = self.hint(span);
                let message = if hint.is_empty() {
                    format!("attempt to call a {} value", other.type_name())
                } else {
                    format!("attempt to call a {} value ({})", other.type_name(), hint)
                };
                Err(self.error(span, message))
            }
        }
    }

    // ----- host channel -------------------------------------------------

    fn send(&self, line: &str) -> Result<(), String> {
        let mut channel = self.channel.borrow_mut();
        if channel.closed {
            return Err("the host channel is closed".to_string());
        }
        let result = channel
            .output
            .write_all(line.as_bytes())
            .and_then(|_| channel.output.write_all(b"\n"))
            .and_then(|_| channel.output.flush());
        if let Err(e) = result {
            channel.closed = true;
            return Err(format!("cannot write to the host: {e}"));
        }
        Ok(())
    }

    /// The next message of the host, and how many `values` it carries.
    fn receive(&self) -> Result<(Value, Option<usize>), String> {
        let mut channel = self.channel.borrow_mut();
        if channel.closed {
            return Err("the host channel is closed".to_string());
        }
        let mut line = Vec::new();
        match channel.input.read_until(b'\n', &mut line) {
            Ok(0) => {
                channel.closed = true;
                Err("the host closed the channel".to_string())
            }
            Ok(_) => {
                wire::decode_message(&line).map_err(|e| format!("malformed host message: {e}"))
            }
            Err(e) => {
                channel.closed = true;
                Err(format!("cannot read from the host: {e}"))
            }
        }
    }

    /// A fault for a failure of the channel itself.
    fn channel_fault(&self, span: u32, message: String) -> Fault {
        let error = crate::table::Table::new();
        let value = Value::table(error);
        if let Value::Table(t) = &value {
            let mut t = t.borrow_mut();
            t.set_str(b"kind", Value::str("host.channel"));
            t.set_str(b"message", Value::string(message));
        }
        self.throw_at(span, value)
    }

    /// Sends a request and waits for the reply.
    fn exchange(&self, request: &str, span: u32) -> PResult {
        if let Err(message) = self.send(request) {
            return Err(self.channel_fault(span, message));
        }
        let (reply, count) = match self.receive() {
            Ok(reply) => reply,
            Err(message) => return Err(self.channel_fault(span, message)),
        };
        let Value::Table(reply) = reply else {
            return Err(self.channel_fault(span, "host reply is not an object".to_string()));
        };
        let reply = reply.borrow();
        if reply.get_str(b"ok").truthy() {
            // As many values as the host sent: a `nil` it returned is a value,
            // also when it is the last one.
            let values = match reply.get_str(b"values") {
                Value::Table(list) => {
                    let list = list.borrow();
                    (1..=count.unwrap_or(0) as i64)
                        .map(|index| list.get_int(index))
                        .collect()
                }
                _ => Vec::new(),
            };
            return Ok(Multi::from_vec(values));
        }
        let error = reply.get_str(b"error");
        let cancelled = reply.get_str(b"cancelled").truthy();
        let mut fault = self.throw_at(span, error);
        if cancelled {
            fault.kind = FaultKind::Cancelled;
        }
        Err(fault)
    }

    /// Calls a host function.
    pub fn host_call(&self, name: &str, args: &[Value], span: u32) -> PResult {
        let mut request = String::from("{\"op\":\"call\",\"fn\":");
        wire::encode_text(name, &mut request);
        request.push_str(",\"args\":[");
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                request.push(',');
            }
            wire::encode(arg, &mut request).map_err(|e| {
                self.error(
                    span,
                    format!(
                        "argument {} of '{}' cannot cross the host boundary: {}",
                        i + 1,
                        name,
                        e
                    ),
                )
            })?;
        }
        request.push_str("]}");
        self.exchange(&request, span)
    }

    /// Writes program output through the host.
    pub fn print(&self, text: &[u8], span: u32) -> Result<(), Fault> {
        let mut request = String::from("{\"op\":\"print\",\"text\":");
        wire::encode_text(&String::from_utf8_lossy(text), &mut request);
        request.push('}');
        self.send(&request).map_err(|m| self.channel_fault(span, m))
    }

    fn hello(&self) -> PResult {
        let mut request = format!("{{\"op\":\"hello\",\"protocol\":{PROTOCOL_VERSION},\"build\":");
        wire::encode_text(self.meta.build, &mut request);
        request.push_str(",\"interface\":");
        wire::encode_text(self.meta.interface, &mut request);
        request.push('}');
        self.exchange(&request, 0)
    }

    fn finish(&self, result: &PResult) {
        let mut message = String::from("{\"op\":\"finish\",");
        match result {
            Ok(values) => {
                message.push_str("\"ok\":true,\"values\":[");
                let mut encoded = String::new();
                let mut failure = None;
                for (i, value) in values.clone().into_vec().iter().enumerate() {
                    if i > 0 {
                        encoded.push(',');
                    }
                    if let Err(e) = wire::encode(value, &mut encoded) {
                        failure = Some(format!(
                            "result {} cannot cross the host boundary: {}",
                            i + 1,
                            e
                        ));
                        break;
                    }
                }
                match failure {
                    None => {
                        message.push_str(&encoded);
                        message.push_str("]}");
                    }
                    Some(text) => {
                        message = String::from(
                            "{\"op\":\"finish\",\"ok\":false,\"kind\":\"error\",\"message\":",
                        );
                        wire::encode_text(&text, &mut message);
                        message.push_str(",\"traceback\":[]}");
                    }
                }
            }
            Err(fault) => {
                message.push_str("\"ok\":false,\"kind\":");
                message.push_str(match fault.kind {
                    FaultKind::Error => "\"error\"",
                    FaultKind::Cancelled => "\"cancelled\"",
                });
                message.push_str(",\"message\":");
                wire::encode_text(&crate::fault::failure_text(&fault.value), &mut message);
                let mut encoded = String::new();
                if wire::encode(&fault.value, &mut encoded).is_ok() {
                    message.push_str(",\"error\":");
                    message.push_str(&encoded);
                }
                message.push_str(",\"traceback\":[");
                for (i, entry) in fault.traceback.iter().enumerate() {
                    if i > 0 {
                        message.push(',');
                    }
                    message.push_str("{\"function\":");
                    wire::encode_text(&entry.function, &mut message);
                    message.push_str(",\"file\":");
                    wire::encode_text(&entry.file, &mut message);
                    message.push_str(&format!(",\"line\":{}}}", entry.line));
                }
                message.push_str("]}");
            }
        }
        let _ = self.send(&message);
    }
}

/// Runs a program: greets the host, receives the input, calls the entry
/// point and reports the outcome. Returns the process exit code.
pub fn run(meta: &'static Meta, entry: fn(&Rt, Value) -> PResult) -> std::process::ExitCode {
    let worker = std::thread::Builder::new()
        .name("prio".to_string())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            let rt = Rt::new(
                meta,
                Box::new(std::io::BufReader::new(std::io::stdin())),
                Box::new(std::io::stdout()),
            );
            run_with(&rt, entry)
        });
    match worker {
        Ok(handle) => handle.join().unwrap_or(std::process::ExitCode::from(4)),
        Err(e) => {
            eprintln!("prio: cannot start the program thread: {e}");
            std::process::ExitCode::from(4)
        }
    }
}

/// [`run`] on an existing context. Tests drive it with in-memory channels.
pub fn run_with(rt: &Rt, entry: impl FnOnce(&Rt, Value) -> PResult) -> std::process::ExitCode {
    let input = match rt.hello() {
        Ok(values) => values.first(),
        Err(fault) => {
            eprintln!(
                "prio: the host refused the program: {}",
                crate::fault::failure_text(&fault.value)
            );
            return std::process::ExitCode::from(3);
        }
    };
    let result = entry(rt, input);
    rt.finish(&result);
    match result {
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(fault) => match fault.kind {
            FaultKind::Error => std::process::ExitCode::from(1),
            FaultKind::Cancelled => std::process::ExitCode::from(2),
        },
    }
}

/// Builds a string value from a static byte string.
pub fn lit(bytes: &'static [u8]) -> Value {
    Value::Str(Str::new(bytes))
}
