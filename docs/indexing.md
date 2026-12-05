# Indexing

Prio stores checked declarations, searchable text, extracted structure and
GitHub observations in PostgreSQL. [Try a filesystem scan](#filesystem-walkthrough)
or [run the GitHub fixture](#github-fixture-walkthrough) to see what remains
available after the acquiring process exits.

The host uses the calling program's checked document to apply records or scan
a source. The Prio extractor parses and checks indexed `.prio` documents as
data. Neither path compiles or runs scripts it finds, follows instructions in
indexed content, or gives scripts authority to act on those instructions.

## Status of this revision

| Part | State |
| --- | --- |
| Index declarations in documents | Implemented: [document format](spec/document.md#index-declarations) |
| Filesystem acquisition and path selection | Implemented and exercised against local file fixtures |
| GitHub acquisition | Implemented and exercised against scripted transport fixtures |
| Local Git acquisition | One-shot authenticated workers publish pinned commits from sparse checkouts through the retained Index |
| PostgreSQL store, declaration application, search and rebuild | Implemented and exercised against disposable PostgreSQL |
| Retained identities, revisions and evidence | PostgreSQL ledger with resumable import of recoverable step-1 data |
| Retained queries and graph | Single-source capability-scoped exact, structured, full-text, history and Markdown graph reads |
| Named reconciliation requests | Explicit synchronous claim, bounded retry and atomic committed-result replay |
| The `index.*` host functions | Implemented and specified in the [host interface](spec/host-interface.md#the-index) |

## Store and authority

The persistent index was adopted in **v0.0.3 — The Index**. The host opens
the connection named in its [index configuration](host-configuration.md#the-index)
on the first authorized call that needs the store. A later host process
opens its own session. Pointing both processes at the same database makes
previously committed rows available across runs. Index calls commit through
the host's reserved connection, outside any guest `db` transaction. Even
when a program applies records and scans a source in one invocation, those
calls commit independently.

The database must exist before the host connects. Initialize or upgrade it
with a trusted local writer before serving retained reads. The database role
that performs initialization needs privileges for its schema and migration
objects. Step 1 is the original store. Later steps add the retained evidence
schema, resumable import and explicit reconciliation requests. Versioned DDL
commits separately from the bounded backfill batches. The host checks the
migration ledger and refuses changed or newer history.

For an existing store, take a PostgreSQL backup and verify a restore before
cutover. Stop legacy host writers. If an active legacy transaction blocks the
migration fence, stop that writer and retry. A crash during import leaves the
resume point at the last committed batch. Re-run a trusted host operation to
continue. Old connected writers are refused by the database after the fence
is installed. Retire access from old readers separately because legacy reads
retain their compatibility behavior. Once a new writer has produced retained
evidence, recovery to the old host requires a planned restore of the pre-cutover
backup. Switching binaries alone would discard the meaning of new evidence.
The import preserves recoverable payload, hashes, locator state and available
timestamps. Subsequent additive migrations install worker policy, bounded
session staging, maintenance and typed relationship projections. Relationship
backfill also records its own durable checkpoint. Readers and workers wait
for both imports to complete. It marks imported evidence and starts history from what step 1
actually retained. It cannot restore text previously discarded by deletion.

The subagent contract must request the capabilities below and the host must
grant them. The [host interface](spec/host-interface.md#the-index) defines
the filters, result fields and errors for each operation.

| Operation | Capabilities |
| --- | --- |
| Legacy sources, document metadata or text, search hits, extracts, observations, or applied records | `index.read` |
| Retained resource, scoped queries and current relationships | `index.query:<namespace>/<source>` |
| Retained content revisions and acquisitions | `index.history:<namespace>/<source>` |
| Apply checked records and schemas or rebuild the store's derived data | `index.write` |
| Scan a filesystem source | `index.write` and `fs.read` covering the root |
| Scan named GitHub repositories | `index.write` and `github.read:<owner>/<repo>` for every repository |
| Scan a local Git content binding | Operator worker policy with an exact `git.content:<binding>` acquisition grant |
| Discover and scan the visible repositories of a GitHub owner | `index.write`, `github.read:<owner>/*` and read access covering each repository acquired |

The GitHub connector must be enabled for acquisition. With the CLI, choose
`--github gh` and provide `--ledger <path>` as documented under [GitHub access](spec/host-interface.md#access).
The index sends reads only, and the host's `gh` process handles authentication.
A later query of stored observations or files uses only `index.read` and
works with the acquisition connector disabled.

Legacy source queries and rebuilds use the namespace of the calling document.
`index.records` can read declarations across namespaces. Keep the legacy
whole-store grant for trusted local programs. Scoped calls check only the
explicit configured source before looking up IDs or returning results.
`visibility` remains descriptive metadata. Give guest SQL connections separate
roles without access to the index's schema and migration objects if they
reach the same database. Configured index access does not confer shell,
database SQL, source mutation or subagent-invocation powers.

### Restore a retained store

Restore the PostgreSQL dump into an isolated database while serving is
stopped. Use the same supported schema and verify the restored migration
ledger and intended database grants. Scoped readers also check the ledger
in their read snapshot. Restore the PostgreSQL roles as part of the deployment's recovery plan.
Grants bind a login name and its role OID. For a logical restore to a fresh
cluster, verify the identities of the destination roles and explicitly
repin any changed OIDs as the operator before enabling shared access.
Check exact resource IDs, retained
payload and requests against authorized reads from the backup point. Before
serving again, rotate the epoch as the database operator:

```sql
update prio_index.instance set serving_epoch = gen_random_uuid();
```

This preserves the Index UUID and rejects pre-restore continuations. The
PostgreSQL backup includes the cursor authentication key and retained data.
Protect it with the same authority as the source store. PostgreSQL dump and
restore qualification covers the retained store and pending request state.
It does not cover automated point-in-time recovery or reconstructing a lost
ledger from the live sources.

### Reconcile as a durable worker

Initialize the store using a trusted migration role before starting workers.
Provision a `prio_index.worker_grant` row as the database operator. Bind it
to the authenticated PostgreSQL role name and its current OID from
`pg_catalog.pg_roles`, a worker principal, a checked namespace and source,
the canonical owner document path and SHA-256, and the independent acquisition
capabilities. Permit only the intended `fs.read:<absolute directory>` or
`github.read:<owner>/<repository>` scopes. Set concrete item, byte, time and
schedule limits in the grant. Worker SQL roles need temporary table access
and the Index publisher privileges. The frontend checks the document and
reads its Index declaration without building or running any script.

```sh
prio index-worker source.prio --config host.toml --worker library --source documents
prio index-worker source.prio --config host.toml --worker library --source documents --watch
prio index-worker source.prio --config host.toml --worker library --source documents --hint
```

A one-shot invocation takes a due or dirty claim. `--watch` starts with a
sweep, then uses filesystem hints for a filesystem source and the configured
schedule for filesystem and GitHub sources. GitHub acquisition also requires `--github gh`.
On Linux the observer subscribes to pinned directory descriptors and filters
ordinary file hints using the declared selectors. Directory changes, overflow
and lost subscriptions prompt revalidation. A periodic full sweep recovers
missed hints and a volume that returns. A failed acquisition leaves the prior
view available as stale and can be retried on the next schedule. The hint
command only coalesces durable queue state and wakes the authorized listener.
A lost notification leaves the queue in PostgreSQL for recovery. A newly
started worker always wakes to reconcile its source.

Claim, acquisition and publication use the shared maintenance lock and the
source lock. Acquisition writes bounded batches to a private per-session
PostgreSQL stage. Losing the session discards the stage. Readers keep the
previous committed view until the new publication and the durable request
result commit together. The final transaction checks the source generation,
attempt and current operator grant revision. A revoked worker closes only
its interrupted attempt and leaves retained content and the publication
watermark in place. A later authorized claim can recover the request.

### Publish a local Git source

Configure an exact [Git content binding](host-configuration.md#local-git-content-bindings)
and obtain its current pin with:

```sh
prio index-worker --config host.toml --git-content-binding-sha256 release-notes
```

Name the binding in the checked declaration and replace the example digest
with the resulting value:

```prio check
# Release notes
prio: 0.0.3
namespace: example.release

## index notes
source: local-git
binding: release-notes
binding-sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
extract: [text, prio]
```

Apply Index migration 11 through the trusted migration role before starting
the worker. Provision the exact worker database role and OID, namespace and
source, checked document path and SHA-256, and the independent acquisition
grant `git.content:release-notes`. Keep role and connection setup under
the [shared policy rules](#shared-role-and-policy-setup). Reconcile once:

```sh
prio index-worker source.prio --config host.toml --worker library --source notes
```

The source identity binds the approved checkout and the complete exact path
selection. To publish another commit for that source, update the host
binding commit, recompute its pin and authorize the new checked document digest.
Preserving the same selection preserves the resource identities and history.
Use a new source for a changed selection. A local Git worker takes one
claim per invocation. Use `--hint` before the invocation to request
reconciliation when the source has no due claim.

Acquisition from a sparse checkout verifies every selected object before
staging the complete set. The commit ID is retained in each document's
acquisition provenance. Missing objects, unsupported entries, breached
limits and worker revocation prevent new document publication. A failed
attempt can be visible in status while the previous revisions remain
available. An absent selected path supplies no deletion evidence.

### Shared role and policy setup

Use authenticated Unix sockets for local operators, or TLS with an explicit
CA and verified host for TCP. Provision separate PostgreSQL logins and a
reserved Index connection for worker, reader and operator processes. Give
ordinary guest database roles no Index schema, table or function privileges.
Allow a scoped reader to select the required retained projections, migration
ledger and readiness row. Grant `EXECUTE` on `prio_index.read_policy` to
scoped reader roles. Provision an exact program/document pin and permitted
source in `prio_index.reader_grant`; history is a separate permission.

On an initialized store, enable `prio_index.policy_mode.require_scoped` as
the operator before using shared roles. Authorize a checked declaration or
observation publisher by exact authenticated role, namespace, document path
and digest in `prio_index.author_grant`. Give only that publisher's reserved
connection the required Index writer privileges and access to
`prio_index.author_write_allowed`. Worker privileges include the staged
publisher relations, the role-restricted grant and queue, and access to
`prio_index.worker_policy_fence`. The ordinary guest connection map omits
the reserved Index alias. Use a distinct operator configuration to initialize
schema and provision policy. A policy edit and an in-flight publication are
ordered by their PostgreSQL row lock. Read pages use the policy and retained
view from the same snapshot. A change to an unrelated grant leaves an
otherwise valid cursor usable.

### Provision a catalogue worker

Configure each source in its own pinned `catalogue-publish` definition.
The worker grant covers one `namespace/catalogue:<source>` and one exact
acquisition capability. The publisher role selects its worker grant, queue,
migration ledger and readiness rows. It updates its worker queue and can
execute `prio_index.worker_policy_fence`. The reserved Index connection
also has the retained publisher privileges for `instance`, `publication`,
`source`, `root`, `resource`, `location`, `payload`, `revision`, `acquisition`,
`resource_current` and `catalogue_receipt`. The publisher uses that connection
for its source transaction and never lends it to a guest.

Catalogue publishers commit one private `ObservationBatch` and its request
receipt through the retained Index ledger. Use the resulting explicit scope
and stable record reference in the native catalogue. Migration 10 adds the
publisher source type and receipts. See the [publisher contract](spec/project-catalogue.md#run-an-operator-publisher)
for the definition, lifecycle and recovery rules.

### Retain and rebuild under the operator role

Provision the exact authenticated operator role and its current OID in
`prio_index.maintenance_operator`, and grant that role `EXECUTE` on the
operator function. Keep its Index connection reserved in a separate
operator configuration. `prio index-admin` accepts the following operations,
with an explicit `--config` and `--scope namespace/source`.

| Operation | Input |
| --- | --- |
| `policy` | `version`, `min_age_seconds`, `keep_revisions`, `reason` |
| `pin` | `request_id`, `resource_id`, `revision`, `hold_seconds` if needed, `reason` |
| `unpin` | `request_id`, `reason` |
| `preview` | `version`, optional `limit` |
| `expire` | `version`, `request_id`, `reason`, optional `limit` |
| `replay` | Optional `resource_id` and `limit` |

Supply the record through `--input` or `--input-file`. Preview the bound
policy before expiring payloads. Versioned policies act on old retained
payloads with an audited idempotency key and preserve stable IDs, revision
metadata, acquisitions and the protected current, recent, pinned and
assertion-supported evidence. A payload used by another revision remains.
Replay uses stored extraction selections and verified text to restore
derived pointers and search vectors while sources are unavailable. Keep a
PostgreSQL backup for loss of the authoritative ledger itself.

## Kinds of information

The index keeps apart things that are easy to blur:

| Kind | What it is | Where it comes from |
| --- | --- | --- |
| **Text** | The characters of a document, searchable | Reading the document |
| **Structure** | What a parser found in a document: headings, keys, items of code | An extractor |
| **Observation** | The state of something outside, at the time it was looked at: an Issue, a branch, a workflow run | A source, with the time of retrieval |
| **Declaration** | What a `.prio` document states as a record | The author of the document |
| **Inference** | A conclusion a program drew, with the evidence it rests on | A program's own data |

Prio matches text with PostgreSQL full-text search. Extraction records what
each parser found and the outcome of running it. Semantic retrieval is a
[separate proposal](future-language.md#66-semantic-retrieval).

## Sources

An index declaration names a source:

- `local-git`: the exact approved file selection of an operator-pinned local
  Git commit, independent of the working-tree materialization.

- `fs`: a directory. The files under `root`.
- `github`: named repositories or the repositories visible to the host
  under an owner, plus the work-management evidence the declaration lists
  (`work`). The host reads a repository's numeric ID and default branch,
  resolves the branch to a full commit SHA, and requests that commit's tree
  and the blob IDs listed in it. It checks the identities returned by GitHub
  and the listed blob size. Symbolic links and submodules are unsupported
  entries. Work observations are collected from separate listings and have
  their own retrieval times.

Filesystem and GitHub declarations are inert until a program or worker
selects their checked declaration. A local Git declaration is selected by
its one-shot worker. The host resolves the declaration from the checked document.
A filesystem root is relative to that document. A GitHub scan needs a read
grant for each repository, and wildcard discovery also needs the owner-wide
grant. See [the host interface](spec/host-interface.md#the-index).

A source is identified by its namespace and declaration name and owned by
the declaring document's canonical path. A second document claiming that
source returns `index.conflict`.
The store keeps each scan attempt and the configuration and coverage used
for it. Documents are identified by source and relative path. A GitHub path
also includes the lowercase repository, as `owner/repo/path`. The
document's `revision` is the selected commit SHA when the content was last
verified. A filesystem document carries a content hash and retrieval time
after a successful read.

GitHub work observations have singular kinds `issue`, `pull`, `branch`,
`run`, `release` and `milestone`. The store keys an observation by source,
immutable repository ID, kind and provider item. The displayed key uses
`owner/repo/<item>`. The item is an Issue, pull request or milestone
number, a branch name, or a run or release ID. `remote_version` uses the
branch tip SHA, the item's update time, or a `sha256:` fingerprint of the
indexed fields when there is no provider version. `state` holds the recorded
provider state or workflow status. For releases it is `draft` or `published`.
Branches have no `state`. Observation data includes the repository name
and numeric ID. `retrieved_at` dates acquisition separately from scan
publication and file revision. An omitted work item retains its last recorded
observation. Check the retrieval time and scan coverage when using these
rows as evidence of current provider state.

The [proposed Index architecture](spec/index.md) extends this baseline with
stable identities and durable evidence. Its [PostgreSQL model](spec/index-postgresql.md)
and [implementation roadmap](index-roadmap.md) cover storage, migration and
acceptance.

## Which files

`include` and `exclude` are patterns on paths relative to the root, with `/`
between the parts of a path. A file is indexed when it matches an `include`
pattern (or there are none) and no `exclude` pattern.

| In a pattern | Matches |
| --- | --- |
| `*` | any run of characters within one part of the path |
| `?` | one character within one part |
| `[abc]`, `[a-z]`, `[!a-z]` | one character of, or not of, a set |
| `**` as a whole part | any number of parts, including none |
| anything else | itself |

`*.md` matches Markdown files at the root only; `**/*.md` matches them at any
depth; `drafts/**` matches everything under `drafts`. A pattern matches the
whole path, not a part of it. A malformed pattern is an error of the scan,
not a pattern that matches nothing.

Two rules hold whatever the patterns say:

- The directories of version control systems (`.git`, `.hg`, `.svn`, `.jj`)
  are not content and are not entered.
- A symbolic link is never followed. It is recorded as an entry that was not
  read, so a tree cannot lead the indexer outside its root. This holds for a
  tree that is changed while it is read, too: every file and directory is
  opened by its name inside the already open directory that holds it, never
  by a path from the root, and never through a link.

## Reading a directory

Files are reported in a fixed order: the files of a directory by name, then
its directories, each in the same way. The same tree is read the same way
every time.

Every selected file is reported, also when it has no content to give:

| Status | Meaning |
| --- | --- |
| `read` | The content was read. |
| `too-large` | Larger than `max-file-bytes`. The size is recorded, the content is not read. |
| `unsupported` | A symbolic link, or not a regular file. |
| `unreadable` | The operating system refused; the reason is recorded. |

A walk is **complete** when every directory under the root was listed to its
end and checked for changes during the walk. An inaccessible or changed
directory, an unclassified directory entry, a name that is not UTF-8,
more than 256 directory levels, or a stopped walk makes coverage incomplete.
A seen file can have an unreadable outcome in a complete walk.

## Scan publication and freshness

### Attempts and published coverage

The host takes a per-source lock and writes a `running` attempt with an ID,
run ID and configuration before acquisition. Readers can inspect that
attempt in the source entry's `last_scan` from `index.sources()` while the
previously committed data remains available. `complete` and `partial`
describe committed scans. They carry file counts, coverage and any problems
that limited coverage. The publication transaction commits the source
configuration, document changes, work observations, extracts, search data
and terminal attempt state together.

Filesystem coverage records the opened root, its scope identity and whether
the walk was complete. GitHub coverage records whether discovery completed
and, for each repository, its numeric ID, commit SHA, file coverage and
coverage by requested work kind. A truncated tree, missing listing page or
failed enumeration can commit a `partial` scan with what was acquired. The
repository snapshot and its work listings can have different completeness.
A selected file that cannot be read can still occur in a `complete` scan.

### Comparable coverage and deletion

A scan marks a previously present, unseen path `deleted` only when the
whole scan is complete, the current filters still select that path, and the
previous scope was covered. Filesystem scope is the normalized root and the
opened directory's device and inode. Replacing the root or excluding a path
leaves the old path unconfirmed. For GitHub, the numeric repository ID must
match a covered repository. An explicitly empty Git repository counts as
covered. A scan that is partial, even because a requested work listing is
incomplete, leaves all previously present unseen paths unconfirmed.
Confirmed deletions leave a `deleted` metadata row without text or extracts.

### Content freshness and retrieval

`present` describes a path. `stale` describes whether its content was
verified by the latest terminal attempt for the source. When a scan sees a
path but cannot read it, the row is `present` and `extraction` records the
reason. If the previous read was from the same scope, the row retains its
text, hash, revision and retrieval time when available. A path that has
never been read successfully is stale too. A successful reread of the same
bytes in the same scope refreshes the verification and retains the time
when those bytes were stored. Freshness reflects scan evidence, so a change
at the source becomes visible when a later attempt observes it.

Use `index.search` to find ranked full-text matches by source and
`index.read` to get stored text and provenance for a path. The search uses
PostgreSQL full-text matching with `simple` tokenization. Search and
`index.extracts` use present content that the latest terminal attempt
verified and extracts from the current versions. `index.read` exposes
stale or deleted rows for inspection. `index.observations` gives the last
recorded evidence for an item, with retrieval time and provider version.
See the [index API](spec/host-interface.md#the-index) for the full results
and available filters.

### Failures, cancellation and recovery

The host rechecks the filesystem root and each acquired GitHub repository's
identity before publication. If it cannot confirm the same identity, the
attempt fails. Failures or a cancellation detected before commit roll back
the acquisition transaction. An attempt that started is recorded as
`failed` with its reason where the database can be reached. Previously
stored content remains available to `index.read`, but a newer failed
attempt makes it stale for search and extract queries. An attempt still
marked `running` has no effect on freshness. If a host exits without
recording a terminal outcome, the next scan closes the abandoned attempt
as failed after acquiring the source lock.

Inspect the latest attempt and check `coverage`, `problems` or `reason`
before treating an empty result as evidence of absence. Resolve a source,
configuration or database failure and scan again to reverify the content.
If the source lock is held, `index.busy` is a retryable error. A
cancellation request is checked during acquisition and before publication.
An in-flight connector request may need to return before the host can act
on cancellation. If a process ends near commit, read back the latest
attempt before drawing conclusions about what was published. See [runtime
diagnostics](diagnostics.md#index-runtime-errors) for the error kinds.

## Rebuilding extracts

Repeated scans use the content hash to avoid re-extracting unchanged text
when the requested extractors and their versions still match. A rebuild
regenerates search vectors and reconstructs the extractors of the last
published declaration from retained text of present documents. It updates
missing or changed extracts, removes obsolete extracts and preserves
retrieval and freshness evidence. Scans and rebuilds coordinate through
source locks. Rebuild uses stored data and needs only `index.write`.
Acquiring sources again requires a scan.

Supply `source` and exact legacy `path` to rebuild only one stored
locator. Add `extractor` to refresh only that registered and configured
extractor. Targeted extraction updates the active retained projection and
its source's cursor watermark. It leaves acquisition evidence and other
extractors in place. The original source can be offline throughout.

## What content is

Content is **text** when it is valid UTF-8 and holds no zero byte. Anything
else is **binary**: the index stores the byte count and hash. Text is stored
for reads and rebuilds. Search covers all text through 192 KiB; the search
vector for a longer document uses its first 49,152 characters. This bound
keeps large documents within PostgreSQL's vector size limit.

## Extractors

An extractor reads text and reports elements: a kind, a name, a line and
data. A declaration lists the extractors to run (`extract`); the default is
`text`.

| Extractor | Reads | Elements |
| --- | --- | --- |
| `text` | every text | none: its contribution is the searchable text |
| `markdown` | `.md`, `.markdown` | `heading` (name: the title; data: `level`, `anchor`), `link` (name: the target; data: `text`, `image`). Fenced code is skipped. |
| `structured` | `.json`, `.yaml`, `.yml`, `.toml` | `key` for every scalar (name: its path, such as `jobs.verify.steps[0].uses`; data: `value`). YAML and TOML give the line. |
| `rust` | `.rs` | `rust.fn`, `rust.struct`, `rust.enum`, `rust.union`, `rust.trait`, `rust.impl`, `rust.mod`, `rust.type`, `rust.const`, `rust.static`, `rust.macro` (name: the path inside the file, such as `Point::new` or `tests::it_works`; data: `visibility`, and for functions `test`, `async`, `unsafe`, `parameters`) |
| `prio` | `.prio` | `prio.document`, `prio.record`, `prio.schema`, `prio.index`, `prio.subagent`, `prio.script` (name: the namespace or the section's name; data: what the section declares) |

For each document an extractor says one of three things, and the index
records which:

| Outcome | Meaning |
| --- | --- |
| `ok` | It read the document. A note says what was left out, if anything. |
| `not-applicable` | The document is not of a kind this extractor reads. |
| `failed` | It is of that kind and could not be read as one. The reason is recorded: a YAML file that does not parse, Rust that is not valid Rust, a `.prio` document with errors. |

Extractors have versions. An extract made by another version of its
extractor is out of date and is made again when the index is rebuilt.

The `rust` extractor parses the declarations in a file without compiling
it. It skips comments and strings as item sources and leaves macros
unexpanded. It names an `impl` by its trait and type without their generic
arguments. The `prio` extractor uses the `prio check` frontend. Unsupported
versions and unrecognized document syntax, including the specified
[PNBS 0.0.2 format](pnbs.md), produce a `failed` extraction with a diagnostic
note. Successfully acquired text remains available independently of that
extractor's failure.

### Limits

Indexed content is written by anyone. What an extractor does with a document
costs time and memory in proportion to the size of the document, whatever
the document holds, because each of these is bounded:

| Limit | Value | Beyond it |
| --- | --- | --- |
| Elements recorded for one document by one extractor | 5 000 | The rest are counted; the extract says how many there were |
| Characters of one recorded value | 400 | The value is cut and marked `truncated` |
| Characters of one recorded name or path | 1 000 | It is cut and ends in `…` |
| Nesting of values in YAML, TOML and JSON | 128 | The document is not read: `failed` |
| Values one YAML text may describe, counting what aliases repeat | 1 000 000 | `failed` |
| Bytes of text that aliases add to a YAML text, counting the copies kept for them | 16 MiB | `failed` |
| Scopes (modules, `impl`s, traits) followed into each other in Rust | 64 | Deeper scopes are not read; the extract says so |
| Nesting of lists and records, and of types, in a `.prio` document | 64 | The document has an error: `failed` |

No extractor follows the nesting of a document by calling itself once per
level, so a document cannot exhaust the stack of the host by nesting deeply.

How YAML and TOML are read is part of the host interface:
[structured text](spec/host-interface.md#structured-text).

## Declared records

`index.apply()` stores the checked records and schemas of the calling
document with their declaration path and source SHA-256. It reconciles the
document's declarations atomically. Unchanged records are reused. Removing
a declaration removes only a row owned by that document. If another
document in the same namespace owns the record ID or schema name, the
operation fails with `index.conflict`.

Use `index.records` to retrieve applied records and their associated schema
names. A record discovered in scanned `.prio` content is a `prio.record`
element available through `index.extracts`. A scan never applies the
declarations of an acquired document.

## Disposable PostgreSQL setup

Run the filesystem example from the repository root in `nix develop` with
Bash, as a regular user. The setup builds the CLI and starts a fresh
PostgreSQL cluster with peer authentication in a private temporary
directory. It listens only on a Unix socket. The same setup can be used
with the [PostgreSQL integration examples](../examples/README.md).

```sh
set -e
cargo build --locked -p prio-cli

umask 077
index_demo=$(mktemp -d /tmp/prio-index.XXXXXXXX)
finish_index_demo() {
  if pg_ctl -D "$index_demo/db" status >/dev/null 2>&1; then
    pg_ctl -D "$index_demo/db" -m fast -w stop || return
  fi
  rm -rf -- "$index_demo"
}
trap finish_index_demo EXIT

initdb --username="$(id -un)" --auth-local=peer --auth-host=reject \
  --encoding=UTF8 --locale=C -D "$index_demo/db"
pg_ctl -D "$index_demo/db" -l "$index_demo/postgres.log" \
  -o "-c listen_addresses= -k $index_demo -p 54329" -w start
createdb --host="$index_demo" --port=54329 --username="$(id -un)" knowledge
cat > "$index_demo/host.toml" <<EOF
[connections.knowledge]
url = "host=$index_demo port=54329 user=$(id -un) dbname=knowledge"

[index]
connection = "knowledge"
EOF
```

## Filesystem walkthrough

[The example program](../examples/indexing/persistent.prio) declares a
typed `guide.lantern` record and a `notes` source. The program and its one
Markdown fixture are copied into the temporary directory so the walkthrough
can change the fixture freely. A contract's `fs.read:./sample` request is
relative to the program document. A command-line grant is relative to the
working directory, so the walkthrough supplies an absolute path.

With the shell and database from the [setup](#disposable-postgresql-setup),
copy the inputs and define the three actions. Each call to `run_index_demo`
launches its own `prio run` process and writes a distinct run report.

```sh
mkdir "$index_demo/sample"
cp examples/indexing/persistent.prio "$index_demo/"
cp examples/indexing/sample/lantern.md "$index_demo/sample/"

run_index_demo() {
  local action=$1 label=$2
  shift 2
  PRIO_CACHE_DIR="$index_demo/cache" ./target/debug/prio run "$index_demo/persistent.prio" \
    --config "$index_demo/host.toml" --input "{\"action\":\"$action\"}" \
    --out-dir "$index_demo/build" --report "$index_demo/$label.json" "$@"
  cat "$index_demo/$label.json"
}

populate_index_demo() {
  run_index_demo populate "$1" --grant index.write \
    --grant "fs.read:$index_demo/sample"
}

populate_index_demo first-scan
run_index_demo query current --grant index.read
populate_index_demo same-content
run_index_demo rebuild rebuild --grant index.write
```

Compare `detail.values[0]` in the reports. The first run applies one
record and a complete scan adds `lantern.md`. The next run retrieves the
record, the `Lantern care` heading, the search hit for `lantern` and the
stored text with `stale = false`. It uses no source grant. The repeat
reports `changed = 0` for the apply and `unchanged = 1` for the scan.
Rebuild uses stored text with only `index.write`, and reports zero extract
changes because the fixture's extracts are already current. The CLI may
report contract requests that the current action does not need or receive.

In the same disposable directory, make the file one byte larger than the
default 1 MiB read limit, then remove it and scan again.

```sh
head -c 1048577 /dev/zero > "$index_demo/sample/lantern.md"
populate_index_demo oversize-scan
run_index_demo rebuild stale-rebuild --grant index.write
run_index_demo query stale --grant index.read

rm -- "$index_demo/sample/lantern.md"
populate_index_demo deletion-scan
run_index_demo query deleted --grant index.read
```

The oversize scan is complete with `unreadable = 1`. The query still finds
the path and its previous text by direct read, with `state = "present"`,
`stale = true` and extraction status `too-large`. Rebuild leaves that
freshness unchanged. Search and headings are empty. After deletion in the
same root with the same filters, the scan reports `deleted = 1`; the next
query returns `state = "deleted"` without text. The applied record is still
there because it belongs to the program document.

When finished, exit the dedicated shell or run `finish_index_demo` to stop
the server and remove the temporary directory.

## GitHub fixture walkthrough

[The GitHub program](../examples/indexing/persistent-github.prio) acquires
`README.md` and an Issue from a fictional repository using
[scripted transport responses](../examples/indexing/github-index-fixture.json).
The fixture path is provided by the test host. The CLI's GitHub adapter
choices are `off` and `gh`, so use the test instead of connecting to a
live repository. From the repository root in `nix develop`, run as a
regular user.

```sh
cargo test --locked -p prio-cli --test index github_example_persists_the_fixture_snapshot_for_a_query_without_github
```

The test starts its own disposable PostgreSQL server. The first guest run
uses `index.write` and `github.read:example-org/sample-repo`. It checks that
the acquisition completes and that every scripted request is a read. A
separate `prio run` process opens the same store using `index.read` alone
and reports the committed file at `example-org/sample-repo/README.md`, its
commit SHA, and the closed Issue `example-org/sample-repo/7` with repository
ID `1001` and its provider update time. The stored coverage identifies the
same repository and revision and marks both its file tree and Issue
listing complete. The test uses no GitHub credentials or network calls.

For loss-of-coverage and repository replacement scenarios, run the
[host fixture tests](../crates/prio-host/tests/index_github.rs).

```sh
cargo test --locked -p prio-host --test index_github
```
