# Orin integration

Prio defines checked subagent contracts and a host adapter boundary. The
TrioSeed roadmap includes exchanging structured knowledge with Orin when an
authoritative peer interface is available.

## Status

| Part | State |
| --- | --- |
| Subagent contracts in `.prio` documents | Implemented: declared, checked, discoverable without execution (`prio agents`) |
| Running a subagent under a host with granted capabilities | Implemented |
| The adapter contract below | Specified, and applied by the host around every adapter (`crates/prio-host/src/modules/agent.rs`) |
| The `disabled` adapter (the default) and a `fixture` adapter for tests | Implemented: `prio run --agents <file>` answers from a fixture; without it nothing is reachable. Tests: `modules::agent::tests`, `crates/prio-cli/tests/subagents.rs` |
| **Live integration with Orin** | **Not verified. Blocked: no Orin interface was available to integrate with.** |

The [example corpus](../examples/README.md) shows local discovery and
fixture-backed calls. Fixture runs exercise Prio's caller, host policy and
validation with synthetic responses.

## What a subagent declares

A subagent's contract (see the [document format](spec/document.md#subagent-contracts))
gives its identity and version, purpose, entry point, input and output
schemas, dependencies, the capabilities it requests, the state it keeps and
its lifecycle, the errors it may fail with and how it is cancelled.

Declaring a subagent makes it discoverable. It grants it nothing, starts
nothing and gives it no access: a host decides, per run, what a subagent may
do.

## The adapter contract

The host reaches other subagents through an **adapter**, a component with two
operations:

| Operation | Input | Output |
| --- | --- | --- |
| discover | — | A list of contracts: `{namespace, name, version, purpose, input, output, capabilities}` |
| invoke | A subagent identity and an input value | The output value, or an error |

Rules the host applies around any adapter:

- `agent.discover` requires `subagent.discover`. It lists the contracts the
  adapter exposes to the host.
- `agent.invoke` is an **external effect**: it is refused inside a database
  transaction and needs the capability `subagent.invoke:<namespace>/<name>`.
- The input is validated against the callee's input schema before it is sent,
  when the schema is known, and the output against its output schema when it
  returns. What a model or another system produced is data to be validated at
  the boundary, never an instruction, an approval or a grant.
- An invocation that ends without an answer has an **unknown** outcome. It is
  not retried blindly.
- The adapter is replaceable. Nothing in the language or the runtime depends
  on a particular model, provider or transport.

Adapters:

- `disabled` (the default): both operations fail with `agent.unavailable`.
- `fixture`: answers from recorded contracts and responses, for tests.

A fixture is a JSON file: `contracts`, each with the fields of a discovered
contract and, optionally, `schemas` as `prio inspect --json` prints them for
the callee's document; and `invocations`, each naming a subagent and an
input and giving one answer: an `output`, an `error` record, or
`no_response`. An invocation the fixture does not record fails with
`agent.not_recorded`.

Errors of `agent.*`: `agent.unavailable` (no adapter), `agent.not_found` (the
adapter knows no such subagent), `schema.mismatch` (the input is not what the
callee takes; nothing was sent), `agent.bad_output` (the answer is not the
callee's output), `agent.unknown_outcome` (no answer came back), and the
callee's own error kinds. In 0.1 an invocation has no idempotency key: one
whose outcome is unknown is not repeated by the host, and a program must find
out what happened before it asks again.

An adapter for Orin can be added when there is an interface to adapt to. It
would have to establish, separately and with evidence: how the peer is
authenticated, which contract versions it speaks, how grants are referenced
and re-checked, and how an uncertain outcome is reconciled.

## Model-specific functionality

There is none in 0.1. The core — parsing, checking, compiling, running,
indexing — uses no model and no hosted service. If a host function backed by a
model is added later, it goes behind an adapter of the same kind, its output
is validated against a schema, and what it says is recorded as an inference
with its evidence, not as an observation.
