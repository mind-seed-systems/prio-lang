# Project catalogue declarations

The catalogue uses [The Index](index.md) for identity, publication and
access. Project designations, aliases, metadata and relationship assertions
are checked Prio data. Host and provider observations have independent
acquisition authority and freshness. A placement result is a proposal.
It confers no authority to open, move, modify or execute the project.

## Checked declaration contract

The [native declaration view](../../examples/catalogue/project.prio) defines
version `0.1.0` of the `Declarations` and operation input and output schemas.
Each declaration is a Prio record or an item in a checked `Declarations`
record. The `view` entry accepts a selected declaration set and a selector. A caller
supplies the set after enforcing access to each declaration and its evidence.
The `indexed` entry takes `scope`, a stable Index `reference`, the selector
and optional host and traversal inputs. It calls `index.get` under that scope
before retrieving the declaration. It validates the payload of one checked
`Declarations` record, so a projection uses a single retained revision. The result names
the record reference, revision and freshness. A missing record returns the
empty `missing` result; an unavailable payload or a wrong schema fails.
Supply a grant for the precise scope. A scope mismatch yields no project
metadata, relationships, proposals or candidate counts.
The [project declaration fixture](../../examples/catalogue/request.json)
contains synthetic identities and host scopes only.

| Record | Purpose |
| --- | --- |
| `Project` | Stable project ID, name, optional organization, functional categories, lifecycle and explicit metadata. |
| `Defaults` | An organization or category ID and authored defaults. These defaults convey no acquisition authority. |
| `Override` | Explicit field values and field names to clear, keyed by stable project ID. There is one effective override declaration per project in a view. |
| `Alias` | A `current` or `former` alias or forge locator identifying a candidate stable project ID. |
| `Placement` | Advisory host, storage volume and relative path with optional exact project, organization and category selectors. |
| `Relation` | An assertion ID, source project, predicate and target project. Supported predicates are `depends-on`, `child-of`, `fork-of`, and `related-to`. |

A local project uses `local:<declared-key>`. A forge-backed project uses
`forge:<issuer>:<immutable-key>` with an issuer configured by the host and
an immutable repository key supplied by that issuer. A local declaration's
association with a remote requires separate evidence. Keys contain ASCII
letters, digits, dot, underscore or hyphen, up to 128 bytes. `.` and `..`
are reserved. A GitHub display name and physical checkout location are
aliases; neither is an identity key. A transfer or rename preserves the
stable ID and can retain the previous locator as `former`. A replacement
at a reused locator can claim the same alias with its own ID. Authored
claims can be checked for shape. Their source and approval govern authority.

An exact selector is a stable ID, an `alias:<key>` token, or a
`locator:<issuer>:<owner>/<name>` token. Forge locator components are ASCII
case-insensitive. Stable IDs use lowercase issuer keys and compare bytewise,
as do plain aliases. A stable-ID selector is exact. Alias resolution
collects visible project IDs and deduplicates by ID. It returns `missing`,
`resolved` or `ambiguous`, with candidate IDs in bytewise order. Both former
and current aliases are preserved in the declarations and remain candidates.
Resolution never chooses by role, recency or input order.

Lifecycle is an explicit declaration with values `active`, `paused` and
`archived`. An archived project remains resolvable and traversable and
produces no placement candidates. Inaccessible storage has no effect on a
project's declared lifecycle. Each placement candidate names a host and
volume and contains a relative path made of key components. All supplied
selectors must agree. Applicable candidates are returned in rule ID order.
A host or volume name in a proposal conveys no claim of current availability.

## Metadata and relationship projection

A metadata field is a string, integer or boolean. Resolve each field
independently. A persistent override can replace an explicit value or clear
it so no inherited value surfaces. Otherwise an explicit project value
wins. Absent explicit values, take defined defaults from the organization
and all assigned categories. Identical values agree regardless of how many
sources supply them. Unequal values produce `catalogue.inheritance_conflict`
and the field has no effective value. The claims are retained in the result.
If a field is assigned and cleared in the same override, the input is invalid.
The view does not change any declaration or materialize inherited values as
new declarations. Reconciliation must preserve separately authored override
records and their own evidence while refreshing observations.

Relation traversal starts from one resolved project, includes only assertions
between projects supplied in the authorized view and supports incoming,
outgoing or both directions. Each project is expanded at most once and an
assertion enters the result once in each eligible direction. Depth must be
between 1 and 16. The result is breadth-first. Within each depth it is ordered
by asserting project, predicate, target project, assertion ID and direction.
If the 256-assertion budget would be exceeded, traversal returns no edges and
reports `catalogue.traversal_budget`. Callers can narrow predicate and depth.
An undisclosed endpoint does not become a missing-edge count or a candidate.

The native view is a pure, repeatable projection. Invalid IDs and duplicate
project, organization, category or override declarations reject the selected
input with stable diagnostics. Inheritance disagreement is a field result;
other fields remain available. Advisory placement and bounded traversal
report their own diagnostics. Sort the completed diagnostics by code and
subject. Reading or validating the declarations does not run the program.

## Observation and persistence boundary

Publication and acquisition use The Index. A production catalogue operation
must authorize scope before resolving aliases, computing inheritance,
expanding relationships or aggregating. It must not pass mixed-authorization
records into this projector or use its result as an authority grant. A
selected source can contain multiple declarations for a common disclosure
scope. Split declarations across separately classified Index scopes when
readers differ. Persist authored declarations and overrides separately from
acquisitions so an incomplete refresh cannot replace an override.

Filesystem discovery, Git checkout state, forge work and development session
observations require independent acquisition grants. Store each with its
source and observed-at time. A host-specific checkout has a host key and a
checkout key distinct from the project key. Repeated checkouts and worktrees
can share a project identity without conflating paths, volumes, availability
or development state. A missing or unreadable volume retains its last
verified observations and an unavailable/stale outcome. A filesystem hint
for an ordinary working-tree path can invalidate dirty state even when HEAD,
the index and refs have not changed. Missed or coalesced hints converge via
the Index reconciliation procedure when a scope is again available.

Apply authorized authored records using Index publication. Refresh and
recovery require the corresponding Index operations and source adapters.
A multi-scope catalogue needs an authorized view for the full selection.
The `indexed` entry accepts a single authorized declaration record and
projects only its assertions. A migration can first
map declarations to stable IDs and compare their selected views using the
same authorization scopes. Persist host evidence separately and retain its
last-known state until each connector can verify coverage. Readback of alias
ambiguity, overrides, and unavailable mounts is required before switching an
existing consumer to the native results.
