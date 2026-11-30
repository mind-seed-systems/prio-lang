# Development

## Environment

The repository pins its tools with a Nix flake:

```console
$ nix develop
```

gives rustc, cargo, clippy and rustfmt at the release `rust-toolchain.toml`
names, a C compiler and a static C library, bubblewrap, `prlimit`,
PostgreSQL 17 and the reference Lua 5.4. `flake.lock` fixes every version.

Without Nix: rustup installs the pinned compiler from `rust-toolchain.toml`;
you also need a C linker with a static libc (`libc6-dev` on Debian and
Ubuntu), `bubblewrap`, `util-linux`, PostgreSQL 17 and `lua5.4`. On Ubuntu
24.04 and later, unprivileged user namespaces are restricted by AppArmor;
bubblewrap needs `sysctl kernel.apparmor_restrict_unprivileged_userns=0` or a
profile that allows it.

`prio build` needs the pinned rustc on the search path (or `PRIO_RUSTC`) and,
where the static C library is not on the linker's default path,
`PRIO_STATIC_LIBC` pointing at its directory. The development shell sets both.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
PRIO_REQUIRE_LUA=1 cargo test --locked --workspace
cargo xtask leak-check
git diff --check
```

CI runs two more, which matter when their inputs change: `cargo xtask
licenses --check` (the dependency list matches the lockfile) and `cargo xtask
unicode --check` (the table of characters that are not shown as themselves is
what the pinned Unicode Character Database gives). Without `--check`, each
rewrites its file.

| Variable | Effect |
| --- | --- |
| `PRIO_REQUIRE_LUA=1` | The conformance suite fails if the reference Lua is missing, instead of skipping the comparison. CI sets it. |
| `PRIO_TEST_ISOLATION=none` | Tests run programs without a sandbox. For environments that cannot provide one; an explicit choice, never a fallback. Sandbox tests then report themselves as not run. |
| `PRIO_CACHE_DIR` | Where the compiled runtime is cached. `.cargo/config.toml` points it at `target/` for everything Cargo runs. |
| `PRIO_UCD_DIR` | The Unicode Character Database that `cargo xtask unicode` reads. The development shell sets it. |

What the suites are:

| Suite | Where | What it establishes |
| --- | --- | --- |
| Unit tests | each crate | The parts: tables, number formatting, the pattern matcher, the document parser, the checker, capability decisions |
| Conformance | `tests/conformance`, run by `crates/prio-cli/tests/conformance.rs` | Programs through the whole pipeline. `lua/`: output equals the stated expectation **and** what reference Lua prints. `prio/`: Prio's own semantics. |
| Diagnostics | `tests/diagnostics`, run by `crates/prio-cli/tests/diagnostics.rs` | Documents that are wrong in known ways, and exactly which codes they are reported with, where. Every documented code has a case. |
| Host | `crates/prio-cli/tests/host.rs`, `crates/prio-host` | Isolation, limits, cancellation, capability denial, stale and tampered artifacts |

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

> Status of this revision: the policy is in force and `main` is protected.
> The `integrate` and `cleanup` workflows and `cargo xtask agent` are being
> added through the first pull requests. Until they are merged, the same
> steps are carried out by hand, with the same preconditions.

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
marks the worktree as disposable and created by this tooling.

### Which pull requests are integrated automatically

A pull request is **eligible** when all of these hold:

1. its head is a `task/*` branch of this repository (not a fork);
2. it is not a draft, and carries the label `integrate` — the author's
   statement that the task is complete and the branch is no longer being
   edited;
3. no review requests changes.

For an eligible pull request, the `integrate` workflow enables auto-merge.
GitHub then adds it to the merge queue as soon as the required check `verify`
has passed on its head, runs `verify` again on the queued combination with
the current `main` and whatever is ahead of it in the queue, and merges if
that passes. A pull request that fails in the queue is removed from it; it is
fixed on its branch and re-enters.

Removing the label, converting to a draft or pushing to the branch takes the
pull request out: integration evidence applies to one head and one base.

The required check is one job with a stable name, `verify`. It is never
skipped, weakened or made non-blocking to get something merged. No one merges
with an administrator override.

### After a merge

The `cleanup` workflow deletes the remote branch of a merged pull request if
it is a `task/*` branch and its tip is still the commit that was merged. A
branch that received commits after the merge is left alone and reported.

`cargo xtask agent finish`, run by the task's owner, does the local half and
treats its three steps as separate operations, each with its own
precondition:

| Step | Precondition |
| --- | --- |
| Confirm the merge | The pull request is merged, its merge commit is on `origin/main`, and the head that was merged is the local branch's tip. Squash and rebase merges are recognised from the pull request's record, not from ancestry. |
| Delete the local branch | The merge is confirmed, so the branch holds nothing that is not on `main`. |
| Remove the worktree | The worktree was created by this tooling and is marked disposable; it has no uncommitted change, no untracked file, and no ignored file other than build output (`target/`). |

If a precondition fails, the step and those after it are skipped and the
reason is printed. `finish` never forces, never resets and never cleans: a
worktree that holds anything it cannot account for stays where it is.

`cargo xtask agent sync` fetches, fast-forwards the local `main` when its
checkout is clean, and reports for each remaining task how far it is behind.
It updates a task branch only when asked (`--update`), by merging
`origin/main` into it, and only in a clean worktree the caller owns. It does
not rebase, because a submitted branch is shared with its pull request.

### When something fails

A failure in the queue or in post-merge verification stops there. The
evidence (the run, the logs) is kept, the task is corrected on its branch,
and work that depends on it waits. Nothing is integrated on top of an
unresolved failure.

### Why it is built this way

- The merge queue tests the combination that will exist, so two changes that
  each pass alone cannot break `main` together.
- Auto-merge is enabled by a workflow with the repository's own token, so no
  long-lived credential is stored. Events caused by that token do not start
  workflows; the checks that matter are started by GitHub itself — by the
  pull request's own events and by the queue's `merge_group` event — which is
  why `verify` runs on both.
- Branch deletion is conditional on the tip, so work pushed after a merge is
  never lost to cleanup.
