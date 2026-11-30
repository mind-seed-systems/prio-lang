//! Prio values.
//!
//! Every value a Prio program manipulates is a [`Value`]. Strings are
//! immutable byte strings, tables are shared mutable references, functions
//! and host handles compare by identity.

use std::cell::RefCell;
use std::rc::Rc;

use crate::fault::Fault;
use crate::rt::Rt;
use crate::table::Table;

/// Result of a call: zero or more values, or a fault.
pub type PResult = Result<Multi, Fault>;
/// Result of an operation that yields exactly one value.
pub type VResult = Result<Value, Fault>;

/// A Prio value.
#[derive(Clone, Default)]
pub enum Value {
    #[default]
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Str),
    Table(TableRef),
    Func(FuncRef),
    Handle(HandleRef),
}

/// An immutable byte string.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Str(Rc<[u8]>);

impl Str {
    pub fn new(bytes: &[u8]) -> Self {
        Str(Rc::from(bytes))
    }

    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Str(Rc::from(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The string as text, when it is valid UTF-8.
    pub fn as_utf8(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// The string as text, with invalid sequences replaced.
    pub fn to_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

pub type TableRef = Rc<RefCell<Table>>;

/// The signature of a callable value.
pub type NativeFn = dyn Fn(&Rt, &[Value]) -> PResult;

/// A callable value.
pub struct FuncObj {
    pub name: String,
    /// Implemented by the runtime rather than by the program.
    pub native: bool,
    pub call: Box<NativeFn>,
}
pub type FuncRef = Rc<FuncObj>;

/// An opaque reference to an object the host owns (for example a database
/// connection). The program can pass it back to the host and nothing else.
pub struct HandleObj {
    pub class: String,
    pub id: i64,
}
pub type HandleRef = Rc<HandleObj>;

impl Value {
    pub fn str(text: &str) -> Value {
        Value::Str(Str::new(text.as_bytes()))
    }

    pub fn bytes(bytes: &[u8]) -> Value {
        Value::Str(Str::new(bytes))
    }

    pub fn string(text: String) -> Value {
        Value::Str(Str::from_vec(text.into_bytes()))
    }

    pub fn table(table: Table) -> Value {
        Value::Table(Rc::new(RefCell::new(table)))
    }

    pub fn new_table() -> Value {
        Value::table(Table::new())
    }

    pub fn func(name: &str, call: impl Fn(&Rt, &[Value]) -> PResult + 'static) -> Value {
        Value::Func(Rc::new(FuncObj {
            name: name.to_string(),
            native: false,
            call: Box::new(call),
        }))
    }

    /// A function the runtime implements.
    pub fn native(name: &str, call: impl Fn(&Rt, &[Value]) -> PResult + 'static) -> Value {
        Value::Func(Rc::new(FuncObj {
            name: name.to_string(),
            native: true,
            call: Box::new(call),
        }))
    }

    pub fn handle(class: &str, id: i64) -> Value {
        Value::Handle(Rc::new(HandleObj {
            class: class.to_string(),
            id,
        }))
    }

    /// Only `nil` and `false` are false.
    pub fn truthy(&self) -> bool {
        !matches!(self, Value::Nil | Value::Bool(false))
    }

    pub fn is_nil(&self) -> bool {
        matches!(self, Value::Nil)
    }

    /// The name `type()` reports.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Bool(_) => "boolean",
            Value::Int(_) | Value::Float(_) => "number",
            Value::Str(_) => "string",
            Value::Table(_) => "table",
            Value::Func(_) => "function",
            Value::Handle(_) => "userdata",
        }
    }

    pub fn as_str(&self) -> Option<&Str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&TableRef> {
        match self {
            Value::Table(t) => Some(t),
            _ => None,
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Value {
        Value::Int(i)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Value {
        Value::Float(f)
    }
}

/// A local variable that a closure captures and that is assigned after its
/// declaration. Every holder sees the same storage.
#[derive(Clone)]
pub struct Var(Rc<RefCell<Value>>);

impl Var {
    pub fn new(value: Value) -> Var {
        Var(Rc::new(RefCell::new(value)))
    }

    pub fn get(&self) -> Value {
        self.0.borrow().clone()
    }

    pub fn set(&self, value: Value) {
        *self.0.borrow_mut() = value;
    }
}

/// The values of an expression list or a call result.
#[derive(Clone, Default)]
pub enum Multi {
    #[default]
    Zero,
    One(Value),
    Many(Vec<Value>),
}

impl Multi {
    pub fn from_vec(mut values: Vec<Value>) -> Multi {
        match values.len() {
            0 => Multi::Zero,
            1 => Multi::One(values.pop().unwrap_or_default()),
            _ => Multi::Many(values),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Multi::Zero => 0,
            Multi::One(_) => 1,
            Multi::Many(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The first value, or `nil` when there is none.
    pub fn first(self) -> Value {
        match self {
            Multi::Zero => Value::Nil,
            Multi::One(v) => v,
            Multi::Many(v) => v.into_iter().next().unwrap_or_default(),
        }
    }

    /// The value at a zero-based position, or `nil`.
    pub fn get(&self, index: usize) -> Value {
        match self {
            Multi::Zero => Value::Nil,
            Multi::One(v) => {
                if index == 0 {
                    v.clone()
                } else {
                    Value::Nil
                }
            }
            Multi::Many(v) => v.get(index).cloned().unwrap_or_default(),
        }
    }

    pub fn into_vec(self) -> Vec<Value> {
        match self {
            Multi::Zero => Vec::new(),
            Multi::One(v) => vec![v],
            Multi::Many(v) => v,
        }
    }

    /// Appends these values to an argument list under construction.
    pub fn append_to(self, out: &mut Vec<Value>) {
        match self {
            Multi::Zero => {}
            Multi::One(v) => out.push(v),
            Multi::Many(mut v) => out.append(&mut v),
        }
    }
}

impl From<Value> for Multi {
    fn from(v: Value) -> Multi {
        Multi::One(v)
    }
}

/// Reads an argument, yielding `nil` past the end of the list.
pub fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).cloned().unwrap_or_default()
}
