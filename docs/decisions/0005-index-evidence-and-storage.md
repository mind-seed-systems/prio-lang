# 0005 — Keep index evidence and relationships in PostgreSQL

Status: proposed. Date: 2026-12-02.

## Context

The persistent index shipped in milestone v0.0.3. Its store holds current
path-based state and retained text. Stable lookup, history and relationship
traversal require identities and evidence that survive source changes.
The [host boundary](0003-host-boundary.md) puts all acquisition, SQL and
capability checks in the trusted host.

## Proposed decision

- Extend the existing host-owned PostgreSQL store and migration set. Local
  and shared uses have the same relational model.
- Give each index a durable UUID. Distinguish resource identity, scoped
  locator, observed provider version, payload digest and content revision.
  Require coverage to prove absence and connector evidence to prove moves.
- Store revision-bound evidence, first-class typed relationships and
  independent assertions. Current views are derived projections over the
  retained record. Rebuilds can reconstruct those views with no source read.
- Publish changes in one transaction. Use short snapshots and view-bound
  keyset cursors. Reject continuations when the view or authority changes.
- Scope all reads and writes at the host. Require authenticated transport
  for shared operation and qualify cross-index references independently of
  connection configuration. Defer federation.

## Consequences

The [Index specification](../spec/index.md) defines behavior and the
[PostgreSQL model](../spec/index-postgresql.md) defines storage, migration and
operations. The [roadmap](../index-roadmap.md) defines what qualifies each
phase. An existing database can supply only the history and acquisition
evidence that it retained. A fresh scan acquires evidence under its own
scope and time.

A graph store would separate edge publication and recovery from the
evidence that supports it. A generic document store would make identity
and provenance constraints application conventions. PostgreSQL adjacency
rows and typed keys keep both in the same transaction. Holding open
snapshots across guest calls would bind retention and connection use to
guest lifetimes. Restartable view-bound cursors keep the query contract
deterministic with bounded host resources.
