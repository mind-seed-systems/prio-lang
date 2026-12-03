# Architecture

## The pipeline

```text
.prio source
  │  prio-cli: package.rs             verify optional local package lock
  │  prio-lang: doc.rs, lua/           parse the documents and their scripts
  ▼
syntax
  │  prio-lang: check/                 resolve names, apply the rules of the
  ▼                                    subset, check contracts
checked representation (hir.rs)
  │  prio-lang: codegen.rs             one Rust function per Prio function
  ▼
generated Rust   ──────────────►  <name>.rs, sourcemap.json
  │  prio-cli: driver.rs               pinned stock rustc, direct invocation
  ▼
native executable + assembly ──►  <name>, <name>.s, manifest.json
  │  prio-host                         isolation, protocol, capabilities, effects
  ▼
a run
```

Every program that runs has been through all of it. `prio run` is `prio
build` followed by the host; there is no other way to execute a script, no
interpreter mode and no fallback when compilation fails.

## Crates

| Crate | Role | Depends on |
| --- | --- | --- |
| `prio-rt` | The guest runtime: values, operations, the library, the program's end of the host protocol. Linked into every program. | the standard library only |
| `prio-lang` | The frontend: document format, scripting language, checks, code generation. Executes nothing. | `prio-rt` (for the tables that define the library and the host interface) |
| `prio-host` | The trusted host: isolation, protocol, capability decisions, and the modules that perform effects. | `prio-lang`, `prio-rt` |
| `prio-cli` | The `prio` command and the build driver. | all of the above |
| `xtask` | Development automation. | — |

`prio-rt` is compiled twice: by Cargo, as a workspace member with its tests,
and by `prio build`, which carries the same source files inside the `prio`
binary and hands them to rustc. That is why it has no dependencies: a program
links the runtime and the standard library and nothing else.

## What the generated Rust looks like

- Each Prio function is one Rust function. A function that refers only to its
  own locals, module variables and other such functions is called directly:
  the call graph of the program is the call graph of the Rust.
- A function that captures variables of an enclosing function receives them
  in an explicit environment tuple. A captured variable that is also assigned
  lives in a shared cell (`Var`); one that is never assigned is copied.
- Control flow is Rust control flow: `if`, `while`, `loop`, `for`, `return`,
  `break`.
- An operation is a call into `prio_rt::ops`: the semantics of `+` on two
  values of unknown type cannot be an inline `add`. These are the "explicitly
  defined runtime operations": each is a small function whose behaviour is
  specified in [spec/script.md](spec/script.md).
- Fallible operations carry the index of a source position, so that a runtime
  error can say `file:line:` and what it was applied to.
- Text from the document reaches the Rust only as escaped byte-string and
  string literals and in comments that cannot contain a line break. Nothing
  is spliced into code.

The generated file starts with `#![forbid(unsafe_code)]`.

## Artifacts and the manifest

`prio build` writes one directory per program (default
`prio-out/<name>/` beside the source):

| File | What it is | What it covers |
| --- | --- | --- |
| `<name>.rs` | The generated Rust | The whole program |
| `<name>.s` | Assembly emitted by rustc | **The generated program crate only.** Code of the runtime and of the standard library is linked from their own objects and is not in this file, except where rustc inlined it. |
| `<name>` | The executable | Statically linked: program, runtime, standard library, C library |
| `manifest.json` | The build record | See below |
| `sourcemap.json` | Regions of the Rust ↔ positions in the `.prio` source | Statements, declarations, functions |
| `rustc-diagnostics.jsonl` | What rustc reported | Unedited, one JSON object per line |

The assembly of the runtime crate is produced when the runtime is compiled and
kept in the toolchain cache; the manifest records its hash. Assembly of the
standard library is not emitted. To see every instruction that runs,
disassemble the executable.

The **manifest** records:

- the entry source name, SHA-256 and size. Package builds record the verified
  lock digest, linked module hashes, package identities, resolved import
  edges and the program source digest;
- the source document's language version and the compiler package version;
- the Rust toolchain actually used: the full version line, release, commit;
- dependencies: the crates linked into the program (`prio-rt`, with the hash
  of its source and its enabled features — none), and the hash of the
  `Cargo.lock` the `prio` toolchain itself was built with;
- the target triple, every compiler flag, and that linking is static;
- the host interface and protocol versions;
- the SHA-256 of each artifact;
- the subagent's contract, the document's schemas, index declarations and
  records, which the host needs at run time.

The manifest contains no timestamps and no absolute paths.

### The build key

