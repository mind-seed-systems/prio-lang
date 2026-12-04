# The Index

Status: proposed architecture for the persistent index introduced in milestone
v0.0.3. [Indexing](../indexing.md) and the [host interface](host-interface.md#the-index)
describe the implemented behavior. This document specifies the target contract.
The [PostgreSQL model](index-postgresql.md) and
[implementation roadmap](../index-roadmap.md) specify storage and acceptance.

## Purpose and baseline

The Index is Prio's persistent, queryable representation of acquired evidence
and structured knowledge. PostgreSQL holds retained content for retrieval
after a source goes away. An indexed assertion represents what a source,
author or producer said, with evidence of acquisition and derivation.

| Area | Available at the v0.0.3 baseline | Target |
| --- | --- | --- |
| Source selection | Checked declarations, root-relative globs, descriptor-relative traversal without following links, GitHub trees pinned to a commit | Durable root and coverage identities, host-owned triggers, provider-specific continuity rules |
| Extraction | Bounded `text`, `markdown`, `structured`, `rust` and `prio` extractors | Normalize existing results into revision-bound entities, spans, evidence and relationships |
| Persistence | Host-owned PostgreSQL migration set `prio_index`, step 1. Current documents by source and path, stored text, extracts, applied records and schemas, provider observations and scan attempts | Stable identities, history, retained evidence, publication revisions and offline reconstruction |
| Reconciliation | Explicit scan and apply, coverage-qualified deletion, atomic result publication, stale retained content, scan serialization and rebuild | Evidence-based moves, durable scheduling, scoped replay, retention and stronger recovery semantics |
| Retrieval | `index.read`, `search`, `documents`, `extracts`, `observations`, `records` and `sources`. Current ranked search has bounded coverage | Stable-ID, exact, structured and paged retrieval, namespace resolution, graph traversal and history |
| Authority | Per-call host grants and a reserved PostgreSQL connection. Reads are broad within a store, source visibility is descriptive, and the database client lacks TLS | Scoped policy for every result and mutation, authenticated shared connections and separate administration |

[The host interface](host-interface.md#retained-index-reads-and-reconciliation)
specifies the implemented retained reads and named reconciliation requests.
[The catalogue contract](project-catalogue.md) consumes a retained declaration
from one authorized source. The rest of this document remains the target.

The baseline landed in [PR #22](https://github.com/trioseed/prio-lang/pull/22).
GitHub acquisition has scripted transport evidence. Live acquisition remains
unverified. PNBS has an [accepted direction and proposed fixtures](../decisions/0004-native-block-syntax.md).
The checker supports document formats 0.0.3 and 0.0.1. A PNBS input may be stored
as inert text with a failed `prio` extraction and yields no checked
declaration. A future PNBS frontend joins through the same checked model after
[issue #20](https://github.com/trioseed/prio-lang/issues/20) qualifies it.

## Components and trust boundary

~~~mermaid
flowchart LR
    trigger[Explicit request, watcher or schedule] --> discover[Discovery and classification]
    source[Configured source] --> discover
    discover --> extract[Extraction and normalization]
    extract --> reconcile[Reconciliation and atomic publication]
    reconcile --> store[(PostgreSQL)]
    store --> query[Host query and authorization]
    query --> guest[Compiled Prio program]
~~~

The trusted host and operator-authorized host workers perform acquisition,
publication and retrieval. Reuse the current scanner, classifier, extractors,
checked document model, capability evaluator and PostgreSQL migration
mechanism. The native storage boundary in `prio-host` owns SQL and exposes
typed operations for attempts, publication, queries, rebuild and retention.
The frontend and `prio-rt` know host functions and wire values. Indexed
content never reaches the execution pipeline.

One PostgreSQL deployment serves one logical index initially. Local and
shared operation use the same schema and host operations. Relational keys,
constraints and adjacency tables support the required workloads inside one
publication and recovery boundary. Format-specific fields use versioned
data. Introducing a separate graph store would duplicate publication and
recovery. Storing all objects as generic JSON would obscure the integrity
and lookup keys.

## Identity, revisions and provenance

| Object | Identity and ownership |
| --- | --- |
| Index | Random UUID allocated at creation and preserved across connection changes and restoration. An independent fork gets a new UUID. Host aliases and database addresses are configuration. |
| Source | Index-local opaque ID, with a unique `(namespace, declaration name)` binding to its owning checked document. A display label may change independently. A second owner claiming the binding fails atomically. |
| Root | Source-local scope including connector identity and a coverage epoch. A filesystem root records the identity of the opened directory and its acquisition host scope. A GitHub root is keyed by immutable repository ID within the configured provider. Replacement opens a distinct coverage epoch. |
| Resource | Opaque ID within the index for a document, file, applied record or schema, or provider item. Its source owns it. A locator has at most one current occupant within a root. Historical occupancy survives relocation and deletion. |
| Revision | Immutable, resource-scoped ID and strictly increasing sequence for successive normalized content states. Hashes identify bytes or canonical typed data. Provider versions identify source views. |
| Extractor result | Exact revision, extractor key and immutable version, including any result-affecting profile. Records applicability, outcome, diagnostics, truncation and normalized output. |
| Entity | Declaration, symbol, heading or other normalized element. A durable declaration or adapter key gets a stable entity ID in its defined scope. Other entities belong to an exact extraction and ordinal. |
| Relationship | Assertion ID, asserting resource revision, predicate, source endpoint, typed target and evidence. Independent assertions retain independent IDs. |

A resource reference carries `(index_id, resource_id)`. Exact evidence can
additionally pin a revision, extractor result or assertion. Public IDs are
opaque strings in host values. They never need conversion to guest numbers.

### Continuity and conflicts

Use a connector's durable object key when its contract guarantees continuity.
For GitHub Issues and pull requests the key includes the provider, immutable
repository ID, item kind and provider item key. A branch name without a
durable branch-object key is a locator. A Git commit pins the repository view.
Git similarity heuristics supply candidate moves. Replacing a repository
under the same display name never transfers identity.

For a file without a durable object key, repeated verified observations of
the same occupied locator in a comparable scope describe successive states
of that resource. After confirmed deletion, a later occupant gets a new ID
unless authoritative continuity evidence identifies the earlier resource.
Preserve an ID across moves only with connector-defined proof of a single
object's continuity and unique old and new occupancy within the same
authority scope. Matching hashes, inode numbers and watcher rename pairs
alone cannot establish continuity. The initial generic filesystem and Git
tree connectors may publish a qualified removal and a new resource and
record a candidate move. Preserve separate IDs for copies, hard links and
ambiguous candidates. Cross-root continuity requires a qualified connector
contract or separately authorized attestation.

Checked declarations retain `namespace/kind/name` semantics. A conflict over
ownership of an applied record or schema rejects the entire application.
Extracted declarations and externally acquired claims preserve separate
candidates and provenance. Resolution reports ambiguity, including when
payloads agree. It never picks by recency, trust score, path or content hash.
The Rust extractor reports lexical structure within its observed scopes.

### Revisions and evidence

Create a content revision when a verified read changes the resource's content
or canonical typed payload. A return from A to B to A creates three revisions
and may reuse the A payload. Re-observing identical content, moving it without
editing it, or observing it in a different commit records acquisition
evidence. Missing or failed reads cannot fabricate a revision. Extractor
version changes create results on the same content revision. Only the
designated results participate in current search and traversal.

Acquisition evidence records source, root, exact locator, coverage, attempt,
retrieval time, provider revision where available, digest algorithm and value,
byte length, classification and outcome. Derived entities and edges point to
their supporting acquisition or authored revision and their producer. A span
belongs to that exact revision. Use a UTF-8 byte interval `[start, end)` when
the producer has precise offsets, or the producer's one-based line when it
has only a line. Preserve declaration field order and typed references.

Record assertion origins as `source-derived`, `externally-asserted`,
`manually-authored`, `generated` or `inferred`. A connector's observation of
an externally authored claim preserves acquisition and authorship separately.
Store asserted values and supporting or contradicting evidence separately.
Record producer and input references when available. Start with source
derivations, authored declarations and external observations. Accepting new
generated or inferred claims requires a separately authorized producer API.

Retain admitted text and structured payloads in PostgreSQL. Unsupported
binary inputs retain metadata and digest as in the baseline. Expose content,
extraction and search coverage and truncation. Future extractors that need
binary payloads for offline reconstruction must define how inputs are
retained. A retrieval miss never triggers a source read.

## Indexing lifecycle

**Discovery → Classification → Extraction → Normalisation → Reconciliation →
Persistence → Retrieval**

1. Discovery resolves a checked declaration into an authorized acquisition
   plan. Capture roots, filters, connector versions and scope completeness.
   Reuse existing selection and VCS directory exclusions. Pin Git tree reads
   to one verified repository ID and commit. Revalidate filesystem root
   identity and report directory churn as incomplete coverage.
2. Classification records what was observed and what can be read under
   configured limits. Hash the bytes actually consumed. Reject unstable
   reads where the connector detects a change.
3. Extraction uses registered, bounded extractors. Reuse results only when
   exact input, version and all output-affecting context agree, including
   path or format hints where significant. A transient worker failure is
   recorded on the attempt.
4. Normalisation maps the typed outputs and provider observations to the
   model. Preserve source positions, occurrence keys and reported truncation.
   Sort by connector keys and extractor ordinal independent of worker order.
5. Reconciliation compares the candidate scan with the last published
   source view. Confirm absence only when root identity is comparable, the
   earlier locator is still selected, complete evidence covers that locator
   and authority still covers the acquisition. Start with the existing
   conservative whole-source rule. A finer coverage rule must prove absence
   in the exact affected scope. Missing provider work items retain their last
   observation until absence has a connector-defined proof.
6. Persistence publishes revisions, occupancy, state, extracts, edges,
   coverage and counters in one transaction. Terminal failure metadata can
   commit separately with the earlier content intact.
7. Retrieval reads a committed authorized view. Results report freshness and
   provenance without running indexed scripts or resolving arbitrary links.

Explicit requests, filesystem events, periodic reconciliation and extractor
upgrades feed the same pipeline. Watchers mark sources dirty. Coalesce hints
while keeping a pending request for a change that arrives during a scan.
Startup and periodic full scans, including a sweep when a watcher overflows
or loses its subscription, recover missed, duplicated and reordered events.
The worker uses its own configured grant. A script requesting a scan cannot
lend a standing grant to a watcher. Selective re-extraction of retained
revisions needs no source read. Selective acquisition never proves deletion
outside verified scope.

### States and visibility

A durable request is queued, claimed, completed, cancelled or exhausted.
Only the lock holder may claim a queued request. A retryable failure returns
the request to the queue under a bounded retry policy. Completion stores the
terminal result under the request ID before releasing ownership. A watcher
or scheduled acquisition arriving while a request is claimed advances the
pending watermark instead of changing the claimed configuration.

Attempts transition from `running` to `complete`, `partial`, `failed` or
`cancelled`. Completion requires all requested acquisition scopes. A partial
attempt can publish verified data with limited coverage. A failed or
cancelled attempt publishes only attempt and scoped freshness metadata. The
baseline represents cancelled attempts using `failed`.

| Evidence | Presence | Outcome and retrieval |
| --- | --- | --- |
| Current verified read | Present | Verified. Content and qualifying extracts can match |
| Entry seen, read refused or failed | Present | Unreadable, inaccessible or temporarily unavailable. Direct retrieval can return prior content with stale status |
| Entry unsupported or over limit | Present | Metadata stays visible. Earlier content is stale |
| Entry unseen under incomplete, filtered or incomparable coverage | Unconfirmed | Retain last evidence and record coverage gap. No deletion |
| Entry absent under complete, comparable and authorized coverage | Deleted | Tombstone with proof and last known revision. Current payload is absent. Authorized history may retain it |
| Whole acquisition failed, cancelled or temporarily unavailable | Prior presence and locator retained | Record reason, preserve content and mark evidence within the affected scope stale where currency cannot be established |

Presence, outcome and freshness are independent. Inaccessible means discovery
or access was denied by the source or its operating environment. Unreadable
means a seen item could not be decoded or read. Temporarily unavailable
covers retryable connector, transport or source faults. Unsupported means the
item has no eligible reader. An unavailable PostgreSQL store returns an
availability error. Default search, resolution and traversal use fresh
eligible results. A failed extractor can publish a diagnostic alongside
verified text and unrelated successful results. An authorized stale or
historical read labels its evidence.

### Concurrency and recovery

Serialize writers to one source by durable source key. Independent sources
can acquire in parallel. Take a shared maintenance lock and then a source
lock on a dedicated session at claim, keeping them through bounded staging
and publication. Bound attempt duration and lock wait so exclusive
maintenance can proceed. Readers never use staging. The publication
transaction rechecks authority under the policy fence before locking the
version row. Revalidate root identity, attempt ownership and base generation.
Reconcile from a fresh base if staged evidence is still valid, or reacquire.
Exclusive maintenance uses the same lock order for migration, rebuild
cutover and retention.

If a worker loses the dedicated session that holds its lock, a replacement
marks the abandoned attempt terminal under that lock. A retry gets a new
attempt and fencing token on the same durable request. A late worker cannot
publish under an invalid token. Commit the request result with the content.
On uncertain acknowledgement read the result by request ID before retrying.
A confirmed commit cannot publish twice. Cancellation is terminal for the
request unless a new one is authorized. Bound retry and lock waits and expose
exhausted work.

Retain immutable normalized extractor outputs, including canonical
entities, original reference facts, occurrence keys and the result-affecting
context. Offline rebuild uses those outputs with retained revisions,
identity mappings, provenance and a recorded projection recipe. It can
recreate derived entity and relationship projections without running old
extractor binaries. It preserves IDs, revision ordering,
tombstone evidence, acquisition times and freshness. A selective extractor
upgrade records new outputs without backdating them. Publish the completed
projection atomically. Replaying a retained ledger with its allocation map,
policies and versioned recipe yields the same logical view and order. A fresh
scan of identical sources into an independent index can reproduce equivalent
content and structure. Recovery of earlier IDs and evidence requires a
preserved ledger or backup.

## Relationships

A relationship is a directed, typed assertion with an ID, asserting revision,
source resource or entity, predicate, typed target, optional properties and
evidence links. An inverse is a direction and presentation name in the
predicate definition. Initial predicates cover structural containment, a
typed Prio reference and a Markdown link. A duplicate emitted within one
extractor result reuses its deterministic occurrence key. The same relation
asserted by independent producers keeps both assertions and evidence chains.

A target is an exact resource/entity reference, a typed selector for a scoped
declaration or locator, or an external reference token. An exact binding
records its evidence and follows identity across moves. Resolve selectors
against one authorized publication to zero, one or multiple eligible
candidates. Interpret relative links against the source locator recorded with
the assertion. Keep original unresolved, ambiguous, unsupported and external
tokens. A historical read returns the assertion and any exact binding acquired
with it. It makes no claim about the selector's historical resolution.

Incident inspection returns assertions even if they cannot be traversed.
For each authorized asserting endpoint return predicate, origin, original
token where available, assertion ID, evidence references and status
(`resolved`, `unresolved`, `ambiguous`, `unsupported` or `external`).
An exact hidden target appears unresolved with its stored endpoint ID omitted.
Candidate status is calculated after filtering for authorization. Never
return hidden endpoint IDs, attributes or counts in cursor or error metadata.
An unresolved selector has no incoming endpoint to inspect.

Traversal follows only uniquely resolved authorized endpoints. Apply
predicate, direction, freshness and authorization at every hop. Use
breadth-first expansion and order by depth, starting endpoint, predicate,
opposite endpoint and assertion ID. Expand a visited node once and emit an
edge once per traversal direction. Cycles can appear in the evidence. Foreign
or hidden endpoints and hidden candidate counts do not enter the traversal.
An accessible source's original token may remain visible as source content.

## Native query interface

The existing function signatures and result shapes remain normative until a
versioned host change adopts this interface. The proposed calls use ordinary
Prio records and lists through the host table and checker.

| Proposed call | Required authority | Result |
| --- | --- | --- |
| `index.get(ref [, options])` | Read on resource scope, history when requested | One resource or entity, optional exact revision and bounded retained payload |
| `index.query(spec [, page])` | Read for searched scopes | Page of exact, structured or full-text matches, with revision, freshness and applicable ranking profile |
| `index.resolve(selector [, page])` | Read for candidate scopes | Zero, one or many authorized declarations, with missing, unique or ambiguous status |
| `index.related(ref, spec [, page])` | Read on seed, assertions and visible endpoints | Authorized assertion page in incident mode or bounded directed traversal |
| `index.provenance(ref [, page])` | Read on evidence scope, history for historical evidence | Page of acquisition, producer, revision and source-span evidence |
| `index.history(ref [, page])` | History read for resource scope | Descending revision sequence and any retained-history boundary |
| `index.status([filter [, page]])` | Scoped read for state and administration for sensitive details | Page of authorized source, attempt, coverage and publication summaries |

A single-item lookup returns absent for unknown and unauthorized object IDs
within an authorized call. A known, authorized object with purged requested
payload returns a retention outcome to readers authorized for history. An
ungranted operation reports capability denial. Reject malformed IDs,
filters, type tags, options and cursors. These calls accept IDs of the
configured index.

A resource reference contains index and resource IDs and optionally an
entity ID scoped to that resource. Use `options.revision` to request exact
retained history. A query specifies one match mode (`exact`, `structured`
or `full-text`), its target kind and typed filters. Exact mode requires an
identity, declared name or locator selector. Full-text mode requires a
bounded query string. A resolution selector names a namespace, kind and
name, optionally narrowed by source or root. A relationship query specifies
mode (`incident` or `traverse`), direction and optional predicate set and
depth cap. Incident order is by direction, predicate and assertion ID.
A page request supplies a bounded positive limit and optionally a cursor.
List results hold `items` and an optional `next` cursor. Require versioned
host values and document concrete defaults, caps and stable error codes
before exposing the calls.

Structured filters are a closed typed set: source or root, locator, namespace,
resource or entity kind, declared name, classification, origin, presence,
freshness and exact revision where applicable. Conjoin supplied filters.
Omitted fields add no condition and missing data fails equality. Exact names
and locators use their connector or language normalization, then bytewise
comparison. There is no implicit case folding for Prio names, filesystem
paths or arbitrary metadata. Full-text reads use a versioned profile for
tokenization, query syntax, coverage and relevance. The initial profile uses
the documented baseline web-search term, phrase and negation behavior and
ranking within the bounded text prefix. No searchable terms yields an empty
result. Return the ranking profile and coverage. SQL and database-specific
values are private to the storage adapter.

Ordinary lists order by source ID, normalized locator or declared key, then
object ID. Evidence orders by acquisition generation and evidence ID.
Full-text orders by descending rank and then the ordinary list keys. History
and traversal use the orders specified above. Orders use bytewise ties, nulls
last and a unique final key. Every list has a page limit. Cursor pages use the
full sort tuple and an opaque authenticated cursor bound to index, serving
epoch, operation, normalized criteria, principal, effective policy version
and publication watermarks for the authorized scopes the operation may
read. Treat scopes as activity disclosure units and return only scoped
publication metadata. Each page uses one database snapshot. Changes to those bindings yield
a restartable stale cursor error. Activity confined to scopes unavailable
to the caller cannot invalidate the cursor. A scope is also an activity
disclosure boundary. Deployments that need finer activity isolation must
partition those scopes or use separate stores. No cursor holds a transaction
open between calls. Exceeding the traversal work budget
fails explicitly. Payload reads have a byte budget and continuations pinned
to the exact revision and authorization context.

## Access, execution and shared operation

| Operation | Boundary |
| --- | --- |
| Current retrieval | Effective capability and host policy binding the principal to approved index, source and namespace scopes |
| History and provenance | Explicit history authorization for retained revisions, evidence and locators, including version-specific disclosure constraints |
| Scan and apply | Index write on authorized scopes and ownership of declarations. Acquire sources under separately checked filesystem or connector grants |
| Watcher and schedule | Trusted operator configures worker identity, scope, trigger and limits. Worker rechecks policy at claim and publication |
| Maintenance | Explicit operator authority for migration, rebuild, retention, backup/restore and policy changes |
| PostgreSQL | Host-configured alias and least-privilege role. Guest values carry no DSN, role, SQL, database identifier or secret |

Scope authorization comes from the effective host policy. A namespace claimed
by a document and a public visibility label grant no access. Check policy on
every native call, cursor, content continuation and edge hop, with scope
filtering before aggregation and ranking. Apply the stricter of acquisition
disclosure restrictions and current policy unless authorized reclassification
supplies provenance. References confer no access to targets.

For a shared index, all serving hosts check the same authoritative policy
revision in the index store. A host whose effective policy is stale or
unavailable refuses queries and publications. Reads authorize in the page
snapshot. A write rechecks the policy revision while it holds the
publication fence, so a revocation and publication are ordered. Cursors
and continuations are reauthorized against the current effective policy.
A request can observe a pre-revocation snapshot if it read the policy
before the revocation committed.

Local connections can use Unix sockets and PostgreSQL authentication. Shared
connections require authenticated clients and verified server identity via
certificate chain and hostname verification, or an explicitly configured
mutually authenticated transport. Use separate operator, writer and reader
roles. Fail closed on identity and policy mismatch. The initial topology
trusts configured hosts within one database authority. Mutually untrusted
hosts require separate databases or a mediated service with independent
authorization. Guest SQL roles have no index privileges. Bind parameters to
fixed SQL and bound database, query and connection costs. Keep secrets in
host configuration or secret services. Acquiring, inspecting and querying
confer no authority to run source content, write files, delegate or publish.
Apply Prio's printable escaping to human-facing indexed text and diagnostics.

## Federation and other extensions

Qualify references with the index UUID and keep namespaces local to it. A
cross-index reference is a stored typed target with original authority and
provenance evidence. Local traversal reports it as external without opening
a peer connection. A future federation host may map configured issuers to
index UUIDs and authenticated endpoints, checking local and remote grants.
Never use a reference string as a connection address. Keep original
acquisition and relay provenance, source-qualified results, peer generations,
coverage and conflicting assertions. Report an unavailable peer separately
from a missing target. Federation, distributed transactions and replicated
authority are outside the v0.0.3 implementation work.

Add semantic, vector or advanced graph retrieval as optional typed query
profiles over the same authorized identities and retained revisions. Derived
embeddings and graph projections record producer, algorithm or model version,
inputs and coverage. They can be rebuilt independently of resource identities
and source claims. Prio self-indexing uses ordinary source declarations for
specifications, decisions, compiler and runtime source, modules, libraries,
native documents, examples and tests. The same interfaces serve TrioSeed
agents and applications independently of any agent or model provider.
