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

/// What an error value reads as, for people.
///
/// A string or a number reads as itself. A record with a `message`, which is
/// what a failed host call raises, reads as `kind: message`. Any other value
/// has no text of its own; it is described the way the Lua interpreter
/// describes it.
pub fn failure_text(value: &Value) -> String {
    let text = |value: Value| match value {
        Value::Str(text) => Some(String::from_utf8_lossy(text.as_bytes()).into_owned()),
        _ => None,
    };
    match value {
        Value::Str(_) | Value::Int(_) | Value::Float(_) => {
            String::from_utf8_lossy(&crate::ops::display(value)).into_owned()
        }
        Value::Table(table) => {
            let table = table.borrow();
            match (
                text(table.get_str(b"kind")),
                text(table.get_str(b"message")),
            ) {
                (Some(kind), Some(message)) => format!("{kind}: {message}"),
                (None, Some(message)) => message,
                (Some(kind), None) => kind,
                (None, None) => "(error object is a table value)".to_string(),
            }
        }
        other => format!("(error object is a {} value)", other.type_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::Table;
    use crate::value::Str;

    fn record(fields: &[(&str, Value)]) -> Value {
        let mut table = Table::new();
        for (name, value) in fields {
            table.set_str(name.as_bytes(), value.clone());
        }
        Value::table(table)
    }

    fn string(text: &str) -> Value {
        Value::Str(Str::new(text.as_bytes()))
    }

    #[test]
    fn an_error_value_reads_as_what_it_says() {
        assert_eq!(
            failure_text(&string("doc.prio:3: boom")),
            "doc.prio:3: boom"
        );
        assert_eq!(failure_text(&Value::Int(12)), "12");
        assert_eq!(failure_text(&Value::Float(1.5)), "1.5");
        assert_eq!(
            failure_text(&record(&[
                ("kind", string("db.constraint")),
                ("message", string("duplicate key")),
                ("retryable", Value::Bool(false)),
            ])),
            "db.constraint: duplicate key"
        );
        assert_eq!(
            failure_text(&record(&[("message", string("only a message"))])),
            "only a message"
        );
        assert_eq!(
            failure_text(&record(&[("kind", string("only.kind"))])),
            "only.kind"
        );
        // A record whose fields are not text says nothing by itself, and
        // never shows an address.
        assert_eq!(
            failure_text(&record(&[
                ("message", Value::Int(5)),
                ("code", Value::Int(42))
            ])),
            "(error object is a table value)"
        );
        assert_eq!(failure_text(&Value::Nil), "(error object is a nil value)");
        assert_eq!(
            failure_text(&Value::Bool(false)),
            "(error object is a boolean value)"
        );
    }
}
