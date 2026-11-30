//! Tables.
//!
//! A table maps keys to values. Prio fixes two things Lua leaves open:
//!
//! * `#t` is the length of the contiguous run of non-nil values starting at
//!   index 1 (the *sequence*);
//! * traversal order is deterministic: the sequence in index order, then every
//!   other key in the order it was first inserted.
//!
//! The sequence is kept in a vector. The invariant that makes `#t` cheap is
//! that the vector is always maximal: the key `len + 1` never lives in the
//! hash part.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::value::{Str, Value};

/// Why a key cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    Nil,
    NaN,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Bool(bool),
    Int(i64),
    /// Bit pattern of a float that has no integer value.
    Float(u64),
    Str(Str),
    /// Address of a table, function or handle: identity.
    Ref(usize),
}

/// A float that denotes an integer in range is the same key as that integer.
pub fn float_to_int_exact(f: f64) -> Option<i64> {
    if f.floor() == f && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f) {
        Some(f as i64)
    } else {
        None
    }
}

fn key_of(value: &Value) -> Result<Key, KeyError> {
    Ok(match value {
        Value::Nil => return Err(KeyError::Nil),
        Value::Bool(b) => Key::Bool(*b),
        Value::Int(i) => Key::Int(*i),
        Value::Float(f) => {
            if f.is_nan() {
                return Err(KeyError::NaN);
            }
            match float_to_int_exact(*f) {
                Some(i) => Key::Int(i),
                None => Key::Float(f.to_bits()),
            }
        }
        Value::Str(s) => Key::Str(s.clone()),
        Value::Table(t) => Key::Ref(Rc::as_ptr(t) as *const () as usize),
        Value::Func(f) => Key::Ref(Rc::as_ptr(f) as *const () as usize),
        Value::Handle(h) => Key::Ref(Rc::as_ptr(h) as *const () as usize),
    })
}

/// A table.
#[derive(Default)]
pub struct Table {
    seq: Vec<Value>,
    /// Position of each hash-part key in `slots`.
    index: BTreeMap<Key, usize>,
    /// Hash-part entries in insertion order. A removed entry keeps its slot as
    /// `None` until the next compaction.
    slots: Vec<Option<(Value, Value)>>,
    live: usize,
}

impl Table {
    pub fn new() -> Table {
        Table::default()
    }

    pub fn from_seq(values: Vec<Value>) -> Table {
        let mut table = Table::new();
        for value in values {
            table.push(value);
        }
        table
    }

    /// `#t`: the length of the sequence.
    pub fn seq_len(&self) -> usize {
        self.seq.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seq.is_empty() && self.live == 0
    }

    /// Number of entries outside the sequence.
    pub fn hash_len(&self) -> usize {
        self.live
    }

    pub fn seq(&self) -> &[Value] {
        &self.seq
    }

    pub fn get(&self, key: &Value) -> Value {
        match key_of(key) {
            Ok(Key::Int(i)) => self.get_int(i),
            Ok(k) => self.get_key(&k),
            Err(_) => Value::Nil,
        }
    }

    pub fn get_int(&self, i: i64) -> Value {
        if i >= 1 && (i as u64) <= self.seq.len() as u64 {
            self.seq[(i - 1) as usize].clone()
        } else {
            self.get_key(&Key::Int(i))
        }
    }

    pub fn get_str(&self, name: &[u8]) -> Value {
        self.get_key(&Key::Str(Str::new(name)))
    }

    fn get_key(&self, key: &Key) -> Value {
        match self.index.get(key) {
            Some(&slot) => match &self.slots[slot] {
                Some((_, value)) => value.clone(),
                None => Value::Nil,
            },
            None => Value::Nil,
        }
    }

    /// Assigns a value; assigning `nil` removes the key.
    pub fn set(&mut self, key: Value, value: Value) -> Result<(), KeyError> {
        match key_of(&key)? {
            Key::Int(i) => self.set_int(i, value),
            k => self.set_key(k, key, value),
        }
        Ok(())
    }

    pub fn set_str(&mut self, name: &[u8], value: Value) {
        let key = Str::new(name);
        self.set_key(Key::Str(key.clone()), Value::Str(key), value);
    }

    pub fn set_int(&mut self, i: i64, value: Value) {
        let len = self.seq.len() as u64;
        if i >= 1 && (i as u64) <= len {
            let pos = (i - 1) as usize;
            if !value.is_nil() {
                self.seq[pos] = value;
                return;
            }
            // Removing an element ends the sequence there; what followed it
            // keeps its keys in the hash part.
            let tail = self.seq.split_off(pos + 1);
            self.seq.pop();
            for (offset, item) in tail.into_iter().enumerate() {
                let k = i + 1 + offset as i64;
                self.set_key(Key::Int(k), Value::Int(k), item);
            }
        } else if i >= 1 && (i as u64) == len + 1 {
            if value.is_nil() {
                return;
            }
            self.seq.push(value);
            self.absorb();
        } else {
            self.set_key(Key::Int(i), Value::Int(i), value);
        }
    }

    /// Moves keys that now continue the sequence out of the hash part.
    fn absorb(&mut self) {
        if self.live == 0 {
            return;
        }
        loop {
            let next = self.seq.len() as i64 + 1;
            let key = Key::Int(next);
            let Some(slot) = self.index.remove(&key) else {
                break;
            };
            if let Some((_, value)) = self.slots[slot].take() {
                self.live -= 1;
                self.seq.push(value);
            }
        }
        self.compact_if_sparse();
    }

