# Host configuration

The host configuration is a file of the person who runs programs. It says
which database connections the host offers, which connection holds the
index, and which capabilities it grants to a subagent without being asked at
each run. Connection details stay with the host.

```toml
[connections.main]
url = "postgresql:///appdb?host=/run/postgresql"
statement_timeout_ms = 30000

[connections.reports]
url = "host=db.example.com dbname=reports user=reader"

[connections.knowledge]
url = "postgresql:///knowledge?host=/run/postgresql"

[index]
connection = "knowledge"

[grants."example.ns/agent-name"]
source = "/srv/example/agents/agent.prio"
capabilities = ["db:main", "clock"]
```

## Where it is

| | |
| --- | --- |
| `prio run --config <path>` | That file. It must exist. |
| otherwise | `$XDG_CONFIG_HOME/prio/host.toml`, or `$HOME/.config/prio/host.toml` when the variable is not set or not an absolute path. A file that does not exist is an empty configuration. |

The file may hold a password and names addresses, so it belongs outside any
repository and should be readable by its owner only. The repository's ignore
rules exclude a file named `host.toml`, as a backstop; see
[public and private data](data-handling.md).

The file is TOML. A key the host does not know is an error, at the top level
and inside every table: a misspelt `conections` stops `prio run` before it
runs anything, with the line and column of the key. So does a file that
cannot be read, invalid connection settings, and a grant that could never
apply. The host opens connections as they are needed.

## Connections

`[connections.<name>]` defines a named connection. A name consists of
letters, digits, `_`, `-` and `.`. A program opens one of the guest
connections with `db.connect("<name>")`.

| Key | Required | Meaning |
| --- | --- | --- |
| `url` | yes | Where the PostgreSQL server is and how to log in: a URL (`postgresql://host:port/database?user=name`) or a `key=value` string (`host=… dbname=… user=…`), with the keys `host`, `hostaddr`, `port`, `dbname`, `user`, `password`, `options`, `application_name`, `connect_timeout`, `keepalives` and the other settings of the client library. |
| `statement_timeout_ms` | no | The longest one statement may run, in milliseconds. Default 30000. `0` means no limit. |

- A host is required. It is a host name, or the directory of a Unix socket:
  `host=/run/postgresql`, or `?host=/run/postgresql` in a URL. A Unix socket
  with peer authentication needs no password in the file.
- **Connections are not encrypted.** The PostgreSQL client lacks TLS. A
  connection that asks for it (`sslmode=require`) is refused, and every other
  connection is made in the clear: use a Unix socket, or a network you trust
  with what the connection carries.
- Opening a connection gives up after 10 seconds, unless `connect_timeout`
  says otherwise.
- The statement timeout is set on the session when it starts. It is a
  default for well-behaved programs, not a control: a program that may use
  the connection may run any SQL the connection's role may run, including
  `SET statement_timeout`. What bounds a run is its own time limit: when it
  is up, the host cancels the statement in progress.
- Over a network, a server that stops answering without closing the
  connection is noticed only by TCP keep-alive, which starts after two hours
  unless `keepalives_idle`, `keepalives_interval` and `keepalives_retries`
  say otherwise. Until then a call to it waits, whatever the limits of the
  run.
- The host is tested against PostgreSQL 17. Migrations need PostgreSQL 13 or
  newer.
