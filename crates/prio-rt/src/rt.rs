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

/// A source position and, for some operations, a description of the operand
/// the position refers to (for example `local 'x'`).
pub struct SpanInfo {
    pub file: u16,
    pub line: u32,
    pub col: u32,
    pub hint: &'static str,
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
        }
    }

    pub fn meta(&self) -> &'static Meta {
        self.meta
    }

    /// Enters a function. `call_span` is where it was called from.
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
        self.meta.spans.get(span as usize)
    }

    /// The operand description recorded for a span, if any.
    pub fn hint(&self, span: u32) -> &'static str {
        self.span(span).map(|s| s.hint).unwrap_or("")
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
        self.frames.borrow().last().map(|f| f.1).unwrap_or(0)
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
            _ => self.call(callee, args, span),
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

    fn receive(&self) -> Result<Value, String> {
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
            Ok(_) => wire::decode(&line).map_err(|e| format!("malformed host message: {e}")),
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
        let reply = match self.receive() {
            Ok(reply) => reply,
            Err(message) => return Err(self.channel_fault(span, message)),
        };
        let Value::Table(reply) = reply else {
            return Err(self.channel_fault(span, "host reply is not an object".to_string()));
        };
        let reply = reply.borrow();
        if reply.get_str(b"ok").truthy() {
            let values = match reply.get_str(b"values") {
                Value::Table(list) => wire::list_items(&list.borrow()),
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
                let text = crate::ops::display(&fault.value);
                wire::encode_text(&String::from_utf8_lossy(&text), &mut message);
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
            let text = crate::ops::display(&fault.value);
            eprintln!(
                "prio: the host refused the program: {}",
                String::from_utf8_lossy(&text)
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
