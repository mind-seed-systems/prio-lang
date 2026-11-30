//! The operations of the language: arithmetic, comparison, concatenation,
//! length, indexing and method calls.
//!
//! Integers are 64-bit and wrap around on overflow. Mixed integer/float
//! arithmetic is float arithmetic; comparisons between an integer and a float
//! are exact. Strings never convert to numbers implicitly; numbers convert to
//! strings in concatenation.

use std::cmp::Ordering;

use crate::fault::Fault;
use crate::num;
use crate::rt::Rt;
use crate::table::KeyError;
use crate::value::{Multi, PResult, Str, VResult, Value};

/// `a nil value`, or `a nil value (local 'x')` when the compiler recorded
/// what the operand was.
fn described(value: &Value, hint: &str) -> String {
    if hint.is_empty() {
        format!("a {} value", value.type_name())
    } else {
        format!("a {} value ({})", value.type_name(), hint)
    }
}

fn describe(rt: &Rt, value: &Value, span: u32) -> String {
    described(value, rt.hint(span))
}

fn is_number(value: &Value) -> bool {
    matches!(value, Value::Int(_) | Value::Float(_))
}

/// The operand a failed binary operation blames, with its description: the
/// left one unless it is acceptable, as in Lua.
fn culprit<'a>(
    rt: &Rt,
    a: &'a Value,
    b: &'a Value,
    span: u32,
    acceptable: fn(&Value) -> bool,
) -> (&'a Value, &'static str) {
    if acceptable(a) {
        (b, rt.hint2(span))
    } else {
        (a, rt.hint(span))
    }
}

fn arith_error(rt: &Rt, a: &Value, b: &Value, span: u32) -> Fault {
    let (value, hint) = culprit(rt, a, b, span, is_number);
    rt.error(
        span,
        format!(
            "attempt to perform arithmetic on {}",
            described(value, hint)
        ),
    )
}

macro_rules! arith {
    ($name:ident, $int:expr, $float:expr) => {
        pub fn $name(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
            match (a, b) {
                (Value::Int(x), Value::Int(y)) => Ok(Value::Int($int(*x, *y))),
                (Value::Int(x), Value::Float(y)) => Ok(Value::Float($float(*x as f64, *y))),
                (Value::Float(x), Value::Int(y)) => Ok(Value::Float($float(*x, *y as f64))),
                (Value::Float(x), Value::Float(y)) => Ok(Value::Float($float(*x, *y))),
                _ => Err(arith_error(rt, a, b, span)),
            }
        }
    };
}

arith!(add, i64::wrapping_add, |x: f64, y: f64| x + y);
arith!(sub, i64::wrapping_sub, |x: f64, y: f64| x - y);
arith!(mul, i64::wrapping_mul, |x: f64, y: f64| x * y);

/// `/` is always float division.
pub fn div(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
    match (num::to_float(a), num::to_float(b)) {
        (Some(x), Some(y)) => Ok(Value::Float(x / y)),
        _ => Err(arith_error(rt, a, b, span)),
    }
}

/// `^` is always float exponentiation.
pub fn pow(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
    match (num::to_float(a), num::to_float(b)) {
        (Some(x), Some(y)) => Ok(Value::Float(x.powf(y))),
        _ => Err(arith_error(rt, a, b, span)),
    }
}

/// Floor division on integers.
pub fn int_floor_div(x: i64, y: i64) -> Option<i64> {
    if y == 0 {
        return None;
    }
    if y == -1 {
        return Some(x.wrapping_neg());
    }
    let q = x / y;
    Some(if (x % y != 0) && ((x < 0) != (y < 0)) {
        q - 1
    } else {
        q
    })
}

/// Floor modulo on integers: the result has the sign of the divisor.
pub fn int_floor_mod(x: i64, y: i64) -> Option<i64> {
    if y == 0 {
        return None;
    }
    if y == -1 {
        return Some(0);
    }
    let r = x % y;
    Some(if r != 0 && ((r < 0) != (y < 0)) {
        r + y
    } else {
        r
    })
}

