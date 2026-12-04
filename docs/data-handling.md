# Public and private data

This repository is public. Prio is also used on material that is not. This
page says which is which and how the line is kept.

## What is published here

- The language implementation: frontend, runtime, host, command.
- Specifications and decision records.
- Examples and test fixtures that are synthetic or were written for
  publication.
- The development and verification tooling.

## What never is

Private material is not only credentials. It includes names, titles, paths,
relationships and conclusions that come from private sources.

| Material | Where it lives instead |
| --- | --- |
| Private `.prio` programs and their inputs | A private directory outside this checkout |
| Generated Rust, assembly, executables, manifests and compiler output of private programs | Beside those programs (`prio-out/`), never here |
| Exports and excerpts of private repositories | The index database |
| The index, its dumps, action and effect records | The host's PostgreSQL database |
| The effect ledger of `prio run --ledger`, which names repositories and addresses | A file with the host's other private data, for example under `$XDG_DATA_HOME/prio/` |
| Connection settings, grants, credentials | The host configuration, outside any repository |
| Reports and evidence of a reconciliation run | The run's output directory |
| Names of private repositories, machines, people; local paths | Nowhere in this repository, its Issues or pull requests |

Derived artifacts are as private as their source: the generated Rust of a
private program contains its strings, and the manifest contains its records.

## Where private material goes

The host keeps private state in per-user directories, outside any checkout:

| Purpose | Default location |
| --- | --- |
| Host configuration (connections, grants) | `$XDG_CONFIG_HOME/prio/` |
| Programs, reports, the development database | `$XDG_DATA_HOME/prio/` |
| Compiled-runtime cache | `$XDG_CACHE_HOME/prio/` |

A task worktree is disposable. Private data does not belong in one, and the
cleanup tooling refuses to remove a worktree that contains anything it cannot
account for (see [development](development.md#integration)).

## How the line is kept

1. **Ignore rules come first.** `.gitignore` excludes build output,
   `prio-out/`, host configuration and dumps. They are a backstop, not the
   mechanism: the mechanism is that private work happens elsewhere.
2. **`cargo xtask leak-check`** reads what Git stores and would send, not the
   working tree: every blob, path and commit message reachable from the
   commits about to be pushed, and the staged index. It looks for
   - absolute paths into home and data directories,
   - e-mail addresses outside reserved example domains,
   - common credential formats,
   - every literal in a private deny-list (`--deny-file`, or
     `$PRIO_LEAK_DENY`), which is where the names that must not appear are
     kept — outside the repository, because the list is itself private.

   Any match, and any error while reading, fails the check. CI runs it without
   a deny-list; a contributor with access to private material runs it with
   one before pushing.
3. **Public CI uses public inputs.** Tests run on synthetic fixtures, a
   throwaway database and recorded responses. Nothing in CI needs a private
   credential or reaches a private system.
4. **Text for other places is checked for that place.** An Issue or pull
   request in another repository follows that repository's rules about what
   may appear in it. Reconciliation actions carry the visibility of their
   destination, and evidence that the destination may not see stays in the
   private report.

## Visibility in the index

Every indexed source has a visibility, `private` unless its declaration says
`public`. Consumers use that metadata when deciding what to quote to a
destination. A public source label gives no permission to publish.

Use `index.query:<namespace>/<source>` and `index.history:<namespace>/<source>`
for scoped retained reads. Each query limits retrieval to its authorized
source. The legacy `index.read` grant remains for trusted local programs
and can expose private content and declarations from other namespaces.
Protect access to the PostgreSQL store, its backup and any exported view
under the authority of the data they contain. See the [Index host
interface](spec/host-interface.md#the-index) and the [operating guide](indexing.md).
