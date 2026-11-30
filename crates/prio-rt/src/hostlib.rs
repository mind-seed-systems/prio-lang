//! Guest-side shaping of host calls.
//!
//! Most host functions pass straight through [`Rt::host_call`]. The ones here
//! add behaviour that belongs to the language rather than to the host: the
//! shape of a query result and the life cycle of a transaction.

use crate::api::HANDLE_METHODS;
use crate::fault::FaultKind;
use crate::rt::Rt;
use crate::value::{Multi, PResult, Value, arg};
use crate::wire;

/// Calls a host function by name, applying its guest-side wrapper if it has
/// one.
pub fn call(rt: &Rt, name: &str, args: &[Value], span: u32) -> PResult {
    match name {
        "db.query" => db_query(rt, args, span),
        "db.transaction" => db_transaction(rt, args, span),
        _ => rt.host_call(name, args, span),
    }
}

/// `handle:method(...)`. `args` starts with the handle itself.
pub fn handle_method(rt: &Rt, class: &str, method: &[u8], args: &[Value], span: u32) -> PResult {
    let method = String::from_utf8_lossy(method);
    for (handle_class, name, function) in HANDLE_METHODS {
        if *handle_class == class && *name == method {
            return call(rt, function, args, span);
        }
    }
    Err(rt.error(span, format!("a {class} value has no method '{method}'")))
}

/// `db.query(conn, sql [, params])`.
///
/// The result is the list of rows. Each row is a record keyed by column name;
/// a column that is NULL is absent from its row. The list also carries
/// `columns`, the column names in order, so that an absent field can be told
/// from a column that was never selected.
pub fn db_query(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let reply = rt.host_call("db.query", args, span)?.first();
    let Value::Table(reply) = reply else {
        return Err(rt.error(span, "malformed reply to 'db.query'"));
    };
    let reply = reply.borrow();
    let rows = match reply.get_str(b"rows") {
        Value::Table(rows) => wire::list_items(&rows.borrow()),
        _ => Vec::new(),
    };
    let mut result = crate::table::Table::from_seq(rows);
    result.set_str(b"columns", reply.get_str(b"columns"));
    Ok(Value::table(result).into())
}

fn is_retryable(error: &Value) -> bool {
    match error {
        Value::Table(t) => t.borrow().get_str(b"retryable").truthy(),
        _ => false,
    }
}

/// `db.transaction(conn, body [, options])`.
///
/// Begins a transaction, calls `body(conn)` and commits; when the body
/// raises, the transaction is rolled back and the error propagates. With
/// `options.retries = n`, a transaction that fails with a retryable database
/// error (a serialization failure or a deadlock) is run again, up to `n`
/// more times.
///
/// Running the body again is safe with respect to the outside world: the
/// host refuses every external effect while a transaction is open, so a body
/// can only have changed the database, and that change was rolled back.
pub fn db_transaction(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let conn = arg(args, 0);
    let body = arg(args, 1);
    if !matches!(body, Value::Func(_)) {
        return Err(rt.error(
            span,
            format!(
                "bad argument #2 to 'transaction' (function expected, got {})",
                body.type_name()
            ),
        ));
    }
    let mut retries = match arg(args, 2) {
        Value::Table(options) => match options.borrow().get_str(b"retries") {
            Value::Int(n) if n > 0 => n,
            _ => 0,
        },
        _ => 0,
    };
    loop {
        rt.host_call("db.begin", std::slice::from_ref(&conn), span)?;
        let outcome = match rt.call(&body, std::slice::from_ref(&conn), span) {
            Ok(values) => match rt.host_call("db.commit", std::slice::from_ref(&conn), span) {
                Ok(_) => return Ok(values),
                // A failed commit has already ended the transaction.
                Err(fault) => fault,
            },
            Err(fault) => {
                // The rollback's own failure must not hide the body's error.
                let rollback = rt.host_call("db.rollback", std::slice::from_ref(&conn), span);
                if let Err(rollback_fault) = rollback
                    && rollback_fault.kind == FaultKind::Cancelled
                {
                    return Err(rollback_fault);
                }
                fault
            }
        };
        if outcome.kind == FaultKind::Error && retries > 0 && is_retryable(&outcome.value) {
            retries -= 1;
            continue;
        }
        return Err(outcome);
    }
}

/// Wraps a list of values as a call result.
pub fn values(list: Vec<Value>) -> Multi {
    Multi::from_vec(list)
}
