# Command-line reference

For the explicit `--package <dir>` context of `check`, `build` and `run`, and
for `prio lock --package <dir>`, see the [local package specification](spec/packages.md).

Use the [getting-started tutorial](getting-started.md) for a complete session.
Run `prio help` for the terminal summary and `prio version` to identify the
compiler, document format, host interface and pinned rustc.

## Read and validate documents

| Command | Behavior |
| --- | --- |
| `prio check FILE...` | Parses and checks each document. Prints a declaration summary on success and source diagnostics on standard error. |
| `prio fmt [--check] FILE...` | Formats documents that parse. With `--check`, reports format differences without writing files. |
| `prio inspect [--json] FILE` | Shows a checked document's declarations. |
| `prio agents [--json] PATH...` | Lists subagent contracts by reading individual files or recursively discovering `.prio` files in directories. Reports discovery problems and exits with status `1` when any occur. |

These commands perform no script execution. `prio agents` reports local
declarations independently of [host adapter discovery](orin.md).

## Build and run programs

| Command | Behavior |
| --- | --- |
| `prio build FILE` | Checks the source, generates Rust and invokes the pinned rustc to build a native executable with assembly and a manifest. |
| `prio run FILE` | Builds or reuses the matching artifact and starts it under the host. |

Both commands accept `--agent NAME` to select the subagent when a document
declares several, `--out-dir DIR` to set the artifact directory and
`--force` to rebuild. By default, artifacts go under
`prio-out/<name>/` beside the source. See [architecture](architecture.md#artifacts-and-the-manifest)
for artifact names and cache checks. A [standing grant](host-configuration.md#grants)
always causes a fresh private build.

### Run options

| Option | Behavior |
| --- | --- |
| `--input JSON` or `--input-file PATH` | Supplies the contract input. Omit both for JSON `null`. |
| `--grant CAPABILITY` | Adds one run-scoped grant. Repeat for each grant. |
| `--grant-requested` | Grants every request the selected contract makes. Review the requests first, especially when they include wildcards. |
| `--config PATH` | Selects the [host configuration](host-configuration.md#where-it-is) for connections, the persistent index and standing grants. |
| `--isolation bwrap\|none` | Uses the default bubblewrap sandbox or explicitly runs without it. The report records the isolation applied. |
| `--timeout SECONDS` | Sets the host wall-clock limit, which the contract can tighten. |
| `--out DIR` | Selects the directory available to the guest through `out.write`, subject to a matching request and grant. |
| `--report PATH` | Writes the JSON host run report after the host returns an outcome. |
| `--github gh\|off` | Chooses the GitHub transport. Default `off`. See [GitHub access](spec/host-interface.md#access). |
| `--ledger PATH` | Supplies the effect ledger required in `gh` mode. |
| `--agents PATH` | Selects a [recorded subagent fixture](orin.md#the-adapter-contract). The default adapter provides no reachable subagents. |

A relative filesystem grant on the command line is resolved from the
working directory. Relative filesystem requests and index roots are resolved
from the document directory. See [host capabilities](spec/host-interface.md#capabilities)
for the request and grant intersection.

### Output and exit status

A program's `print` output goes to standard output. Completed return values
are available at `detail.values` in the run report. Standard error shows
diagnostics and unsuccessful outcomes. The report also includes the call and
denial counts, duration and isolation layers. Build artifacts, the JSON
report and files written by the guest use separate options.

| Status | Meaning |
| --- | --- |
| `0` | Completed. |
| `1` | A command-specific check or build failed, or the guest reported a failure. |
| `2` | CLI setup or usage error. |
| `65` | Output contract violation. |
| `70` | Guest crashed. |
| `124` | Wall-clock timeout. |
| `126` | Host refused to start or accept the run, including input schema rejection. |
| `130` | Run cancelled, including on SIGINT or SIGTERM. |

See the [host specification](spec/host-interface.md#cancellation) and
[diagnostic reference](diagnostics.md) for details.

## Operate an Index

Use `prio index-worker DOCUMENT --config FILE --worker NAME --source NAME`
to reconcile an operator-provisioned source. See [Index operation](indexing.md#reconcile-as-a-durable-worker)
for grants and scheduling.

Use `prio index-worker --config FILE --git-content-binding-sha256 NAME` to
obtain the current pin for a configured [local Git source](indexing.md#publish-a-local-git-source).
The fingerprint command reads the host configuration and needs no database
connection.
