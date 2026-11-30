//! The library a Prio program can call without any capability: the supported
//! part of Lua's basic, `string`, `table` and `math` libraries.

mod basic;
pub mod lpat;
mod math;
mod string;
mod table;

pub use basic::*;
pub use math::*;
pub use string::*;
pub use table::*;

use crate::fault::Fault;
use crate::num;
use crate::rt::Rt;
use crate::value::{PResult, TableRef, Value};

/// A library function. `span` is the position of the call.
pub type Builtin = fn(&Rt, &[Value], u32) -> PResult;

/// What the compiler needs to know about a library function.
pub struct BuiltinDef {
    /// The name a program uses, for example `string.format`.
    pub name: &'static str,
    /// The function's identifier in this module.
    pub rust: &'static str,
    pub func: Builtin,
    pub min_args: u8,
    /// `ANY_ARGS` for a variadic function.
    pub max_args: u8,
    /// The function always returns exactly one value.
    pub single: bool,
}

impl std::fmt::Debug for BuiltinDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BuiltinDef({})", self.name)
    }
}

pub const ANY_ARGS: u8 = u8::MAX;

macro_rules! builtins {
    ($(($name:literal, $function:ident, $min:literal, $max:expr, $single:literal)),* $(,)?) => {
        /// Every library function, by its Prio name.
        pub const BUILTINS: &[BuiltinDef] = &[
            $(BuiltinDef {
                name: $name,
                rust: stringify!($function),
                func: $function,
                min_args: $min,
                max_args: $max,
                single: $single,
            }),*
        ];
    };
}

builtins![
    ("print", g_print, 0, ANY_ARGS, false),
    ("type", g_type, 1, 1, true),
    ("tostring", g_tostring, 1, 1, true),
    ("tonumber", g_tonumber, 1, 2, true),
    ("ipairs", g_ipairs, 1, 1, false),
    ("pairs", g_pairs, 1, 1, false),
    ("select", g_select, 1, ANY_ARGS, false),
    ("rawequal", g_rawequal, 2, 2, true),
    ("rawlen", g_rawlen, 1, 1, true),
    ("rawget", g_rawget, 2, 2, true),
    ("rawset", g_rawset, 3, 3, true),
    ("error", g_error, 0, 2, false),
    ("assert", g_assert, 1, ANY_ARGS, false),
    ("pcall", g_pcall, 1, ANY_ARGS, false),
    ("string.len", string_len, 1, 1, true),
    ("string.sub", string_sub, 2, 3, true),
    ("string.upper", string_upper, 1, 1, true),
    ("string.lower", string_lower, 1, 1, true),
    ("string.rep", string_rep, 2, 3, true),
    ("string.reverse", string_reverse, 1, 1, true),
    ("string.byte", string_byte, 1, 3, false),
    ("string.char", string_char, 0, ANY_ARGS, true),
    ("string.format", string_format, 1, ANY_ARGS, true),
    ("string.find", string_find, 2, 4, false),
    ("string.match", string_match, 2, 3, false),
    ("string.gmatch", string_gmatch, 2, 3, true),
    ("string.gsub", string_gsub, 3, 4, false),
    ("table.insert", table_insert, 2, 3, false),
    ("table.remove", table_remove, 1, 2, true),
    ("table.concat", table_concat, 1, 4, true),
    ("table.sort", table_sort, 1, 2, false),
    ("table.unpack", table_unpack, 1, 3, false),
    ("math.floor", math_floor, 1, 1, true),
    ("math.ceil", math_ceil, 1, 1, true),
    ("math.abs", math_abs, 1, 1, true),
    ("math.max", math_max, 1, ANY_ARGS, true),
    ("math.min", math_min, 1, ANY_ARGS, true),
    ("math.sqrt", math_sqrt, 1, 1, true),
    ("math.exp", math_exp, 1, 1, true),
    ("math.log", math_log, 1, 2, true),
    ("math.fmod", math_fmod, 2, 2, true),
    ("math.tointeger", math_tointeger, 1, 1, true),
    ("math.type", math_type, 1, 1, true),
];

/// A library constant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Constant {
    Int(i64),
    Float(f64),
}

