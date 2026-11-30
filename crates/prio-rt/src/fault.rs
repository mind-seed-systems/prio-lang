//! Faults: the way a Prio program stops doing what it was doing.

use crate::value::Value;

/// How a fault behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// An error raised by `error`, by a failed operation or by a host call.
    /// `pcall` catches it.
    Error,
    /// The host cancelled the run. `pcall` does not catch it: the program
    /// unwinds to its entry point and ends.
    Cancelled,
}

/// One line of a traceback.
#[derive(Debug, Clone)]
pub struct Trace {
    pub function: String,
    pub file: String,
    pub line: u32,
}

/// The data of a fault.
pub struct FaultData {
    pub kind: FaultKind,
    /// The error value. Runtime errors carry a string that begins with the
    /// source position; `error(v)` carries `v` unchanged.
    pub value: Value,
    /// Where the fault was raised and the calls that led there, innermost
    /// first.
    pub traceback: Vec<Trace>,
}

/// A fault. Boxed so that `Result<_, Fault>` stays one word wide.
pub type Fault = Box<FaultData>;
