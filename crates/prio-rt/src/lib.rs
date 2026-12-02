//! The Prio guest runtime.
//!
//! A compiled Prio program is generated Rust that links this crate. The
//! runtime supplies the value model, the operations of the language, the
//! supported part of Lua's standard library and the channel to the host.
//!
//! It depends on the standard library only, performs no file or network
//! access of its own, and reaches the outside world solely through the host
//! protocol on its standard input and output.

pub mod api;
pub mod fault;
pub mod hostlib;
pub mod num;
pub mod ops;
pub mod rt;
pub mod stdlib;
pub mod table;
pub mod value;
pub mod wire;

pub use fault::{Fault, FaultData, FaultKind, Trace};
pub use rt::{FuncInfo, Meta, Rt, SpanInfo, lit, run};
pub use table::Table;
pub use value::{Multi, PResult, Str, VResult, Value, Var, arg};

/// Version of this runtime. It is part of every build's identity.
pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");
