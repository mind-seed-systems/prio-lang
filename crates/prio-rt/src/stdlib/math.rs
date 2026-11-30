//! The `math` library.

use super::{arg_error, check_any, check_num, type_error};
use crate::fault::Fault;
use crate::num;
use crate::ops;
use crate::rt::Rt;
use crate::table::float_to_int_exact;
use crate::value::{PResult, Value};

fn number(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<Value, Fault> {
    match args.get(index) {
        Some(value @ (Value::Int(_) | Value::Float(_))) => Ok(value.clone()),
        _ => Err(type_error(rt, span, args, index, function, "number")),
    }
}

/// A float as an integer when it fits, otherwise unchanged.
fn integral(f: f64) -> Value {
    match float_to_int_exact(f) {
        Some(i) => Value::Int(i),
        None => Value::Float(f),
    }
}

pub fn math_floor(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(match number(rt, span, args, 0, "floor")? {
        Value::Float(f) => integral(f.floor()),
        other => other,
    }
    .into())
}

pub fn math_ceil(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(match number(rt, span, args, 0, "ceil")? {
        Value::Float(f) => integral(f.ceil()),
        other => other,
    }
    .into())
}

pub fn math_abs(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(match number(rt, span, args, 0, "abs")? {
        Value::Int(i) => Value::Int(i.wrapping_abs()),
        Value::Float(f) => Value::Float(f.abs()),
        other => other,
    }
    .into())
}

fn extreme(rt: &Rt, args: &[Value], span: u32, function: &str, want_max: bool) -> PResult {
    let mut best = number(rt, span, args, 0, function)?;
    for index in 1..args.len() {
        let candidate = number(rt, span, args, index, function)?;
        let better = if want_max {
            ops::lt(rt, &best, &candidate, span)?
        } else {
            ops::lt(rt, &candidate, &best, span)?
        };
        if better {
            best = candidate;
        }
    }
    Ok(best.into())
}

pub fn math_max(rt: &Rt, args: &[Value], span: u32) -> PResult {
    extreme(rt, args, span, "max", true)
}

pub fn math_min(rt: &Rt, args: &[Value], span: u32) -> PResult {
    extreme(rt, args, span, "min", false)
}

pub fn math_sqrt(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(Value::Float(check_num(rt, span, args, 0, "sqrt")?.sqrt()).into())
}

pub fn math_exp(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(Value::Float(check_num(rt, span, args, 0, "exp")?.exp()).into())
}

pub fn math_log(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let x = check_num(rt, span, args, 0, "log")?;
    let result = match args.get(1) {
        None | Some(Value::Nil) => x.ln(),
        Some(_) => {
            let base = check_num(rt, span, args, 1, "log")?;
            if base == 2.0 {
                x.log2()
            } else if base == 10.0 {
                x.log10()
            } else {
                x.ln() / base.ln()
            }
        }
    };
    Ok(Value::Float(result).into())
}

/// `math.fmod(a, b)`: the remainder of a division that rounds toward zero.
pub fn math_fmod(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let a = number(rt, span, args, 0, "fmod")?;
    let b = number(rt, span, args, 1, "fmod")?;
    if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
        if *y == 0 {
            return Err(arg_error(rt, span, 1, "fmod", "zero"));
        }
        return Ok(Value::Int(if *y == -1 { 0 } else { x % y }).into());
    }
    let x = num::to_float(&a).unwrap_or(0.0);
    let y = num::to_float(&b).unwrap_or(0.0);
    Ok(Value::Float(x % y).into())
}

/// `math.tointeger(x)`: the integer `x` denotes, or `nil`. Unlike in Lua, a
/// string never converts.
pub fn math_tointeger(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let value = check_any(rt, span, args, 0, "tointeger")?;
    Ok(match num::to_integer(&value) {
        Some(i) => Value::Int(i),
        None => Value::Nil,
    }
    .into())
}

pub fn math_type(rt: &Rt, args: &[Value], span: u32) -> PResult {
    Ok(match check_any(rt, span, args, 0, "type")? {
        Value::Int(_) => Value::str("integer"),
        Value::Float(_) => Value::str("float"),
        _ => Value::Nil,
    }
    .into())
}