/// Floor modulo on floats.
pub fn float_floor_mod(x: f64, y: f64) -> f64 {
    let r = x % y;
    if (r > 0.0 && y < 0.0) || (r < 0.0 && y > 0.0) {
        r + y
    } else {
        r
    }
}

/// `//`: floor division.
pub fn idiv(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => match int_floor_div(*x, *y) {
            Some(q) => Ok(Value::Int(q)),
            None => Err(rt.error(span, "attempt to divide by zero")),
        },
        _ => match (num::to_float(a), num::to_float(b)) {
            (Some(x), Some(y)) => Ok(Value::Float((x / y).floor())),
            _ => Err(arith_error(rt, a, b, span)),
        },
    }
}

/// `%`: floor modulo.
pub fn modulo(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => match int_floor_mod(*x, *y) {
            Some(r) => Ok(Value::Int(r)),
            None => Err(rt.error(span, "attempt to perform 'n%0'")),
        },
        _ => match (num::to_float(a), num::to_float(b)) {
            (Some(x), Some(y)) => Ok(Value::Float(float_floor_mod(x, y))),
            _ => Err(arith_error(rt, a, b, span)),
        },
    }
}

/// Unary minus.
pub fn unm(rt: &Rt, a: &Value, span: u32) -> VResult {
    match a {
        Value::Int(x) => Ok(Value::Int(x.wrapping_neg())),
        Value::Float(x) => Ok(Value::Float(-x)),
        _ => Err(arith_error(rt, a, a, span)),
    }
}

/// The operands of a bitwise operation as integers.
///
/// As in Lua, two numbers of which one has no integer value fail with
/// `number has no integer representation`, and anything else fails as an
/// operation on the first operand that is not a number.
fn bit_operands(rt: &Rt, a: &Value, b: &Value, span: u32) -> Result<(i64, i64), Fault> {
    if is_number(a) && is_number(b) {
        let no_integer = |hint: &str| {
            let message = if hint.is_empty() {
                "number has no integer representation".to_string()
            } else {
                format!("number ({hint}) has no integer representation")
            };
            rt.error(span, message)
        };
        let x = num::to_integer(a).ok_or_else(|| no_integer(rt.hint(span)))?;
        let y = num::to_integer(b).ok_or_else(|| no_integer(rt.hint2(span)))?;
        return Ok((x, y));
    }
    let (value, hint) = culprit(rt, a, b, span, is_number);
    Err(rt.error(
        span,
        format!(
            "attempt to perform bitwise operation on {}",
            described(value, hint)
        ),
    ))
}

/// Shifts left for a positive count and right for a negative one, filling
/// with zeros. A count of 64 or more yields zero.
pub fn shift_left(x: i64, count: i64) -> i64 {
    if count <= -64 || count >= 64 {
        0
    } else if count >= 0 {
        ((x as u64) << count) as i64
    } else {
        ((x as u64) >> (-count)) as i64
    }
}

macro_rules! bitwise {
    ($name:ident, $op:expr) => {
        pub fn $name(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
            let (x, y) = bit_operands(rt, a, b, span)?;
            Ok(Value::Int($op(x, y)))
        }
    };
}

bitwise!(band, |x: i64, y: i64| x & y);
bitwise!(bor, |x: i64, y: i64| x | y);
bitwise!(bxor, |x: i64, y: i64| x ^ y);
bitwise!(shl, shift_left);
bitwise!(shr, |x: i64, y: i64| shift_left(x, y.wrapping_neg()));

/// Bitwise not.
pub fn bnot(rt: &Rt, a: &Value, span: u32) -> VResult {
    // One operand, in both places: its description is the span's first.
    let (x, _) = bit_operands(rt, a, &Value::Int(0), span)?;
    Ok(Value::Int(!x))
}

// ----- comparison -------------------------------------------------------

fn int_eq_float(i: i64, f: f64) -> bool {
    match crate::table::float_to_int_exact(f) {
        Some(x) => x == i,
        None => false,
    }
}

