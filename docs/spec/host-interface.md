# The host interface

Interface version 0.1, protocol version 1. This document is normative for the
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
| `db.*`, `index.*`, `github.*`, `effects.*`, `agent.*` | Specified below; not implemented yet. A call fails with `host.unavailable`. |

## Protocol

The program's standard input and output are the channel. Each message is one
line of JSON. The program speaks first.

| From | Message | Reply |
| --- | --- | --- |
| program | `{"op":"hello","protocol":1,"build":KEY,"interface":"0.1"}` | The input, or a refusal |
| program | `{"op":"call","fn":NAME,"args":[…]}` | A result |
| program | `{"op":"print","text":TEXT}` | none |
| program | `{"op":"finish","ok":true,"values":[…]}` | none |
| program | `{"op":"finish","ok":false,"kind":"error"\|"cancelled","message":TEXT,"error":VALUE,"traceback":[…]}` | none |

A reply is `{"ok":true,"values":[…]}` or `{"ok":false,"error":{…}}`. A reply
with `"cancelled":true` tells the program that the run is cancelled.

On `hello` the host checks that the protocol and interface versions are its
own and that `build` is the build key of the manifest it was given. A program
that is not the build its manifest describes is refused and never receives
its input. Before starting the program the host also checks that the
executable's hash is the one in the manifest.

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
| `index.read` | Reading the index | — |
| `index.write` | Scanning sources and storing declarations | — |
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

`prio run` takes grants from `--grant <capability>` (repeatable) or
`--grant-requested`, which grants what the contract requests. Granting is an
act of the person running the host.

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

When a run is cancelled (the host receives an interrupt or a termination
signal), the host answers the program's next call with a cancellation instead
of performing it. The program unwinds: cancellation is not an error and
`pcall` does not catch it. If the program does not reach a host call within
two seconds, the host kills it. A contract with `cancellation: immediate` is
killed at once.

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

PostgreSQL. Capability `db:<connection>`. The host's configuration defines
each named connection; a program never sees an address or a credential.

```lua
local conn = db.connect("main")
local rows = conn:query("select id, title from decision where status = $1", {"accepted"})
for _, row in ipairs(rows) do print(row.id, row.title) end

conn:transaction(function(tx)
  tx:exec("insert into decision (id, title) values ($1, $2)", {"d.9", "Use Prio"})
end)
```

| Function | Result |
| --- | --- |
| `db.connect(name)` | A connection handle |
| `conn:query(sql [, params])` | The rows, as a list of records keyed by column name. The list also has `columns`, the column names in order. |
| `conn:exec(sql [, params])` | The number of rows affected |
| `conn:transaction(body [, {retries = n}])` | Runs `body(conn)` in a transaction and returns what it returns |
| `conn:migrate(set, steps)` | Applies the migration steps not yet applied; returns `{applied = [versions], current = version}` |
| `conn:close()` | — |

**Parameters** are always passed separately from the SQL text (`$1`, `$2`,
…); there is no way to splice a value into a statement. The server says what
type each parameter has, and the host converts the value to it or fails with
`db.bad_parameter`.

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

**Migrations.** A step is `{version = n, name = "…", sql = "…"}`; versions
count from 1 without gaps. Each pending step runs in its own transaction and
is recorded with a checksum of its SQL. A step that was applied and has since
changed fails with `db.migration_changed`: applied history is not rewritten.

**Time and cancellation.** Each statement runs under the connection's
statement timeout (host configuration; 30 seconds by default) and fails with
`db.timeout`. Cancelling a run cancels the statement in progress. When a run
ends, the host rolls back an open transaction and closes the connections.

Error kinds: `db.unknown_connection`, `db.unavailable` (retryable),
`db.bad_parameter`, `db.unsupported_type`, `db.constraint`, `db.serialization`
(retryable), `db.syntax`, `db.timeout`, `db.transaction_open`,
`db.migration_changed`, `db.error`. Errors from the server carry `sqlstate`.

### The index

Capabilities `index.read` and `index.write`. The index lives in a PostgreSQL
database the host configures; it is not a connection the program can query
with SQL. [Indexing](../indexing.md) describes what it stores.

