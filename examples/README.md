# Prio examples

This corpus uses synthetic data and Prio's implemented document format,
`0.0.3`. Start with [greeting](greeting.prio) and [knowledge](knowledge.prio),
then move from local scripts to programs that ask the host for access.
The [PNBS specification](../docs/pnbs.md) describes the future
format.

## How to use

From the repository root, enter the pinned development shell with
`nix develop`, then build the CLI:

```sh
cargo build --locked -p prio-cli
```

### Data documents

For any **Data** entry, substitute its path in these commands:

```sh
./target/debug/prio check examples/knowledge/service-map.prio
./target/debug/prio inspect examples/knowledge/service-map.prio
```

Successful checks report the number of records, schemas, index declarations
and subagents. Inspection shows the names and structure of those items. For
example, the service map has one schema and three service records. These
commands only need the CLI and the example document. They use no grants.
Inspecting an index declaration also works without PostgreSQL or GitHub.
Applying declarations and scanning sources are separate operations shown
under [Persistent index](#persistent-index).

### Offline programs

For each **Offline** entry, find its path in [cases.json](cases.json).
Copy a case's `input` as JSON into `--input` and compare
`detail.values[0]` in the report with `expected`. Standard output is empty
unless the case includes a `stdout` expectation. The pinned development
shell provides the compiler, linker and sandbox. These examples use no
grants, credentials or external services.

```sh
example_demo=$(mktemp -d)
: > "$example_demo/host.toml"
./target/debug/prio run examples/fundamentals/arithmetic.prio \
  --config "$example_demo/host.toml" --input '{"dividend":17,"divisor":5}' \
  --out-dir "$example_demo/arithmetic" --report "$example_demo/arithmetic.json"
cat "$example_demo/arithmetic.json"
```

This case returns `{"quotient":3,"remainder":2}`. The temporary host
configuration is empty and the report and build artifacts go in the
temporary directory. The programs use the bounded synthetic inputs
described by their contracts and sample cases. See the
[document specification](../docs/spec/document.md),
[script specification](../docs/spec/script.md) and
[host interface](../docs/spec/host-interface.md) for semantics.

## Catalog

### First examples

| Example | Focus | Mode |
| --- | --- | --- |
| [Greeting](greeting.prio) | Run a typed subagent with an optional input field, a loop and printed output. | Offline |
| [Example knowledge](knowledge.prio) | Declare schemas, records, references and a multiline value in one document. | Data |

### Knowledge

| Example | Focus | Mode |
| --- | --- | --- |
| [Architecture decisions](knowledge/architecture-decisions.prio) | Model decisions, alternatives and traceable supersession. | Data |
| [Research evidence](knowledge/research-evidence.prio) | Separate an observation, an inference and a research question. | Data |
| [Service dependency map](knowledge/service-map.prio) | Describe components and explicit dependency links. | Data |
| [Typed configuration](knowledge/configuration.prio) | Use nested schemas, optional fields, maps and extension fields. | Data |
| [Incident timeline](knowledge/incident-timeline.prio) | Record incident observations and follow-up evidence without attributing unsupported causes. | Data |
| [Inventory records](knowledge/inventory.prio) | Represent synthetic inventory with exact decimal prices and units. | Data |
| [Accessibility findings](knowledge/accessibility-audit.prio) | Link synthetic interface findings to review evidence and suggested changes. | Data |
| [Learning notes](knowledge/learning-notes.prio) | Preserve concepts, prerequisites and a worked explanation. | Data |
| [Work record](knowledge/task-contract.prio) | Describe a bounded task and its acceptance evidence as data. | Data |
| [Value forms](knowledge/value-forms.prio) | Demonstrate scalar types, nested collections, block strings and quoted values. | Data |

### Indexing

| Example | Focus | Mode |
| --- | --- | --- |
| [Documentation index declaration](indexing/documentation.prio) | Select Markdown documents while excluding drafts and generated files. | Data |
| [Rust source index declaration](indexing/rust-source.prio) | Describe a source-code index with explicit extraction and exclusions. | Data |
| [Structured configuration declaration](indexing/structured-config.prio) | Select JSON, YAML and TOML with a bounded file size. | Data |
| [Prio corpus declaration](indexing/prio-corpus.prio) | Describe indexing Prio documents without executing their scripts. | Data |
| [GitHub work declaration](indexing/github-work.prio) | Describe a fictional repository's work evidence without making network calls. | Data |
| [Persistent index](indexing/persistent.prio) | Apply a checked record, scan Markdown, search and rebuild across separate runs. | Configured disposable PostgreSQL |
| [Persistent GitHub index](indexing/persistent-github.prio) | Acquire repository content and work evidence through a fixture, then retrieve the stored content. | Configured disposable PostgreSQL and scripted GitHub transport |

### Fundamentals

| Example | Focus | Mode |
| --- | --- | --- |
| [Integer arithmetic](fundamentals/arithmetic.prio) | Compute a bounded quotient and remainder for positive divisors. | Offline |
| [Collection aggregation](fundamentals/collections.prio) | Aggregate a list using a generic loop and the length operator. | Offline |
| [Closures](fundamentals/closures.prio) | Capture independent mutable state inside a function. | Offline |
| [Text normalization](fundamentals/text-normalization.prio) | Normalize ASCII tags and count matches using Lua patterns. | Offline |
| [Stable sorting](fundamentals/stable-order.prio) | Preserve original order within equal priorities. | Offline |
| [Protected errors](fundamentals/protected-errors.prio) | Handle a deliberately raised error without terminating the run. | Offline |

### Data Processing

| Example | Focus | Mode |
| --- | --- | --- |
| [JSON summary](data-processing/json-summary.prio) | Parse JSON text and compute a typed result. | Offline |
| [YAML settings](data-processing/yaml-settings.prio) | Extract a typed field from a synthetic YAML document. | Offline |
| [TOML settings](data-processing/toml-settings.prio) | Extract settings from TOML without reading the filesystem. | Offline |
| [Markdown outline](data-processing/markdown-outline.prio) | Extract heading anchors and links while ignoring fenced code. | Offline |
| [Content fingerprint](data-processing/fingerprint.prio) | Compute SHA-256 for text without granting file or network access. | Offline |
| [Schema validation](data-processing/schema-validation.prio) | Validate dynamically parsed content against a named schema. | Offline |
| [Record selection](data-processing/record-selection.prio) | Filter the program's own typed records rather than external data. | Offline |

### Engineering

| Example | Focus | Mode |
| --- | --- | --- |
| [Release readiness](engineering/release-readiness.prio) | Derive readiness only from explicit verification outcomes. | Offline |
| [Change plan](engineering/change-plan.prio) | Compare a desired set with an observed set without applying any change. | Offline |
| [Dependency ordering](engineering/dependency-order.prio) | Build a deterministic dependency order or report a blocked graph. | Offline |
| [Log counts](engineering/log-counts.prio) | Count synthetic severity-prefixed log entries and flag malformed lines. | Offline |

### Operations

| Example | Focus | Mode |
| --- | --- | --- |
| [Stock reorder](operations/stock-reorder.prio) | Calculate reorder suggestions from stock and minimum thresholds. | Offline |
| [Invoice totals](operations/invoice-minor-units.prio) | Use bounded integer minor units to avoid binary floating-point prices. | Offline |
| [Capacity allocation](operations/capacity.prio) | Allocate finite capacity in the priority order supplied by the caller. | Offline |

### Science

| Example | Focus | Mode |
| --- | --- | --- |
| [Descriptive statistics](science/descriptive-statistics.prio) | Calculate summary statistics for a bounded nonempty sample. | Offline |
| [Unit conversion](science/unit-conversion.prio) | Convert bounded Celsius readings to Fahrenheit. | Offline |

### Security

| Example | Focus | Mode |
| --- | --- | --- |
| [Authorization plan](security/authorization-plan.prio) | Deny by default unless an action is both requested and granted. | Offline |
| [Structured redaction](security/redaction.prio) | Create a new allowlisted report instead of copying sensitive fields. | Offline |

### Agents

| Example | Focus | Mode |
| --- | --- | --- |
| [Task routing](agents/route-task.prio) | Route a typed task to an illustrative role without invoking another agent. | Offline |
| [Evidence gate](agents/evidence-gate.prio) | Distinguish unavailable evidence from a failed check before proposing execution. | Offline |

### Host

| Example | Focus | Mode |
| --- | --- | --- |
| [Host clock](host/clock.prio) | Request the time through an explicit host capability. | `clock` grant |
| [Host output](host/output-report.prio) | Write a synthetic JSON report into the explicitly selected output directory. | `out.write` grant |
| [Capability denial](host/capability-denial.prio) | Catch a denied clock request and report the host error kind. | No grant or `clock` grant |

### Integrations

| Example | Focus | Mode |
| --- | --- | --- |
| [PostgreSQL parameterized query](integrations/postgres-query.prio) | Query only a configured disposable database using bound parameters. | Configured disposable PostgreSQL |
| [PostgreSQL transaction](integrations/postgres-transaction.prio) | Demonstrate transaction and parameter binding with a temporary table. | Configured disposable PostgreSQL |
| [PostgreSQL migrations](integrations/postgres-migrations.prio) | Apply immutable, versioned steps and observe a no-op on a second run. | Configured disposable PostgreSQL |
| [GitHub evidence read](integrations/github-read.prio) | Read an explicitly authorized fictional repository's open work without writing. | Scripted GitHub transport only |
| [Subagent discovery](integrations/agent-discovery.prio) | List known contracts via the host adapter, not an ambient agent registry. | Recorded agent adapter |
| [Subagent invocation](integrations/agent-invocation.prio) | Invoke one explicitly named synthetic worker through the host adapter. | Recorded agent adapter |
| [Repository reconciliation](reconcile/reconcile.prio) | Inspect repositories, plan corrections and read back authorized writes. | Scripted GitHub transport in the test suite |

### Project catalogue

| Example | Focus | Mode |
| --- | --- | --- |
| [Project declaration view](catalogue/project.prio) | Resolve stable project identities and aliases, apply deterministic metadata inheritance and project overrides, and return advisory placement and bounded relationships. | Offline |

```console
$ prio run examples/catalogue/project.prio --agent view --input-file examples/catalogue/request.json --report target/catalogue-report.json
```

The [synthetic request](catalogue/request.json) resolves the former name of a
transferred project. The resulting report preserves the project ID, reports
one inherited metadata conflict, and returns a placement candidate for the
selected host. The [declaration contract](../docs/spec/project-catalogue.md)
describes the operation and its authorization boundary. The `indexed` entry point
reads one checked declaration record through a scoped Index grant.

## Persistent index

Both examples use a disposable PostgreSQL server. The
[filesystem walkthrough](../docs/indexing.md#filesystem-walkthrough)
applies a typed lantern record, scans a Markdown file, queries the published
content from a second run and rebuilds extracts from stored content. The
[GitHub fixture walkthrough](../docs/indexing.md#github-fixture-walkthrough)
uses a synthetic repository and a scripted transport to demonstrate
acquisition and retrieval without GitHub credentials. Each walkthrough
gives the commands, the required grants and the results to expect.

## Host and integration prerequisites

Run these commands from the repository root after [building the CLI](#how-to-use).
The command-line walkthroughs use the empty configuration and temporary
directory from [Offline programs](#offline-programs) unless a different
configuration is shown.

### Clock and output

```sh
./target/debug/prio run examples/host/clock.prio \
  --config "$example_demo/host.toml" --grant clock \
  --out-dir "$example_demo/clock" --report "$example_demo/clock.json"
./target/debug/prio run examples/host/capability-denial.prio \
  --config "$example_demo/host.toml" \
  --out-dir "$example_demo/denial" --report "$example_demo/denial.json"
./target/debug/prio run examples/host/output-report.prio \
  --config "$example_demo/host.toml" --grant out.write --out "$example_demo/output" \
  --input '{"title":"Sample","count":3}' \
  --out-dir "$example_demo/output-report" --report "$example_demo/output-report.json"
```

The host clock returns `unix` seconds and an ISO timestamp using the real
local host clock. The denial example completes with
`{"available":false,"kind":"capability.denied"}` and one denied call.
Add `--grant clock` to see it return `available: true` and the current
timestamp. The output example writes `summary.json` with the supplied title
and count to the named output directory. Its result gives the file name,
byte count and SHA-256. These examples use no external services.

### PostgreSQL

Start the [disposable PostgreSQL server](../docs/indexing.md#disposable-postgresql-setup)
as a regular user. Create a fresh database and give it a named guest
connection in a separate [host configuration](../docs/host-configuration.md#connections).
The server uses a Unix socket with peer authentication.

```sh
createdb --host="$index_demo" --port=54329 --username="$(id -un)" example
cat > "$index_demo/db-example.toml" <<EOF
[connections.example]
url = "host=$index_demo port=54329 user=$(id -un) dbname=example"
EOF

./target/debug/prio run examples/integrations/postgres-query.prio \
  --config "$index_demo/db-example.toml" --grant db:example \
  --input '{"quantity":3,"unit-price":"12.50"}' \
  --out-dir "$index_demo/query" --report "$index_demo/query.json"
./target/debug/prio run examples/integrations/postgres-transaction.prio \
  --config "$index_demo/db-example.toml" --grant db:example \
  --input '{"name":"sample"}' \
  --out-dir "$index_demo/transaction" --report "$index_demo/transaction.json"
./target/debug/prio run examples/integrations/postgres-migrations.prio \
  --config "$index_demo/db-example.toml" --grant db:example \
  --out-dir "$index_demo/migrations" --report "$index_demo/migrations-first.json"
./target/debug/prio run examples/integrations/postgres-migrations.prio \
  --config "$index_demo/db-example.toml" --grant db:example \
  --out-dir "$index_demo/migrations" --report "$index_demo/migrations-second.json"
```

In the reports, the query returns `{"total":"37.50"}` as exact decimal
text. The transaction inserts and reads `{"name":"sample"}`, then drops
the temporary table when it commits. The migration returns
`{"applied":[1,2],"current":2}` once, then
`{"applied":[],"current":2}` from a separate run against the same
database. The second run observes the recorded SQL checksums. See
[database migrations](../docs/spec/host-interface.md#databases) for how
to add new steps and how the host handles changes to applied steps.
Use `finish_index_demo` to stop and remove the disposable instance after
reading the reports.

### Scripted GitHub

The [GitHub read example](integrations/github-read.prio) targets a
fictional repository. The CLI's GitHub adapter uses `gh`. To run
against the [scripted responses](integrations/github-fixture.json), use
the test harness:

```sh
cargo test --locked -p prio-cli --test examples github_example_reads_only_scripted_evidence
```

The harness grants `github.read:example-org/sample-repo`. It expects
`{"issues":2,"pulls":1}`, checks that every request was a read, and needs
no network, GitHub CLI or credential.

To exercise the full [reconciliation program](reconcile/reconcile.prio)
against a synthetic organization, run:

```sh
cargo test --locked -p prio-cli --test reconcile
```

The harness uses a fixed clock, scratch output and a local effect ledger.
It grants the synthetic owner's scoped repository reads and Issue
permissions, plus `clock` and `out.write`. The scenarios cover a read-only
plan, readback after approved writes, repeat runs and a creation of unknown
outcome. See [the reconciliation guide](../docs/reconciliation.md)
for the supported inputs, report contents and permissions for a live run.

### Recorded subagents

```sh
./target/debug/prio run examples/integrations/agent-discovery.prio \
  --config "$example_demo/host.toml" --agents examples/integrations/agent-fixture.json \
  --grant subagent.discover \
  --out-dir "$example_demo/discover" --report "$example_demo/discover.json"
./target/debug/prio run examples/integrations/agent-invocation.prio \
  --config "$example_demo/host.toml" --agents examples/integrations/agent-fixture.json \
  --grant subagent.invoke:example.worker/summarise --input '{"text":"sample"}' \
  --out-dir "$example_demo/invoke" --report "$example_demo/invoke.json"
```

Both use the [recorded adapter](integrations/agent-fixture.json). Discovery
returns `{"names":["example.worker/summarise"]}`. Invocation validates the
input and output of that named fixture and returns
`{"summary":"recorded sample summary"}`. Neither needs an agent service
or a credential. See [Orin integration](../docs/orin.md) for adapter
behavior and status.

## Verification

```sh
cargo test --locked -p prio-cli --test docs --test examples --test index --test reconcile
```

CI checks every document in the corpus for canonical formatting and valid
syntax and declarations. It checks that the catalog covers every example
and runs each runnable example through the native pipeline. The tests use
exact offline results, a fixed clock, scratch output, recorded adapters
and disposable PostgreSQL. Intentional failures have their own
[diagnostics fixtures](../tests/diagnostics), and the PNBS
[specification fixtures](../tests/fixtures/pnbs) follow their separate format.
