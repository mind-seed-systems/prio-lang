# Prio examples

A synthetic, executable learning corpus for Prio 0.1. Start with [greeting](greeting.prio) and [knowledge](knowledge.prio), then explore a domain. The existing [reconciliation example](reconcile/reconcile.prio) is a larger integration workload.

## How to use

From the repository root in the pinned development shell:

```sh
nix develop
cargo build --locked -p prio-cli
./target/debug/prio check examples/knowledge/service-map.prio
./target/debug/prio inspect examples/indexing/prio-corpus.prio
./target/debug/prio run examples/fundamentals/arithmetic.prio --input '{"dividend":17,"divisor":5}' --report target/example-report.json
```

The returned value is included in a run report when requested; programs need not print it. [cases.json](cases.json) holds typed input and expected first return values for offline examples. CI checks every example recursively and compiles/runs the offline cases without external credentials or grants. Data documents are checked, not executed. CI also runs the host examples with a fixed clock and scratch output, the database examples with a throwaway local PostgreSQL server, and the GitHub and agent examples with recorded synthetic adapters. The prerequisites for running those examples manually are below. The [persistent index example](#persistent-index) scans a synthetic corpus through a compiled program.

Each example uses a distinct namespace; schemas and references are document-local. Examples are not production implementations: bounded synthetic inputs are intentional. See the [document specification](../docs/spec/document.md), [script specification](../docs/spec/script.md) and [host interface](../docs/spec/host-interface.md) for normative semantics.

## Catalog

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

### Fundamentals

| Example | Focus | Mode |
| --- | --- | --- |
| [Integer arithmetic](fundamentals/arithmetic.prio) | Compute a bounded quotient and remainder for positive divisors. | Offline |
| [Collection aggregation](fundamentals/collections.prio) | Aggregate bounded input using numeric and generic loops. | Offline |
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
| [Capacity allocation](operations/capacity.prio) | Allocate finite capacity to requests in priority order. | Offline |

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
| [Host clock](host/clock.prio) | Request the time through an explicit host capability. | Grant: clock |
| [Host output](host/output-report.prio) | Write a synthetic JSON report into the explicitly selected output directory. | Grant: out.write |
| [Capability denial](host/capability-denial.prio) | Catch a denied clock request instead of treating it as success. | No grant or clock grant |

### Integrations

| Example | Focus | Mode |
| --- | --- | --- |
| [PostgreSQL parameterized query](integrations/postgres-query.prio) | Query only a configured disposable database using bound parameters. | Configured disposable PostgreSQL |
| [PostgreSQL transaction](integrations/postgres-transaction.prio) | Demonstrate transaction and parameter binding with a temporary table. | Configured disposable PostgreSQL |
| [GitHub evidence read](integrations/github-read.prio) | Read an explicitly authorized fictional repository's open work without writing. | Scripted GitHub transport only |
| [Subagent discovery](integrations/agent-discovery.prio) | List known contracts via the host adapter, not an ambient agent registry. | Recorded agent adapter |
| [Subagent invocation](integrations/agent-invocation.prio) | Invoke one explicitly named synthetic worker through the host adapter. | Recorded agent adapter |

## Persistent index

Run the following from the repository root in `nix develop`, as a regular
user, after building the CLI as shown above. The temporary server listens
on a local socket. The three runs use the same
[host configuration](../docs/host-configuration.md#the-index).

```sh
demo=$(mktemp -d /tmp/prio-index.XXXXXXXX)
initdb --auth-local=peer --auth-host=reject -D "$demo/db"
pg_ctl -D "$demo/db" -l "$demo/postgres.log" \
  -o "-c listen_addresses= -k $demo" -w start
createdb --host="$demo" --port=5432 --username="$(id -un)" knowledge
cat > "$demo/host.toml" <<EOF
[connections.knowledge]
url = "host=$demo dbname=knowledge"

[index]
connection = "knowledge"
EOF

./target/debug/prio run examples/indexing/persistent.prio \
  --config "$demo/host.toml" --input '{"action":"populate"}' \
  --grant index.write --grant "fs.read:$PWD/examples/indexing/sample" \
  --out-dir "$demo/build" --report "$demo/populate.json"
./target/debug/prio run examples/indexing/persistent.prio \
  --config "$demo/host.toml" --input '{"action":"query"}' \
  --grant index.read --out-dir "$demo/build" --report "$demo/query.json"
./target/debug/prio run examples/indexing/persistent.prio \
  --config "$demo/host.toml" --input '{"action":"rebuild"}' \
  --grant index.write --out-dir "$demo/build" --report "$demo/rebuild.json"

cat "$demo/populate.json" "$demo/query.json" "$demo/rebuild.json"
pg_ctl -D "$demo/db" -w stop
```

The first run applies `guide.lantern` and finds `lantern.md`. The query
returns the stored record, the Markdown heading and the search hit with its
text. Rebuild uses stored content and needs only `index.write`. Running the
populate command again with the same input reports no record changes and
one unchanged file. The contract's `fs.read:./sample` request is relative to
the program document. A command-line grant is relative to the shell's
working directory, so the example uses an absolute grant. `prio run` reports
the requests outside each run's grants. Each action uses only the grants
shown for that command.

## Host and integration prerequisites

- Clock: run with an explicit `--grant clock`; the denial example can also be run without a grant. Real time varies by run.
- Output: provide an explicit `--out <directory>` and grant `--grant out.write`; use synthetic input `{"title":"Sample","count":3}`.
- PostgreSQL: configure the named connection `example` in a throwaway local PostgreSQL instance; grant only `db:example`. Query input: `{"quantity":3,"unit-price":"12.50"}`. Transaction input: `{"name":"sample"}`. No connection settings are included. See [host configuration](../docs/host-configuration.md).
- GitHub: the repository name is synthetic. Use the [scripted responses](integrations/github-fixture.json) through the fixture transport in the [examples test](../crates/prio-cli/tests/examples.rs). The CLI does not expose a fixture GitHub transport; do not point this example at a live repository.
- Agent discovery/invocation: use `--agents examples/integrations/agent-fixture.json` with the [recorded fixture](integrations/agent-fixture.json), not a live system. For discovery grant `subagent.discover`; for invocation grant `subagent.invoke:example.worker/summarise` and use input `{"text":"sample"}`. See [Orin integration](../docs/orin.md).

A capability in a document is a request, never a grant. Do not copy integration examples into a live environment without reviewing their contracts and configuration.
