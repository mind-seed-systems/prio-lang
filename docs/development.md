# Development

## Environment

The repository pins its tools with a Nix flake:

```console
$ nix develop
```

gives rustc, cargo, clippy and rustfmt at the release `rust-toolchain.toml`
names, a C compiler and a static C library, bubblewrap, `prlimit`,
PostgreSQL 17, OpenSSL and the reference Lua 5.4.7. `flake.lock` fixes every version.
Use `nix develop --command <command>` for a single command in the same shell.

Without Nix: rustup installs the pinned compiler from `rust-toolchain.toml`;
you also need a C linker with a static libc (`libc6-dev` on Debian and
Ubuntu), `bubblewrap`, `util-linux` with `setsid` and `prlimit`, PostgreSQL 17, OpenSSL with development
headers, `pkg-config` and `lua5.4`. On Ubuntu
24.04 and later, unprivileged user namespaces are restricted by AppArmor;
bubblewrap needs `sysctl kernel.apparmor_restrict_unprivileged_userns=0` or a
profile that allows it.

`prio build` needs the pinned rustc on the search path (or `PRIO_RUSTC`) and,
where the static C library is not on the linker's default path,
`PRIO_STATIC_LIBC` pointing at its directory. The development shell sets both.

Tests put generated fixture data in `target/prio-tests` by default. Set
`PRIO_TEST_SCRATCH` to an absolute, dedicated directory on another filesystem
when that volume cannot hold the fixtures. `CARGO_TARGET_DIR` and
`PRIO_CACHE_DIR` can place Cargo output and the compiled guest runtime there
as well. The test scratch root carries synthetic data only.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
PRIO_REQUIRE_LUA=1 cargo test --locked --workspace
cargo xtask licenses --check
cargo xtask unicode --check
cargo xtask leak-check
git diff --check
nix build --no-link --print-build-logs .#prio
```

CI runs the workspace checks in Nix and verifies the installable package.
The licence and Unicode commands compare generated files with the lockfile
and pinned Unicode Character Database respectively. Without `--check`, each
rewrites its file. CI uses `cargo xtask leak-check --all` for the reachable
history it checks out.

| Variable | Effect |
| --- | --- |
| `PRIO_REQUIRE_LUA=1` | The conformance suite fails if the reference Lua is missing, instead of skipping the comparison. CI sets it. |
| `PRIO_TEST_ISOLATION=none` | Tests run programs without a sandbox. For environments that cannot provide one; an explicit choice, never a fallback. Sandbox tests then report themselves as not run. |
| `PRIO_TEST_POSTGRES=none` | The database tests are left out, and each says `NOT RUN`. Without it they need `initdb`, `postgres` and `psql` on the search path and fail when one is missing. For environments without PostgreSQL; an explicit choice, never a fallback. |
| `PRIO_CACHE_DIR` | Where the compiled runtime is cached. `.cargo/config.toml` points it at `target/` for everything Cargo runs. |
| `PRIO_UCD_DIR` | The Unicode Character Database that `cargo xtask unicode` reads. The development shell sets it. |

What the suites are:

| Suite | Where | What it establishes |
| --- | --- | --- |
| Unit tests | each crate | The parts: tables, number formatting, the pattern matcher, the document parser, the checker, capability decisions |
| Conformance | `tests/conformance`, run by `crates/prio-cli/tests/conformance.rs` | Programs through the whole pipeline. `lua/`: output equals the stated expectation **and** what reference Lua prints. `prio/`: Prio's own semantics. |
| Diagnostics | `tests/diagnostics`, run by `crates/prio-cli/tests/diagnostics.rs` | Documents that are wrong in known ways, and exactly which codes they are reported with, where. Every documented code has a case. |
| Host | `crates/prio-cli/tests/host.rs`, `crates/prio-host` | Isolation, limits, cancellation, capability denial, stale and tampered artifacts |
| Databases | `crates/prio-host/tests/db.rs`, `crates/prio-cli/tests/db.rs` | The `db` namespace against a real PostgreSQL server. The tests start a throwaway server themselves: its data is under `target/`, it listens on a Unix socket only, and it stops with the test process |
| Index | [CLI tests](../crates/prio-cli/tests/index.rs), [store tests](../crates/prio-host/tests/index.rs), [GitHub tests](../crates/prio-host/tests/index_github.rs) | Independent native runs against disposable PostgreSQL, filesystem coverage and freshness, rebuilds and scripted GitHub acquisition |
| Examples | [Examples test](../crates/prio-cli/tests/examples.rs) and workload-specific tests | Checks the corpus and exercises native entry points with expected results, explicit grants and isolated dependencies |
| Documentation | [Documentation test](../crates/prio-cli/tests/docs.rs) | Local Markdown links, example source and documentation fences |
| PNBS | [PNBS fixtures](../tests/fixtures/pnbs/README.md) | Proposed syntax, expected outcomes and payload integrity for the future frontend |

Adding a test: a conformance program is a `.prio` file with a record named
`expect` (see the header of `conformance.rs`). For `lua/`, write the expected
output from the specification and let the reference interpreter confirm it;
if they disagree, one of the three — expectation, implementation, or the
claim that Prio matches Lua here — is wrong, and the answer is never to
delete the comparison. For `prio/`, the expected output comes from
[spec/script.md](spec/script.md) alone. Every row of its tables of
differences from Lua is tested: by a program there when a running program
can show it, by a diagnostics case when it is a rejection.

A diagnostics case is a document that is wrong on purpose and a file beside
it, `name.expect`, that lists every diagnostic it must be reported with as
`CODE LINE:COLUMN` (see the header of `diagnostics.rs`). A new diagnostic
needs a line in [diagnostics.md](diagnostics.md) and a case.

### Documentation and examples

```sh
cargo test --locked -p prio-cli --test docs --test examples --test index --test reconcile
```

Add runnable programs to the [example corpus](../examples/README.md) with
inputs, expected outcomes, dependencies and the grants the user must supply.
Reuse its existing case catalog for offline programs and fixture-based
tests for host integrations. Examples and tests are synthetic. New host
functions need their contract documented in the
[host specification](spec/host-interface.md) and an appropriate runnable
example or test.

Use inline relative Markdown links for repository pages and files. Use the
following Markdown fence info strings for embedded Prio:

| Info string | Intended use |
| --- | --- |
| `prio example=examples/PATH.prio` | A complete copy of a runnable corpus file. The docs test checks the copy, and the example suites run the source. |
| `prio check` | A complete data-only document checked by the current frontend. |
| `prio fragment` | A partial syntax example in the reference. |
| `prio pnbs` | A future-format illustration. Keep full parser fixtures in the [PNBS corpus](../tests/fixtures/pnbs/README.md). |

A machine shared with other work: run one heavy build at a time.

## Layout

```text
crates/prio-rt     guest runtime (std only; linked into every program)
crates/prio-lang   frontend: document, scripts, checks, code generation
crates/prio-host   trusted host: isolation, protocol, capabilities, modules
crates/prio-cli    the prio command and the build driver
xtask              development automation (cargo xtask …)
docs               specifications, architecture, decisions
examples           public example documents
tests              conformance programs and diagnostics cases
```

## Integration

`main` is protected. Nothing is pushed to it directly: changes arrive as pull
requests and enter through the **merge queue**, which runs the required check
on the combination that will become `main` before it merges.

This section is the repository's integration policy. `cargo xtask agent`
implements the local half; `.github/workflows/` implements the rest.

### A task

One task is one branch `task/<name>` in one worktree, owned by whoever
started it.

```console
$ cargo xtask agent start <name>     # fetch, branch from origin/main, add a worktree
$ cargo xtask agent submit           # push, open the pull request, mark it for integration
$ cargo xtask agent finish           # after the merge: verify, then clean up
$ cargo xtask agent sync             # bring local main and worktrees up to date
$ cargo xtask agent status           # tasks, their pull requests and what is safe to do
```

`start` always begins from a freshly fetched `origin/main`. It records who
owns the task in the worktree's private Git directory (not in the tree), and
marks the worktree as disposable and created by this tooling. The worktree is
made beside the main checkout, in a directory that has the name of the main
checkout's with `-<name>` after it. The owner is the label given with
`--owner` or in `PRIO_AGENT_OWNER`; a task started without one is owned by
`unspecified`.

`submit` refuses a worktree it did not start, one that is not on its task's
branch, and one that is not clean. With `--draft` it opens a draft and does
not mark it. Pull requests are read and written through the GitHub command
line, `gh`, which has to be installed and signed in.

### Which pull requests are integrated automatically

A pull request is **eligible** when all of these hold:

1. its head is a `task/*` branch of this repository (not a fork);
2. it is not a draft, and carries the label `integrate` — the author's
   statement that the task is complete and the branch is no longer being
   edited;
3. no review requests changes.

Nothing automatic checks the third condition: this repository requires no
review, and no workflow reads reviews. A review that requests changes is
answered before the label is set.

Integrating is the author's decision, and it is made with the author's own
credentials: `cargo xtask agent submit` sets the label and enables auto-merge
for the head it has just pushed. GitHub then adds the pull request to the
merge queue as soon as the required check `verify` has passed on that head,
runs `verify` again on the queued combination with the current `main` and
whatever is ahead of it in the queue, and merges if that passes. A pull
request that fails in the queue is removed from it; it is fixed on its branch
and re-enters.

The `integrate` workflow can only take that decision back. When the label is
removed, the pull request becomes a draft or its base is changed, it disables
auto-merge and, if the pull request is already queued, takes it out of the
queue, or warns that it could not. It never enables anything: the
repository's token, which every workflow run holds, cannot get a pull request
merged that its author did not submit.

A push to a submitted branch leaves it submitted: auto-merge stays enabled,
and what can enter the queue is the new head, which has to pass `verify` on
its own and again in the queue. Integration evidence therefore always applies
to one head and one base. `agent submit` is the way to push a submitted
branch; to stop it instead, remove the label.

The required check is one job with a stable name, `verify`. It is never
skipped, weakened or made non-blocking to get something merged. No one merges
with an administrator override.

### After a merge

The `cleanup` workflow deletes the remote branch of a merged pull request if
it is a `task/*` branch and its tip is still the commit that was merged. A
branch that received commits after the merge is left alone and reported.

`cargo xtask agent finish`, run by the task's owner, does the local half and
treats its four steps as separate operations, each with its own precondition.
They are taken in this order:

| Step | Precondition |
| --- | --- |
| Confirm the merge | The pull request is merged into `main`, its merge commit is on `origin/main` after a fetch, and the head that was merged is the local branch's tip. Squash and rebase merges are recognised from the pull request's record, not from ancestry. |
| Delete the remote branch | It is still at the head that was merged. A branch that is gone already is noted, and so is one that goes while `finish` is deleting it: the `cleanup` workflow deletes it at the same time. A branch that has moved is left alone, and one that is still there after a deletion failed is kept; then the steps after this one are not taken. |
| Remove the worktree | The worktree was created by this tooling and is marked disposable; it is on the task's branch; it has no uncommitted change, none that Git was told to overlook, no untracked file, and no ignored file other than build output (`target/`), which is deleted first. |
| Delete the local branch | The merge is confirmed, so the branch holds nothing that is not on `main`, and it has not moved since. |

The worktree goes before the local branch, because Git does not delete a
branch that is checked out. If a precondition fails, the step and those after
it are skipped and the reason is printed. `finish` never forces, never resets
and never cleans: a worktree that holds anything it cannot account for stays
where it is, and its branch with it. With `--keep-worktree` the last two
steps are not taken.

`cargo xtask agent sync` fetches, fast-forwards the local `main` when its
checkout is on `main` and clean, and reports for each remaining task how far
it is behind. It updates a task branch only when asked (`--update`), by
merging `origin/main` into it, and only in a clean worktree the caller owns:
one whose recorded owner is the caller's. A task whose pull request is merged
or marked for integration is not updated, because its branch is no longer
edited. A merge that conflicts is aborted and the worktree is left as it was.
It does not rebase, because a submitted branch is shared with its pull
request.

### When something fails

A failure in the queue or in post-merge verification stops there. The
evidence (the run, the logs) is kept, the task is corrected on its branch,
and work that depends on it waits. Nothing is integrated on top of an
unresolved failure.

### Why it is built this way

- The merge queue tests the combination that will exist, so two changes that
  each pass alone cannot break `main` together.
- Auto-merge is enabled by the author, with the author's own credentials, and
  never by a workflow. No credential is stored in the repository, and the
  token a workflow run holds cannot merge anything; it can only take a pull
  request out. This also keeps the checks running: events caused by that
  token start no workflows, whereas the queue's `merge_group` event for a
  pull request its author put in starts `verify` on the queued combination,
  which is why `verify` runs on `pull_request` and on `merge_group`.
- Branch deletion is conditional on the tip, so work pushed after a merge is
  never lost to cleanup.
