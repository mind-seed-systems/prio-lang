# Prio Native Block Syntax (PNBS) fixtures

Fixture-first design for a future document grammar; see
[decision 0004](../../../docs/decisions/0004-native-block-syntax.md).
The current compiler does not accept these documents. This is not a
normative language specification or evidence of implemented PNBS support.

## Corpus

The source files end in `.prio.fixture` deliberately: existing
formatting tests discover all `.prio` files in `tests/`. These fixtures
must not enter that discovery until the version-aware parser exists.

- `valid/`: nested knowledge and typed payloads, a compiled Lua program
  with document-order scripts, inert source languages, delimiter collisions
  and exact payloads, indexing declarations, and migration.
- `invalid/`: structural errors, duplicate identities and fields, unsupported
  versions and types, illegal placement, and script cardinality.
- `legacy/`: a source in format 0.0.1 with its original short header,
  paired with a proposed migration target.

All documents and inputs are synthetic. None need grants or network access.

## Proposed conventions exercised by the corpus

- A single `@document "Title"` encloses header fields and a tree. Structural
  blocks open with `@kind [name]` and close with `@end kind`; indentation
  of structural lines is cosmetic. Record schema annotations keep `: Schema`.
  Groups may contain groups, declarations and named raw content. Section
  identities are namespace/kind/name as in 0.0.1, not derived from group paths.
  Sections cannot contain other sections. The exact placement matrix will
  be formalized before implementation.
- Existing inline field syntax, references, schema types, and contract
  meanings are retained. For these fixtures, a named raw child of a record
  supplies a string-valued field and preserves content-kind metadata.
  Duplicate names with ordinary fields are errors. Content labels alone
  do not imply parsing of JSON, SQL, HTML or any other embedded language.
- Raw payload blocks open with `@kind [name]` or
  `@kind [name] until LABEL`; for the latter, LABEL is one nonempty ASCII
  identifier ([A-Za-z_][A-Za-z0-9_]*). The corresponding closing line is
  `@end kind` or `@end kind LABEL`. Match the full line after stripping
  horizontal whitespace at both ends; in raw mode all other lines are
  opaque, even lines that look like structural declarations. No escaping,
  dedenting or interpolation inside payloads. An immediate closer yields
  empty text. Every payload line includes its LF, including the final one
  before the closing line; CRLF normalization follows 0.0.1. A custom label
  can avoid a collision with any candidate closing line in the payload.
  Migration of old fenced field strings must account for the difference
  in terminal-newline semantics, not silently change their values. That
  migration representation is an open specification question.
- A script contains exactly one anonymous Lua payload, and only that payload
  enters the existing Lua compilation pipeline. Other content is inert,
  even syntactically valid Lua or Prio. No reading operation executes code.
- Unknown block kinds fail unless explicitly supported by the version or
  a specified extension policy; do not infer semantics from an unknown tag.
- Version 0.0.2 in these files denotes the proposed PNBS target.

## Expectations

`cases.json` is a machine-readable fixture manifest. Paths are relative to
this directory. For valid inputs:

- `blocks` is the proposed ordered preorder traversal, with fixture-local
  paths in kind:name notation. These paths are not stable record identities.
- `identities` contains declaration identities in document order.
- `fields` records selected expected checked fields; `ref` gives the
  expected resolved reference identity. Payload contents and labels remain
  separate from these field assertions.
- `payloads` gives exact normalized source text, with 1-based inclusive
  start and exclusive end line numbers. Empty payloads have equal bounds.
- `script_order` lists the only scripts eligible for compilation, in
  source order. `build_eligible` describes this fixture's program status,
  not a grant, a run, or an observed build result.
- `migration_from` pairs a legacy input with its intended PNBS representation;
  compare declarations, reference resolution and Lua semantics after migration,
  allowing only specified representation changes.

For invalid inputs, `primary_diagnostic` records a proposed semantic
category and 1-based character position. These categories are not assigned
Prio diagnostic codes; exact code mapping and additional diagnostics
belong to the implementation and normative specification. The first
meaningful error must be reported and compilation refused.

The corpus integrity test verifies fixture discovery, manifest shape and
payload bytes/locations, not PNBS parsing. Future parser/checker/formatter
acceptance tests must compare actual results to these expectations, test
limits and adversarial inputs, and promote version support explicitly.
