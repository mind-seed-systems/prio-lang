# 0004 — Prio Native Block Syntax

Status: accepted direction; grammar details proposed. Date: 2026-11-30.

## Context

Prio 0.1 uses Markdown-derived headings and fences as its document surface.
Its sections are flat even though values can contain nested lists and
records. A language for structured knowledge, source artifacts, and
subagent contracts needs explicit content types and recursive containment
without requiring a Markdown parser or guessing the language of a payload.

## Decision

Establish Prio Native Block Syntax (PNBS) as the direction of a future
document format:

- A typed root document and explicitly opened and closed blocks, with
  nestable organizational groups. Structural indentation is cosmetic.
- Preserve the semantic roles of record, schema, index, subagent and script,
  including the existing declaration identity model. Moving a declaration
  between groups does not implicitly rename it.
- Explicit inert text and source payload types: txt, lua, rust, asm, sql,
  json, html and prio. Preserve payload whitespace and specify
  collision-safe terminators. Define extension registration before accepting
  additional kinds.
- Only a valid script's Lua payload can enter the existing native compiler
  pipeline. All reading operations remain non-executing; host authority and
  the decisions in [0001](0001-one-native-pipeline.md) and
  [0003](0003-host-boundary.md) are unchanged.
- Gate incompatible document syntax by version and provide a deterministic
  migration preserving existing semantic content.

The `@kind` / `@end kind` spelling is the accepted design direction.
Exact grammar, payload representations, compatibility version, placement
rules, diagnostic codes and limits must be specified and tested before
activation. The fixture corpus supplies concrete proposed examples and
expected outcomes, not an implemented grammar.

## Consequences

The document frontend will need a recursive structural representation,
raw payload boundaries, version dispatch and source spans. Checking,
formatting, inspection, indexing, compilation and migration must agree on
the same semantics. Bound nesting and input resource consumption; never
interpret an unknown version on a best-effort basis.

Prio 0.1 remains normative in [the document specification](../spec/document.md).
The [fixture corpus](../../tests/fixtures/pnbs/README.md) is isolated from
runnable examples. No parser, compiler, host or version change is made by
recording this decision.