    fn set_key(&mut self, key: Key, original: Value, value: Value) {
        if value.is_nil() {
            if let Some(slot) = self.index.remove(&key) {
                self.slots[slot] = None;
                self.live -= 1;
                self.compact_if_sparse();
            }
            return;
        }
        match self.index.get(&key) {
            Some(&slot) => {
                if let Some(entry) = &mut self.slots[slot] {
                    entry.1 = value;
                }
            }
            None => {
                self.index.insert(key, self.slots.len());
                self.slots.push(Some((original, value)));
                self.live += 1;
            }
        }
    }

    fn compact_if_sparse(&mut self) {
        if self.slots.len() < 32 || self.live * 2 >= self.slots.len() {
            return;
        }
        let old = std::mem::take(&mut self.slots);
        self.slots = old.into_iter().flatten().map(Some).collect();
        for (position, entry) in self.slots.iter().enumerate() {
            if let Some((key, _)) = entry
                && let Ok(k) = key_of(key)
            {
                self.index.insert(k, position);
            }
        }
    }

    /// Appends to the sequence. A `nil` is not stored.
    pub fn push(&mut self, value: Value) {
        if value.is_nil() {
            return;
        }
        self.seq.push(value);
        self.absorb();
    }

    /// Inserts into the sequence at a one-based position, shifting later
    /// elements up. `pos` must be in `1..=len + 1`.
    pub fn insert_at(&mut self, pos: usize, value: Value) {
        self.seq.insert(pos - 1, value);
        self.absorb();
    }

    /// Removes the sequence element at a one-based position, shifting later
    /// elements down. `pos` must be in `1..=len`.
    pub fn remove_at(&mut self, pos: usize) -> Value {
        self.seq.remove(pos - 1)
    }

    /// Replaces the sequence, keeping the hash part.
    pub fn replace_seq(&mut self, values: Vec<Value>) {
        self.seq = values;
        self.absorb();
    }

    /// The keys in traversal order, as they are at this moment.
    pub fn keys(&self) -> Vec<Value> {
        let mut keys = Vec::with_capacity(self.seq.len() + self.live);
        for i in 1..=self.seq.len() {
            keys.push(Value::Int(i as i64));
        }
        for (key, _) in self.slots.iter().flatten() {
            keys.push(key.clone());
        }
        keys
    }

    /// The hash-part entries in insertion order.
    pub fn hash_entries(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.slots.iter().flatten().map(|(k, v)| (k, v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> Value {
        Value::Int(i)
    }

    fn as_int(v: &Value) -> Option<i64> {
        match v {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    #[test]
    fn sequence_grows_and_absorbs_waiting_keys() {
        let mut t = Table::new();
        t.set_int(3, int(30));
        t.set_int(2, int(20));
        assert_eq!(t.seq_len(), 0);
        t.set_int(1, int(10));
        assert_eq!(t.seq_len(), 3);
        assert_eq!(t.hash_len(), 0);
        assert_eq!(as_int(&t.get_int(3)), Some(30));
    }

    #[test]
    fn removing_inside_the_sequence_ends_it_there() {
        let mut t = Table::from_seq(vec![int(1), int(2), int(3), int(4)]);
        t.set_int(2, Value::Nil);
        assert_eq!(t.seq_len(), 1);
        assert!(t.get_int(2).is_nil());
        assert_eq!(as_int(&t.get_int(3)), Some(3));
        assert_eq!(as_int(&t.get_int(4)), Some(4));
        t.set_int(2, int(22));
        assert_eq!(t.seq_len(), 4);
    }

    #[test]
    fn float_keys_with_integer_values_are_integer_keys() {
        let mut t = Table::new();
        t.set(Value::Float(1.0), int(7)).unwrap();
        assert_eq!(t.seq_len(), 1);
        assert_eq!(as_int(&t.get(&int(1))), Some(7));
        t.set(Value::Float(1.5), int(8)).unwrap();
        assert_eq!(as_int(&t.get(&Value::Float(1.5))), Some(8));
        assert_eq!(t.set(Value::Float(f64::NAN), int(1)), Err(KeyError::NaN));
        assert_eq!(t.set(Value::Nil, int(1)), Err(KeyError::Nil));
    }

    #[test]
    fn traversal_is_sequence_then_insertion_order() {
        let mut t = Table::new();
        t.set_str(b"z", int(1));
        t.set_str(b"a", int(2));
        t.push(int(9));
        t.set_str(b"m", int(3));
        t.set_str(b"a", Value::Nil);
        t.set_str(b"a", int(4));
        let keys: Vec<String> = t
            .keys()
            .iter()
            .map(|k| match k {
                Value::Int(i) => i.to_string(),
                Value::Str(s) => s.to_lossy(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(keys, ["1", "z", "m", "a"]);
    }

    #[test]
    fn compaction_keeps_lookups_correct() {
        let mut t = Table::new();
        for i in 0..200 {
            t.set_str(format!("k{i}").as_bytes(), int(i));
        }
        for i in 0..190 {
            t.set_str(format!("k{i}").as_bytes(), Value::Nil);
        }
        assert_eq!(t.hash_len(), 10);
        for i in 190..200 {
            assert_eq!(as_int(&t.get_str(format!("k{i}").as_bytes())), Some(i));
        }
        assert!(t.get_str(b"k5").is_nil());
    }
}