A build is identified by its **build key**: a hash over the language version,
the compiler version, the host interface version, the source hash (or the
package program's source closure digest), the source
file's name, the subagent name, the runtime package version and source hash,
the full toolchain version and the flags. The file's name is in it because
the program reports positions by that name and the artifacts are named after it. The same text
under another name is another build. The key is written into the manifest and
compiled into the program.

- `prio build` reuses existing artifacts only if the manifest has the key a
  fresh build would have, every named artifact matches its recorded hash,
  and the executable carries that build key. Otherwise it rebuilds. A failed build leaves no
  executable behind.
- The host refuses to start an executable whose hash is not the manifest's,
  and a program whose compiled-in key is not the manifest's.

So an artifact that runs corresponds to the checked source and to the runtime
and interface it was checked against, as far as its output directory can be
trusted: the key and the hashes are no secrets, and whoever can write to the
directory can put a build there that agrees with them. A program that a
standing grant of the [host configuration](host-configuration.md) reaches is
therefore never reused: `prio run` builds it afresh in a private directory
and runs it from there. Capabilities are **not** part of any of this: they
are evaluated when the run starts, from the grants given to that run,
whatever happened at build time.

## Determinism and reproducibility

These are different properties and are claimed separately.

| Property | Claim | Evidence |
| --- | --- | --- |
| Generated Rust is a pure function of the source, the compiler version and the build key | Yes | `tests/reproducibility.rs` generates twice and compares |
| A build can be repeated from the manifest's inputs | Yes: source, toolchain release, runtime hash and flags are all recorded | the manifest |
| Two builds give bit-identical executables | Observed on one machine with the pinned toolchain; **not claimed in general** | `tests/reproducibility.rs` records the observation; nothing depends on it |
| A run is deterministic | Only as far as its inputs are: the input value, the host's answers, the clock | — |

A program that reads the clock, a database others write to, or GitHub, is not
reproducible from its source alone. Those are inputs from outside.

## What is checked, and by what

Five different things are called "checking". They are not substitutes for
each other.

1. **Prio's static analysis** (`prio check`): syntax, names, the rules of the
   subset, argument counts of library and host calls, contracts and schemas.
   Its diagnostics are P0xxx–P3xxx.
2. **The Rust compiler on the generated code**: type and borrow checking,
   which here guard against defects in Prio's code generator, and flow
   analyses whose findings about the program are mapped back to Prio source
   (P9001–P9004). A rustc *error* on generated code is a defect in Prio and
   is reported as one (P9000), with the compiler's own output kept.
3. **Run-time validation** of what crosses a boundary: the input and output
   schemas of a contract, `prio.check`, the value encoding.
4. **Isolation and capability enforcement** by the host at run time.
5. **Behavioural tests of the translation**: the conformance suite.

What follows from what:

- Rust compiling the generated code says the code is well-formed Rust. It
  does **not** say the translation preserves the program's meaning; only (5)
  speaks to that, and only for what the suite covers.
- Nothing above says the program does what its author intended.
- A program compiling says nothing about what it is allowed to do. Only (4)
  decides that, per run.

**Exact execution** means: for the same input and the same answers from the
host, a program produces the same results, the same failures and the same
sequence of host calls as the specification says. The conformance suite tests
this against expectations derived from the specification and, where Prio
promises Lua's behaviour, against the reference Lua interpreter.

## Verification of the translation

- `tests/conformance/lua`: programs that are also valid Lua 5.4. Each states
  its expected output; the suite runs it through the full pipeline and under
  the reference interpreter (pinned to 5.4.7 by the flake) and requires both
  to print exactly that.
- `tests/conformance/prio`: behaviour that is Prio's own, including every
  deliberate difference from Lua, tested against the specification.
- `tests/diagnostics`: documents that are wrong in known ways, each with the
  complete list of diagnostics it must be reported with: code, line and
  column. Every diagnostic code reproducible from a Prio document has a case.

The reference interpreter is a test oracle. It is an external program the
test suite starts; no part of `prio` contains or calls an interpreter.
The [development guide](development.md#documentation-and-examples) describes
how documentation and runnable examples are checked alongside conformance.

## Text shown to people

Diagnostics quote the source; `prio inspect` and `prio agents` show what
documents say; `prio run` reports what a failed program raised. All of that
is text someone else wrote. Before it is printed, every character that is
not shown as itself is replaced by a visible `\u{..}` escape, and a value is
shown on one line. A document cannot clear the screen, recolour the output,
add a line that reads as the tool's own, reverse the reading order, or carry
text that a program or a model reads and a person does not see.

Which characters are shown as themselves is not a list kept in the code. It
follows from two properties of the Unicode Character Database: a character is
shown when its General_Category is a letter, a mark, a number, punctuation, a
symbol or a space separator, and it is not a Default_Ignorable_Code_Point.
Controls, format characters (every bidirectional control among them),
private-use and unassigned code points, line and paragraph separators,
variation selectors, tag characters and the other characters that are
invisible by default are escaped. The rule is an allow-list: a code point
the database does not describe is escaped too. `cargo xtask unicode` derives
the table in `crates/prio-lang/src/unicode_tables.rs` from the database the
development shell pins, and CI fails when the two differ.

This is exact rather than pretty: a joiner inside an emoji sequence or
between letters of a script that needs one is shown as an escape as well.

The exception is deliberate: what a program prints with `print` is its
output and is passed through unchanged. JSON output (`--json`, the run
report) is escaped by being JSON.

## The host

See [spec/host-interface.md](spec/host-interface.md) for the protocol, the
capability model, isolation and the functions. In short: the program is a
confined child process whose only channel is its standard input and output;
the host owns credentials and connections, checks every request against what
was requested and what was granted, and records external effects before
sending them.

The [persistent index](indexing.md) is a host module over a reserved
PostgreSQL connection. A later host invocation can query the same store.
Acquisition and extraction read source content as data, and checked Prio
declarations are applied explicitly through the host. A stored source or
record can support a subsequent program's decisions without participating
in its compilation or earning a capability grant.
