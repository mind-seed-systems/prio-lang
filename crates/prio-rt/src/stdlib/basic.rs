//! Basic functions.

use std::cell::Cell;
use std::rc::Rc;

use super::{arg_error, check_any, check_int, check_table, type_error};
use crate::fault::{Fault, FaultKind};
use crate::num;
use crate::ops;
use crate::rt::Rt;
use crate::value::{Multi, PResult, Str, Value, arg};

pub fn g_print(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let mut line = Vec::new();
    for (i, value) in args.iter().enumerate() {
        if i > 0 {
            line.push(b'\t');
        }
        line.extend_from_slice(&ops::display(value));
    }
    line.push(b'\n');
    rt.print(&line, span)?;
    Ok(Multi::Zero)
}

pub fn g_type(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let value = check_any(rt, span, args, 0, "type")?;
    Ok(Value::str(value.type_name()).into())
}

pub fn g_tostring(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let value = check_any(rt, span, args, 0, "tostring")?;
    Ok(Value::Str(Str::from_vec(ops::display(&value))).into())
}

pub fn g_tonumber(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let value = check_any(rt, span, args, 0, "tonumber")?;
    if matches!(args.get(1), None | Some(Value::Nil)) {
        return Ok(match &value {
            Value::Int(_) | Value::Float(_) => value,
            Value::Str(s) => num::parse_number(s.as_bytes()).unwrap_or_default(),
            _ => Value::Nil,
        }
        .into());
    }
    let base = check_int(rt, span, args, 1, "tonumber")?;
    let Value::Str(text) = &value else {
        return Err(type_error(rt, span, args, 0, "tonumber", "string"));
    };
    if !(2..=36).contains(&base) {
        return Err(arg_error(rt, span, 1, "tonumber", "base out of range"));
    }
    Ok(match num::parse_in_base(text.as_bytes(), base as u32) {
        Some(i) => Value::Int(i),
        None => Value::Nil,
    }
    .into())
}

/// The keys `pairs` visits: a snapshot taken when the traversal starts.
pub fn pairs_keys(rt: &Rt, value: &Value, span: u32) -> Result<Vec<Value>, Fault> {
    match value {
        Value::Table(t) => Ok(t.borrow().keys()),
        other => Err(rt.error(
            span,
            format!(
                "bad argument #1 to 'pairs' (table expected, got {})",
                other.type_name()
            ),
        )),
    }
}

/// `pairs(t)`: an iterator over the keys present when it is called. Keys
/// removed during the traversal are skipped; keys added during it are not
/// visited.
pub fn g_pairs(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "pairs")?;
    let keys = Rc::new(table.borrow().keys());
    let position = Rc::new(Cell::new(0usize));
    let subject = table.clone();
    let iterator = Value::native("pairs iterator", move |_, _| {
        loop {
            let at = position.get();
            let Some(key) = keys.get(at) else {
                return Ok(Multi::One(Value::Nil));
            };
            position.set(at + 1);
            let value = subject.borrow().get(key);
            if !value.is_nil() {
                return Ok(Multi::Many(vec![key.clone(), value]));
            }
        }
    });
    Ok(Multi::Many(vec![iterator, Value::Table(table), Value::Nil]))
}

pub fn g_ipairs(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let subject = check_any(rt, span, args, 0, "ipairs")?;
    let iterator = Value::native("ipairs iterator", move |rt, args| {
        let index = match arg(args, 1) {
            Value::Int(i) => i.wrapping_add(1),
            _ => 1,
        };
        let value = ops::index(rt, &arg(args, 0), &Value::Int(index), rt.take_call_span())?;
        if value.is_nil() {
            Ok(Multi::One(Value::Nil))
        } else {
            Ok(Multi::Many(vec![Value::Int(index), value]))
        }
    });
    Ok(Multi::Many(vec![iterator, subject, Value::Int(0)]))
}

pub fn g_select(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let count = args.len() as i64 - 1;
    if let Some(Value::Str(s)) = args.first()
        && s.as_bytes() == b"#"
    {
        return Ok(Value::Int(count).into());
    }
    let n = check_int(rt, span, args, 0, "select")?;
    let start = if n < 0 { count + n } else { n - 1 };
    if n == 0 || start < 0 {
        return Err(arg_error(rt, span, 0, "select", "index out of range"));
    }
    let start = (start as usize).min(count as usize);
    Ok(Multi::from_vec(args[1 + start..].to_vec()))
}

pub fn g_rawequal(_: &Rt, args: &[Value], _: u32) -> PResult {
    Ok(Value::Bool(ops::eq(&arg(args, 0), &arg(args, 1))).into())
}

pub fn g_rawlen(rt: &Rt, args: &[Value], span: u32) -> PResult {
    match args.first() {
        Some(Value::Table(t)) => Ok(Value::Int(t.borrow().seq_len() as i64).into()),
        Some(Value::Str(s)) => Ok(Value::Int(s.len() as i64).into()),
        _ => Err(arg_error(rt, span, 0, "rawlen", "table or string expected")),
    }
}

pub fn g_rawget(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "rawget")?;
    let value = table.borrow().get(&arg(args, 1));
    Ok(value.into())
}

pub fn g_rawset(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "rawset")?;
    ops::set_index(
        rt,
        &Value::Table(table.clone()),
        arg(args, 1),
        arg(args, 2),
        span,
    )?;
    Ok(Value::Table(table).into())
}

/// `error(value [, level])`. A string value gains the position of the call
/// (level 1, the default) or of the caller of the running function (level 2);
/// level 0 adds nothing.
pub fn g_error(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Err(raise(rt, args, span))
}

/// The fault `error(...)` raises. Generated code returns it directly, so that
/// the Rust compiler sees that the statement does not continue.
pub fn raise(rt: &Rt, args: &[Value], span: u32) -> Fault {
    let value = arg(args, 0);
    let level = match args.get(1) {
        None | Some(Value::Nil) => 1,
        Some(_) => match check_int(rt, span, args, 1, "error") {
            Ok(level) => level,
            Err(fault) => return fault,
        },
    };
    let value = match (&value, level) {
        (Value::Str(text), 1 | 2) => {
            let position = rt.position(if level == 1 { span } else { rt.caller_span() });
            if position.is_empty() {
                value
            } else {
                let mut bytes = position.into_bytes();
                bytes.push(b' ');
                bytes.extend_from_slice(text.as_bytes());
                Value::Str(Str::from_vec(bytes))
            }
        }
        _ => value,
    };
    rt.throw_at(span, value)
}

pub fn g_assert(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let value = check_any(rt, span, args, 0, "assert")?;
    if value.truthy() {
        return Ok(Multi::from_vec(args.to_vec()));
    }
    match args.get(1) {
        Some(message) => Err(rt.throw_at(span, message.clone())),
        None => Err(rt.throw_at(span, Value::str("assertion failed!"))),
    }
}

/// `pcall(f, ...)`: calls `f` and reports an error as values instead of
/// propagating it. A cancellation is not an error and passes through.
pub fn g_pcall(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let callee = check_any(rt, span, args, 0, "pcall")?;
    match rt.call_from_library(&callee, &args[1..], span) {
        Ok(values) => {
            let mut out = vec![Value::Bool(true)];
            values.append_to(&mut out);
            Ok(Multi::Many(out))
        }
        Err(fault) => match fault.kind {
            FaultKind::Error => Ok(Multi::Many(vec![Value::Bool(false), fault.value])),
            FaultKind::Cancelled => Err(fault),
        },
    }
}
