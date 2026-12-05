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
| `tls_ca_file` | for verified TLS | Absolute path to a PEM bundle of trusted certificate authorities. Each TCP endpoint must have a `host` to verify. |

- A host is required. It is a host name, or the directory of a Unix socket:
  `host=/run/postgresql`, or `?host=/run/postgresql` in a URL. A Unix socket
  with peer authentication needs no password in the file.
- With `tls_ca_file`, the host requires TLS 1.2 or newer and verifies both the
  certificate chain and the server identity in `host` against the supplied
  bundle. Provide `host` with `hostaddr` to control the network address while
  retaining the expected certificate name. Apply the same trust configuration
  to every host connecting to a shared Index. Cancellation reuses the established
  session's server name and the same verifying connector.
- Connections without `tls_ca_file` use the existing Unix socket or clear TCP
  transport. A connection URL with `sslmode=require` needs a CA bundle. A CA
  bundle combined with `sslmode=disable` is a configuration error.
- The default TCP connection establishment timeout is 10 seconds. Set
  `connect_timeout` to override it.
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

The database must already exist. A trusted operation using the legacy Index
session applies the `prio_index` migrations. Give the migration role permission
to create and manage its schema and ledger. Scoped retained reads use a
read-only snapshot and require the initialized schema and read access to its
migration ledger. The host reserves the configured connection for `index.*`,
including when the run has a `db:*` grant.

A shared Index connection over TCP uses a trusted `tls_ca_file` and PostgreSQL
role authentication. TLS authenticates the server and protects traffic. A
server-side rule such as `hostssl` with `scram-sha-256` authenticates the role.
An application role, Index writer, and migration operator need separately
managed PostgreSQL permissions. Index scope grants remain host policy.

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

## Git checkout bindings

The optional `[git]` table enables `git.observe` for specifically approved
checkouts. Set `program` to the absolute path of a trusted Git executable.
`runtime_files` lists individual absolute paths to the dynamic loader and
required shared libraries, at the paths the binary uses. A trusted static
executable needs no `runtime_files`. Choose these files from an approved Git
installation. The inspector also needs `bwrap` and `prlimit` on the host's
trusted `PATH`.

```toml
[git]
program = "/example/tools/git"

[git.checkouts.sample]
path = "/example/work/sample"
git_dir = "/example/work/sample/.git"
common_dir = "/example/work/sample/.git"

[git.checkouts.sample-review]
path = "/example/work/sample-review"
git_dir = "/example/work/sample/.git/worktrees/sample-review"
common_dir = "/example/work/sample/.git"
```

Give a trusted observer only the binding it needs, such as
`git.read:sample-review`. The binding authorizes observation of the checkout
and its listed administrative data, including repository refs and objects
shared by linked worktrees. It confers no filesystem, forge, execution or
workspace authority. Use a host account that owns the approved checkout and
can read its metadata. The inspector does not inherit the host account's Git
configuration, including any `safe.directory` exceptions. Use distinct,
nonoverlapping checkout roots when they require independent disclosure.

Keep the binding file outside indexed content. If a checkout moves, update
its approved paths before the next observation. A missing or unverified
binding yields an acquisition error. Recording absence or changing project
lifecycle requires independent evidence and authority.

### Local Git content bindings

A host can explicitly approve a finite file selection from a commit in a
configured checkout. This extends the `[git]` configuration above.

```toml
[git.content.published-catalogue]
checkout = "sample"
commit = "0123456789abcdef0123456789abcdef01234567"
paths = ["catalogue.prio", "records/sources.prio"]
```

Grant `git.content:published-catalogue` to the exact program that can read
those files. Both the grant and the program's request use the exact binding
name. Configure a new selection using an approved full SHA-1 or SHA-256
commit ID and paths determined by the source's disclosure policy. A path is
relative to the commit root and selects one regular file by its exact UTF-8
name. The configured command, linked checkout metadata and scoped Git
object store retain the isolation requirements of Git checkout observations.

Changes to an operator binding change the authorized input to future runs.
Keep all bindings in trusted host configuration outside indexed content.
Use the [local content interface](spec/host-interface.md#local-git-commit-content)
to interpret acquisition results and limits.

## Adapter settings

GitHub and subagent adapters take their settings at host startup. See
[GitHub access](spec/host-interface.md#access) and
[subagent adapters](orin.md).