/// `==`. Never fails.
pub fn eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Nil, Value::Nil) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => int_eq_float(*x, *y),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Table(x), Value::Table(y)) => std::rc::Rc::ptr_eq(x, y),
        (Value::Func(x), Value::Func(y)) => std::rc::Rc::ptr_eq(x, y),
        (Value::Handle(x), Value::Handle(y)) => {
            std::rc::Rc::ptr_eq(x, y) || (x.class == y.class && x.id == y.id)
        }
        _ => false,
    }
}

const TWO_63: f64 = 9_223_372_036_854_775_808.0;

fn int_lt_float(i: i64, f: f64) -> bool {
    if f.is_nan() {
        false
    } else if f >= TWO_63 {
        true
    } else if f > -TWO_63 {
        i < f.ceil() as i64
    } else {
        false
    }
}

fn int_le_float(i: i64, f: f64) -> bool {
    if f.is_nan() {
        false
    } else if f >= TWO_63 {
        true
    } else if f >= -TWO_63 {
        i <= f.floor() as i64
    } else {
        false
    }
}

fn float_lt_int(f: f64, i: i64) -> bool {
    if f.is_nan() || f >= TWO_63 {
        false
    } else if f >= -TWO_63 {
        (f.floor() as i64) < i
    } else {
        true
    }
}

fn float_le_int(f: f64, i: i64) -> bool {
    if f.is_nan() || f >= TWO_63 {
        false
    } else if f > -TWO_63 {
        f.ceil() as i64 <= i
    } else {
        true
    }
}

fn compare_error(rt: &Rt, a: &Value, b: &Value, span: u32) -> Fault {
    let (x, y) = (a.type_name(), b.type_name());
    if x == y {
        rt.error(span, format!("attempt to compare two {x} values"))
    } else {
        rt.error(span, format!("attempt to compare {x} with {y}"))
    }
}

/// `<`.
pub fn lt(rt: &Rt, a: &Value, b: &Value, span: u32) -> Result<bool, Fault> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x < y),
        (Value::Float(x), Value::Float(y)) => Ok(x < y),
        (Value::Int(x), Value::Float(y)) => Ok(int_lt_float(*x, *y)),
        (Value::Float(x), Value::Int(y)) => Ok(float_lt_int(*x, *y)),
        (Value::Str(x), Value::Str(y)) => Ok(x.as_bytes().cmp(y.as_bytes()) == Ordering::Less),
        _ => Err(compare_error(rt, a, b, span)),
    }
}

/// `>`: `b < a`, with the operands still evaluated left to right by the caller.
pub fn gt(rt: &Rt, a: &Value, b: &Value, span: u32) -> Result<bool, Fault> {
    lt(rt, b, a, span)
}

/// `>=`.
pub fn ge(rt: &Rt, a: &Value, b: &Value, span: u32) -> Result<bool, Fault> {
    le(rt, b, a, span)
}

/// `<=`.
pub fn le(rt: &Rt, a: &Value, b: &Value, span: u32) -> Result<bool, Fault> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x <= y),
        (Value::Float(x), Value::Float(y)) => Ok(x <= y),
        (Value::Int(x), Value::Float(y)) => Ok(int_le_float(*x, *y)),
        (Value::Float(x), Value::Int(y)) => Ok(float_le_int(*x, *y)),
        (Value::Str(x), Value::Str(y)) => Ok(x.as_bytes().cmp(y.as_bytes()) != Ordering::Greater),
        _ => Err(compare_error(rt, a, b, span)),
    }
}

// ----- strings ----------------------------------------------------------

/// The text `tostring` produces.
pub fn display(value: &Value) -> Vec<u8> {
    match value {
        Value::Nil => b"nil".to_vec(),
        Value::Bool(true) => b"true".to_vec(),
        Value::Bool(false) => b"false".to_vec(),
        Value::Int(i) => i.to_string().into_bytes(),
        Value::Float(f) => num::float_to_string(*f).into_bytes(),
        Value::Str(s) => s.as_bytes().to_vec(),
        Value::Table(t) => format!("table: {:p}", std::rc::Rc::as_ptr(t)).into_bytes(),
        Value::Func(f) => format!("function: {}", f.name).into_bytes(),
        Value::Handle(h) => format!("{}: {}", h.class, h.id).into_bytes(),
    }
}

