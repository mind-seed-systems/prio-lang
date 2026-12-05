# The Prio document format

The grammar and semantics below apply to formats `0.0.4`, `0.0.3`
and `0.0.1`. Use `prio: 0.0.4` for [local function imports](packages.md). Existing documents can
keep their original headers.
The implementation is `crates/prio-lang/src/doc.rs` (reading) and
`crates/prio-lang/src/check/` (checking).

A document is read, checked, formatted, inspected and indexed **without
executing anything**. Scripts are text until `prio build` compiles them.
For the future native block syntax, see the [PNBS status and migration guide](../pnbs.md).

## Encoding and lines

- A document is UTF-8 without a byte order mark. A BOM is an error.
- Lines end with LF. CRLF is accepted and read as LF; the canonical form uses
  LF. A carriage return anywhere else is an error.
- The format is line-oriented. Indentation has no meaning and is not allowed
  before a field, a heading or a list item.
- Positions in diagnostics are `file:line:column`, both one-based; the column
  counts characters.

## Structure

```text
document  := title header-field* section*
title     := "# " text
section   := "## " kind " " name [":" schema-name]
             (field | comment | code-block)*
field     := key ":" " " inline-value
           | key ":" newline (fenced-block | bullet-list)
comment   := ">" text
```

```prio check
> Comments start with ">". They are kept by the formatter and ignored otherwise.
# Title of the document

prio: 0.0.3
namespace: example.docs

## record decision.one
title: A first decision
```

- The first line that is neither blank nor a comment is the title, `# text`.
  A document has exactly one.
- The fields between the title and the first section are the **header**.
- A section starts with `## kind name`. There are no deeper headings.
- A line that is none of: blank, a comment, the title, a section heading, a
  field, a list item or a fence, is an error. A document has no free prose;
  prose goes in comments or in string values.

### The header

| Field | Required | Meaning |
| --- | --- | --- |
| `prio` | yes | The document format. This toolchain reads `0.0.4`, `0.0.3` and `0.0.1`, including their original spellings `0.3` and `0.1`. Other headers, including the proposed PNBS fixture target `0.0.2`, produce P0020. |
| `namespace` | yes | A dotted name. Together with a section's kind and name it forms the section's identity. |
| `description` | no | A string. |

Any other header field is an error, unless its key starts with `x-`.

`prio fmt` retains the header version. Inspection, build manifests and
index extraction report the declared version label. Updating an older supported
header to `prio: 0.0.3` requires no other source changes and
preserves declaration identities and script behavior. An edited header
changes the source hash and build key, so a grant pinned to the original
hash needs to be updated separately. The version in a subagent declaration
identifies that subagent.

### Section kinds

