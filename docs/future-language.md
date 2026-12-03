# The language to come

The first working document format is now labelled 0.0.1. The current format
is 0.0.3, which retains that grammar and semantics. This document says
what Prio is meant to become: for each capability, what it is for, how it
is meant to behave, what it depends on, how it will be accepted, and its
status.

This is a statement of intent. What Prio does is specified in [spec/](spec/)
and tested; nothing described here does anything unless its status says it is
implemented, and then the specification, not this page, says exactly what.
The [documentation map](README.md#current-state) records the current versions
and adopted project milestones.

## Statuses

| Status | Meaning |
| --- | --- |
| **implemented** | In this revision: specified in [spec/](spec/) or the documents it links, and tested |
| **accepted** | Decided and to be built; not built yet |
| **proposed** | A design put forward here and not decided |
| **experimental** | Built behind an explicit opt-in, to learn from; may be withdrawn |
| **unresolved** | A question that has to be answered before the capability can be designed |

A capability moves from proposed to accepted by a decision recorded in
[decisions/](decisions/), and to implemented by the change that builds it,
which also updates [requirements.md](requirements.md) and this page.

## What does not change

Every capability below keeps the invariants of the repository
([AGENTS.md](../AGENTS.md)): one pipeline and no interpreter; nothing executes
while a document is read; a program has no ambient authority; a contract
requests and the host grants; generated code is a pure function of the
checked program; the specification defines the semantics; derived artifacts
are derived; text from outside is data wherever it goes.

The design stance stays: *Lua for humans, Rust for AIs, assembly for
machines* — a small syntax to write in, an explicit form a real compiler
checks, and native code that can be looked at. It is a stance, not a claim
about any other language.

Prio stays local-first. No capability may make parsing, checking, compiling
or running depend on a hosted service. Where a capability uses a remote
service or a model, it does so through a host function that the host may
refuse, and the result is marked as what it is.

## 1. Lua compatibility

### 1.1 The supported Lua subset
**Status: implemented.** A strict subset of Lua 5.4, compiled; every
difference from Lua written down and tested ([spec/script.md](spec/script.md),
`tests/conformance`).

### 1.2 Variadic functions
**Status: proposed.**
- *Purpose:* helpers that forward arguments, and library functions written in
  Prio.
- *Behaviour:* `...` in parameter lists and expressions, `select('#', ...)`,
  `table.pack` with its `n` field, exactly as in Lua 5.4.
- *Depends on:* nothing new; the code generator already carries multiple
  values.
- *Accepted when:* differential programs against the reference interpreter
  cover varargs in calls, returns, table constructors and `select`.

### 1.3 The `utf8` library
**Status: proposed.**
- *Purpose:* text handling that respects characters; strings stay byte
  strings.
- *Behaviour:* Lua 5.4's `utf8` library, unchanged.
- *Accepted when:* differential programs pass, including invalid sequences.

### 1.4 Metatables
**Status: unresolved.**
- *Question:* metatables make the meaning of `t.x`, `a + b` and `#t` depend on
  data at run time. That defeats the static checks that make scripts safe to
  accept from others, and the deterministic semantics Prio defines. Which of
  their uses (records with behaviour, operator overloading, read-only
  tables) are worth a narrower, static form?

### 1.5 `goto`, `<close>` and coroutines
**Status:** `goto` **proposed to stay out**; `<close>` **proposed** as a scoped
release of host handles; coroutines **unresolved** (see 5.3).

### 1.6 Following Lua
**Status: proposed.** The reference is pinned (5.4.7). A move to a later Lua is
a change of the language version, made with the conformance suite run
against both.

## 2. Types and contracts

### 2.1 Schemas at boundaries
**Status: implemented.** Schemas type records, the input and output of a
subagent, and values checked with `prio.check`
([spec/document.md](spec/document.md#schemas)).

### 2.2 Inferred types inside scripts
**Status: proposed.**
- *Purpose:* report at compile time what is now found at run time (calling a
  number, indexing a boolean, arithmetic on a string), and let the code
  generator use unboxed integers and floats where a type is certain.
- *Behaviour:* local inference, no annotations. A program is rejected only
  when an operation is certain to fail; everything else compiles as now.
- *Depends on:* the checked representation (`hir`), which already resolves
  every name.
- *Accepted when:* no program accepted by 0.0.1 is rejected unless it is
  certain to fail, and the conformance suite gives identical output with and
  without specialisation.

### 2.3 Annotations in scripts
**Status: unresolved.** Every script Prio accepts is valid Lua. An annotation
syntax would have to live in comments, or the promise would end. Is the
promise worth more than the syntax?

### 2.4 Typed records in scripts
**Status: proposed.** A value checked against a schema (`prio.check`) is
known to have its fields; field access on it can be checked at compile time,
and a misspelt field becomes a diagnostic.

### 2.5 Parameterised schemas
**Status: proposed.**
- *Purpose:* `Page<T>`, `Result<T>` and other shapes that recur.
- *Behaviour:* parameters on schemas only; scripts stay without generics.
- *Accepted when:* the document grammar, the formatter and `prio.check` handle
  them, with diagnostics for arity and unknown parameters.

### 2.6 Collections
**Status:** lists and records **implemented**; sets **proposed** as a schema
type (`set<string>`) and a library over tables with deterministic order;
immutable values **unresolved**.

### 2.7 Exact numbers and time
**Status: proposed.** A `decimal` library computing exactly on the decimal
strings the host already exchanges for `numeric` columns, and a `time`
library for RFC 3339 timestamps and durations. Neither reads a clock: the
time is an input (`clock.now`).

### 2.8 Memory
**Status:** reference counting, with cycles freed at the end of a run,
**implemented** and documented ([spec/script.md](spec/script.md#memory)).
Collecting cycles during a run is **unresolved**: no workload has needed it.

## 3. Modules, packages and versions

### 3.1 Imports between documents
**Status: accepted.** The document format reserves this. A program is
currently one document.
- *Purpose:* shared schemas, shared functions, libraries written in Prio.
- *Behaviour (proposed):* an `## import name` section naming a namespace, a
  path and a version, pinned by hash in a lockfile. Imported scripts expose
  what they export; nothing is fetched while a document is read or built:
  resolution reads only what the lockfile names, already on disk.
- *Depends on:* module-level linking in the code generator; 3.2.
- *Accepted when:* two documents compile into one executable whose build
  manifest records the hash of each, and a changed import without a changed
  lockfile is an error.

### 3.2 Packages
**Status: proposed.** A directory of documents with a manifest and a lockfile;
`prio build` on a package; no registry in the first form (paths and Git
revisions).

### 3.3 Language versions
**Status:** the version header **implemented**: a toolchain reads exactly the
versions it lists. `prio fmt --upgrade`, rewriting a document to the next
version where the change is mechanical, **proposed**.

### 3.4 Versions of subagents
**Status: proposed.** Comparing two versions of a contract and reporting
breaking changes of input and output schemas, so that a version number can be
checked against what changed.

### 3.5 The host interface version
**Status: implemented.** Recorded in every build and checked before a run.

### 3.6 Prio Native Block Syntax (PNBS)
**Status: accepted direction; grammar proposed.** Replace Markdown-derived
headings and fences with typed, recursively nested blocks, preserving the
one native pipeline and existing declaration identities. See
[decision 0004](decisions/0004-native-block-syntax.md) and the
[fixture corpus](../tests/fixtures/pnbs/README.md). Version activation,
normative grammar, compatibility migration, parser/checker/formatter,
index extraction and source mapping are not implemented. The fixture
revision number is provisional. The [status and migration guide](pnbs.md)
describes the compatibility boundary and links the paired fixtures.

## 4. Errors, state, transactions, recovery and replay

### 4.1 Errors as values
**Status: implemented.** Failed host calls raise records with `kind`,
`message` and `retryable`; `pcall` catches them; cancellation is not an error.

### 4.2 Declared error kinds
**Status:** the `errors` field of a contract and the host's note on an
undeclared kind **implemented**; checking at compile time where a kind is
raised literally **proposed**.

### 4.3 Durable state
**Status: accepted.** Contracts declare `lifecycle: resumable` and the
capabilities that hold `state`; the declaration is checked. A host-provided
store, keyed by the subagent's identity and readable by the next run, is not
built yet.

### 4.4 Transactions and external effects
**Status: implemented.** Database transactions of the `db` module, with retries
on serialization failures, and a host that refuses every external effect
while a transaction is open ([host interface](spec/host-interface.md#databases)).

### 4.5 Idempotent external effects
**Status: implemented.** The ledger of the
[host interface](spec/host-interface.md#github): intended, confirmed, failed,
unknown; a write whose outcome is unknown is never repeated blindly; records
are kept per program and read or settled only with the capability for their
repository.

### 4.6 Recovery
**Status: proposed.**
- *Purpose:* a run that stopped half-way is finished, not redone.
- *Behaviour:* a run records its plan (the effects it intends, under their
  keys) before acting. A later run with the same plan skips what is
  confirmed, reads back what is unknown, and continues.
- *Depends on:* 4.5, and on programs that derive keys from their inputs.
- *Accepted when:* a reconciliation run killed at every step in turn, then
  run again, makes each intended change exactly once.

### 4.7 Replay
**Status: proposed.**
- *Purpose:* debugging and audit: run the same executable again against what
  the host answered last time.
- *Behaviour:* the host records each request and reply of a run; `prio replay`
  feeds the recorded replies to the same executable and fails at the first
  request that differs.
- *Accepted when:* every conformance program replays to identical output and
  identical requests.

## 5. Concurrency, events, scheduling and distribution

### 5.1 One run, one thread
**Status: implemented.** A program runs on one thread and calls the host one
call at a time. Its behaviour depends only on its input and the host's
replies.

### 5.2 Concurrent reads
**Status: proposed.** A batch call (`host.all{…}`) in which the host performs
independent reads concurrently and returns the results in order. The program
stays sequential; only the host waits in parallel.

### 5.3 Coroutines
**Status: unresolved.** Lua's coroutines in compiled code need either stackful
coroutines in the runtime or a transformation of the program. Is there a
workload that needs them, rather than 5.2 or 5.4?

### 5.4 Events and triggers
**Status: proposed.** A contract declares what starts it (`on: schedule`,
`on: index change`, `on: work item`). A host-side dispatcher outside the
program starts runs; the program remains a function from its input to its
output.

### 5.5 Scheduling
**Status: proposed.** The dispatcher of 5.4 on a schedule, with the limits of
each contract, and a record of every run it starts.

### 5.6 Distribution
**Status: unresolved.** Running subagents on other machines depends on Orin
(8.3) and on how capabilities are granted across machines.

## 6. Knowledge

[The Index](spec/index.md) specifies the proposed architecture beyond the
persistent v0.0.3 baseline. Its [roadmap](index-roadmap.md) gives the order
and acceptance evidence for the remaining index work.

### 6.1 Records with identities and references
**Status: implemented.** `namespace/kind/name` identities, references between
records, schemas, and checks ([spec/document.md](spec/document.md#records)).

### 6.2 Kinds of information
**Status: implemented.** The index stores text, structure, observations and
checked declarations with their provenance. Programs own the inferences they
draw from that data ([indexing.md](indexing.md)).

### 6.3 Relationships
**Status: proposed.** [The Index](spec/index.md#relationships) models
extractor and declaration relationships as first-class typed assertions and
specifies traversal. New schema-level relationship syntax is independent work.

### 6.4 Time and evidence
**Status: proposed.** Every observation already carries retrieval time.
[Revision and provenance queries](spec/index.md#native-query-interface)
retrieve retained index evidence. Validity periods and queries about truth
or knowledge at a wall-clock time need a separate contract.

### 6.5 Full-text retrieval
**Status: implemented.** `index.search` returns bounded, ranked results from
PostgreSQL full-text search over current indexed text
([host interface](spec/host-interface.md#the-index)).

### 6.6 Semantic retrieval
**Status: proposed, as experimental when built.** Similarity search over
embeddings, through a host function and a local model, never required, and
always marked as inferred rather than found.

## 7. Extraction and code analysis

### 7.1 The supported extractors
**Status: implemented.** `text`, `markdown`, `structured`, `rust` and `prio`,
each bounded in time and memory by the size of its input
([indexing.md](indexing.md#extractors)).

### 7.2 More languages
**Status: proposed.** Token-level scanners like the `rust` extractor for
TypeScript, Python, Nix, shell and Lua: the items a file declares, with their
lines, without executing or fully parsing anything.

### 7.3 Cross-references
**Status: proposed.** [Index relationships](spec/index.md#relationships)
preserve the original reference and distinguish missing, unique and ambiguous
targets. Symbol resolution depends on what the extractor can establish.

### 7.4 Deeper code analysis
**Status: proposed.** Types and call graphs from established local tools the
host runs in a sandbox (language servers, compilers), recorded as structure
with the tool's name and version.

### 7.5 Binary documents
**Status: unresolved.** PDF and office formats need converters, which are
large and have a history of vulnerabilities. They would run sandboxed in the
host. Is the value worth the surface?

## 8. Subagents and Orin

### 8.1 Contracts
**Status: implemented.** Identity, version, purpose, entry, schemas,
dependencies, capabilities, state, lifecycle, errors, cancellation and limits
([spec/document.md](spec/document.md#subagent-contracts)).

### 8.2 Discovery
**Status: implemented** locally: `prio agents` reads contracts without
running anything, and `agent.discover` goes through an adapter
([orin.md](orin.md)).

### 8.3 Live integration with Orin
**Status: accepted; blocked.** Discovery and invocation through Orin's own
interface. There was no Orin interface to integrate with; the adapter
contract and its fixtures exist, and a mock is not evidence that the
integration works.

### 8.4 Communication between subagents
**Status:** `agent.invoke` is **implemented** through the recorded fixture
adapter, with validation when the callee's schemas are provided. Live
communication depends on 8.3.

### 8.5 Delegation
**Status: proposed.** A subagent hands another a subset of its own grants,
never more, and the host records the chain. Delegation of what one does not
hold is refused at the host.

### 8.6 Memory
**Status: proposed.** A subagent's memory as records in a namespace it owns in
the index, written with a capability of its own, read by its later runs and,
when granted, by others.

## 9. Connectors

### 9.1 Databases
**Status:** PostgreSQL **implemented** without TLS through the `db` module of
the [host interface](spec/host-interface.md#databases). An embedded
SQLite store for single-user installations, behind the same `db` namespace,
**proposed**.

### 9.2 Files
**Status:** reading through index declarations and writing through `out.write`
**implemented**; direct reads within a granted directory (`fs.read`)
**proposed**.

### 9.3 GitHub
**Status:** GitHub **implemented**: the `github` module of the
[host interface](spec/host-interface.md#github), tested against a scripted
transport. Other forges **proposed** behind the same functions.

### 9.4 Network
**Status: proposed.** `http.get` and `http.post` with a capability naming the
host (`net:<host>`), through the host, which applies its own allow-list.
Never raw sockets.

### 9.5 Tools
**Status: proposed.** `tool.run` with a capability naming the tool, arguments
as a list and no shell, run by the host in a sandbox with its own limits.

### 9.6 Models
**Status: proposed.** `model.complete` and `model.embed` through a provider the
host configures, local by default, with a capability naming the model, and
the output marked as generated.

## 10. Native code, targets and verification

### 10.1 Linux executables
**Status: implemented** for x86-64: static, position-independent executables
with their assembly and manifest. Other architectures: **proposed** (the
package builds for aarch64; programs are not verified there).

### 10.2 Cross-compilation
**Status: proposed.** Building for another target than the host's, with the
target in the build manifest.

### 10.3 A dedicated operating-system target
**Status: proposed.** An operating-system image in which subagents are the
units that run, with their contracts as the units' declarations and the
host's limits as the system's. Depends on the platform the image belongs to.

### 10.4 Optimisation
**Status: proposed.** Unboxed numbers and direct calls where 2.2 proves types,
measured against the conformance suite for identical behaviour.

### 10.5 Debugging
**Status:** source maps from generated Rust to `.prio` lines **implemented**;
`prio debug` with debug information mapped to `.prio` lines **proposed**.

### 10.6 Reproducible builds
**Status:** generated Rust as a pure function of its inputs **implemented** and
tested; bit-for-bit identical executables **unresolved**: not claimed until a
test verifies it across machines.

### 10.7 Verifying the translation
**Status: proposed.** Generated Lua programs, run under the reference
interpreter and through the pipeline, compared at scale; and a system-call
filter for the sandbox.

## 11. Library, tools, editors and distribution

### 11.1 The standard library
**Status:** the current library is **implemented**. Additions are proposed in 1.3, 2.7
and 6.6.

### 11.2 The command line
**Status:** `check`, `fmt`, `inspect`, `agents`, `build` and `run`
**implemented**; `index`, `test`, `replay` and `new` **proposed**.

### 11.3 Interactive use
**Status: unresolved.** A read–eval–print loop implies an interpreter, which
invariant 1 rules out. A loop that compiles each input is possible and slow;
`prio watch`, which rebuilds and reruns on change, is **proposed** instead.

### 11.4 Editors
**Status: proposed.** A language server on the checker and the formatter:
diagnostics, formatting, outline and inspection, without running anything.

### 11.5 Distribution
**Status:** a Nix package of the toolchain **implemented**; release archives
with the pinned compiler, and signed releases, **proposed**.

## Choosing a representation

The TrioSeed direction is to use Prio as a canonical representation for
structured knowledge, index declarations and supported executable contracts.
Use checked records and schemas when stable identities and validation matter.
Use Prio scripts for logic that fits the supported Lua subset and the current
host API. A checked contract can express requirements for a workflow even
when scheduling, event dispatch or general delegation still needs an external
system.

Keep external formats when an existing system owns their contract. Markdown
remains suitable for prose and reference pages. The host configuration is
TOML owned by the operator. PostgreSQL accepts SQL, and integration fixtures
and tool APIs use their defined formats. Prio can index supported external
sources and parse supported JSON, TOML and YAML values as data. These paths
preserve the source format. See [structured text](spec/host-interface.md#structured-text)
and [extractors](indexing.md#extractors).

Keep implementation code in the language and environment its boundary
requires, such as Rust for new host integrations. A Prio script can call an
implemented host function with the appropriate grant. Arbitrary external
code execution, package imports and native orchestration still depend on the
capabilities described above. Generate an external representation from Prio
when the supported encoders and host calls can produce the required format
and the consuming tool can validate it.

## Order of work

| Revision | Content |
| --- | --- |
| Milestone v0.0.3 and document formats 0.0.3 and 0.0.1 | The working language, including the persistent index and source scans |
| Next proposed work | Recovery (4.6), events (5.4), more extractors (7.2), `prio index` and `prio test`. PNBS has its own activation and migration work (3.6). |
| Later proposed work | Imports and packages (3.1, 3.2), varargs and `utf8` (1.2, 1.3), exact numbers and time (2.7), inferred types (2.2), the language server (11.4), replay (4.7) |
| Stable format | A stable document format and host interface with a compatibility promise. Live Orin integration (8.3, 8.4) depends on a peer interface. |

The order is a proposal. It changes with what the workloads need, and each
step is accepted the same way: specified, tested, and recorded.

## Open questions

The capabilities marked unresolved, gathered:

1. Which uses of metatables deserve a static form (1.4)?
2. Is the promise that every script is valid Lua worth more than annotation
   syntax (2.3)?
3. Should values be immutable by default anywhere (2.6)?
4. Does any workload need cycle collection during a run (2.8)?
5. Coroutines, or batch calls and events instead (5.3)?
6. How are capabilities granted across machines (5.6)?
7. Is the value of binary documents worth the converters' surface (7.5)?
8. Can executables be made bit-for-bit reproducible across machines, and how
   would that be verified (10.6)?
9. Is an interactive loop that compiles every input worth having (11.3)?
