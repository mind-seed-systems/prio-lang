# Reconciliation of an owner's repositories

[`examples/reconcile/reconcile.prio`](../examples/reconcile/reconcile.prio) is
the first real workload written in Prio: a compiled program that reads every
repository of a GitHub owner, compares what each one says about itself with
what it is, writes a report with the evidence, and plans and applies
corrections to the repositories' own records.

The logic is the program's: which repositories to examine, what to read,
which comparisons to make, what counts as a finding, how findings become
actions and how actions are checked. The host does what a program cannot
and should not: the requests to GitHub with complete pagination, the ledger
of writes, the files of the report. The program itself names no owner and no
repository; who runs it says which owner, and the host's grant decides what
it may read and write.

## Running it

Start with the [synthetic test](#tests). For an authorized live plan, use
the default sandbox, authenticated `gh`, a private working directory and an
owner the credential can read. The plan reads GitHub and writes reports to
that directory. Substitute the authorized owner in `owner` and the input:

```sh
owner=example-org
work="$(mktemp -d)"
prio run examples/reconcile/reconcile.prio --github gh --ledger "$work/effects.json" \
    --grant "github.read:$owner/*" --grant clock --grant out.write \
    --out "$work/reports" --out-dir "$work/build" \
    --input '{"owner":"example-org","mode":"plan"}'
```

The contract requests `github.read:*` and `github.issues:*`: any owner. The
plan grants reads for one owner and withholds Issue writes. Authorized
apply runs also need `github.issues:<owner>/*`, the approved action keys and
the same durable ledger across attempts. Keep reports, builds and the ledger
with the owner's [private material](data-handling.md). See
[GitHub access](spec/host-interface.md#access) for transport and ledger rules.

| Input | Meaning |
| --- | --- |
| `owner` | The account or organisation |
| `mode` | `plan` reads and proposes; `apply` also carries out the actions named in `approve` |
| `approve` | Keys of planned actions, from a plan, to carry out |
| `repos` | Only these repositories (all when absent) |
| `no_actions` | Repositories for which nothing is ever proposed |
| `stale_days` | When an open pull request counts as stale (30) |
| `max_markdown_files` | Target for Markdown selection per repository (60). See [current limitations](#current-limitations). |

## What it reads

Every repository the host can see, through complete pagination; a listing
that cannot be completed ends the run rather than being taken for whole.
Archived repositories are listed and not examined. For each other one: its
file tree at the default branch, its Issues, pull requests, branches,
up to 20 workflow runs of the default branch, releases and milestones, and its
Markdown files: those at the root that instruct or describe (`README.md`,
`AGENTS.md`, `CONTRIBUTING.md`, `CLAUDE.md`, `SECURITY.md`), then those at the
root and under `docs/` or `doc/` until the selection reaches the target.

The report's coverage table says, for every repository and every one of
these, what was read, what failed and why, and how many Markdown files were
read and left unread. Coverage (what was looked at) and depth (how closely)
are stated separately: the program does not analyse source code beyond the
names of build manifests and workflow files.

## What it finds

| Class | State | Finding |
| --- | --- | --- |
| `docs.broken-link` | observed | A relative link in a Markdown file leads to nothing in the tree |
| `reference.unknown-repository` | observed | A document names `<owner>/<name>` and the owner has no such repository |
| `verification.none` | observed | A build manifest and no workflow under `.github/workflows` |
| `verification.failing` | observed | The latest completed run on the default branch did not succeed |
| `work.stale-pull` | observed | An open pull request unchanged for longer than `stale_days` |
| `work.orphan-pull` | observed | An open pull request whose branch is gone |
| `work.unclosed-issue` | inferred | An open Issue that a merged pull request into the default branch says it closes |
| `hygiene.merged-branch` | observed | A branch still at the head a merged pull request merged |
| `plan.overdue-milestone` | observed | An open milestone past its due date with open Issues |

Each finding links its evidence: the file at the tree's commit and line, the
Issue, the pull request, the run. *Observed* means read from the records;
*inferred* means concluded from them, and the evidence for the conclusion is
given.

## What it does about them

A plan has at most one action per repository: keep one Issue in that
repository listing its actionable findings. Each action has a key derived
from its content (`reconcile/<owner>/<repo>/<hash>`), so the same findings
plan the same key and different ones a different key.

In `apply` mode, for each approved key, the program:

1. refreshes the repository's open Issues and looks for the one that carries
   the reconciliation's marker;
2. if there is one and its managed section already says what it should,
   does nothing and reports **already correct**;
3. if it says something else, replaces only the managed section, between its
   markers, and keeps everything else a person wrote; the update is
   conditional on the Issue not having changed since it was read;
4. if there is none, creates it, unless the ledger says an earlier creation
   under the same key has an **unknown** outcome, in which case it does
   nothing and says so: a creation that may have happened is never sent
   again until a readback settles it;
5. reads the Issue back. Update verification checks for the managed section.
   Creation verification checks for the repository marker.

Every write goes through the host's ledger under its own key (the creation
`…/create`, an update `…/update/<hash of the new body>`), so repeating a run
replays what was done instead of doing it twice.

An Issue in a public repository never names what is private: findings about
other repositories of the owner are withheld from it, and the Issue says how
many were. `no_actions` keeps the program from proposing anything for a
repository at all.

The return value `applied` counts outcome entries for approved actions.
The report records whether each entry was verified, already correct,
failed or needs readback. Use those outcomes to determine what changed.

## Tests

Run `cargo test --locked -p prio-cli --test reconcile` in the
[development shell](development.md#environment). The suite runs the compiled program under the host
against a synthetic organisation played by the scripted transport: a plan
that accounts for every repository and sends nothing but reads; an apply that
creates once and verifies, a second apply that finds the Issue and writes
nothing, and an update that keeps a person's text; and a creation whose
answer was lost, which the next run does not send again.

## Limits

- Findings are only as good as their rules. The rules are deliberately few
  and conservative: each has a clear observation behind it.
- Text is matched as text. A document that names a repository in prose
  without the owner's prefix is not seen; a name inside a code block is.
- The program does not merge, close, delete or change anything but its own
  Issues.

### Current limitations

- The priority root files are selected before checking `max_markdown_files`.
  In the synthetic plan fixture, setting `max_markdown_files` to `0`
  still requests `alpha/README.md`.
- A creation readback can report `created; verified` when the Issue has
  the repository marker but lacks the managed section. The fixture
  `apply_creates_once_and_a_second_run_is_a_verified_no_op` in the
  [reconciliation suite](../crates/prio-cli/tests/reconcile.rs) reproduces
  this with a marker-only response.
