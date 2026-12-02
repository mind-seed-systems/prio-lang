# The Index in PostgreSQL

Status: proposed schema and operating contract for [The Index](index.md).
The [implementation roadmap](../index-roadmap.md) defines delivery gates.
The SQL below describes proposed keys and constraints. It is documentation.

## Logical model

~~~mermaid
erDiagram
    INDEX_INSTANCE ||--o{ SOURCE : owns
    SOURCE ||--o{ ROOT : scopes
    SOURCE ||--o{ SCAN_REQUEST : schedules
    SCAN_REQUEST ||--o{ SCAN_ATTEMPT : claims
    SCAN_ATTEMPT ||--o{ COVERAGE : records
    SOURCE ||--o{ RESOURCE : owns
    ROOT ||--o{ LOCATION : contains
    RESOURCE ||--o{ LOCATION : occupies
    RESOURCE ||--o{ REVISION : has
    REVISION ||--o{ ACQUISITION : verifies
    SCAN_ATTEMPT ||--o{ ACQUISITION : acquires
    REVISION ||--o{ EXTRACTION : supplies
    EXTRACTION ||--o{ ENTITY_VERSION : yields
    EXTRACTION ||--o{ RELATIONSHIP : asserts
    REVISION ||--o{ RELATIONSHIP : supports
~~~

A source owns resources. Roots scope locators and evidence for comparing
scans. A revision describes content. Acquisitions record what was observed
and under which conditions. Extractions represent interpretation by a
specific version. Assertions, including relationships, identify their
producers and evidence. Current pointers select eligible committed data.
An ordinary scan changes those pointers only when it has evidence to do so.

## Proposed relations and keys

The existing schema is `prio_index`. The table names below describe the
target alongside the existing plural-named tables during migration. The
singleton instance row holds the public UUID, serving epoch, monotonically
increasing view version and active recipe. Sequence values order publications
within the store and are independent of wall-clock time.

| Relation | Keys, values and constraints |
| --- | --- |
| `instance` | Singleton key. Unique UUID, serving epoch, view version, active projection recipe and compatibility version. |
| `source` | ID, unique checked namespace/name binding, owner document identity, connector, configuration revision, default classification and last publication. Applied declarations use an internal checked-document source keyed by owner in a reserved key space. |
| `scope_head` | Authorized scope and its own monotonic cursor watermark. Update with any change to fields visible within that scope. A graph query binds every scope it can traverse. |
| `policy_head` | Authoritative effective policy revision for shared readers and publishers. Updating it serializes against the publication fence. May point to operator-managed policy outside the store. |
| `root` | ID, source FK, unique source/connector scope/coverage epoch, configured locator, acquisition host or provider identity, active state. A Git repo rename changes display locator, retaining scope. |
| `scan_request`, `scan_attempt` | Request ID, source FK, cause, requested scope and config, owner policy, dirty watermark, durable result. Attempt ID, request FK, source and base generation, fence, start/end timestamps, terminal state, counts and diagnostics. Only one live attempt per source. |
| `coverage` | Attempt FK, root FK, coverage selector, kind (files or provider collection), scope epoch, completeness, provider revision and failure reason. Coverage belongs to the same source as its attempt. |
| `publication` | View version, operation, author/worker identity, recipe, policy version, optional attempt FK and commit time. Terminal attempt metadata that can change query answers advances this version too. |
| `resource` | ID, source FK, kind and optional durable connector key unique in the connector-defined scope. Retained identity/tombstone rows are never recycled. |
| `location` | Resource and root FKs constrained to the same source, normalized and original locator, start and optional end publication. Unique current occupant per root/locator. Ordered occupancy changes have nonoverlapping intervals. |
| `payload` | ID, disclosure domain, format/encoding version, digest and length, text or typed structured body. Domain/format/digest/length identify deduplication candidates. Byte equality is required before reuse. |
| `revision` | Resource FK and unique revision sequence, optional payload FK, digest, length, media type, retention status and first publication. A payload-less revision can represent verified binary metadata, or explicitly retired content. |
| `acquisition` | Resource, root, attempt or checked apply publication, locator, optional exact revision, evidence ID, outcome, retrieval time, provider version, visibility and diagnostics. An unsuccessful read can point to the last verified acquisition as context. It does not claim verification. |
| `resource_current` | Per-resource pointer to latest known revision, active locator, latest applicable evidence and last verified evidence, presence, outcome and freshness inputs. Exact evidence pointers are resource constrained. |
| `extraction`, `active_extraction` | Immutable result for resource/revision/extractor/version/context fingerprint. Immutable normalized output, outcome, diagnostics, truncation, recorded recipe and exact input evidence. Active pointer per resource and extractor entry. |
| `entity`, `entity_version` | Durable entity IDs for stable resource-local keys. Version rows key each occurrence by result/ordinal and record typed kind, namespace/name where applicable, original spelling, source span and bounded properties. Ephemeral entity IDs belong to one result/ordinal. |
| `declaration_claim` | Applied record/schema namespace, kind and name with a uniqueness constraint on the current owner. Extracted candidates carry resource and extractor version keys and may coexist. Typed values preserve field order. |
| `relationship` | ID, asserting revision, optional extraction FK, source endpoint, predicate, target tag, typed target and original token. Unique producer/occurrence key. Store local exact targets with FKs, and foreign qualified IDs as inert values. |
| `relationship_evidence` | Relationship and acquisition or supporting revision FK, evidence role and optional source span. Many independent entries can support or contradict an assertion. |
| `search_current` | Eligible current revision per searchable resource and profile, bounded vector, declared coverage limits and active recipe. Derived and rebuildable. |
| `retention_pin`, `retention_event` | Exact protected revision/evidence FK plus author, reason and expiry, or audited removal decision with policy and prior availability. |

Use foreign keys for exact local evidence. For an entity or revision pointer,
composite keys tie it to the correct resource. Use typed relational columns
for frequently filtered fields and versioned structured values for bounded
format details. Validate offset and line ranges against the exact payload.
A source-defined name or value never becomes a SQL identifier or predicate.
Store text as UTF-8. Store typed data with a versioned canonical encoding
that preserves ordered fields and reference tags, for example ordered field
pairs in JSON. Do not rely on JSONB object key order.

### Proposed core DDL

The excerpt shows the central ownership, revision and edge constraints.
Names and storage types of remaining relations follow the logical model.
Revision and evidence references use `ON DELETE RESTRICT` by default.
IDs shown as UUIDs are allocated by the host. Check the occurrence keys and
cross-column constraints in the migration implementation.

~~~sql
CREATE TABLE prio_index.instance (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    id uuid NOT NULL UNIQUE,
    serving_epoch uuid NOT NULL,
    view_version bigint NOT NULL CHECK (view_version >= 0),
    recipe text NOT NULL
);

CREATE TABLE prio_index.publication (
    version bigint PRIMARY KEY CHECK (version > 0),
    operation text NOT NULL,
    policy_version text NOT NULL,
    recipe text NOT NULL,
    recorded_at timestamptz NOT NULL
);

CREATE TABLE prio_index.source (
    id uuid PRIMARY KEY,
    namespace text COLLATE "C" NOT NULL,
    binding text COLLATE "C" NOT NULL,
    owner_document text NOT NULL,
    connector text NOT NULL,
    UNIQUE (namespace, binding)
);

CREATE TABLE prio_index.root (
    id uuid PRIMARY KEY,
    source_id uuid NOT NULL REFERENCES prio_index.source,
    scope_key text COLLATE "C" NOT NULL,
    epoch bigint NOT NULL CHECK (epoch > 0),
    locator text NOT NULL,
    UNIQUE (source_id, scope_key, epoch),
    UNIQUE (source_id, id)
);

CREATE TABLE prio_index.resource (
    id uuid PRIMARY KEY,
    source_id uuid NOT NULL REFERENCES prio_index.source,
    kind text NOT NULL,
    durable_key text COLLATE "C",
    UNIQUE (source_id, id),
    UNIQUE (source_id, durable_key)
);

CREATE TABLE prio_index.location (
    source_id uuid NOT NULL,
    root_id uuid NOT NULL,
    resource_id uuid NOT NULL,
    locator text COLLATE "C" NOT NULL,
    original_locator text NOT NULL,
    opened_at bigint NOT NULL REFERENCES prio_index.publication,
    closed_at bigint REFERENCES prio_index.publication,
    PRIMARY KEY (root_id, locator, opened_at),
    FOREIGN KEY (source_id, root_id) REFERENCES prio_index.root (source_id, id),
    FOREIGN KEY (source_id, resource_id)
        REFERENCES prio_index.resource (source_id, id),
    CHECK (closed_at IS NULL OR closed_at > opened_at)
);
CREATE UNIQUE INDEX one_live_occupant
    ON prio_index.location (root_id, locator) WHERE closed_at IS NULL;

CREATE TABLE prio_index.payload (
    id uuid PRIMARY KEY,
    disclosure_domain text NOT NULL,
    encoding text NOT NULL,
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    bytes bigint NOT NULL CHECK (bytes >= 0),
    body text NOT NULL
);
CREATE INDEX payload_candidates
    ON prio_index.payload (disclosure_domain, encoding, sha256, bytes);

CREATE TABLE prio_index.revision (
    resource_id uuid NOT NULL REFERENCES prio_index.resource,
    sequence bigint NOT NULL CHECK (sequence > 0),
    published_at bigint NOT NULL REFERENCES prio_index.publication,
    payload_id uuid REFERENCES prio_index.payload,
    sha256 bytea CHECK (octet_length(sha256) = 32),
    bytes bigint CHECK (bytes >= 0),
    content_state text NOT NULL
        CHECK (content_state IN ('retained', 'metadata-only', 'expired')),
    PRIMARY KEY (resource_id, sequence),
    CHECK ((content_state = 'retained') = (payload_id IS NOT NULL))
);

CREATE TABLE prio_index.relationship (
    id uuid PRIMARY KEY,
    asserting_resource uuid NOT NULL,
    asserting_sequence bigint NOT NULL,
    from_resource uuid NOT NULL REFERENCES prio_index.resource,
    predicate text COLLATE "C" NOT NULL,
    target_kind text NOT NULL
        CHECK (target_kind IN ('exact', 'selector', 'external')),
    to_resource uuid REFERENCES prio_index.resource,
    target_spec jsonb,
    original_token text,
    FOREIGN KEY (asserting_resource, asserting_sequence)
        REFERENCES prio_index.revision (resource_id, sequence),
    CHECK ((target_kind = 'exact') = (to_resource IS NOT NULL)),
    CHECK ((target_kind <> 'exact') = (target_spec IS NOT NULL))
);
CREATE INDEX relationship_outgoing
    ON prio_index.relationship (from_resource, predicate, id);
CREATE INDEX relationship_incoming
    ON prio_index.relationship (to_resource, predicate, id)
    WHERE to_resource IS NOT NULL;
~~~

For an exact local entity endpoint, add the entity key constrained to its
resource. Store selector components in indexed typed columns where needed
for reverse lookup, including selector type, normalized name or locator
and declared scope. Resolution may use a rebuildable projection. Revalidate
that projection against the query snapshot and visible candidates. A logical
selector and an exact foreign key have different integrity obligations.
Insert them as different tagged values. An edge which later loses its
preferred current target remains a valid assertion with a historical binding
or unresolved selector.

## Transactions and query plans

The final publisher uses a short transaction with the shared maintenance and source session
locks already held. Check the current policy and attempt fences and base
generation under lock. PostgreSQL Read Committed suffices for
those serialized writes. Lock the singleton version row near final
publication and allocate the next version in the transaction. Stage and
validate batches before this point. Use a fixed sorted locking order for
operations touching multiple sources. Use a single statement snapshot or a
short read-only Repeatable Read transaction for a query page, including its
authorization scope, freshness joins, applicable scope watermarks and data.
An advance covers changes to visible attempt state, freshness, retention
or query projections. Increment only affected scope watermarks. Use scoped
watermarks in responses and cursors to avoid revealing the global publication
count. Recheck the authoritative policy head in the publishing transaction
under its fence.
A restored instance rotates its serving epoch before
accepting calls. [PostgreSQL 17 transaction isolation](https://www.postgresql.org/docs/17/transaction-iso.html)

Use B-tree keys for active locators, scope and revision lookup, declarations,
provenance by resource and generation, and both relationship directions.
Use the bounded `simple` text search profile with a GIN vector index. Rank
authorized, eligible matches and use deterministic keyset pagination. Retain
profile and search coverage with the result. Add new indices only after
representative plans show a need. Test plans for exact lookup, filtered text
search and bounded traversal with selective and broad filters.
[PostgreSQL 17 text search indexes](https://www.postgresql.org/docs/17/textsearch-indexes.html)

## Migration and compatibility

1. Preserve every applied `prio_index` step and its checksum. Reuse the
   existing migration lock and ledger. Admit only known compatible code and
   schema versions. Snapshot the store, verify restore and stop legacy writers
   before any cutover.
2. Append steps for instance initialization and additive target tables.
   Backfill from legacy sources, documents, observations, extracts, records,
   schemas and attempts in restartable bounded chunks. A durable key mapping
   makes reruns reuse IDs. Record legacy dataset cutover status separately.
   Preserve stored paths, visibility, hashes, byte lengths, timestamps and
   attempt links. The old store holds latest state and only retained content.
   Import that evidence as such. A row without recoverable content or
   acquisition detail explicitly reports that limitation. Step 1 never
   yields a fabricated revision history, resolved edge or deletion proof.
3. Validate FK coverage, key uniqueness, counts, retained payload hashes,
   compatible legacy query results, and readback after restart. Freeze or
   fence every old writer, including a host already connected before
   migration. Under the exclusive maintenance lock, verify no writes since
   the final backfill pass, then atomically select the target store and host
   compatibility version. Refuse an unknown newer schema.
4. Keep rollback possible through pre-cutover database and host artifacts.
   Once target-only writes occur, switching to the old projection would
   lose evidence. Roll back by an explicitly planned restore or a forward
   repair. Retire legacy rows only after verified restore, compatibility
   gates and an authorized retention step.

Legacy API behavior has compatibility evidence before promotion. Source
path replacement can make the old lookup a projection over current
occupancy. Preserve old semantics within its authorized scope. Never expose
an old broad access path to a shared scoped deployment. Record any public
host interface change in the API table and spec, and advance its version.

## Retention and operations

Set retention by scope, age, retained revision count and evidence obligations.
Until configured, preserve history under an explicit storage quota. Reject
or pause publication with a diagnostic when capacity is exhausted. Never
silently discard required evidence. Preserve current and last verified
payloads, legal or operator pins, referenced proof and tombstone identity
with its coverage evidence. Under lock, plan which revision payloads can
expire and check dependencies, pins and policy again before committing.
Retain the revision's identity and explicit expired state. Search and
extraction projections must stop exposing expired payloads. Release payload
storage only when there are no references, including from active results or
evidence. Preserve acquisition and extraction rows that prove present state,
a retained tombstone, a retained assertion or pinned evidence. Remove other
superseded evidence and projections as a bounded dependency-checked batch
under the retention policy. Record a per-resource or per-source evidence
horizon and explicit gaps so a history query cannot imply completeness across
purged observations. Reclaim abandoned staging only after its attempt is
terminal and the source fence confirms that no worker can publish it.
Cross-reference cycles, shared payloads and in-flight reads must remain
consistent. Configuration changes and exceptional erasure have a separate
authorization and audit contract, including disposition of backups.

Use bounded source, extractor and connection concurrency. Give every
stage byte, item, queue and time budgets. Commit staging batches, apply
backpressure before admitting more work, and fail or publish partial coverage
when limits are reached. A single over-limit input yields a classified
outcome. Large sources keep one logical publication while streaming bounded
chunks to staging. Set quotas for staging and persisted payloads. Adopt
projection swaps, partitioning and chunked search only after measured need
and compatibility evidence. Use session-pinned connections while holding a
session lock. Reader, publisher and operator pools have separate limits and
permissions. Set connect, statement and lock deadlines and discard broken
sessions. Shared connection handling verifies server and client identity.
[PostgreSQL 17 TLS verification](https://www.postgresql.org/docs/17/libpq-ssl.html)

Record scan duration, per-stage throughput, coverage gaps, stale counts,
extractor failures by version, retries, queue depth, query latency, lock waits
and storage growth. Use IDs and bounded, sanitized diagnostics in metrics.
Detailed provenance is authorized query data. Keep credentials and indexed
payloads out of operational logs. Per deployment, record scale assumptions,
budgets, alerts, recovery-point and recovery-time objectives and measurement
conditions.

Back up the instance ID, payloads, evidence, allocation keys, migration
ledger, policies and recipe. Keep role and credential recovery procedures
under operator control. Use consistent PostgreSQL backups and WAL archiving
when point-in-time recovery is required. Restore into an isolated database,
check version and integrity, compare authorized queries and offline rebuild,
then rotate serving epoch and rebind the index alias. Verify restored
retention and access rules before serving restored history. Test the stated
recovery objectives through a timed drill.
[PostgreSQL 17 backup and point-in-time recovery](https://www.postgresql.org/docs/17/continuous-archiving.html)