- What a program may do in the database is decided by the role the connection
  logs in as. The host adds nothing to that and takes nothing away, except
  that it keeps transaction control to itself (see the
  [host interface](spec/host-interface.md#databases)).

Defining a connection grants nothing. A program can use it when its contract
requests `db:<name>` and the host grants it.

## The index

`[index]` takes one required key, `connection`, which names a table under
`[connections]`. A name that is missing or unknown makes the configuration
invalid. An omitted `[index]` leaves `index.*` unavailable.

On the first authorized call that needs the store, the host opens the
connection and applies the `prio_index` migrations in the configured
database. The database must already exist. Give the index role permission to
create and manage its schema and migration objects. The host reserves the
connection for `index.*`, including when the run has a `db:*` grant.

Prefer a dedicated database for the index. If a guest SQL connection reaches
the same database, use a separate PostgreSQL role without access to the
index schema or migration objects. PostgreSQL privileges enforce isolation
between connections to the same database. Querying the index requires
`index.read`. Applying declarations, scanning and rebuilding require
`index.write`. Scans also require a grant for the source they read. See the
[index API](spec/host-interface.md#the-index) and the
[disposable example](indexing.md#filesystem-walkthrough).

## Grants

`[grants."<namespace>/<name>"]` grants capabilities to the subagent of that
namespace and name in one document, every time `prio run` runs it.

| Key | Required | Meaning |
| --- | --- | --- |
| `source` | yes | The document, by its absolute path. |
| `sha256` | no | The SHA-256 of the document, in 64 hexadecimal digits (what `sha256sum` prints). With it, the grant holds only while the document has exactly that content. |
| `program-sha256` | for linked programs | The program source digest from `source.program_sha256` in the build manifest, in 64 hexadecimal digits. It pins the entry and its resolved import closure. |
| `capabilities` | yes | A list of capabilities, written as in a contract: `db:main`, `clock`, `github.read:example/*`. |

A run gets the capabilities of a grant when all of this holds:

- the document `prio run` was given is the `source`: both paths lead to the
  same file once every symbolic link is resolved;
- the document still holds what was built: a document that changed while it
  was being built gets nothing;
- the subagent being run has the namespace and the name of the table;
- the document has the `sha256` of the grant, when the grant has one;
- an imported program has a matching `program-sha256`; Prio rechecks the
  linked source snapshot before launch. A single-document run uses the
  single-document grant rules.

When the grant applies, `prio run` says on standard error, before the program
starts, which capabilities came from the configuration:
`prio: granted by the host configuration: db:main, clock`. When the table's
name is the subagent's and something else does not hold, the run gets
nothing from the table, and a note says why.

**Decision: a grant names a document, not a name.** The namespace and name
of a subagent are what its document says about itself, and anybody can write
a document that says anything. A grant given to a name would be given to
every document that claims the name, and request is not grant: a name a
program chooses for itself cannot be the key to a grant. `source` binds the
grant to one file, so that a document written elsewhere gets nothing.
`sha256` binds it to one version of that file: without it, whoever can change
the document can change what the grant is given to.

What a grant is decided by is the document as `prio run` reads and checks it
for this run: its path, its content, and the namespace, name and requests of
its subagent, never what a build directory says about it.

**Decision: a program that a grant reaches is built afresh.** Without a grant
of the configuration, `prio run` reuses an earlier build when the build
directory (`prio-out/` beside the document, or `--out-dir`) has one for
exactly this content. The key and the hashes it compares are no secrets:
whoever can write to that directory can put a build there that agrees with
them and is another program. So when a grant of the configuration applies,
`prio run` reuses nothing. It builds the document into a directory of its
own under the cache directory (`runs/<unique>`, open to its owner only), runs
the program from there, and removes the directory afterwards (a `prio run`
that is killed leaves it behind). The artifacts are then copied to the build
directory to be looked at; a file in the way is replaced, and a link there is
not followed. The cache directory (`$PRIO_CACHE_DIR`, `$XDG_CACHE_HOME/prio`
or `$HOME/.cache/prio`) holds the compiled runtime that every program links,
and must be its owner's alone in any case.

A grant in the file adds to `--grant` on the command line and to
`--grant-requested`, which work as they always did. As always, a run can use
a capability only when its contract requests it too: granting what a program
did not ask for gives it nothing.

A grant is checked when the file is read. One without `source`, or with a
`source` that is not an absolute path or that leads to no file, is an error
that names the table it is in, and so is a `sha256` that is not 64
hexadecimal digits. So is a capability that could never apply: a class the
host does not know, or an argument where the class takes none. A class that
takes an argument must have one; `*` matches any run of characters, so
`db:*` grants every connection.

## Adapter settings

GitHub and subagent adapters take their settings at host startup. See
[GitHub access](spec/host-interface.md#access) and
[subagent adapters](orin.md).
