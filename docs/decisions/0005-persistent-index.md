# 0005 — The host owns the persistent index

Status: accepted. Date: 2026-12-02.

## Context

Prio needs queries over source content and checked declarations that survive
separate runs. Local and GitHub sources can change during acquisition, and
the part the host can read can change between scans. Queries need to show the
difference between confirmed deletion and evidence the host could no longer
verify. The index must uphold [the host boundary](0003-host-boundary.md)
and the single [native pipeline](0001-one-native-pipeline.md).

## Decision

- Use a host-owned PostgreSQL connection and a separate `prio_index`
  migration set. Only the index host API uses the reserved connection.
  PostgreSQL roles enforce isolation from guest SQL connections to the same
  database.
- Identify a source by namespace and declaration name, with one declaring
  document. Track the configuration and coverage of each attempt. Identify
  documents by source and relative path, including repository identity for
  GitHub. Resolve each GitHub repository to one immutable commit before
  acquiring its file content.
- Record scan attempts durably and publish content, observations, derived
  data and terminal results in one transaction. Serialize mutations to a
  source against scans and rebuilds. Confirm deletions only within comparable
  verified coverage. Expose stale content through explicit reads and use
  current content for search and element queries.
- Store text, extracts, work observations and applied declarations with
  their respective provenance. Use the supported checker for Prio
  extraction. Apply only the calling document's checked declarations, with
  atomic ownership checks and removal of its old declarations.
- Keep stored text as the input for rebuilds. Store the extractor version
  and outcome alongside derived structure. Use bounded PostgreSQL full-text
  search over current text with deterministic tie ordering.

## Consequences

The PostgreSQL store and its migration history can be reused by later host
runs. A source outage or an interrupted scan leaves earlier content with
observable freshness and scan evidence. Rebuilding can restore derived
state without source access. PNBS support depends on its own frontend work
under [decision 0004](0004-native-block-syntax.md). Semantic retrieval,
events and general replay follow the [roadmap](../future-language.md).
