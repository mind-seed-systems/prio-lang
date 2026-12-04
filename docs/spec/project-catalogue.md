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
| `Checkout` | Declared checkout ID, project, host, volume and kind. A linked checkout names its primary checkout on the same host and project. |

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

### Observations and freshness

The native `observed` entry reads the selected declaration record and
resolves the project before opening any observation source. Its `sources`
input lists exact Index references and their scopes. It returns the existing
declaration view, selected declared checkouts, and a list of typed, scoped
observations. The checkout key is unique in the declaration set. Multiple
hosts and linked worktrees can use the same project ID. The optional host
selector limits checkout, host, volume, Git and session results to that host.
Forge evidence concerns the repository and remains project-wide.

| Observation | Evidence carried |
| --- | --- |
| Availability | Separate host, volume and checkout states for visible bindings. Host availability can be current while an observed volume is unavailable. Neither changes project lifecycle. |
| Local Git | Selected checkout, branch, revision, dirty state, shallow status, and optional divergence from a named cached tracking ref. |
| Forge | Branch, issue, pull request or workflow run key, optional state and revision. A retained GitHub Index item binds to `forge:github.com:<repository_id>` using the connector's verified repository ID. The current Index acquisition time supplies the observation timestamp. Provider names and item update timestamps do not supply this binding or timestamp. |
| Session | Selected checkout, stable session key, status, and an optional task key. State comes from the source that owns the session evidence. |

Read the authorized resource before parsing its data. A denied observation
source, absent reference, or reference outside its selected scope produces
no row, marker or count. An authorized malformed batch or unavailable Index
fails the operation. Result rows name the authorized source scope, resource
reference and supplying revision. The source scope comes from the exact
authorized read. The batch cannot supply its own issuer. The operation reads
each source independently and exposes the revision supplying each result.

An authored `ObservationBatch` is a checked record with a version, one
evidence kind, source acquisition state and check time. Every observation
has its own acquisition and expiry times in Unix seconds. A freshness
window is 1 to 86,400 seconds. For raw retained GitHub items, supply the
window in the source selection. A verified claim before its expiry is
`fresh`. Expired, future-dated or Index-stale claims are `stale`. When a
source records an unavailable acquisition, its claims remain visible with
their original acquisition times and `unavailable` freshness. The row also
names the most recent source check time. Contradictory fresh availability
values for the same subject and acquisition second are `conflicting`. The
view retains both authorized claims. A fresh measurement that reports a
volume as unavailable is distinct from an unavailable evidence source.

The view accepts up to 16 selected resources and 64 claims per authored
batch. It returns at most 256 authorized claims, ordered by subject and
exact source key. Repeated identical source selections coalesce. A source
with duplicate visible claims for one subject or a selection with conflicting
freshness windows fails. Declared checkout relationships and source claims
contain opaque keys and no physical locator field.

### Acquisition, publication and recovery

Register declarations and overrides using checked Index application. A
separately scoped publisher owns each `ObservationBatch` record and needs an
explicit `index.write` grant for its checked document. Schema validation
checks shape. The operator authorizes that owner and reviews the source's
acquisition grants and report handling. A publisher cannot establish an
issuer by adding a string to its batch. Publish the evidence from one source
in its own scope, since a grant can disclose the whole retained resource.

`capture-git` reads the authorized project declaration and verifies that the
selected project has the requested checkout. It separately requires
`git.read` for the checkout binding and calls the isolated Git observer.
The result is a checked batch to give to the approved publisher. Capture
performs no publication. The GitHub bridge reads connector evidence that
was already acquired with the corresponding GitHub grant. Filesystem,
host, storage and session publishers supply checked batches under their own
source authority. The catalogue query never probes a host, opens a checkout
or invokes a session.

A source publisher preserves its last verified rows when acquisition fails
or storage is unreachable. It can publish the new unavailable state and
check time while preserving original values and timestamps. Apply the
completed checked record atomically and replay the same record after an
uncertain acknowledgement. Keep each source's publication owner stable.
Authored declarations and overrides remain independent of observations.
Watcher hints for ordinary working-tree changes can trigger a new scoped
Git capture even when HEAD and Git metadata do not change. The reconciler
handles missed hints through a scheduled revisit and captures again after
an unavailable scope returns.

For migration, first map authored declarations and stable IDs, then persist
host and development evidence in independent scopes. Compare alias
ambiguity, overrides, checkout selection and unavailable volumes in the
authorized views before switching a consumer. Keep workspace permission and
physical placement enforcement at their existing host boundary.
