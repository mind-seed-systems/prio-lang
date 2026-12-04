# Documentation

## Learn Prio

- [Getting started](getting-started.md) checks a knowledge document and runs a native program.
- [Example corpus](../examples/README.md) progresses from records and scripting to host integrations.
- [Persistent index walkthroughs](indexing.md) cover local files and a scripted GitHub fixture.

## Reference and architecture

- [Document format](spec/document.md) and [scripting language](spec/script.md) define the supported syntax and semantics.
- [TextMate grammar](../syntaxes/prio.tmLanguage.json) provides scope `source.prio` for the supported `.prio` formats. It embeds `source.lua` in script fences and treats fenced field values as literal text. [Issue #30](https://github.com/trioseed/prio-lang/issues/30) tracks GitHub Linguist adoption.
- [Command-line reference](cli.md) covers commands, options, output and exit statuses.
- [Local packages](spec/packages.md) defines locked native function imports.
- [Diagnostics](diagnostics.md) lists compiler codes and index runtime errors.
- [Architecture](architecture.md) explains the compilation pipeline, artifacts, host boundary and verification.
- [Host interface](spec/host-interface.md) specifies the wire protocol, values, function contracts and capability checks.

## Operate and integrate

- [Host configuration](host-configuration.md) covers PostgreSQL connections and standing grants.
- [Indexing](indexing.md) explains acquisition, storage, freshness and retrieval across runs.
- [Native project catalogue](spec/project-catalogue.md) defines checked declarations, advisory placement and scoped retained reads.
- [GitHub access](spec/host-interface.md#access) covers the host transport and effect ledger. [Reconciliation](reconciliation.md) shows a workload written in Prio.
- [Subagent adapters](orin.md) describes discovery, invocation and the status of Orin integration.
- [Public and private data](data-handling.md) covers publication checks and index visibility.

## Develop and extend

- [Development](development.md) covers the pinned environment, tests and pull-request workflow.
- [Repository instructions](../AGENTS.md) record the invariants and contributor responsibilities.
- [Requirements and evidence](requirements.md) connects implementation claims to tests and observations.
- [Dependencies and licences](dependencies.md) records third-party packages.

## Current state

These identifiers describe independently versioned parts of Prio.

| Part | Version or status |
| --- | --- |
| Compiler package | `0.3.0` in the [workspace manifest](../Cargo.toml). |
| Supported document formats | `0.0.4` for local function imports, and `0.0.3` and `0.0.1` with their short aliases. See the [document reference](spec/document.md). |
| Prio Native Block Syntax (PNBS) | `0.0.2` is the proposed fixture target. See the [status and migration guide](pnbs.md). |
| Host interface and wire protocol | Interface `0.0.5`, wire protocol `1`. See the [host specification](spec/host-interface.md). |
| Persistent index schema | Migration `10` in the [index migration source](../crates/prio-host/src/index/schema.rs). |
| Project milestones | **v0.0.2 — PNBS** established the design and fixture baseline in [PR #21](https://github.com/trioseed/prio-lang/pull/21). **v0.0.3 — The Index** added the persistent store in [PR #22](https://github.com/trioseed/prio-lang/pull/22). These names identify work adopted on `main`. Distribution is tracked separately through [GitHub Releases](https://github.com/trioseed/prio-lang/releases). |

The [roadmap](future-language.md) records future work and its status.
[Decision records](decisions/) preserve the reasoning and status at the time
of each decision. The specifications define current semantics. Report a
disagreement between a specification and the implementation as a defect
with an example and its observed behavior.