/// The bytes a string or a number contributes to a concatenation or to a
/// string-library call.
pub fn string_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Str(s) => Some(s.as_bytes().to_vec()),
        Value::Int(_) | Value::Float(_) => Some(display(value)),
        _ => None,
    }
}

/// `..`.
pub fn concat(rt: &Rt, a: &Value, b: &Value, span: u32) -> VResult {
    let (Some(mut left), Some(right)) = (string_bytes(a), string_bytes(b)) else {
        let (value, hint) = culprit(rt, a, b, span, |v| string_bytes(v).is_some());
        return Err(rt.error(
            span,
            format!("attempt to concatenate {}", described(value, hint)),
        ));
    };
    left.extend_from_slice(&right);
    Ok(Value::Str(Str::from_vec(left)))
}

/// `#`.
pub fn len(rt: &Rt, a: &Value, span: u32) -> VResult {
    match a {
        Value::Str(s) => Ok(Value::Int(s.len() as i64)),
        Value::Table(t) => Ok(Value::Int(t.borrow().seq_len() as i64)),
        other => Err(rt.error(
            span,
            format!("attempt to get length of {}", describe(rt, other, span)),
        )),
    }
}

// ----- indexing ---------------------------------------------------------

/// `object[key]`.
pub fn index(rt: &Rt, object: &Value, key: &Value, span: u32) -> VResult {
    match object {
        Value::Table(t) => Ok(t.borrow().get(key)),
        Value::Str(_) => match key {
            Value::Str(name) => Ok(crate::stdlib::string_member(rt, name.as_bytes())),
            _ => Ok(Value::Nil),
        },
        other => Err(rt.error(
            span,
            format!("attempt to index {}", describe(rt, other, span)),
        )),
    }
}

/// `object.name`.
pub fn field(rt: &Rt, object: &Value, name: &'static [u8], span: u32) -> VResult {
    match object {
        Value::Table(t) => Ok(t.borrow().get_str(name)),
        Value::Str(_) => Ok(crate::stdlib::string_member(rt, name)),
        other => Err(rt.error(
            span,
            format!("attempt to index {}", describe(rt, other, span)),
        )),
    }
}

/// `object[key] = value`.
pub fn set_index(
    rt: &Rt,
    object: &Value,
    key: Value,
    value: Value,
    span: u32,
) -> Result<(), Fault> {
    match object {
        Value::Table(t) => match t.borrow_mut().set(key, value) {
            Ok(()) => Ok(()),
            Err(KeyError::Nil) => Err(rt.error(span, "table index is nil")),
            Err(KeyError::NaN) => Err(rt.error(span, "table index is NaN")),
        },
        other => Err(rt.error(
            span,
            format!("attempt to index {}", describe(rt, other, span)),
        )),
    }
}

/// `object.name = value`.
pub fn set_field(
    rt: &Rt,
    object: &Value,
    name: &'static [u8],
    value: Value,
    span: u32,
) -> Result<(), Fault> {
    match object {
        Value::Table(t) => {
            t.borrow_mut().set_str(name, value);
            Ok(())
        }
        other => Err(rt.error(
            span,
            format!("attempt to index {}", describe(rt, other, span)),
        )),
    }
}

