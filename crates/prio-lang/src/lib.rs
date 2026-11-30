//! The Prio language frontend: the document format, the Lua-based scripting
//! subset, static checks, formatting and Rust code generation.
//!
//! Nothing in this crate executes a program. Parsing, checking, formatting and
//! inspecting a document are pure functions of its text.

pub mod check;
pub mod codegen;
pub mod data;
pub mod diag;
pub mod doc;
pub mod fmt;
pub mod hir;
pub mod inspect;
pub mod lua;
pub mod source;
pub mod types;
pub mod unicode_tables;

pub use diag::{Diagnostic, Severity};
pub use source::{SourceFile, Span};

/// Stack reserved for [`with_deep_stack`].
const DEEP_STACK_BYTES: usize = 64 << 20;

/// Runs `work` on a thread with a large stack.
///
/// The parser, the checker and the code generator recurse over nested code.
/// They bound the nesting they accept, and this stack is far larger than that
/// bound needs, so source text cannot overflow the stack however it nests.
/// Callers that process files they did not write should run inside it.
pub fn with_deep_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("prio-frontend".to_string())
            .stack_size(DEEP_STACK_BYTES)
            .spawn_scoped(scope, work);
        match handle {
            Ok(handle) => match handle.join() {
                Ok(value) => value,
                Err(panic) => std::panic::resume_unwind(panic),
            },
            Err(error) => panic!("cannot start the frontend thread: {error}"),
        }
    })
}