| Function | Capability | Result |
| --- | --- | --- |
| `index.apply()` | `index.write` | Stores the records the document declares. `{records, changed, removed}` |
| `index.scan(name)` | `index.write`, and `fs.read` or `github.read` for what the declaration names | Runs an index declaration of the document. `{scan, source, status, complete, seen, added, changed, unchanged, deleted, unreadable}` |
| `index.rebuild([{source = …}])` | `index.write` | Rebuilds extracts and search data from stored content |
| `index.sources()` | `index.read` | The indexed sources with their last scans |
| `index.documents([filter])` | `index.read` | Documents: `{source, path, state, hash, revision, retrieved_at, extraction}` |
| `index.read(source, path)` | `index.read` | A document with its text, or `nil` |
| `index.search(query [, {source, limit}])` | `index.read` | Full-text matches: `{source, path, rank}` |
| `index.extracts([filter])` | `index.read` | Structure found in documents: `{source, path, kind, line, data}` |
| `index.observations([filter])` | `index.read` | Work-management evidence: `{source, kind, key, state, remote_version, retrieved_at, data}` |
| `index.records([filter])` | `index.read` | Declared records: `{namespace, id, schema, data, declared_in}` |

### GitHub

Reads need `github.read:<owner>/<repo>`; listing an owner's repositories needs
`github.read:<owner>/*`. A repository is named `owner/name`.

| Function | Result |
| --- | --- |
| `github.repos(owner)` | Every repository of the owner visible to the host, through complete pagination |
| `github.repo(repo)` | One repository |
| `github.issues(repo [, {state = "open"\|"closed"\|"all"}])` | Issues, without pull requests |
| `github.issue(repo, number)` | One Issue, with its comments |
| `github.pulls(repo [, {state = …}])`, `github.pull(repo, number)` | Pull requests |
| `github.branches(repo)`, `github.releases(repo)`, `github.milestones(repo)` | — |
| `github.runs(repo [, {branch, limit}])` | Workflow runs |
| `github.projects(owner)` | Projects of the owner |
| `github.file(repo, path [, ref])` | `{path, text, sha, ref}` or `nil` |

A listing that the transport could not complete fails; it never returns a
partial list as if it were whole. Error kinds: `github.not_found`,
`github.forbidden`, `github.rate_limited` (retryable), `github.unavailable`
(retryable), `github.conflict`.

Writes are **external effects**. They need `github.issues:<repo>` or
`github.pulls:<repo>`, are refused inside a database transaction, and each
carries `key`, an idempotency key the program chooses.

| Function | Effect |
| --- | --- |
| `github.issue_create(repo, {key, title, body, labels})` | Creates an Issue |
| `github.issue_update(repo, number, {key, title, body, state, expect_updated_at})` | Changes an Issue |
| `github.issue_comment(repo, number, {key, body})` | Adds a comment |
| `github.pull_create(repo, {key, head, base, title, body, draft})` | Opens a pull request for an existing branch |
| `github.pull_update(repo, number, {key, title, body, expect_updated_at})` | Changes a pull request |

Each returns `{key, number, url, updated_at, replayed}`.

**The ledger.** Before sending a write, the host records it under its key.
Afterwards the record is `confirmed` (with the result), `failed` (the service
answered that it did not happen) or `unknown` (no answer, or an answer that
does not settle it).

- A write whose key is `confirmed` is not sent again; the recorded result
  comes back with `replayed = true`.
- A write whose key is `unknown` is refused with `effect.unknown_outcome`. The
  program must look at the remote state and then settle the key with
  `effects.settle`. A write that may have succeeded is never repeated blindly.
- A key used again with different content fails with `effect.key_reused`.
- The host limits the writes of a run per repository
  (`effect.budget_exceeded`).

`expect_updated_at` makes an update conditional: the host reads the object
first and, if it has changed since that time, fails with `github.conflict`
without writing. GitHub offers no atomic compare-and-set for these objects, so
a change in the instant between the read and the write is still possible; the
check narrows the window, it does not close it.

| Function | Result |
| --- | --- |
| `effects.get(key)` | `{key, kind, target, state, result, attempts}` or `nil` |
| `effects.settle(key, {state = "confirmed"\|"failed", result = …})` | Records what a readback established |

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