/// `object:name(args)`.
pub fn method(rt: &Rt, object: &Value, name: &'static [u8], args: &[Value], span: u32) -> PResult {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push(object.clone());
    full.extend_from_slice(args);
    match object {
        Value::Table(t) => {
            let callee = t.borrow().get_str(name);
            if callee.is_nil() {
                return Err(rt.error(
                    span,
                    format!(
                        "attempt to call a nil value (method '{}')",
                        String::from_utf8_lossy(name)
                    ),
                ));
            }
            rt.call(&callee, &full, span | crate::rt::METHOD_CALL)
        }
        Value::Str(_) => match crate::stdlib::string_function(name) {
            Some(function) => function(rt, &full, span | crate::rt::METHOD_CALL),
            None => Err(rt.error(
                span,
                format!(
                    "attempt to call a nil value (method '{}')",
                    String::from_utf8_lossy(name)
                ),
            )),
        },
        Value::Handle(h) => crate::hostlib::handle_method(rt, &h.class, name, &full, span),
        other => Err(rt.error(
            span,
            format!("attempt to index {}", describe(rt, other, span)),
        )),
    }
}

// ----- numeric for ------------------------------------------------------

/// The state of a numeric `for` loop.
pub enum ForLoop {
    /// `more` counts the iterations that follow the pending one.
    Int {
        next: i64,
        step: i64,
        more: u64,
        pending: bool,
    },
    Float {
        next: f64,
        step: f64,
        limit: f64,
    },
    Done,
}

/// Prepares `for v = start, limit, step`.
///
/// When start and step are integers the loop is an integer loop whose
/// iteration count is computed up front, so it cannot overflow. Otherwise all
/// three values are floats.
pub fn for_loop(
    rt: &Rt,
    start: &Value,
    limit: &Value,
    step: &Value,
    span: u32,
) -> Result<ForLoop, Fault> {
    let check = |value: &Value, what: &str| -> Result<(), Fault> {
        if matches!(value, Value::Int(_) | Value::Float(_)) {
            Ok(())
        } else {
            Err(rt.error(
                span,
                format!(
                    "bad 'for' {} (number expected, got {})",
                    what,
                    value.type_name()
                ),
            ))
        }
    };
    check(start, "initial value")?;
    check(limit, "limit")?;
    check(step, "step")?;
    if let (Value::Int(first), Value::Int(step)) = (start, step) {
        let (first, step) = (*first, *step);
        if step == 0 {
            return Err(rt.error(span, "'for' step is zero"));
        }
        // Clip a float limit to the integer range in the direction of travel.
        let limit = match limit {
            Value::Int(l) => *l,
            Value::Float(f) => {
                if f.is_nan() {
                    return Ok(ForLoop::Done);
                }
                let clipped = if step > 0 { f.floor() } else { f.ceil() };
                if clipped >= TWO_63 {
                    if step < 0 {
                        return Ok(ForLoop::Done);
                    }
                    i64::MAX
                } else if clipped < -TWO_63 {
                    if step > 0 {
                        return Ok(ForLoop::Done);
                    }
                    i64::MIN
                } else {
                    clipped as i64
                }
            }
            _ => 0,
        };
        if (step > 0 && first > limit) || (step < 0 && first < limit) {
            return Ok(ForLoop::Done);
        }
        let distance = if step > 0 {
            (limit as u64).wrapping_sub(first as u64)
        } else {
            (first as u64).wrapping_sub(limit as u64)
        };
        let magnitude = if step > 0 {
            step as u64
        } else {
            (step as u64).wrapping_neg()
        };
        return Ok(ForLoop::Int {
            next: first,
            step,
            more: distance / magnitude,
            pending: true,
        });
    }
    let first = num::to_float(start).unwrap_or(0.0);
    let limit = num::to_float(limit).unwrap_or(0.0);
    let step = num::to_float(step).unwrap_or(0.0);
    if step == 0.0 {
        return Err(rt.error(span, "'for' step is zero"));
    }
    // A loop that has no start, no end or no direction does not run. Lua
    // runs such a loop once, never or without end, depending on which of
    // the three is NaN and on the other two.
    if first.is_nan() || limit.is_nan() || step.is_nan() {
        return Ok(ForLoop::Done);
    }
    Ok(ForLoop::Float {
        next: first,
        step,
        limit,
    })
}

