# Prio Native Block Syntax status and migration

The compiler reads [document formats 0.3 and 0.1](spec/document.md).
Use `prio: 0.3` with the title, header, section headings and Lua script
fences for new runnable documents. Existing `prio: 0.1` files still work.

[Decision 0004](decisions/0004-native-block-syntax.md) accepted the direction
for Prio Native Block Syntax (PNBS). [PR #21](https://github.com/trioseed/prio-lang/pull/21)
added the proposed `0.2` fixture target. The fixtures describe expected
structure and behavior. The remaining grammar, activation, frontend and
migration work is tracked in [Issue #20](https://github.com/trioseed/prio-lang/issues/20).

| Concern | Supported 0.3 and 0.1 | PNBS design fixtures |
| --- | --- | --- |
| Document structure | Title and flat sections with typed values | Explicit root, section boundaries and nestable groups |
| Declaration identity | `namespace/kind/name` | Same identity independent of group placement |
| Text and embedded content | Fenced field strings and Lua in script sections | Typed raw payload blocks with explicit boundaries |
| Execution | Lua in script sections enters the native pipeline | A script's Lua payload is intended to enter the same pipeline. Other payloads remain inert. |

Use the [fixture README](../tests/fixtures/pnbs/README.md) to interpret the
expected structure and diagnostics. The
[legacy source](../tests/fixtures/pnbs/legacy/migration-source.prio.fixture)
and [proposed migration target](../tests/fixtures/pnbs/valid/migration-target.prio.fixture)
show an intended representation change. Migration must preserve declaration
identities, reference resolution and Lua semantics. The representation of
0.1 fenced field strings without a terminal newline is still an open
design question.

There is no executable PNBS migration command. Use the supported
heading-based format for runnable documents and treat `.prio.fixture` files
as specification inputs.
The fixture-integrity test checks the manifest and payload spans. Parser
acceptance, formatting and semantic round-trip verification belong to the
implementation work.
