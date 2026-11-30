# Host configuration

The host configuration is a file of the person who runs programs. It says
which database connections the host offers and which capabilities it grants
to the subagent of which document without being asked at each run. A program
never reads it: a program names a connection, and what is behind the name
stays with the host.

```toml
[connections.main]
url = "postgresql:///appdb?host=/run/postgresql"
statement_timeout_ms = 30000

[connections.reports]
url = "host=db.example.com dbname=reports user=reader"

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
cannot be read, a connection that cannot be used, and a grant that could
never apply.

## Connections

`[connections.<name>]` defines the connection a program opens with
`db.connect("<name>")`. A name consists of letters, digits, `_`, `-` and `.`.

| Key | Required | Meaning |
| --- | --- | --- |
| `url` | yes | Where the PostgreSQL server is and how to log in: a URL (`postgresql://host:port/database?user=name`) or a `key=value` string (`host=… dbname=… user=…`), with the keys `host`, `hostaddr`, `port`, `dbname`, `user`, `password`, `options`, `application_name`, `connect_timeout`, `keepalives` and the other settings of the client library. |
| `statement_timeout_ms` | no | The longest one statement may run, in milliseconds. Default 30000. `0` means no limit. |

- A host is required. It is a host name, or the directory of a Unix socket:
  `host=/run/postgresql`, or `?host=/run/postgresql` in a URL. A Unix socket
  with peer authentication needs no password in the file.
- **Connections are not encrypted.** TLS is not supported in 0.1. A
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

## Grants

`[grants."<namespace>/<name>"]` grants capabilities to the subagent of that
namespace and name in one document, every time `prio run` runs it.

| Key | Required | Meaning |
| --- | --- | --- |
| `source` | yes | The document, by its absolute path. |
| `sha256` | no | The SHA-256 of the document, in 64 hexadecimal digits (what `sha256sum` prints). With it, the grant holds only while the document has exactly that content. |
| `capabilities` | yes | A list of capabilities, written as in a contract: `db:main`, `clock`, `github.read:example/*`. |

A run gets the capabilities of a grant when all of this holds:

- the document `prio run` was given is the `source`: both paths lead to the
  same file once every symbolic link is resolved;
- the document still holds what was built: a document that changed while it
  was being built gets nothing;
- the subagent being run has the namespace and the name of the table;
- the document has the `sha256` of the grant, when the grant has one.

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

## What the configuration does not hold

In this revision the two tables above are all there is. Parts of the host
that are specified and not implemented yet (the index, GitHub, other
subagents) have no configuration, and any other key is an error.
