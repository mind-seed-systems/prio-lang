# 0001 — One native compilation pipeline

Status: accepted. Date: 2026-11-30.

## Context

Prio scripts are written in a subset of Lua. The obvious way to run them is an
interpreter, and the obvious way to "compile" them cheaply is to generate a
Rust file that embeds the script and an interpreter for it.

The owner's requirement is that every executable program becomes inspectable
Rust, is compiled by the stock Rust compiler, and exists as native code with
inspectable assembly.

## Decision

There is exactly one way a script executes:

```text
.prio → parse and check → checked representation → generated Rust
      → pinned stock rustc → native executable + assembly
```

- Control flow is translated to Rust control flow and every Prio function to
  one Rust function. Operations whose behaviour depends on run-time types are
  calls to small runtime functions, each specified in the language
  specification.
- The compiler is invoked directly (`rustc`), with flags recorded in the
  manifest. The runtime is the only crate a program links, and it depends on
  the standard library alone, so no dependency resolution happens when a
  program is built.
- There is no interpreter in the product and no fallback: a program that does
  not compile does not run. A reference Lua interpreter is used by the test
  suite as an external oracle and by nothing else.

## Consequences

- Values are dynamically typed in the generated code (`Value`), so the Rust
  compiler's type checking guards the code generator, not the program's
  logic. Its flow analyses still say true things about the program, and those
  are surfaced.
- A program needs a Rust toolchain to be built. Building is a development and
  deployment step; running needs only the executable and a host.
- Type-specialised code generation (unboxed integers and floats where types
  are known) is future work. It must give the same results as the operations
  it replaces, and the conformance suite is how that will be shown.

## Alternatives considered

- **Interpreter behind a generated wrapper.** Rejected: it would satisfy the
  letter of "generates Rust" and nothing of its purpose.
- **A Cargo project per program.** More moving parts for no gain while the
  runtime has no dependencies; a direct rustc invocation is simpler to record
  and reproduce.
- **Static typing of scripts.** A full type system would no longer be Lua and
  is not needed for the first workload. Schemas are used where data crosses a
  boundary instead.
