# 0003 — Programs are confined processes; effects belong to the host

Status: accepted. Date: 2026-11-30.

## Context

A subagent needs to read and change things: databases, files, issue trackers.
It also runs code that an author, possibly a model, wrote. The questions are
where credentials live, who decides what a program may do, and what actually
stops a program that does something else.

## Decision

- A compiled program is a **separate process** whose only channel is its
  standard input and output, speaking a line-based JSON protocol with the
  process that started it, the **host**.
- The program's runtime has no file, network or process API. Every effect,
  including printing and reading the clock, is a request to the host.
- The host holds credentials and connection settings. They never enter the
  program's address space.
- **Capabilities**: a contract requests them, a run is granted some, and a
  call is allowed only when both cover it. The check happens at each call, in
  the host, from the grants of that run.
- **Isolation** is enforced by the kernel, not by the absence of an API:
  namespaces (through bubblewrap) with a read-only root that contains only the
  statically linked executable, no network, resource limits, and a wall-clock
  limit enforced by the host. The run report lists the layers applied.
- **External effects are separated from transactions**: the host refuses a
  write to another system while a database transaction is open, and records
  each such write under an idempotency key before sending it.

## Consequences

- A host call costs a process boundary crossing. Programs that call the host
  in tight loops pay for it; batch-shaped host functions are the answer where
  that matters.
- Running a program needs bubblewrap, or an explicit `--isolation none` that
  the run report states.
- The protocol is small and textual, so another host — in another language,
  or inside another system — can implement it.

## What is not claimed

There is no system-call filter. A kernel vulnerability reachable by an
unprivileged process in empty namespaces is outside what this design stops. A
seccomp filter is future work.
