# Local packages and native function imports

Use `prio: 0.0.4` in documents with import or export sections. Other heading
formats keep their existing behavior. The package and lock formats are both
versioned separately at 1. They use inert Prio records and accept ordinary
supported heading headers.

## Package manifest

A local package has a `prio.package.prio` document at its root. The document's
namespace equals the package ID. It contains only these untyped records:

| Record | Fields |
| --- | --- |
| `package` | `format: 1`, dotted `id`, exact three-part `version`, optional `entry` path |
| `module.<name>` | `path` to a complete library `.prio` document and its expected `namespace` |
| `dependency.<alias>` | Expected package `id`, exact `version` and package-relative directory `path` |

The dependency alias is a single Prio key. `self` is reserved for the package
of the importing document. A module name is a Prio name and may contain
dots. Use forward slashes and normalized relative paths. Empty components,
dot components, symbolic links within the package, aliased source files and
overlapping dependency mounts are rejected. Two aliases can name the same
exact mounted package. A graph may contain one version and location per
package ID, and every library document namespace is unique. An ordinary
package entry lies within the root, outside dependency mounts and declared
library files. The position of a CLI file operand follows the working directory.
An optional manifest `entry` is relative to the package root.

## Imports and exports

A program imports a module through its own package or a direct dependency.

```prio fragment
## import util
package: framework
module: utilities
```

A library declares the function names it makes available. These names must
be declared with bare top-level `function name(...) ... end` statements in
that document.

```prio fragment
## export public
functions: [gcd, lines]
```

A script resolves `util.gcd` to a function at check time. It can call the
function directly or pass it as a value. Two aliases for the same export
have the same function identity. An import alias is a Lua identifier and may
not collide with a built-in, reserved global or script binding. Dot
selection is the only use of an alias. Assignment, indexing with brackets,
method calls on the alias, and passing the alias as a value are errors.
A library's unexported names are private. Libraries cannot re-export imports
or declare subagents or indexes.

A library's top-level statements are plain or local function declarations and
single immutable scalar literal bindings of the form
`local name <const> = literal`. Numeric, boolean, string and nil literals
are supported. Library functions can use normal Prio operations when called.
Each imported document contributes its own lexical scope. Shared dependencies
link once, in dependency-first order with bytewise package and module names
breaking ties. A cycle fails with a chain of import locations. The program's
own scripts keep their established initialization and subagent entry rules.

## Commands and provenance

```text
prio lock --package .
prio check --package . days/example.prio
prio build --package . days/example.prio
prio run --package . days/example.prio --input-file private/request.json
```

`prio build <package-dir>` and `prio run <package-dir>` select the manifest's
optional default entry. In explicit package context, `check` can also check
a declared library. Document-local formatting, inspection and indexing never
resolve imports. For modular documents, inspection and extraction report
declarations without validating script linkage or capability reachability.
Build and run require a checked program.

The generated `prio.lock.prio` pins each package's manifest and location,
its dependency aliases, and each declared module's source path, namespace,
length and SHA-256. A consumed package's own lock has no effect on the
consumer's resolution. `prio lock` is the explicit step to validate a changed
graph and replace its lock. Keep the lock with the source and review pin
changes there. The digest covers decoded records. Edge identity is the owner
and alias, and module identity is the package and module name. Ordinals in
record headings label those records for reading. All of these commands operate on existing files offline.
Git fetching, a registry, version ranges and importing schemas or records
remain outside this format.

A missing or stale lock fails before cache lookup, even for an unrelated
pinned module. The build key covers the entry, imported source closure,
package manifests, resolved bindings and existing toolchain inputs.
Unrelated module edits with unchanged participating manifests can leave the
build key identical after relocking. The manifest still reports which lock was
verified. Runtime and compiler diagnostics name original documents. The normal
native compiler and host run a single executable for the selected subagent.

Reachable imported host calls contribute to the entry subagent's capability
requests, including a callback stored as a value. The host still checks
capabilities at each call. A configured standing grant to a linked program
requires its canonical entry path, subagent identity, and a
`program-sha256` pin from `source.program_sha256` in the build manifest.
The pin is checked against the closure again before launch. The ordinary
document hash pin retains its meaning and existing single-document grants
retain their behavior.
