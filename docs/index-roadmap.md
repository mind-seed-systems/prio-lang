# The Index implementation roadmap

The [Index specification](spec/index.md) and
[PostgreSQL model](spec/index-postgresql.md) define the proposed target.
The persistent baseline is implemented in
[PR #22](https://github.com/trioseed/prio-lang/pull/22) and documented in
[Indexing](indexing.md). The phases below extend that baseline. Implementation
and migrations belong to separately scoped work.

## Order and acceptance

| Phase | Dependencies | Acceptance evidence |
| --- | --- | --- |
| 1. Identity, retained evidence and migration | Existing host store and migration ledger | Fresh and step-1 stores produce equivalent legacy reads for retained data. Repeated backfill preserves IDs and checksums. A → B → A yields three revisions, with one new acquisition per read. An authorized query retrieves retained text with its source offline. A mixed-version writer is refused. |
| 2. Bounded reconciliation and publication | Phase 1, existing filesystem and GitHub acquisition | Crash or cancel at every persistence boundary. A reader sees one complete publication and a retry observes a previously committed request result. Ambiguous moves, copies and replaced roots preserve identity and comparable-coverage deletion rules. Two sources can acquire independently. Same-source acquisitions cannot publish out of order. |
| 3. Scoped native queries and first-class edges | Phases 1–2 and reviewed access policy. Phase 1 includes the edge schema and evidence | Every native call crosses the checked host table and denies absent grants. Exact lookups, structured filtering, resolution, history and both graph directions return the specified authorized, ordered results. Equal-rank and cyclic fixtures paginate consistently. A relevant view or policy change invalidates a cursor. Changes confined to hidden scopes do not. |
| 4. Watch, schedule, re-extract and retain | Phases 1–3 and operator policy | Demonstrate convergence to full reconciliation after dropping, scrambling and duplicating event hints. Exercise changes arriving during a scan, restart with pending work, and worker grant revocation. Exercise retention with pinned, shared and cyclic evidence, and reproduce the authorized view offline. |
| 5. Shared access and operational qualification | Phases 1–4, authenticated PostgreSQL transport and reviewed roles | Two trusted hosts use the same persistent index through an authenticated connection. An untrusted server or hostname fails. Application SQL roles cannot inspect index data. A backup restore retains identity, data and policy and invalidates pre-restore cursors. Record measured query, storage and recovery results. |
| 6. Self-indexing and provider acceptance | Phases 1–5, approved public source and declared budgets | Index the public Prio tree with ordinary declarations and retrieve each content class by ID, type and provenance after taking the source offline. Separately exercise an authorized GitHub acquisition and report its real coverage. Existing transport fixtures remain regression evidence. |

The initial relationship model is part of the store design from Phase 1.
Phase 3 exposes the query surface. PNBS support depends on version-gated
frontend qualification in [issue #20](https://github.com/trioseed/prio-lang/issues/20).
No phase requires PNBS. Federation and similarity retrieval have separate
design, authority and acceptance work.

## Implementation evidence to date

The retained ledger, bounded staged reconciliation, durable workers,
scoped native reads and independently authorized catalogue publishers are implemented.
The original Index API remains available in local compatibility mode.

| Phase | Current boundary |
| --- | --- |
| 1 | PostgreSQL retains instance and resource identity, supported occupancy, verified revision and acquisition evidence, and normalized Markdown assertions. The resumable step-1 import preserves the evidence it can recover. |
| 2 | Bounded session staging keeps acquisition outside the publication transaction. Request replay, session loss, prior-view visibility and revocation are exercised at controlled boundaries. |
| 3 | Scoped exact, structured and full-text results, declaration resolution, history, provenance and status use signed continuations. Large payload parts preserve a pinned revision and return exact bounded UTF-8 bytes. Entity traversal covers Markdown, checked typed references and containment. Explicit additional sources are authorized before graph resolution. |
| 4 | Durable worker grants, coalesced hints, filesystem subscriptions and scheduled sweeps share the staged pipeline. Operators can version policy, pin evidence, expire eligible payloads and replay retained extraction and search projections. Source-level notifications and explicitly qualified re-extraction bound the work. |
| 5 | Shared role and TLS checks exercise pinned scoped readers, hidden-scope cursor isolation and guest SQL denial. The retained store supports dump, restore and operator epoch rotation. An opt-in qualification measures independent staged workers and backup/restore at a recorded synthetic workload and verifies the recovered authorized view. Deployment budgets and recovery objectives are chosen for the target installation. |
| 6 | The opt-in local suite indexes an archived public revision and reads retained examples offline. Live provider qualification is separate from scripted fixtures. |

See the [requirements evidence](requirements.md) and [operating guide](indexing.md)
for current entry points and test boundaries.

## Test strategy

Use synthetic trees, scripted providers, disposable PostgreSQL 17 instances
and sandboxed compiled Prio programs. Derive assertions from the
[specification](spec/index.md). Preserve the differential Lua suite for
behavior Prio shares with Lua. Use Prio conformance programs for native
query behavior and diagnostics cases for new documented static diagnostics.

| Boundary | Cases and oracle |
| --- | --- |
| Scanner and extractors | Globs, non-UTF-8 names, symlinks, root churn, large files, malformed text, JSON/YAML/TOML bounds, macro and comment handling, PNBS and unknown versions as inert text. Compare normalized records and coverage with fixtures and rerun in a different worker order. |
| Identity and provenance | Changed file, identical revisit, A → B → A, multiple copies, hard links, proven and ambiguous moves, locator reuse after deletion, root and provider replacement. Verify byte ranges and the relationship between the provider version, payload hash and acquisition time. |
| Deletion and freshness | Partial source, runtime denial, filtered scan, unreadable content, unsupported content, complete absence, reconnect and source removal. Only comparable complete absence yields a tombstone. Verify the default and explicit stale read paths. |
| Transactions and concurrency | Observe from a separate session before and after commit. Kill a worker during staging and during an open transaction. Drop its connection immediately after a committed publication. Verify same-source fencing, different-source interleaving, rollback, retries, cancellation and retention/rebuild serialization. |
| Query and graph | Exact Unicode spelling, null filters, duplicate namespace candidates, legal and rejected cursor reuse, search limits, tied ranks, unresolved, foreign and hidden endpoints, cycles, fan-out and traversal direction. Compare concatenated pages with the full authorized order at the same view. |
| Authorization | Read vs write, history and administration, source grants, namespace spoofing, ownership conflicts, policy change, query counts and timing budgets, forged cursors, direct database grants, authenticated shared connections and printable output. Verify that indexed scripts and reference tokens cannot perform effects. |
| Migration, retention and restore | Fresh schema, legacy snapshot, interrupted backfill, unsupported schema, downgrade refusal, payload and evidence pins, expiry and orphan collection, backup and point-in-time recovery. Compare offline rebuild and authorized reads before and after a tested restore. |
| Scale and reproducibility | Record corpus size, input bytes, worker count, database version and configuration. Benchmark complete and incremental scans, read latency percentiles, peak memory, staging bytes, lock waits, DB growth and restore duration. Repeat logical replay from the same ledger and compare canonical results. |

Use controlled synchronization points to exercise failures and concurrency.
Record attempted, verified, unverified and skipped cases. Keep live provider
acceptance, shared deployment qualification and local synthetic results
independent in the requirements evidence. Run the existing
[repository checks](development.md#checks) for every phase.

## Open decisions and implementation gates

- Define a continuity proof before claiming move preservation for a connector.
  The generic filesystem and Git tree paths can ship with conservative
  delete/add reconciliation and candidate-move provenance.
- Establish query, traversal, staging and retention budgets on representative
  workloads before enabling unattended work. Document recovery objectives
  and an acceptable pagination restart rate before promoting shared use.
- Production shared deployments provision authenticated PostgreSQL TLS,
  explicit scoped reader and worker roles and a tested recovery policy.
  The disposable TLS and role suites qualify this boundary independently.
- Specify each connector's completeness and retry contract before using
  targeted scans for deletion. Set watcher backend and scheduling defaults
  using measured churn and batch costs.
- Define payload erasure and backup expiry with deployment policy.
  Time-validity queries, inferred claim ingestion and protected historical
  formats require their own contracts.