impl Iterator for ForLoop {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        match self {
            ForLoop::Int {
                next,
                step,
                more,
                pending,
            } => {
                if *pending {
                    *pending = false;
                    return Some(Value::Int(*next));
                }
                if *more == 0 {
                    return None;
                }
                *more -= 1;
                *next = next.wrapping_add(*step);
                Some(Value::Int(*next))
            }
            ForLoop::Float { next, step, limit } => {
                let value = *next;
                let inside = if *step > 0.0 {
                    value <= *limit
                } else {
                    *limit <= value
                };
                if !inside {
                    return None;
                }
                *next = value + *step;
                Some(Value::Float(value))
            }
            ForLoop::Done => None,
        }
    }
}

/// Stores `[key] = value` while a table constructor runs.
pub fn init_key(
    rt: &Rt,
    table: &mut crate::table::Table,
    key: Value,
    value: Value,
    span: u32,
) -> Result<(), Fault> {
    match table.set(key, value) {
        Ok(()) => Ok(()),
        Err(KeyError::Nil) => Err(rt.error(span, "table index is nil")),
        Err(KeyError::NaN) => Err(rt.error(span, "table index is NaN")),
    }
}

/// Stores the values of a trailing call at consecutive positions, starting
/// at `first`, while a table constructor runs.
pub fn init_tail(table: &mut crate::table::Table, first: i64, values: Multi) {
    for (offset, value) in values.into_vec().into_iter().enumerate() {
        table.set_int(first + offset as i64, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_division_and_modulo_follow_the_divisor() {
        assert_eq!(int_floor_div(7, 2), Some(3));
        assert_eq!(int_floor_div(-7, 2), Some(-4));
        assert_eq!(int_floor_div(7, -2), Some(-4));
        assert_eq!(int_floor_div(-7, -2), Some(3));
        assert_eq!(int_floor_div(i64::MIN, -1), Some(i64::MIN));
        assert_eq!(int_floor_div(1, 0), None);
        assert_eq!(int_floor_mod(7, 3), Some(1));
        assert_eq!(int_floor_mod(-7, 3), Some(2));
        assert_eq!(int_floor_mod(7, -3), Some(-2));
        assert_eq!(int_floor_mod(-7, -3), Some(-1));
        assert_eq!(int_floor_mod(i64::MIN, -1), Some(0));
        assert_eq!(int_floor_mod(1, 0), None);
        assert_eq!(float_floor_mod(5.5, 2.0), 1.5);
        assert_eq!(float_floor_mod(-5.5, 2.0), 0.5);
        assert_eq!(float_floor_mod(5.5, -2.0), -0.5);
        assert!(float_floor_mod(1.0, 0.0).is_nan());
    }

    #[test]
    fn integer_float_comparison_is_exact() {
        let big = 9_007_199_254_740_993i64; // 2^53 + 1, not a float
        assert!(!eq(
            &Value::Int(big),
            &Value::Float(9_007_199_254_740_992.0)
        ));
        assert!(float_lt_int(9_007_199_254_740_992.0, big));
        assert!(!int_lt_float(big, 9_007_199_254_740_992.0));
        assert!(int_lt_float(i64::MAX, TWO_63));
        assert!(!int_le_float(i64::MIN, f64::NEG_INFINITY));
        assert!(int_le_float(i64::MIN, -TWO_63));
        assert!(float_le_int(-TWO_63, i64::MIN));
        assert!(!float_lt_int(-TWO_63, i64::MIN));
        assert!(!int_lt_float(1, f64::NAN));
        assert!(!float_le_int(f64::NAN, 1));
        assert!(eq(&Value::Int(1), &Value::Float(1.0)));
        assert!(!eq(&Value::Float(f64::NAN), &Value::Float(f64::NAN)));
    }

    #[test]
    fn shifts_fill_with_zeros() {
        assert_eq!(shift_left(1, 63), i64::MIN);
        assert_eq!(shift_left(1, 64), 0);
        assert_eq!(shift_left(-1, -63), 1);
        assert_eq!(shift_left(-1, -64), 0);
        assert_eq!(shift_left(0xf0, -4), 0xf);
    }
}
