//! The scripting language: a subset of Lua 5.4.

pub mod ast;
pub mod lexer;
pub mod parser;

pub use parser::parse_chunk;
