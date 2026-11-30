# 0002 — A strict subset of Lua 5.4

Status: accepted. Date: 2026-11-30.

## Context

The scripting language should be familiar and small. Full Lua compatibility
is not a goal of the first version, but "Lua-like with surprises" would be
worse than either Lua or something new.

## Decision

- The reference is **Lua 5.4** (the manual, and interpreter version 5.4.7 for
  behaviour the manual leaves to the implementation).
- Every accepted script is syntactically valid Lua 5.4. Prio adds no syntax.
- Where a construct is supported, it means what it means in Lua, and this is
  tested by running the same code under the reference interpreter.
- Differences are deliberate, few, and listed in one place
  (`docs/spec/script.md`). They fall into three groups: stricter (no implicit
  globals, no implicit string-to-number conversion, fixed library
  namespaces), defined where Lua is silent (traversal order, the length of a
  table with holes, evaluation order, a stable sort), and unsupported
  (metatables, coroutines, `goto`, variadic functions, the I/O and OS
  libraries).
- Unsupported constructs are rejected at compile time with a diagnostic that
  names them. Nothing unsupported is accepted and then behaves differently.

## Why these differences

- **No implicit globals** turns the most common Lua mistake (a misspelt name)
  into a compile-time error, and makes it possible to resolve every call
  statically.
- **No implicit string-to-number conversion**: data from outside arrives as
  strings, and silently computing with it hides mistakes.
- **Deterministic traversal and evaluation order**: a program's output should
  be a function of its input. Lua programs cannot rely on an order, so
  defining one breaks none of them.
- **No metatables or coroutines** keeps every operation's behaviour visible
  at the call site and the translation direct. They are candidates for later
  versions.
- **No I/O, OS or `require`**: a program's only way to the outside is its
  host.
