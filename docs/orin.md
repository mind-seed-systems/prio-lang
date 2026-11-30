# Orin integration

Prio is meant to become a language for defining Mind-Seed subagents and for
exchanging structured, executable knowledge with Orin. This page says what
exists today.

## Status

| Part | State |
| --- | --- |
| Subagent contracts in `.prio` documents | Implemented: declared, checked, discoverable without execution (`prio agents`) |
| Running a subagent under a host with granted capabilities | Implemented |
| The adapter contract below | Specified |
| A `fixture` adapter for tests | Planned with the adapter |
| **Live integration with Orin** | **Not verified. Blocked: no Orin interface was available to integrate with.** |

The last row is the important one. Nothing in this repository has exchanged a
message with Orin. Tests of `agent.discover` and `agent.invoke` run against a
fixture; a fixture is evidence that Prio's side of the contract works, not
that a connection to Orin does.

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