/// Every library constant, by its Prio name.
pub const CONSTANTS: &[(&str, Constant)] = &[
    ("math.pi", Constant::Float(std::f64::consts::PI)),
    ("math.huge", Constant::Float(f64::INFINITY)),
    ("math.maxinteger", Constant::Int(i64::MAX)),
    ("math.mininteger", Constant::Int(i64::MIN)),
];

/// The library function with a Prio name.
pub fn builtin(name: &str) -> Option<&'static BuiltinDef> {
    BUILTINS.iter().find(|def| def.name == name)
}

/// A library function as a new first-class value. Programs get the value
/// through [`Rt::library_function`], which keeps one per function.
pub(crate) fn builtin_value(def: &'static BuiltinDef) -> Value {
    let function = def.func;
    Value::native(def.name, move |rt, args| {
        function(rt, args, rt.take_call_span())
    })
}

/// The `string` function a method call on a string resolves to.
pub fn string_function(name: &[u8]) -> Option<Builtin> {
    let name = std::str::from_utf8(name).ok()?;
    BUILTINS
        .iter()
        .find(|def| def.name.strip_prefix("string.") == Some(name))
        .map(|def| def.func)
}

/// `("text").name`: the member of the `string` library, or `nil`.
pub fn string_member(rt: &Rt, name: &[u8]) -> Value {
    let Ok(name) = std::str::from_utf8(name) else {
        return Value::Nil;
    };
    match BUILTINS
        .iter()
        .find(|def| def.name.strip_prefix("string.") == Some(name))
    {
        Some(def) => rt.library_function(def.name),
        None => Value::Nil,
    }
}

// ----- argument checking ------------------------------------------------

fn type_of(args: &[Value], index: usize) -> &'static str {
    match args.get(index) {
        Some(value) => value.type_name(),
        None => "no value",
    }
}

/// `bad argument #n to 'function' (message)`.
///
/// As in Lua, a function called with the method syntax does not count the
/// object: `("x"):rep({})` has a bad argument #1, and when the object itself
/// is what is wrong the message says so.
pub(crate) fn arg_error(rt: &Rt, span: u32, index: usize, function: &str, message: &str) -> Fault {
    let number = if span & crate::rt::METHOD_CALL == 0 {
        index + 1
    } else if index == 0 {
        return rt.error(
            span,
            format!("calling '{function}' on bad self ({message})"),
        );
    } else {
        index
    };
    rt.error(
        span,
        format!("bad argument #{number} to '{function}' ({message})"),
    )
}

pub(crate) fn type_error(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
    expected: &str,
) -> Fault {
    arg_error(
        rt,
        span,
        index,
        function,
        &format!("{} expected, got {}", expected, type_of(args, index)),
    )
}

pub(crate) fn check_int(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<i64, Fault> {
    match args.get(index) {
        Some(Value::Int(i)) => Ok(*i),
        Some(value @ Value::Float(_)) => num::to_integer(value).ok_or_else(|| {
            arg_error(
                rt,
                span,
                index,
                function,
                "number has no integer representation",
            )
        }),
        _ => Err(type_error(rt, span, args, index, function, "number")),
    }
}

pub(crate) fn opt_int(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
    default: i64,
) -> Result<i64, Fault> {
    match args.get(index) {
        None | Some(Value::Nil) => Ok(default),
        Some(_) => check_int(rt, span, args, index, function),
    }
}

pub(crate) fn check_num(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<f64, Fault> {
    match args.get(index).and_then(num::to_float) {
        Some(f) => Ok(f),
        None => Err(type_error(rt, span, args, index, function, "number")),
    }
}

/// A string argument. A number is accepted and converted, as in Lua.
pub(crate) fn check_str(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<Vec<u8>, Fault> {
    match args.get(index).and_then(crate::ops::string_bytes) {
        Some(bytes) => Ok(bytes),
        None => Err(type_error(rt, span, args, index, function, "string")),
    }
}

pub(crate) fn check_table(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<TableRef, Fault> {
    match args.get(index) {
        Some(Value::Table(t)) => Ok(t.clone()),
        _ => Err(type_error(rt, span, args, index, function, "table")),
    }
}

pub(crate) fn check_any(
    rt: &Rt,
    span: u32,
    args: &[Value],
    index: usize,
    function: &str,
) -> Result<Value, Fault> {
    match args.get(index) {
        Some(value) => Ok(value.clone()),
        None => Err(arg_error(rt, span, index, function, "value expected")),
    }
}
