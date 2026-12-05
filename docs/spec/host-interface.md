# The host interface

Interface version 0.0.7, protocol version 1. This document is normative for the
boundary between a compiled Prio program and its host. The single definition
of the function list is `crates/prio-rt/src/api.rs`; this document describes
it.

A compiled program computes. For everything else it sends a request to the
**host**, the process that started it, and waits for the answer. The program
holds no credentials, opens no files and no sockets, and cannot name anything
the host does not hand it.

## Status of this revision

| Part | State |
| --- | --- |
| Protocol, value encoding, capabilities, isolation, limits, cancellation | Implemented |
| `parse.*`, `encode.json`, `hash.sha256`, `prio.*`, `clock.now`, `out.write` | Implemented |
| `db.*` | Implemented for PostgreSQL with Unix sockets and configured verified TLS. |
| `github.*`, `effects.*` | Implemented. The public verification suite uses scripted responses. A host provides the functions when configured for [GitHub access](#access). |
| `agent.*` | Implemented with two adapters: `disabled` (the default; every call fails with `agent.unavailable`) and a recorded `fixture` for tests. There is no adapter for a live system: see [Orin integration](../orin.md). |
| `index.*` | Implemented with a host-owned PostgreSQL store across runs. Filesystem scans use a granted root. GitHub acquisition is covered by scripted transport fixtures. Operator workers acquire pinned local Git sources. |

## Protocol

The program's standard input and output are the channel. Each message is one
line of JSON. The program speaks first.

| From | Message | Reply |
| --- | --- | --- |
| program | `{"op":"hello","protocol":1,"build":KEY,"interface":"0.0.7"}` | The input, or a refusal |
| program | `{"op":"call","fn":NAME,"args":[…]}` | A result |
| program | `{"op":"print","text":TEXT}` | none |
| program | `{"op":"finish","ok":true,"values":[…]}` | none |
| program | `{"op":"finish","ok":false,"kind":"error"\|"cancelled","message":TEXT,"error":VALUE,"traceback":[…]}` | none |

A reply is `{"ok":true,"values":[…]}` or `{"ok":false,"error":{…}}`. A reply
with `"cancelled":true` tells the program that the run is cancelled.

On `hello` the host checks that it supports the protocol and interface and
that `build` is the build key of the manifest it was given. The old interface
label `0.2` names the same function table as `0.0.2` and is accepted for
previously built programs. A program that is not the build its manifest
describes is refused and never receives its input. Before starting the
program the host verifies its executable hash against the manifest.

The program's standard error is not part of the protocol. The host collects
it (bounded) and shows it when a program ends without reporting an outcome.

## Values at the boundary

| Prio value | JSON |
| --- | --- |
| `nil` | `null` |
| boolean | `true`, `false` |
| integer | a number without fraction or exponent |
| float | a number with a fraction or an exponent; must be finite |
| string | a string; must be valid UTF-8 |
| table used as a list | an array; missing positions are `null` |
| table used as a record | an object, keys in insertion order |
| host handle | `{"$prio":"handle","class":…,"id":…}` |

- An integer and a float stay distinct in both directions: `1` is an integer,
  `1.0` is a float. An integer outside the 64-bit range arrives as a float.
- A table with no entries has no shape. It is sent as `[]`, and the host
  accepts it wherever a list or a record is expected.
- Values with no encoding cannot cross: a function, NaN or an infinity, a
  string that is not UTF-8, a table that has both list positions and named
  fields, a record with the key `$prio`. Sending one raises an error in the
  program; the call is not made.
- `null` is `nil`: a record field that is `null` is absent, and a list
  position that is `null` is a hole.
- A function returns as many values as the host sends. A result that is
  `nil` is a value: `select("#", parse.json("null"))` is 1.

## Capabilities

A subagent's contract lists the capabilities it **requests**. The host is
given the capabilities it **grants** to a run. A call is allowed when the
capability it needs is covered by both lists; otherwise it fails with
`capability.denied`, and the error says which side is missing. A program can
neither use what its contract did not declare nor obtain something by
declaring it.

| Capability | Allows | Argument |
| --- | --- | --- |
| `db:<connection>` | Using a database connection the host has configured | The connection's name; `*` matches any run of characters |
| `index.read` | Legacy whole-store index reads | — |
| `index.query` | Read a retained Index source | `namespace/source` |
| `index.history` | Read retained revisions and evidence for a source | `namespace/source` |
| `git.read` | Observe a host-bound Git checkout | Checkout ID |
| `git.content` | Read a host-bound exact local Git commit selection | Exact content binding ID |
| `index.write` | Scanning sources, storing declarations and rebuilding derived data | — |
| `fs.read:<directory>` | Indexing files under a directory | A path; covers everything inside it |
| `github.read:<owner>/<repo>` | Reading a repository and its work-management state | `owner/*` covers an owner's repositories |
| `github.issues:<owner>/<repo>` | Creating and updating Issues and their comments | as above |
| `github.pulls:<owner>/<repo>` | Creating and updating pull requests | as above |
| `clock` | Reading the time | — |
| `out.write` | Writing documents to the run's output directory | — |
| `subagent.discover` | Listing other subagents | — |
| `subagent.invoke:<namespace>/<name>` | Invoking another subagent | The subagent |

Functions without a capability (parsing, encoding, hashing, the program's own
declarations) compute from their arguments and from the program's own build;
they reach nothing else.

`prio run` takes grants from `--grant <capability>` (repeatable), from
`--grant-requested`, which grants what the contract requests, and from the
[host configuration](../host-configuration.md), which can grant capabilities
to the subagent of one document. A grant there names the document by its
path, and may pin its content: the namespace and name a document gives its
subagent are the document's own claim, and are never enough. A program such
a grant reaches is built afresh for the run, never taken from a build
directory. A run has all of them together. Granting is an act of the person
running the host.

## Isolation and limits

The host runs the program:

- in new user, mount, PID, network, IPC, UTS and cgroup namespaces
  (bubblewrap), with a read-only root file system that contains the executable
  and nothing else, no network interface but an isolated loopback, all
  capabilities dropped and no inherited environment (only `PWD` is set);
- under resource limits (`prlimit`): address space, CPU time, open files, no
  core dumps;
- where a systemd user manager is available, in its own cgroup scope with a
  memory limit and a task limit;
- under a wall-clock limit, enforced by killing the program.

The executable is statically linked, which is why it needs no other file.

**What this is not.** There is no system-call filter: the program can make
any system call the kernel allows an unprivileged process in empty namespaces.
A kernel vulnerability reachable from there is not mitigated. `--isolation
none` runs the program as an ordinary child process with no namespaces; the
run report says so. Every run report lists the layers that were applied, so
"isolated" is always a statement about a particular run.

The limits of a run are the host's, tightened by the contract's `timeout` and
`memory` when those are smaller.

## Cancellation

A run is cancelled when whoever started it says so. `prio run` cancels its
run when it receives an interrupt (SIGINT) or a termination signal (SIGTERM),
and then exits with status 130. The launcher creates a separate session
before starting the sandbox wrappers. Terminal interrupts reach the host.
The host ends the isolated process group when forced cancellation is due.

When a run is cancelled, the host answers the program's next call with a
cancellation instead of performing it. The program unwinds: cancellation is
not an error and `pcall` does not catch it. If the program does not reach a
host call within two seconds, the host kills it. A contract with
`cancellation: immediate` is killed at once.

A call that is in progress when the run is cancelled is interrupted where the
host can interrupt it, and is then answered with the cancellation like a call
that was never started. A database statement is such a call. It is
interrupted in the same way when the run reaches its wall-clock limit; the
program is killed then and gets no answer.

A cancelled run leaves the database as its last committed transaction left
it: an open transaction is rolled back. An external effect that was already
sent is not undone; its outcome is in the ledger.

## Errors

A failed call raises a record:

| Field | Meaning |
| --- | --- |
| `kind` | A dotted name: `capability.denied`, `db.constraint`, `github.conflict`, … |
| `message` | For people |
| `retryable` | `true` when making the same call again may succeed without anything else changing |
| others | Depend on the kind: `sqlstate`, `capability`, `problems`, … |

Kinds every function can produce: `capability.denied`, `host.bad_argument`,
`host.unavailable` (this host does not provide the function),
`effect.in_transaction`.

## Functions

### Parsing, encoding, hashing

No capability. These read nothing but their arguments.

| Function | Result |
| --- | --- |
| `parse.json(text)` | The value. Fails with `parse.error`. |
| `parse.yaml(text)`, `parse.toml(text)` | The value, read as described under [structured text](#structured-text). Fails with `parse.error`. |
| `parse.markdown(text)` | `{headings = [{level, text, line, anchor}], links = [{text, target, line, image}]}`. Fenced code is skipped. |
| `parse.prio(text)` | `{namespace, language, records, schemas}` from checked Prio declarations. Fails with `parse.error`. |
| `encode.json(value [, {pretty = true}])` | JSON text |
| `hash.sha256(text)` | Lowercase hexadecimal digest |

#### Structured text

YAML and TOML become the values JSON would give. Where a lenient reading
would change what a text says, the text is refused with `parse.error`
instead.

**YAML** is read by the core schema of YAML 1.2:

- A text holds one document. An empty text, or one of comments only, is
  `nil`. A second document in the same text is an error.
- An unquoted scalar is `null` (`null`, `~`, or nothing), a boolean (`true`,
  `false`), an integer (decimal, `0x…`, `0o…`), a float, or else a string.
  `yes`, `no`, `on` and `off` are strings. A quoted or block scalar is a
  string. `.inf` and `.nan` have no value here and are errors.
- A key is the text that was written: `on:` is the key `"on"`, `1:` is the
  key `"1"`. A key that is a list or a mapping is an error, and so is a key
  written twice in one mapping. Keys keep their order. `<<` is an ordinary
  key: there are no merge keys.
- An alias repeats the value its anchor names. A text may describe at most
  1 000 000 values, counting what aliases repeat, nested at most 128 deep,
  and aliases may add at most 16 MiB of text to it.
- Of tags, the ones of the core schema are accepted (`!!str` makes a string
  of any scalar). Any other tag is an error: a tag names an application
  type, and Prio constructs none.

**TOML** tables are records and arrays are lists. An integer is an integer
(64-bit; beyond that is an error), a float a float (`inf` and `nan` are
errors). A date or a time is a string, in the form it was written. Keys keep
their order.

#### Prio declarations

`parse.prio` checks the supplied document's declarations with the current
frontend. Scripts remain inert and package imports stay unresolved. The
result gives the declared language label, document namespace, records in
source order (`{id, schema, data}` as in `prio.records`) and a map from schema
name to field names and rendered types. References use the existing
`{"$ref":"namespace/id"}` form. A document-local unqualified reference
receives the document namespace. Reference resolution across documents is
an Index operation.

The call accepts up to 256 KiB of text. It enforces budgets for record-schema
checking and namespace expansion in references, and rejects record values
with the reserved wire key `$prio`. If the frontend reports declaration
errors, `parse.error` carries the first error's `code`, one-based `line` and
`column`, and a `reason` limited to 512 characters. Unsupported formats and
budget errors also use `parse.error`.

The [compiled example](../../tests/conformance/prio/parse_prio.prio) shows
typed data, references and access to a document with dormant script content.

### The program's own declarations

No capability: this is the program's own document.

| Function | Result |
| --- | --- |
| `prio.check(schema, value)` | `value`, if it conforms to the schema of the document. Otherwise fails with `schema.mismatch`; `problems` lists what is wrong and where. |
| `prio.records([schema])` | The records the document declares: `[{id, schema, data}]`, optionally only those of a schema. |
| `prio.run()` | `{run_id, namespace, subagent, version, build}` |

### Clock and output

| Function | Capability | Result |
| --- | --- | --- |
| `clock.now()` | `clock` | `{unix = seconds, iso = "2026-11-30T02:04:05Z"}`. Time is an input from outside: a run that reads it is not reproducible from its inputs alone. |
| `out.write(name, text)` | `out.write` | Writes a document into the run's output directory. `name` is a relative path of letters, digits, `-`, `_`, `.` and `/`. Returns `{name, bytes, sha256}`. |

### Databases

PostgreSQL. Capability `db:<connection>`. The host's
[configuration](../host-configuration.md) defines each named connection; a
program receives an opaque connection handle. A configured TLS connection
verifies the PostgreSQL server name and chain against an operator-selected
CA bundle. The host uses the same verification for statement cancellation.

The [transaction example](../../examples/integrations/postgres-transaction.prio)
uses a parameterized insert and reads it back inside a transaction. The
[PostgreSQL walkthrough](../../examples/README.md#postgresql) runs it,
a parameterized query and an idempotent migration on a disposable server.

| Function | Result |
| --- | --- |
| `db.connect(name)` | A connection handle |
| `conn:query(sql [, params])` | The rows, as a list of records keyed by column name. The list also has `columns`, the column names in order. |
| `conn:exec(sql [, params])` | The number of rows affected |
| `conn:transaction(body [, {retries = n}])` | Runs `body(conn)` in a transaction and returns what it returns |
| `conn:migrate(set, steps)` | Applies the migration steps not yet applied; returns `{applied = [versions], current = version}` |
| `conn:close()` | — |

**Connections.** `db.connect` checks the capability before it looks the name
up: a program that may not use a connection learns nothing about it, not even
whether it exists. A name the host does not have fails with
`db.unknown_connection`, and a server that cannot be reached with
`db.unavailable`. Each call opens a session of its own. A handle is good for
the run that opened it, until `conn:close()`; a handle that is closed, or
that the run never had, fails with `db.bad_handle`. Every function checks the
capability again.

**Statements.** `sql` is one statement. `conn:query` returns its rows; a
statement that returns none gives an empty list. A record holds one value per
name, so two columns with the same name fail with `db.duplicate_column`: name
them apart with `AS`. `conn:exec` returns the count the server reports: rows
inserted, updated or deleted, rows returned for a `SELECT`, and 0 for a
statement that has no count.

**Parameters** are always passed separately from the SQL text (`$1`, `$2`,
…); there is no way to splice a value into a statement. `params` is a list:
its first item is `$1`. An item that is `nil`, and a parameter the list does
not reach, is `NULL`; more items than the statement has parameters is an
error. The server says what type each parameter has, and the host converts
the value to it or fails with `db.bad_parameter`, which names the `position`
and the `type`.

| PostgreSQL type | From Prio | To Prio |
| --- | --- | --- |
| `boolean` | boolean | boolean |
| `smallint`, `integer`, `bigint` | integer in range | integer |
| `real`, `double precision` | integer or float | float |
| `numeric` | integer, or a string holding a decimal | **string**, exactly as PostgreSQL prints it |
| `text`, `varchar`, `name` | string | string |
| `json`, `jsonb` | any value | the value |
| `timestamptz` | RFC 3339 string | RFC 3339 string in UTC |
| `timestamp` | `YYYY-MM-DDTHH:MM:SS[.ffffff]` | the same form, without a zone |
| `date` | `YYYY-MM-DD` | `YYYY-MM-DD` |
| `uuid` | string | string |
| arrays of the above | list | list |
| `NULL` | `nil` | absent from the row |

A decimal is a string on purpose: Prio has integers and binary floats, and
neither holds `12.50` exactly. A column of another type fails with
`db.unsupported_type`, naming the column; cast it in SQL. A float that is NaN
or infinite cannot cross the boundary.

Nothing is guessed, and a value that does not fit its type is refused:

- Nothing is converted between kinds beyond what the table says: an integer
  may be sent where a float or a decimal is expected, but a float is not an
  integer even when its value is whole, a string is not a number, and a
  number is not a string.
- A number sent to a `real` or a `double precision` becomes the nearest value
  of that type, as a cast in PostgreSQL makes it: a float sent to a `real` is
  rounded to the precision of `real`, and an integer beyond 2^53 may lose its
  last digits. A number outside the range of `real` is not sent to one. A
  `real` arrives as the float with the same value, which is usually not the
  float its shortest decimal form would give: `0.1::real` is
  `0.10000000149011612`.
- A decimal sent as a string is digits with an optional `-` in front and an
  optional fraction: no exponent, no spaces. Every digit is kept, also
  trailing zeros. `NaN` and the infinities of `numeric` arrive as PostgreSQL
  prints them and cannot be sent.
- Timestamps and dates cover the years 0001 to 9999. A `timestamptz` is sent
  with `Z` or an offset `±HH:MM` and always arrives in UTC, with `Z`,
  whatever the time zone of the session. The fraction of a second has six
  digits on arrival and is left out when it is zero. PostgreSQL keeps
  microseconds: a finer fraction is refused rather than rounded.
- A `uuid` is sent in the form `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, in
  either case, and arrives in lower case.
- An array has one dimension. An element that is `NULL` is a hole in the
  list.
- JSON holds data, nested at most 100 levels deep in either direction. Its
  numbers are integers and floats as everywhere at the boundary, and a number
  that no float can hold does not cross. A value with a host handle in it is
  not sent, and a value from the database in which a record has the key
  `$prio` does not cross.
- Text holds no zero byte, because PostgreSQL text has none.
- `nil` is `NULL` for a parameter of any type, also of a type that cannot be
  sent otherwise.

Whether the columns of a result can cross is known before the statement
runs: a statement with a column of an unsupported type, with two columns of
one name, or with a column named `$prio` (`db.unrepresentable`) is refused
and has no effect. Whether a value can cross is known only once the
statement has run. A value that cannot — a float that is not finite, an
`infinity` timestamp, a year outside the forms, an array of more than one
dimension — fails the call with `db.unrepresentable` (for the array,
`db.unsupported_type`), and what the statement did stays done, or is the
transaction's to roll back.

**Transactions.** `conn:transaction(body)` begins, calls the body and commits.
If the body raises, the transaction is rolled back and the error propagates.
With `retries = n`, a transaction that fails with a serialization failure or
a deadlock is run again, up to `n` more times.

A connection has at most one open transaction. **While any transaction is
open, the host refuses every external effect** (`effect.in_transaction`). A
rollback cannot undo a write to another system, and a retried body must not
repeat one; refusing them inside transactions makes both impossible rather
than a matter of care. The pattern for an external effect is: commit the
intention, perform the effect, record the result in a second transaction.

So that no transaction is open without the host knowing, transactions are
the host's to open and to end. `conn:transaction` does so through
`db.begin(conn)`, `db.commit(conn)` and `db.rollback(conn)`, which fail with
`db.transaction_open` and `db.no_transaction` when there is one already or
none. The statements `BEGIN`, `START TRANSACTION`, `COMMIT`, `END`,
`ROLLBACK`, `ABORT` and `PREPARE TRANSACTION` (which hands the transaction
over to two-phase commit and leaves the session without one) are refused
with `db.transaction_control` and are not sent. `SAVEPOINT`, `RELEASE` and
`ROLLBACK TO SAVEPOINT` are ordinary statements, and `SET TRANSACTION` as the
first statement of a body chooses its isolation level.

An error inside a transaction leaves it failed, as PostgreSQL has it: every
further statement fails until the transaction is rolled back, or rolled back
to a savepoint. The host does not hide this. A commit that does not happen is
an error, and it ends the transaction: that holds for a commit the server
refuses, and for the commit of a failed transaction, which PostgreSQL would
answer by rolling back without a word.

**Migrations.** A step is `{version = n, name = "…", sql = "…"}`; versions
count from 1 without gaps, and a list that is anything else fails with
`db.bad_migration`. Each pending step runs in its own transaction and is
recorded with a checksum of its SQL. A step that was applied and has since
changed fails with `db.migration_changed`: applied history is not rewritten.

- The SQL of a step may hold several statements. It runs inside the step's
  transaction, together with the record of the step: a step that fails
  leaves the steps before it applied and nothing of itself, and the error
  names its `set` and `version` and lists the versions `applied` before it.
- A step may not end that transaction. A step with a statement that opens
  or ends a transaction (`BEGIN`, `START TRANSACTION`, `COMMIT`, `END`,
  `ROLLBACK`, `ABORT`, `PREPARE TRANSACTION`, also with `AND CHAIN`) is
  refused with `db.bad_migration` before anything is applied; the host
  splits a step into its statements as PostgreSQL does, so strings, quoted
  names, dollar quotes, comments and the `BEGIN ATOMIC` body of a function
  hide nothing and are not mistaken for statements. After a step's SQL has
  run, and before the step is recorded, the host checks that the
  transaction is still the one it began; a step that ended it in a way the
  splitting did not see fails with `db.bad_migration`, is not recorded, and
  what can still be rolled back is. What such a step committed by itself
  stays committed. `SAVEPOINT`, `RELEASE` and `ROLLBACK TO SAVEPOINT` stay
  inside the step's transaction and are allowed.
- What is applied is recorded in the table `prio_migrations`, in the schema
  the connection creates tables in. The host creates it when it is missing.
- Two runs that migrate the same set at the same time apply each step once:
  the second waits, and then finds the step applied.
- `current` is the highest version on record, which is higher than the last
  step when the database was migrated by a newer program.
- A migration does not run inside a transaction of the program
  (`db.transaction_open`).

**Time and cancellation.** Each statement runs under the connection's
statement timeout (host configuration; 30 seconds by default) and fails with
`db.timeout`. The timeout is a setting of the session, which SQL can change
for it. Cancelling a run cancels the statement in progress, and so does the
end of the run's time limit. When a run ends, the host rolls back an open
transaction and closes the connections.

**Losing a connection.** When the server ends a session or cannot be reached
any more, the call fails, with `db.unavailable` unless the server gives
another reason for ending the session. The connection's transaction is gone
with it, and its handle is closed: connect again. Closing that handle is
still allowed, once. If the connection is lost while committing, the error
is not marked retryable and has `outcome = "unknown"`, because it cannot be
known whether the transaction was committed.

Error kinds: `db.unknown_connection`, `db.unavailable` (retryable),
`db.bad_handle`, `db.bad_parameter`, `db.unsupported_type`,
`db.unrepresentable`, `db.duplicate_column`, `db.constraint`,
`db.serialization` (retryable), `db.syntax`, `db.timeout`,
`db.transaction_open`, `db.no_transaction`, `db.transaction_control`,
`db.bad_migration`, `db.migration_changed`, `db.error`.

Errors from the server carry its message and `sqlstate`, and `detail` when
the server gives one. Their kind follows from the SQLSTATE: class 23 is
`db.constraint`, with the name of the `constraint` when there is one; 40001
and 40P01 are `db.serialization`; class 42 is `db.syntax`, which also covers
names that do not exist and privileges that are missing; 57014 is
`db.timeout`; class 08 and 57P01 to 57P03 are `db.unavailable`; everything
else is `db.error`.

### The index

The host owns the [PostgreSQL index connection](../host-configuration.md#the-index).
Source queries and rebuilds use the namespace of the calling document.
`index.apply` and `index.scan` use that document's checked declarations.
`index.records` can read declarations from any namespace in the store, so
grant `index.read` accordingly. `visibility` is source metadata. Use separate
stores for data that must be isolated from different index readers.

[Indexing](../indexing.md) defines coverage, freshness and provenance.

| Function | Capability | Result |
| --- | --- | --- |
| `index.apply()` | `index.write` | Reconciles the calling document's records and schemas. `{records, changed, removed}` counts the records declared, inserted or updated, and removed. |
| `index.scan(name)` | `index.write` and the relevant `fs.read` or `github.read` grants | Scans a named declaration. `{scan, source, status, complete, seen, added, changed, unchanged, deleted, unreadable, unconfirmed}`. |
| `index.rebuild([filter])` | `index.write` | Rebuilds derived data from stored text. `{documents, rebuilt}` counts documents whose extraction changed and the extracts rebuilt. |
| `index.sources()` | `index.read` | Sources with their last scan attempts, ordered by source name. |
| `index.documents([filter])` | `index.read` | Document metadata. `{source, path, state, stale, visibility, hash, revision, retrieved_at, extraction}`, ordered by source and path. |
| `index.read(source, path)` | `index.read` | The same metadata with `text` when available. Returns `nil` for an unknown path or source. |
| `index.search(query [, filter])` | `index.read` | Full-text matches. `{source, path, rank}`, ordered by descending rank, then source and path. |
| `index.extracts([filter])` | `index.read` | Extracted elements. `{source, path, kind, name, line, data}`, ordered by source, path, extractor, then the extractor's element order. |
| `index.observations([filter])` | `index.read` | Work-management evidence. `{source, kind, key, state, remote_version, retrieved_at, data}`, ordered by source, kind and key. |
| `index.records([filter])` | `index.read` | Applied records. `{namespace, id, schema, data, declared_in}`, ordered by namespace and ID. |

#### Retained Index reads and reconciliation

The compatibility versions `0.0.6`, `0.0.5`, `0.0.4`, `0.0.3`, `0.0.2`
and `0.2` remain accepted. The current interface is `0.0.7` over wire protocol `1`.

| Function | Capability | Result |
| --- | --- | --- |
| `index.reconcile(name, request)` | Same grants as `index.scan` | Scan result with its `request` key. A repeat of the committed request returns the stored result. |
| `index.query(spec [, page])` | `index.query:<scope>` | Exact, structured or full-text matches in a single authorized source. |
| `index.resolve(selector [, page])` | `index.query:<scope>` | Checked record or schema candidates and `missing`, `unique` or `ambiguous` status. |
| `index.status(filter [, page])` | `index.query:<scope>` | Published terminal scan summaries with opaque attempt IDs. |
| `index.get(ref, options)` | `index.query:<scope>`, plus `index.history:<scope>` for an explicit revision | Metadata with optional retained payload, or `nil` when absent in the authorized source. |
| `index.payload(ref, options)` | `index.query:<scope>` and `index.history:<scope>` | One byte-bounded part of an exact retained revision and an optional continuation. |
| `index.history(ref [, page])` | `index.history:<scope>` | Retained content revisions in descending sequence. |
| `index.provenance(ref [, page])` | `index.history:<scope>` | Retained acquisition evidence in descending publication and evidence order. |
| `index.related(ref, spec [, page])` | `index.query:<scope>` | Incident assertions or bounded traversal in the source. |

A scope is `namespace/source`. Name a scan source by its declaration name.
An applied document's source name is `applied:` followed by the lowercase
SHA-256 of its exact host owner path. Provision it from the trusted host.
The guest's own namespace and a source's visibility label give no authority.
Use `index.query:<scope>` and `index.history:<scope>` in the checked contract
and the host grant for retained reads. Never supply the legacy whole-store
`index.read` grant to a guest whose access must be scoped.

References contain `index_id` and `resource_id` as opaque UUID strings.
`index.get` and `index.related` also accept `entity_id` to address an entity
owned by that resource. Supply `scope` in the `index.get` options and in `index.query`,
`index.resolve`, `index.status` and `index.related` specs. For `index.history` and
`index.provenance`, add `scope` to the reference record itself. Any reference
outside the selected scope is absent in that view.

`index.query` accepts `mode` (`exact`, `structured`, or `full-text`), optional `kind`
(`document`, `record`, `schema`, `observation`), `locator`, `resource_id` and
`stale`. Exact queries require a locator or ID. Filters are conjoined and
compared bytewise. For GitHub documents the locator is repository-relative.
Lists order by locator and stable resource ID. Full-text mode requires a
`text` search expression up to 1,024 bytes. It ranks current documents with an active text extraction and reports `simple-websearch-prefix-1` and search truncation.
Equal ranks use locator and stable resource ID. Stale rows require
`stale=true` in exact and structured modes. `index.resolve` accepts `kind` (`record` or `schema`) and
`name` in the selected scope. `index.get` accepts `revision` (a positive
resource-local sequence) and `payload=true`. Its payload is text when
retained and at most 64 KiB. An oversized payload reports `payload_limited`.
Exact history can read through deletion. A current lookup reports freshness
and presence alongside the latest retained revision when available.
`acquired_at` is the Unix time in seconds of the supplying verified read.
For an explicit revision it refers to the first retained verified acquisition
with a known time. A legacy import may have no recoverable timestamp.
An entity result reports its `kind`, `namespace`, `name`, `line` when
available, extractor `data`, `extractor_version` and `origin`. A current
lookup requires an active extraction of the entity. An explicit revision
selects the highest retained extractor version for the requested resource
revision while its content is available. `payload=true` returns the owning
resource revision's retained text under the same byte limit.

`index.status` accepts `scope` and an optional `status` of `complete`,
`partial` or `failed`. It pages through published terminal attempts and
returns timestamps in Unix seconds and scoped counters. The attempt UUID
excludes database-global sequence information.

List operations accept `{limit, cursor}` with a default of 20 and a maximum
of 100 items. Responses contain `items` and `next` when there is another
page. A cursor is authenticated and bound to the host-identified program,
selection, serving epoch and the publication watermark for that source.
A changed authorized publication returns `index.stale_cursor`; restart the
query. Activity in other scopes preserves the cursor. Every page checks
its grants again and reads a single PostgreSQL snapshot.

`index.related` accepts `mode` (`incident` by default, or `traverse`),
`direction` (`incoming`, `outgoing`, or `both` by default) and up to 16
`predicates`. Add `scopes` with up to seven additional explicitly authorized
sources when resolving a declaration selector across sources. Use an optional
`entity_id` to start at a normalized entity belonging to the referenced
resource. Traversal defaults to depth 2 with a maximum of 8. The call
fails with `index.work_limit` when it encounters more than 1,000 candidate
assertions. Current Markdown link assertions resolve relative locators in
the asserting root. Unsupported, external and unresolved assertions retain
their original token. Checked typed references resolve only against eligible
authorized declarations. Source-derived containment binds a document to its
normalized entities. Traversal follows unique, eligible targets.
Incoming assertions, endpoint IDs and candidate counts are filtered before
being reported. The edge includes the assertion ID and its evidence ID
when retained. Reading the acquisition itself requires `index.history`.

`index.rebuild` accepts an optional `source`, exact legacy `path` and
registered `extractor`. `path` requires `source`. It uses stored text and
publishes any changed retained projection without claiming a new acquisition.

A reconciliation request key contains 1–128 ASCII letters, digits or
`_.:-`. It is bound to the source, source owner and acquisition
configuration. Reuse a key after uncertain acknowledgement. A different
configuration with the same key returns `index.request_conflict`. An
abandoned or retryable claim can be retried up to three attempts. A
cancelled or terminally failed request needs a new key for a new scan.
A guest request has the authority of the active host invocation. Unattended
work uses `prio index-worker` and a separate operator-provisioned grant.
With shared policy enabled, filesystem and forge acquisition use this
worker path. A checked author can still apply an explicitly pinned document
under its own operator-granted authority.

##### Continuing a retained payload

Call `index.payload` with a resource reference (`index_id` and `resource_id`)
and options containing `scope` and a positive `revision`. `limit` is a byte
budget from 4 to 65,536 and defaults to 65,536. The first call leaves out
`cursor`. Each call returns `ref`, `revision`, `content_state`, `bytes`,
`offset`, `text` and `next`. For retained text, `bytes` is the total UTF-8 byte
length and `offset` is the zero-based byte position of this part. Parts
contain whole UTF-8 scalar values and advance without overlap. Concatenate
`text` in offset order. A final part has no `next`.

To continue, pass `next` as `cursor` with the same reference, scope, revision
and effective limit. The host checks both grants and the effective policy
again and reads one PostgreSQL snapshot per call. The continuation is
bound to the authenticated database role, checked program, serving epoch,
effective policy, disclosed payload identity and exact revision. An ordinary
source update allows the retained revision to continue. Changes to its
disclosure context, policy, identity or serving epoch make the cursor stale.
Retention policy can expire the payload during a continuation.

An absent or out-of-scope revision returns `nil` on an initial request.
A known `metadata-only` or `expired` revision reports that state and its
available byte count with no `text` or `next`. A continuation for unavailable
or changed retained content returns `index.stale_cursor`. Missing grants
return capability or policy denial.

#### Legacy scan and read behavior

`seen` counts selected files, including entries whose contents could not be
read. Its categories are `added`, `changed`, `unchanged` and `unreadable`.
`deleted` and `unconfirmed` describe earlier paths the scan did not see.
Each query that returns a collection returns an empty list when nothing
matches. A missing value such as `text`, `schema`, a provider version or an
element's line is absent. `index.documents` includes present and deleted
paths by default. `extraction` holds `status`, any `reason`, the byte count
and binary flag when available, and an `extractors` map keyed by extractor
name. Each entry gives its outcome `status`, `version` and any `note`.
`index.sources` returns `source`, `kind`, `location`, `visibility`,
`declared_in` and `last_scan`. For an existing source, the source metadata
describes the last published scan. `last_scan` describes the latest attempt,
including `scan`, `run_id`, `status`, `started_at`, `ended_at`, `complete`,
the scan counters, `configuration`, `coverage`, `problems` and any failure
`reason`. `configuration` records `kind`, `location` and the `declaration`
used for that attempt. Filesystem coverage gives `root`, the opened root's
`scope` identity and `complete`. GitHub coverage gives `discovery_complete`
and `repositories`. Each repository entry holds `repository`,
`repository_id`, `revision`, `files_complete` and `work`, a map from
observation kind to listing completeness.

`name`, `source`, `path` and `query` are strings. Filters are optional
records. An omitted or `nil` field leaves that condition unrestricted.
String filters match exactly. Unknown keys, invalid types and values outside
the allowed choices raise `host.bad_argument`.

| Function | Filter fields |
| --- | --- |
| `index.documents` | `source`, `state` (`present` or `deleted`), `stale` (boolean) |
| `index.search` | `source`, `limit` (integer from `1` to `200`, default `20`) |
| `index.extracts` | `source`, `path`, `kind` |
| `index.observations` | `source`, `kind`, `key`, `state` |
| `index.records` | `namespace`, `schema`, `id` |
| `index.rebuild` | `source` |

`index.search` uses PostgreSQL `websearch_to_tsquery` with the `simple`
configuration and `ts_rank`. A query with no searchable terms returns no
matches. Rank ties use PostgreSQL's `C` collation for source and path.
Only current present documents with a successful `text` extract
from the current extractor version can match. Large texts have
[bounded search coverage](../indexing.md#what-content-is). `index.extracts`
likewise uses current present documents and current extractor versions.
`index.read` supports direct inspection of stale metadata and retained text.
A confirmed deletion is readable as a metadata row with `state = "deleted"`,
`stale = false` and no `text`.

A scan asks for `fs.read` covering the filesystem root or `github.read` for
the repositories it reads. Wildcard discovery also needs `github.read` for
the owner's wildcard. Rebuild regenerates search data for the selected
stored text and needs no source grant. It preserves any stale status.
Capability refusals, unavailable connectors, a missing index configuration,
database errors and failed scans are reported as errors. A committed partial
scan returns `status = "partial"` and `complete = false`. See
[index runtime errors](../diagnostics.md#index-runtime-errors) for the error
kinds and how to inspect a scan attempt.

### Git checkout observations

| Function | Capability | Result |
| --- | --- | --- |
| `git.observe(checkout_id)` | `git.read:<checkout-id>` | A fresh, timestamped observation of one host-configured primary or linked checkout. |

`checkout_id` selects an explicit host binding. Both the subagent and the
host grant must cover that ID. A request cannot enter a filesystem path or
enumerate bindings. For a linked worktree, the checked-out `.git` pointer and
the administrative backlink and common-directory pointer all have to agree
with the approved binding. The same filesystem path can be replaced while
acquiring evidence, so the acquisition pins opened descriptors and verifies
the binding and sampled metadata again before returning the observation.

The result contains `checkout_id`, `checkout_kind` (`primary` or `linked`),
`branch` (absent when detached), `revision` (absent when unborn), `dirty`,
`shallow`, `coverage`, `started_at`, and `observed_at`. Times are UTC. It can
also contain `divergence` with `tracking_ref`, `ahead`, and `behind` for a
local cached tracking ref. Shallow divergence is limited to the available
history. The report carries no host paths, remote URLs, sibling worktree
locators, changed filenames, or subprocess diagnostics.

Coverage `local-worktree-no-submodules` describes Git status for the
approved checkout, including staged changes, ordinary in-place tracked
edits and untracked entries. The host checks status afresh and disables
Git's filesystem monitor and untracked cache. Git's ignore and index-entry
rules apply. A report covers one acquisition interval. Reconcilers use a
new observation after checkout invalidation.

The host runs the approved Git binary in a read-only Bubblewrap namespace
with network isolation, resource limits and a bounded deadline. The
mounts expose the checkout, the administrative files needed by this
operation and the exact trusted runtime files. The checkout's `.git` entry
and the object store's `info` directory, which can contain external alternate
paths, are masked in the status namespace. A separate bounded config read
disables includes and passes
only permitted data settings to status. Git's ownership check is kept.
Hooks, aliases, filesystem monitors, filter commands and inherited Git
configuration cannot configure the inspector.

Unavailable tools, mutable bindings, malformed metadata and failed
acquisition produce `git.unavailable`. Checkout forms outside the
isolated profile, including configured filter drivers, config includes,
sparse or split-index operation, external object alternates, reftable and
worktree config extensions, can produce `git.unsupported`. These results
leave the last verified observation available to an authorized reconciler.
See [host Git bindings](../host-configuration.md#git-checkout-bindings).

### Local Git commit content

| Function | Capability | Result |
| --- | --- | --- |
| `git.content(binding)` | `git.content:<binding>` | The full commit ID and its authorized regular files in path order. |

The caller names one configured content binding. The contract request and
the host grant must each name that exact binding. Authority comes from the
operator's checkout, full commit ID and exact path list. Git runs offline
against the pinned object store. The host verifies the Git identity of
every commit, tree and blob used in the read. The selected bytes are
independent of which paths a worktree materializes and of unstaged edits.

The result is `{commit, files}`. A file contains `path`, `object` (the
Git blob ID), `executable`, `bytes` (its byte count), `sha256` (the hash of
its original bytes), `encoding` and `content`. The encoding is `utf-8`
for valid UTF-8 bytes and `base64` otherwise. Base64 uses the padded
standard alphabet on one line.

A request returns all selected files or fails. Unavailable, missing or
inconsistent objects return `git.content_unavailable`. Selecting a tree,
symlink, submodule or other non-regular entry returns
`git.content_unsupported`. A read exceeding its time or byte budgets
returns `git.content_limit`. Limits are 128 paths, 1,024 UTF-8 bytes and
32 components per path, 64 KiB of commit data, 4 MiB of tree data, 1 MiB
per file, 4 MiB of file data per call, and 12 seconds per acquisition.

The [native acceptance fixture](../../crates/prio-cli/tests/git_content.rs)
exercises scoped reads of sparse SHA-1 and SHA-256 repositories.

### GitHub

Reads need `github.read:<owner>/<repo>`; a listing by owner (`github.repos`,
`github.projects`) needs `github.read:<owner>/*`. A repository is named
`owner/name`: the owner of at most 39 letters, digits, `-` and `_`, not
beginning with `-`; the name of at most 100 of these and `.`, neither `.` nor
`..`, and not ending in `.git`. Anything else is `host.bad_argument`. The
capability is checked before anything is sent.

A host has no GitHub unless it is started with it: by default every function
here and under [the ledger](#the-ledger) fails with `host.unavailable`. See
[Access](#access).

| Function | Result |
| --- | --- |
| `github.repos(owner)` | Every repository of the owner that the host may see: `[repository]` |
| `github.repo(repo)` | One `repository` |
| `github.issues(repo [, {state = "open"\|"closed"\|"all"}])` | `[issue]`, without pull requests, in order of creation. `state` is `open` unless given. |
| `github.issue(repo, number)` | One `issue`, with `comment_list` |
| `github.pulls(repo [, {state = …}])` | `[pull]`, in order of creation |
| `github.pull(repo, number)` | One `pull` |
| `github.branches(repo)` | `[branch]` |
| `github.releases(repo)` | `[release]` |
| `github.milestones(repo)` | `[milestone]`, of every state |
| `github.runs(repo [, {branch, limit}])` | Workflow runs, newest first: `[run]`. With `limit`, the newest that many. |
| `github.projects(owner)` | Projects of the owner: `[project]` |
| `github.file(repo, path [, ref])` | `{path, text, sha, ref}` or `nil` |
| `github.tree(repo [, ref])` | `{sha, ref, entries = [{path, type, sha, size}]}`: every entry of the repository's tree at `ref`, the default branch when none is given. `type` is `blob` (a file), `tree` (a directory) or `commit` (a submodule); `size` is a file's. A repository without a commit has `sha = nil` and no entries. A tree GitHub lists only in part fails with `github.too_large`: it is never returned as if it were whole. |

An option record takes the fields shown and no others: a field it does not
have is `host.bad_argument`.

**Records.** A result is a compact record with fixed fields, not the object
GitHub sends. A field GitHub leaves empty is absent.

| Record | Fields |
| --- | --- |
| `repository` | `name`, `full_name`, `visibility`, `archived`, `fork`, `default_branch`, `description`, `pushed_at`, `updated_at`, `open_issues_count`, `has_issues`, `license` (its SPDX identifier) |
| `issue` | `number`, `title`, `state`, `state_reason`, `labels` (names), `user` (login), `created_at`, `updated_at`, `closed_at`, `body`, `comments` (how many), `url`. From `github.issue` also `comment_list`: `[{id, user, created_at, updated_at, body}]` |
| `pull` | `number`, `title`, `state`, `draft`, `merged`, `merged_at`, `merge_commit_sha`, `head`: `{ref, sha, repo}`, `base`: `{ref, sha}`, `labels`, `user`, `created_at`, `updated_at`, `closed_at`, `body`, `url` |
| `branch` | `name`, `sha`, `protected` |
| `run` | `id`, `name`, `event`, `status`, `conclusion`, `head_branch`, `head_sha`, `created_at`, `updated_at`, `url` |
| `release` | `tag`, `name`, `draft`, `prerelease`, `published_at` |
| `milestone` | `number`, `title`, `state`, `open_issues`, `closed_issues`, `due_on` |
| `project` | `number`, `title`, `closed`, `public`, `items` (how many) |

`url` is the address of the page people read. `open_issues_count` is GitHub's
count, which includes open pull requests. `merge_commit_sha` is what GitHub
reports: before a merge, a commit it made to try the merge. `head.repo` is the
full name of the repository the branch is in.

**Renamed and moved.** A capability is for a name. GitHub answers a request
for a repository that was renamed or transferred with the repository at its
new place, and a request for an Issue that was moved to another repository
with the Issue there; the transport follows such a redirect and does not say
so. The host does not follow. Before the first request of a run that concerns
a repository, it reads the repository and compares the name in the answer,
and it compares the address that an Issue or a pull request read by its
number gives for itself. An answer about another repository fails with
`github.moved`, which does not say where the thing went. This holds for
writes as well: see [Writes](#writes).

**Listings** are read to the last page or they fail. The host asks for a
hundred items a page and follows GitHub's link to the next page until there is
none. If any page cannot be read, the call fails and returns nothing of what
did arrive. An item that two pages hold is returned once. A listing that leads
back to a page already read, or has not ended after 1000 pages, fails. Of
GitHub's link only the query is followed: the path of every page is the one
the host built from the arguments it checked.

A listing is not a snapshot. Pages are read one after the other, and GitHub
counts them from the start of the listing each time. Something that joins the
listing while it is read can appear on two pages, and is returned once.
Something that leaves it — an Issue that is closed while the open Issues are
listed, a branch that is deleted — moves what follows it, and an item at the
edge of a page can then be missed without any sign. Issues and pull requests
are listed in order of creation, so with `state = "all"` nothing leaves the
listing short of being deleted or moved.

- `github.issue` treats pull requests as `github.issues` does: a number that
  names a pull request fails with `github.not_found` (`pull_request = true`).
- `github.repos` first reads the account, which has to be the one asked for
  and to say whether it is an organisation or a user. For an organisation the
  result is what GitHub lists for it to the host. For a user account it is
  that account's public repositories together with its private ones among the
  repositories the host's own account has access to.
- `github.runs` fails with `github.incomplete` when the listing ends with
  fewer runs than were asked for and fewer than GitHub counts. GitHub's
  documentation gives a thousand results as the most a filtered listing
  returns; ask for no more than that with `limit`.
- `github.projects` reads Projects through the GraphQL API.

**Files.** `github.file` returns a file as text. `path` is relative to the
root of the repository; `ref` is a branch, a tag or a commit, and in the
result the one asked for or, when none was, the branch GitHub read. The result
is `nil` when GitHub answers 404 for the file: the repository is there, so the
file is not, or the reference is not one GitHub knows. A directory, a
submodule and a symbolic link that GitHub does not answer with the file it
leads to fail with `github.not_a_file` (`type` says which), content that is
not UTF-8 with `github.not_text`, and a file larger than GitHub sends as
content (about 1 MB) with `github.too_large` (`size`).

**Errors.**

| Kind | When | Further fields |
| --- | --- | --- |
| `github.not_found` | Status 404; a pull request where an Issue is meant | `status` |
| `github.moved` | The answer is about another repository | — |
| `github.forbidden` | Status 401 or 403 | `status` |
| `github.rate_limited` (retryable) | Status 429; a 403 that carries `retry-after` or `x-ratelimit-remaining: 0`, or that says it is a rate limit | `status`; `retry_after_seconds` and `rate_limit_reset` (Unix time) when GitHub gives them |
| `github.unavailable` (retryable) | A status from 500 to 599; no answer to a request that only reads; a write that was not sent | `status` when there was one |
| `github.error` | Any other status; an answer the host does not understand | `status`; `errors`, GitHub's own list, with a 400, 409, 410 or 422 that has one |
| `github.incomplete` | GitHub lists fewer workflow runs than were asked for and than it counts | `total`, `listed` |
| `github.conflict` | `expect_updated_at` does not hold | `expected`, `actual` |
| `github.not_a_file`, `github.not_text`, `github.too_large` | See Files | `type`, `size` |

A message quotes what GitHub said only with the statuses 400, 404, 409, 410
and 422, where it is about the request. What GitHub says with any other
status, and with an error of the GraphQL API, can be about who asks: the
account, its address, what its token may do. That is the host's business, and
a program may write what it is told somewhere public. It goes to the host's
standard error instead, as does what the transport prints about a failure of
its own.

A cancelled run ends at the program's next host call. A listing that is being
read when the cancellation arrives is read to its end first.

#### Writes

Writes are **external effects**. They need `github.issues:<repo>` or
`github.pulls:<repo>`, are refused inside a database transaction, and each
carries `key`, an idempotency key the program chooses: a string that is not
blank, of at most 200 characters.

| Function | Effect |
| --- | --- |
| `github.issue_create(repo, {key, title, body, labels})` | Creates an Issue. `title` is required. |
| `github.issue_update(repo, number, {key, title, body, state, expect_updated_at})` | Changes an Issue: `title`, `body`, `state` (`open` or `closed`), at least one of them |
| `github.issue_comment(repo, number, {key, body})` | Adds a comment to an Issue. `body` is required. |
| `github.pull_create(repo, {key, head, base, title, body, draft})` | Opens a pull request for an existing branch. `head`, `base` and `title` are required. |
| `github.pull_update(repo, number, {key, title, body, expect_updated_at})` | Changes a pull request: `title`, `body`, at least one of them |

Each returns `{key, number, url, updated_at, replayed}`. For a comment,
`number` is the Issue's and `url` the comment's.

The capability for Issues does not write pull requests. GitHub's Issues API
changes and comments on pull requests as readily as on Issues, so
`github.issue_update` and `github.issue_comment` first read what the number
names and fail with `github.not_found` when it is a pull request.
The host interface provides no function for commenting on a pull request.

**What a write does**, the same for all five:

1. It checks the arguments and the capability.
2. It looks the key up among the program's keys in
   [the ledger](#the-ledger). A key stands for one write: the function, the
   target (`owner/name`, or `owner/name#number`) and the content that is
   sent. Labels count as a set. `expect_updated_at` is a condition, not
   content.

   | The ledger holds | The call |
   | --- | --- |
   | nothing under the key | goes on |
   | the same write, `confirmed` | returns the recorded result with `replayed = true`; nothing is sent |
   | the same write, `failed` | goes on, as a further attempt |
   | the same write, `unknown` or `intended` | fails with `effect.unknown_outcome`; nothing is sent |
   | another write | fails with `effect.key_reused`; nothing is sent |

3. It checks the budget: a run sends at most five writes to one repository
   (`effect.budget_exceeded`). A replay sends nothing and does not count. A
   write that was sent counts whatever became of it; one that was not sent
   does not.
4. It reads from GitHub what must hold: that the name still means the
   repository (once in a run, see *Renamed and moved*); for the two Issue
   functions that take a number, that the number names an Issue of that
   repository; with `expect_updated_at`, that the object's `updated_at` is
   exactly that text (`github.conflict`). If this fails, nothing is recorded
   and nothing is written.
5. It records the write as `intended`, durably. If the ledger cannot be
   written, nothing is sent.
6. It sends the request, once.
7. It records what became of it:

   | GitHub's answer | Recorded as | The call |
   | --- | --- | --- |
   | A status from 200 to 299, with an answer that names what was made or changed, in the repository the write was for | `confirmed`, with `{key, number, url, updated_at}` | returns that, with `replayed = false` |
   | 400, 401, 403, 404, 409, 410, 422 or 429 | `failed` | fails with the error of that status |
   | None, because nothing was sent | `failed` | fails with `github.unavailable` |
   | None although the request may have been sent; any other status; a success whose answer cannot be read, or is about something else | `unknown` | fails with `effect.unknown_outcome` |

   A status alone does not confirm a write. A write that GitHub redirects
   reaches the place it is sent on to as a mere reading, and what comes back
   then is a success that changed nothing.
8. If the outcome cannot be recorded for certain, the call fails with the
   ledger's error, which carries `outcome` and, when there is one, `result`.
   The record is then still `intended`, which reads as unknown, unless the
   ledger wrote the outcome and failed only in making it last. Either way the
   request is not sent again by this call, and a write that may have happened
   is not sent again by a later one.

A write whose outcome is not known is never repeated blindly: the program
reads what is there and then settles the key.

`expect_updated_at` makes an update conditional: the host reads the object
first and, if its `updated_at` is not the expected one, fails with
`github.conflict` (`expected`, `actual`) without writing. GitHub offers no
atomic compare-and-set for these objects, so a change in the instant between
the read and the write is still possible; the check narrows the window, it
does not close it. The same holds for a repository that is renamed between the
host's look at it and the write.

#### The ledger

| Function | Result |
| --- | --- |
| `effects.get(key)` | `{key, kind, target, state, result, attempts, detail}` or `nil` |
| `effects.settle(key, {state = "confirmed"\|"failed", result = …})` | Records what a readback established; returns the record |

`state` is `intended`, `confirmed`, `failed` or `unknown`. `kind` is the
function that made the record and `target` what it applies to; `attempts`
counts how often the write was tried, and `detail` says why the record is in
its state where that needs saying.

**Keys are a program's own.** The ledger keeps each record under the program
that made it, named by the namespace and the subagent of its manifest
(`<namespace>/<subagent>`; the version is not part of it). A program reads,
replays and settles its own keys only, and the same key used by another
program is another write. A program whose namespace or subagent is renamed
starts with no keys: what it wrote under its old name is not replayed, and is
sent again.

`effects.get` shows a record only to a run that holds a capability for the
record's repository: `github.read:<repo>`, or the capability of the record's
write. To any other run it answers `nil`, as for a key the ledger does not
hold. `effects.settle` needs the capability of the record's write
(`github.issues:<repo>` or `github.pulls:<repo>`), because settling decides
whether the write is sent again; without it the call fails with
`capability.denied`. Which capability that is depends on the record, so the
table of host functions lists none for either function and the check of a
document cannot see it: a contract requests it all the same, and P3013 may
call it unneeded in a program that does nothing but settle.

`effects.settle` applies to a record that is `unknown` or `intended`. Any
other record fails with `effect.not_unsettled`, and a key the ledger does not
hold for the program with `effect.not_found`. Settling as `confirmed` needs
`result`, a record with `number` and `url`, and `updated_at` if it is known;
for a write on a numbered object the number is that object's. The write is a
replay from then on. Settling as `failed` takes no `result` and lets the
write be sent again.

Error kinds: `effect.unknown_outcome` and `effect.key_reused` (both with
`key`, `kind`, `target`, `state`), `effect.budget_exceeded` (`repository`,
`limit`), `effect.not_unsettled`, `effect.not_found`,
`effect.ledger_unavailable` (the ledger cannot be read, written or locked, or
the run's manifest does not name its program) and `effect.ledger_corrupt` (it
cannot be read as a ledger).

#### Access

`prio run` gives a program no GitHub unless it is told to:

| Option | Meaning |
| --- | --- |
| `--github off` | The default. `github.*` and `effects.*` are unavailable, and the index cannot scan GitHub sources. |
| `--github gh` | The host reaches GitHub by running the GitHub command-line program, `gh api`. `gh` holds the credential: the host never reads or handles a token, and none reaches the program. |
| `--ledger <path>` | The file that is the ledger. Required with `--github gh`, and refused without it. |

The ledger is one JSON document, in a directory that exists, that belongs to
the user the host runs as and in which nobody else may write. Any other
directory is refused: whoever may write in it could put a file of their own in
the ledger's place. Every change writes the whole ledger to a new file beside
it, under a name of its own (`<ledger>.<process>-<count>.tmp`), synchronises
that file, renames it into place and synchronises the directory, so a crash
leaves the old ledger or the new one; such a file that a crash left behind is
removed when the ledger is next opened. A file that cannot be read as a
ledger is an error, never an empty ledger. A ledger is locked while a run
uses it, through a file beside it named after it with `.lock` at the end, and
a second run with the same ledger is refused: two hosts writing one file
would lose each other's records. No file of a ledger is opened through a
symbolic link: a link in place of the ledger or of its lock is refused, and a
temporary file is always made new. The ledger names repositories and
addresses, and is kept with the host's private data, outside any checkout
(see [data handling](../data-handling.md)).

When `gh` fails, what that says about a request is decided conservatively. A
program that could not be started sent nothing. A program that printed an HTTP
response delivered an answer, also when it reports failure, as it does for
every status that is not a success; the answer is that of the last request it
made, which after a redirect is not the one it was given. Anything else means,
for a request that only reads, that nothing was changed, and for a write that
its outcome is unknown.

The public host tests verify the functions, pagination and ledger against
scripted responses. They exercise interpretation of `gh api --include`
output with synthetic text and a stand-in executable. The
[reconciliation evidence](../requirements.md) records a historical live
workload separately. GitHub index acquisition has fixture coverage and
remains unverified against the live service.

### Other subagents

| Function | Capability | Result |
| --- | --- | --- |
| `agent.discover()` | `subagent.discover` | The contracts the host's adapter knows |
| `agent.invoke(name, input)` | `subagent.invoke:<name>` | The other subagent's output |

The host reaches other subagents through an adapter. The default adapter is
`disabled`: both functions fail with `agent.unavailable`. See
[Orin integration](../orin.md).

## Versioning

The interface version changes when a function is added, removed or changes
meaning. A program records the interface version it was checked against, and
a host refuses a program built for another version rather than guess.

| Version | Change |
| --- | --- |
| 0.0.1 | The first interface |
| 0.0.2 | `github.tree` and the baseline persistent `index.*` API. |
| 0.0.3 | Scoped retained Index queries, named reconciliation requests and `git.observe`. |
| 0.0.4 | Scoped attempt status, acquisition timestamps, entity-aware relationships and authoritative shared read policy. |
| 0.0.5 | Pinned retained payload continuation reads. |
| 0.0.6 | Read checked Prio declarations from supplied text with `parse.prio`. |
| 0.0.7 | Acquire bounded, authorized local Git content from an exact commit. |

The interface version is independent of the document format, wire protocol,
index schema and project milestones. See the [version map](../README.md#current-state).
