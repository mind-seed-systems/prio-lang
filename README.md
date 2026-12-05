# Prio

Prio is a language for structured knowledge, persistent indexing and native
programs. A `.prio` file is a plain document that can
hold three things side by side:

- **knowledge**: records with stable identities, optionally checked against
  schemas;
- **declarations**: what to index, and the contract of a subagent (its
  purpose, input and output, the capabilities it asks for);
- **scripts**: executable sections written in a documented subset of Lua.

A document that holds only knowledge and declarations is data. It is parsed,
checked, formatted and indexed without running anything.

A document with scripts is a program. Every program that runs has been through
the same pipeline:

```text
.prio source → parse and check → checked representation → generated Rust
             → pinned stock rustc → native executable + assembly
```

The generated Rust and the assembly are kept beside the executable, with a
manifest that records what they were built from. There is no interpreter and
no fallback to one.

**[v0.0.3 — The Index](docs/indexing.md)** is the latest project milestone.
The experimental compiler package is `0.3.0`. Use `prio: 0.0.3` in new
single-document programs and `prio: 0.0.4` for [locked local function imports](docs/spec/packages.md).
The compiler also reads `prio: 0.0.1` and the earlier short headers.
The [documentation map](docs/README.md#current-state) identifies the compiler,
host, storage and milestone versions and the status of native block syntax.

## The idea

The name hints at a trio, and the trio is the design:

> Lua for humans, Rust for AIs, assembly for machines.

- *Lua* gives a small, approachable syntax to write in.
- *Rust* is the form the program takes on the way to the machine: explicit,
  checkable by a real compiler, and readable by people and models.
- *Assembly* is what actually runs, and it is there to be looked at.

This is a design stance, not a benchmark result or a claim about any other
language.

Prio is local-first. Parsing, checking, compiling and running need no network
and no hosted service: a pinned Rust compiler, a linker and, for running, a
sandbox are enough.

## A program

````prio example=examples/greeting.prio
# Greeting

prio: 0.0.3
namespace: example.greeting

## schema Request
name: string
times: integer?

## subagent greet
version: 0.1.0
purpose: Greet someone a number of times
entry: main
input: Request

## script main
```lua
function main(input)
  for i = 1, input.times or 1 do
    print(string.format("%d: Hello, %s", i, input.name))
  end
  return { greeted = input.name }
end
```
````

```console
$ prio run examples/greeting.prio --input '{"name": "Ada", "times": 2}'
1: Hello, Ada
2: Hello, Ada
```

`prio build` leaves this beside the source:

```text
prio-out/greeting/
  greeting.rs              the generated Rust
  greeting.s               assembly of the generated program crate
  greeting                 the native executable (statically linked)
  manifest.json            what the build was made from
  sourcemap.json           generated Rust ↔ Prio source
  rustc-diagnostics.jsonl  the Rust compiler's own output, unedited
```

## How a program runs

A compiled program computes and nothing else. Whatever touches the world — a
database, a file, GitHub, the clock, even its own output — it asks the **host**
to do, over a line-based protocol on its standard input and output.

The host starts the program in an empty, read-only sandbox without network,
holds every credential, and decides per call whether the program may do what
it asks. A subagent's contract *requests* capabilities; the host *grants*
them. Declaring something does not obtain it.

## Quick start

The [getting-started tutorial](docs/getting-started.md) checks a knowledge
document, discovers a subagent, then builds and runs a greeting in the
default Linux sandbox. It needs no credentials, database or host grants.

## Examples

The [example corpus](examples/README.md) contains structured knowledge,
index declarations, offline programs with expected results, and scoped host
integration examples across several domains. The [persistent index example](examples/README.md#persistent-index)
uses separate `prio run` invocations to populate, query and rebuild a local
PostgreSQL index.

## Installing

```console
$ nix profile install github:trioseed/prio-lang
$ prio version
```

installs `prio` together with what it needs at run time on its own search
path: the pinned rustc, a C compiler and a static C library, bubblewrap,
`prlimit` and PostgreSQL. From a checkout, `nix build .#prio` builds the same
package. Compiled runtimes are cached in `$XDG_CACHE_HOME/prio` (or
`~/.cache/prio`); `PRIO_CACHE_DIR` names another directory.

## What is implemented

| Area | State in this revision |
| --- | --- |
| Document format: sections, values, schemas, typed records | Implemented |
| Lua-based scripting subset, checked statically | Implemented |
| Rust generation, pinned-rustc compilation, assembly, build manifest | Implemented |
| Rust compiler findings mapped back to Prio source | Implemented |
| Host protocol, capability checks, sandbox, limits, cancellation | Implemented |
| Conformance suite, compared with reference Lua 5.4 | Implemented |
| Canonical formatter (`prio fmt`), `prio inspect`, subagent discovery (`prio agents`) | Implemented |
| PostgreSQL access through the host, migrations | Implemented, with verified TLS for configured TCP connections |
| [Persistent index](docs/indexing.md) | PostgreSQL storage across runs, filesystem, GitHub and pinned local Git acquisition, checked declarations, ranked full-text search and rebuild |
| [GitHub](docs/spec/host-interface.md#github) | Paginated reads and ledger-backed writes. Repository tests use scripted responses |
| Reconciliation of an owner's repositories, written in Prio ([docs/reconciliation.md](docs/reconciliation.md)) | Implemented and tested against a synthetic organisation |
| [Subagent adapters](docs/orin.md) | Discovery and invocation with recorded fixtures. Live Orin integration is pending an authoritative interface |

[docs/requirements.md](docs/requirements.md) maps every requirement to the
evidence for it and is kept current.

## Documentation

Start at the [documentation map](docs/README.md) for tutorials, language and
host references, operational guides, contributor workflows and roadmap.

## Inspiration

The document format grew out of
[Markdown-KV](https://github.com/NewSwell/markdown-kv): headings that introduce
records and `key: value` lines under them. Markdown-KV is a representation;
Prio adds its own grammar for values, identities, schemas, declarations and
scripts, and none of Markdown-KV's code.

The idea of one direct language for expressing knowledge, tasks and
interaction with a system owes something to HolyC and TempleOS.

## Licence

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. Third-party material is listed in [NOTICE.md](NOTICE.md).

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
