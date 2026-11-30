//! The `table` library. It works on the sequence part of a table.

use super::{arg_error, check_int, check_table, opt_int};
use crate::fault::Fault;
use crate::ops;
use crate::rt::Rt;
use crate::value::{Multi, PResult, Str, Value, arg};

pub fn table_insert(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "insert")?;
    let length = table.borrow().seq_len();
    match args.len() {
        2 => table.borrow_mut().push(arg(args, 1)),
        3 => {
            let position = check_int(rt, span, args, 1, "insert")?;
            if position < 1 || position as u64 > length as u64 + 1 {
                return Err(arg_error(rt, span, 1, "insert", "position out of bounds"));
            }
            let value = arg(args, 2);
            if value.is_nil() {
                // Storing nil in the middle would end the sequence there.
                return Err(arg_error(
                    rt,
                    span,
                    2,
                    "insert",
                    "cannot insert nil into a sequence",
                ));
            }
            table.borrow_mut().insert_at(position as usize, value);
        }
        _ => return Err(rt.error(span, "wrong number of arguments to 'insert'")),
    }
    Ok(Multi::Zero)
}

pub fn table_remove(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "remove")?;
    let length = table.borrow().seq_len() as i64;
    let position = opt_int(rt, span, args, 1, "remove", length)?;
    if args.len() > 1 && position != length && (position < 1 || position > length + 1) {
        return Err(arg_error(rt, span, 1, "remove", "position out of bounds"));
    }
    if position >= 1 && position <= length {
        return Ok(table.borrow_mut().remove_at(position as usize).into());
    }
    let removed = table.borrow().get_int(position);
    table.borrow_mut().set_int(position, Value::Nil);
    Ok(removed.into())
}

pub fn table_concat(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "concat")?;
    let separator = match args.get(1) {
        None | Some(Value::Nil) => Vec::new(),
        Some(_) => super::check_str(rt, span, args, 1, "concat")?,
    };
    let first = opt_int(rt, span, args, 2, "concat", 1)?;
    let last = opt_int(rt, span, args, 3, "concat", table.borrow().seq_len() as i64)?;
    let mut out = Vec::new();
    let mut index = first;
    while index <= last {
        let item = table.borrow().get_int(index);
        match ops::string_bytes(&item) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => {
                return Err(rt.error(
                    span,
                    format!("invalid value (at index {index}) in table for 'concat'"),
                ));
            }
        }
        if index < last {
            out.extend_from_slice(&separator);
        }
        if index == i64::MAX {
            break;
        }
        index += 1;
    }
    Ok(Value::Str(Str::from_vec(out)).into())
}

/// A stable merge sort with a fallible ordering. It never panics, whatever
/// the ordering function answers.
fn merge_sort(
    items: Vec<Value>,
    less: &mut dyn FnMut(&Value, &Value) -> Result<bool, Fault>,
) -> Result<Vec<Value>, Fault> {
    if items.len() <= 1 {
        return Ok(items);
    }
    let mut runs: Vec<Vec<Value>> = items.into_iter().map(|v| vec![v]).collect();
    while runs.len() > 1 {
        let mut merged = Vec::with_capacity(runs.len().div_ceil(2));
        let mut iter = runs.into_iter();
        while let Some(left) = iter.next() {
            match iter.next() {
                Some(right) => {
                    let mut out = Vec::with_capacity(left.len() + right.len());
                    let mut left = left.into_iter().peekable();
                    let mut right = right.into_iter().peekable();
                    loop {
                        match (left.peek(), right.peek()) {
                            (Some(a), Some(b)) => {
                                // Take from the right only when it is strictly
                                // smaller: equal elements keep their order.
                                if less(b, a)? {
                                    out.extend(right.next());
                                } else {
                                    out.extend(left.next());
                                }
                            }
                            (Some(_), None) => out.extend(left.next()),
                            (None, Some(_)) => out.extend(right.next()),
                            (None, None) => break,
                        }
                    }
                    merged.push(out);
                }
                None => merged.push(left),
            }
        }
        runs = merged;
    }
    Ok(runs.pop().unwrap_or_default())
}

/// `table.sort(t [, less])`. Unlike Lua's, the sort is stable, and an
/// inconsistent ordering function yields some permutation rather than an
/// error.
pub fn table_sort(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "sort")?;
    let comparator = arg(args, 1);
    if !matches!(comparator, Value::Nil | Value::Func(_)) {
        return Err(super::type_error(rt, span, args, 1, "sort", "function"));
    }
    let items = table.borrow().seq().to_vec();
    let sorted = if comparator.is_nil() {
        merge_sort(items, &mut |a, b| ops::lt(rt, a, b, span))?
    } else {
        merge_sort(items, &mut |a, b| {
            Ok(rt
                .call_from_library(&comparator, &[a.clone(), b.clone()], span)?
                .first()
                .truthy())
        })?
    };
    table.borrow_mut().replace_seq(sorted);
    Ok(Multi::Zero)
}

/// Most values `table.unpack` returns.
const MAX_UNPACK: i64 = 1_000_000;

pub fn table_unpack(rt: &Rt, args: &[Value], span: u32) -> PResult {
    let table = check_table(rt, span, args, 0, "unpack")?;
    let first = opt_int(rt, span, args, 1, "unpack", 1)?;
    let last = opt_int(rt, span, args, 2, "unpack", table.borrow().seq_len() as i64)?;
    if first > last {
        return Ok(Multi::Zero);
    }
    if last.wrapping_sub(first) >= MAX_UNPACK || last.checked_sub(first).is_none() {
        return Err(rt.error(span, "too many results to unpack"));
    }
    let table = table.borrow();
    Ok(Multi::from_vec(
        (first..=last).map(|i| table.get_int(i)).collect(),
    ))
}
