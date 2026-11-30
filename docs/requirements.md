# Requirements and evidence

Each requirement of the MVP, its state, and where the evidence is. This table
is updated by the change that alters the evidence. "Done" means implemented
**and** checked by something that runs; a requirement without such evidence is
not done, whatever the code looks like.

States: **done**, **partial** (what is missing is stated), **open**,
**blocked** (by something outside this repository; the blocker is stated).

Evidence that involves private material — the organisation reconciliation, the
Desktop installation — is held privately. This table then says what kind of
evidence exists and that it is not public, and nothing more.

| # | Requirement | State | Evidence |
| --- | --- | --- | --- |
| 1 | Public repository, MIT OR Apache-2.0, both licence texts, third-party notices | done | `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE.md`, `Cargo.toml`, `docs/dependencies.md` (checked in CI) |
| 2 | Explicit, versioned grammar of the document format | done | [spec/document.md](spec/document.md); `crates/prio-lang/src/doc.rs` tests |
| 3 | Coherent semantics of the scripting subset, with the reference Lua version and every difference recorded | done | [spec/script.md](spec/script.md); `tests/conformance` |
| 4 | Data-only documents are processed without compilation or execution | done | `prio check`, `prio fmt`, `prio inspect`, `prio agents`; `examples/knowledge.prio`; `check::tests::a_data_only_document_needs_no_script`; `tests/commands.rs::agents_discovers_contracts_without_running_anything` |
| 5 | Canonical formatting | done | `prio fmt`; `fmt::tests`; `tests/commands.rs`: every document in the repository is canonical, formatting is idempotent and keeps what a document declares |
| 6 | Real `.prio` → Rust generation, retained and inspectable | done | `crates/prio-lang/src/codegen.rs`; every conformance program is generated Rust |
| 7 | Compilation by the pinned stock rustc, assembly output, native execution | done | `crates/prio-cli/src/driver.rs`; `tests/reproducibility.rs::the_manifest_records_what_the_build_was_made_from` |
| 8 | No interpreter in the execution path | done | The runtime contains none; `docs/decisions/0001-one-native-pipeline.md` |
| 9 | Build manifest: source and module hashes, versions, toolchain, lockfile and features, target and flags, interface version | done | `tests/reproducibility.rs` |
| 10 | Deterministic generation; reproducibility claimed only as verified | done | `tests/reproducibility.rs::generated_rust_is_a_function_of_the_source`; [architecture.md](architecture.md#determinism-and-reproducibility) |
| 11 | Artifacts correspond to the checked source and runtime interface before execution | done | `tests/host.rs::stale_and_tampered_artifacts_are_never_run` |
| 12 | Diagnostics mapped to `.prio` positions; rustc diagnostics mapped back and kept raw | done | `tests/host.rs::compiler_findings_are_reported_against_the_prio_source`; `rustc_diag` tests; [diagnostics.md](diagnostics.md) |
| 13 | Semantic verification independent of the implementation; differential testing against a pinned Lua where equivalence is promised | done | `tests/conformance/lua` (15 programs, each compared with Lua 5.4.7); `tests/conformance/prio` (15 programs for Prio's own semantics, expected output from the specification); `tests/diagnostics` (14 documents with the complete list of what each is reported with; every documented code has a case) |
| 14 | Native-knowledge indexing (records declared in `.prio`) | open | — |
| 15 | External-source indexing with identity, revision, hash, retrieval time, visibility, extraction status | partial | Reading is done: the walk of a directory with its completeness, the patterns, the classification of content and the five extractors ([indexing.md](indexing.md); unit tests in `crates/prio-host/src/index`). Missing: the store, scans, and the `index.*` functions |
| 16 | PostgreSQL: named connections, parameterised queries, structured results, transactions, errors | open | Specified in [spec/host-interface.md](spec/host-interface.md#databases) |
| 17 | PostgreSQL migrations, connection life cycle, timeouts, cancellation | open | — |
| 18 | Incremental refresh; confirmed deletion; partial scans delete nothing; staleness | open | — |
| 19 | Host permission boundaries enforced at run time | done | `tests/host.rs::a_capability_must_be_requested_and_granted`; `policy` tests |
| 20 | Native isolation, resource limits, cancellation — specified and verified | done | `tests/host.rs`: `the_sandbox_confines_a_program_that_tries_to_escape`, `the_memory_limit_stops_a_program_that_hoards`, `the_wall_clock_limit_…`, both cancellation tests |
| 21 | Subagent contracts: identity, purpose, entry, schemas, dependencies, capabilities, state, lifecycle, errors, cancellation | done | [spec/document.md](spec/document.md#subagent-contracts); `check::tests`; `tests/host.rs::contracts_are_checked_at_the_way_in_and_the_way_out` |
| 22 | Orin: discovery and invocation through an authoritative interface | **blocked** | No Orin interface was available to integrate with. The adapter contract is in [orin.md](orin.md). Live integration is unverified. |
| 23 | Reconciliation logic expressed in a compiled Prio program | open | — |
| 24 | Complete accounting of the accessible organisation scope and of analysis depth | open | — |
| 25 | Plan/check/apply handling of Issue and pull-request actions, with duplicate prevention and uncertain-outcome handling, tested on fixtures | partial | The host's part, tested on scripted, synthetic responses: an Issue or pull-request write is recorded in a ledger under an idempotency key before it is sent; a confirmed key is replayed without sending, a key reused for another write is refused, a write whose outcome is unknown is not sent again until it is settled after a readback, a run's writes per repository are limited, and an update can be made conditional ([spec/host-interface.md](spec/host-interface.md#writes)); keys are a program's own, and a record is shown or settled only to a run that holds a capability for its repository ([the ledger](spec/host-interface.md#the-ledger)). `crates/prio-host`: the `modules::github` and `effects` tests; `tests/github.rs::a_program_reads_issues_and_opens_one_exactly_once`, `tests/github.rs::another_program_has_keys_of_its_own`. Missing: the plan/check/apply workflow itself, which is a Prio program (23). Nothing was run against GitHub (26). |
| 26 | Live actions where findings justify them, with verified readback | open | — |
| 27 | Public/private publication checks | partial | `cargo xtask leak-check` (reads Git objects; unit-tested; runs in CI). Missing: checks of text destined for other repositories |
| 28 | Automatic integration in this repository only: merge queue, required checks on `pull_request` and `merge_group`, observed end to end | done | Policy: [development.md](development.md#integration); `.github/workflows/ci.yml` (`verify` on `pull_request` and `merge_group`), `integrate.yml`, `cleanup.yml`; `cargo xtask agent start` and `submit` (`xtask/src/agent/tests.rs`). Observed on pull request #6: auto-merge enabled by its author entered the merge queue and `verify` ran on `merge_group`; `integrate` took the queued pull request out when its label was removed (after it was given the permission the first run showed it lacked); `cleanup` deleted the merged branch at its merged head. No review that requests changes holds a pull request back automatically: the repository requires none |
| 29 | Safe cleanup and synchronisation after a merge | done | `cargo xtask agent finish` and `sync`, tested against a local remote in `xtask/src/agent/tests.rs`: squash merges, branches that moved after the merge, worktrees that hold something unaccounted for, updates that conflict. Observed: pull requests #7 and #8 were made with `cargo xtask agent start` and `submit`; after each merge `cleanup.yml` deleted the branch at its merged head, `agent sync` fast-forwarded `main`, and `agent finish` confirmed the merge and removed the worktree and the local branch. For a worktree it had not created, `finish` stopped before removing anything |
| 30 | Canonical checkout and verified installation on the development machine | done | The repository is at its canonical location. The toolchain is installed from `main` through its Nix package (which CI now builds) and was verified with a native, sandboxed run. Details are held privately. |
| 31 | MVP documentation | partial | This directory. Missing: the index store, the reconciliation workload |
| 32 | Future-language specification and roadmap | done | [future-language.md](future-language.md): every capability with purpose, behaviour, dependencies, acceptance criteria and status; the order of work; the open questions |