| Kind | Declares | Described in |
| --- | --- | --- |
| `record` | A unit of structured knowledge | [Records](#records) |
| `schema` | The shape of records and of values at boundaries | [Schemas](#schemas) |
| `index` | A source to index and how | [Index declarations](#index-declarations) |
| `subagent` | The contract of an executable subagent | [Subagent contracts](#subagent-contracts) |
| `script` | Executable code | [Scripts](#scripts) |
| `import` | A local package module alias in format `0.0.4` | [Imports and exports](packages.md#imports-and-exports) |
| `export` | The callable surface of a library in format `0.0.4` | [Imports and exports](packages.md#imports-and-exports) |

An unknown kind is an error.

### Names and identity

- A **key** is a letter or `_`, followed by letters, digits, `_` and `-`.
- A **name** is one or more parts joined by dots. The first part is a key;
  later parts may also start with a digit: `decision.2026-11.one`.
- A section's identity is `namespace/kind/name`. Within a document, a kind and
  a name may be used once. The index checks ownership across documents when
  applying records and schemas or scanning a named source. Prio extraction
  records structure with the path of the indexed document.
- Two fields of the same section, or of the same inline record, may not have
  the same key. A repeated key is an error; the later one never wins silently.

### Unknown fields

In `schema`, `index`, `subagent` and `script` sections and in the header, an
unknown field is an error: a misspelt `capabilites` must not be ignored. A
field whose key starts with `x-` is always accepted and preserved; tools that
do not know it ignore it.

In a `record` section, fields are the record's content. A record with a schema
may hold only the schema's fields (and `x-` fields); a record without a schema
may hold anything.

## Values

A field's value is on the field's line, or follows it as a block.

### Inline values

| Form | Example | Notes |
| --- | --- | --- |
| null | `null` | |
| boolean | `true`, `false` | |
| integer | `42`, `-7` | 64-bit. Out of range is an error. No leading zeros, no `+`. |
| float | `0.5`, `-12.0`, `1.5e3` | Needs a decimal point with digits on both sides. Finite. |
| quoted string | `"a \"b\"\n"` | Escapes: `\\ \" \n \r \t \u{HEX}`. Any other escape is an error. |
| bare string | `db:main`, `2026-01-02`, `A title: with a colon` | Everything to the end of the line, trimmed. |
| reference | `@decision.one`, `@other.ns/decision.one` | To a record, in this namespace or a named one. |
| list | `[a, "b, c", 3, [nested]]` | |
| record | `{x: 1, "odd key": true}` | |

A bare scalar is typed by its spelling alone: exactly `null`, `true`, `false`,
an integer or a float is that; anything else is a string. So `2026-01-02`,
`0.1.0`, `01` and `1e5` are strings. To write the *string* `true` or `12`,
quote it.

A value that starts with `"`, `[`, `{` or `@` must be a complete value of that
form; trailing text is an error. A bare string therefore cannot start with one
of those characters, with `>`, `#`, a backtick or `- `; quote it instead.

Inside a list or an inline record, a bare string ends at `,`, `]` or `}` and
may not contain `[`, `{` or `:`.

Lists and inline records nest at most 64 deep. A document is read, checked
and formatted by following its values, and a value nests as deeply as its
author chose; the limit is far above what data needs and makes the cost of
reading a document a matter of its size.

### Block values

A field whose line ends at the colon takes its value from the lines below it.

A **fenced block** is a string:

````prio fragment
purpose:
```text
A value may span several lines.

Blank lines and "key: value" look-alikes inside the fence are text.
```
````

- The fence is three or more backticks, optionally followed by one word naming
  the content. The closing fence has exactly as many backticks.
- The content is taken verbatim: no escapes. The value has no trailing line
  break. An empty fence is the empty string.
- To include a line of three backticks, open with four.

A **bullet list** is a list:

```prio fragment
capabilities:
- db:main
- "a string, with a comma"
```

Each item is an inline value. The list ends at the first line that is not an
item.

A field with nothing on its line and no block below it is an error; write
`null` or `""`.

## Records

```prio fragment
## record decision.native : Decision
title: Programs are compiled to native code
status: accepted
replaces: @decision.interpreter
```

A record is structured knowledge with an identity. The part after `:` names a
schema of the same document; it is optional.

- A record with a schema is checked against it when the document is checked:
  required fields, field types, no fields the schema does not have.
- A field whose value is `null` is absent.
- A reference without a namespace must name a record of the same document;
  one that does not is reported as a warning (the record may live in another
  document of the namespace, which only indexing can tell).

## Schemas

```prio fragment
## schema Finding
id: string
severity: "info" | "warning" | "error"
evidence: [Evidence]
detail: string?
*: any
```

Each field gives a type. `*` gives the type of fields the schema does not
name; without it, such fields are not allowed. A type nests at most 64 deep.

```text
type    := postfix ("|" postfix)*
postfix := primary "?"*
primary := "string" | "integer" | "float" | "number" | "boolean"
         | "timestamp" | "decimal" | "any" | "null"
         | "[" type "]"            a list of
         | "{" type "}"            a record with any keys, with values of
         | '"' text '"'            exactly this string
         | "(" type ")"
         | Name                    another schema of the document
```

| Type | Accepts |
| --- | --- |
| `string`, `boolean` | The value of that kind |
| `integer` | An integer. A float is not an integer, even `1.0`. |
| `float` | A float. An integer is not a float. |
| `number` | An integer or a float |
| `timestamp` | A string holding an RFC 3339 timestamp: `2026-01-02T03:04:05Z`, with optional fraction and a `Z` or numeric offset |
| `decimal` | A string holding an exact decimal number: `12.50` |
| `T?` | `T`, or absent |
| `Name` | A record of that shape; in a document, also a reference to a record |

A field is required unless its type can be absent (`T?`, `any`, `null`, or a
union with one of them).

Schemas are used in three places: for typed records in documents, for the
input and output of a subagent, and wherever a script calls `prio.check`.

## Index declarations

```prio fragment
## index docs
source: fs
root: ./docs
include: ["**/*.md"]
exclude: ["drafts/**"]
extract: [text, markdown]
visibility: private
```

| Field | Applies to | Meaning |
| --- | --- | --- |
| `source` | all | `fs`, `github` or `local-git`. Required. |
| `root` | `fs` | The directory to read, relative to the document. Required. |
| `owner` | `github` | The account or organisation. Required. |
| `repos` | `github` | Repository names, or `["*"]` for every repository visible to the host. Required. |
| `work` | `github` | Work-management evidence to read: `issues`, `pulls`, `branches`, `runs`, `releases`, `milestones`. |
| `binding` | `local-git` | Exact operator-configured Git content binding. Required. |
| `binding-sha256` | `local-git` | Full lowercase SHA-256 pin of that host binding. Required. |
| `include`, `exclude` | `fs`, `github` | Glob patterns on paths. |
| `extract` | all | Extractors: `text`, `markdown`, `structured`, `rust`, `prio`. Default `[text]`. |
| `visibility` | all | `private` (default) or `public`: what the indexed content may be shown to. |
| `max-file-bytes` | all | Default 1048576. Filesystem and GitHub scans record oversized entries as unread. A local Git scan fails if any selected file exceeds this limit. |

A declaration is data. A compiled program can ask the host to scan it in
a [configured index](../host-configuration.md#the-index). The host checks
index and source capabilities before acquisition. See the [walkthroughs](../indexing.md)
and [API reference](host-interface.md#the-index).

An [operator-provisioned worker](../indexing.md#publish-a-local-git-source)
runs each `local-git` declaration once per acquisition. The exact file
selection belongs to the pinned host binding.

## Subagent contracts

```prio fragment
## subagent reconcile
version: 0.1.0
purpose: Compare the recorded state of repositories with the evidence
entry: main
input: Request
output: Report
capabilities:
- db:prio
- github.read:example-org/*
state: ["db:prio"]
lifecycle: resumable
errors: [evidence.unavailable]
cancellation: at-host-call
timeout: 15m
memory: 512MiB
```

| Field | Required | Meaning |
| --- | --- | --- |
| `version` | yes | `MAJOR.MINOR.PATCH` of the subagent. With the namespace and the name it is the subagent's identity. |
| `purpose` | yes | What it is for, in a sentence. |
| `entry` | yes | The function a run calls. It is declared at the top level of a script and takes at most one parameter, the input. |
| `input`, `output` | no | Schemas. The host checks the input before the program starts and the result after it ends. |
| `dependencies` | no | Other subagents it invokes: `namespace/name` or `namespace/name@1.2.3`. |
| `capabilities` | no | What it asks the host for. See the [host interface](host-interface.md#capabilities). Default: none. |
| `state` | no | Which of its capabilities hold state that outlives a run. Each entry must be one of the capabilities. |
| `lifecycle` | no | `oneshot` (default): a run depends on nothing a previous run left. `resumable`: a run continues from the declared `state`, which must then be non-empty. |
| `errors` | no | The error kinds it may fail with. A failure of another kind is reported as undeclared. |
| `cancellation` | no | `at-host-call` (default): a cancelled run unwinds at its next host call and is killed if it does not reach one in time. `immediate`: it is killed at once. |
| `timeout` | no | Wall-clock limit of a run: `90s`, `15m`, `2h`. |
| `memory` | no | Memory limit of a run: `64KiB`, `512MiB`, `2GiB`. |

A contract **requests**. Nothing in it grants anything: the host decides which
capabilities a run gets, and a limit in the contract can only tighten the
host's own.

`prio check` compares the host functions a subagent can come to call with
the capabilities it requests. What counts is the code the subagent can run:
the top-level statements of the module, its entry point, and every function
those mention. A call that needs a capability the contract does not request
is an error; a requested capability that none of that code needs is a
warning. A document can therefore hold several subagents over the same
scripts, each requesting only what its own entry point reaches. This is a
help to authors. The control is the host's check at run time.

## Scripts

````prio fragment
## script main
```lua
function main(input)
  return input
end
```
````

A script section holds one fenced block marked `lua`. All script sections of a
document form one module, in document order. The language is described in
[script.md](script.md).

## Canonical form

`prio fmt` rewrites a document into its canonical form:

- LF line endings, no trailing whitespace, one blank line before each section
  and none between fields;
- one space after a field's colon;
- strings unquoted where the rules above allow it, quoted otherwise, with the
  escapes above;
- lists and records with `, ` between items;
- the order of fields and sections, comments, the layout of each value
  (inline, fenced block, bullet list) and the code of scripts are kept as
  written. Script code is not reformatted;
- a fence keeps its length, or grows when its content holds a line that
  would close it.

Formatting is idempotent, and a formatted document reads to the same content
as the original.
