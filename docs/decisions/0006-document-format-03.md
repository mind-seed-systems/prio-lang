# 0006 — Make 0.3 the current document format

Status: accepted. Date: 2026-12-02. The labels were updated in [0007](0007-three-part-version-labels.md).

## Decision

Compiler package 0.3.0 uses `prio: 0.3` for new heading-based documents and
continues to accept `prio: 0.1`. Both versions have the same grammar,
declaration identities and scripting semantics. A document retains its
declared version in formatting, inspection, build manifests and indexing.
Only the two specified header versions are accepted.

[Decision 0004](0004-native-block-syntax.md) continues to govern PNBS. Its
proposed fixture version `0.2` remains unsupported for runnable documents.

## Consequences

Existing sources require no migration. Changing only a supported 0.1 header
to 0.3 preserves meaning and changes the document hash and build identity.
The checker and native execution pipeline are shared across both versions.
The `prio` extractor version advances so the existing scan and rebuild
paths revisit extracts created by a toolchain that could not read 0.3.
