# Diagnostics

Every diagnostic has a stable code. A diagnostic shows the code, a message,
the position in the `.prio` file and the source line:

```text
error[P2001]: undeclared variable 'total'
 --> report.prio:14:3
   |
14 |   total = total + 1
   |   ^^^^^
   = note: Prio has no implicit globals; declare the variable with 'local'
```

Errors stop a build. Warnings do not. The
[diagnostics suite](../crates/prio-cli/tests/diagnostics.rs) inventories code
coverage and runs the [intentional negative cases](../tests/diagnostics/).
P9000 reports a defect in the generated Rust and cannot be induced by a
valid fixture as part of the language contract.
Runtime errors use a kind rather than a compiler code. See
[host errors](spec/host-interface.md#errors) and [run exit statuses](cli.md#output-and-exit-status).

## P0xxx — the document

| Code | Meaning |
| --- | --- |
| P0001 | The document does not start with a title line `# Title`. |
| P0003 | A heading that is neither the title nor a `## kind name` section. |
| P0004 | A malformed section heading: unknown kind, missing or invalid name, or a schema annotation where none is allowed. |
| P0005 | A line that is not a field, heading, list item or comment; an indented field; no space after the colon. |
| P0006 | A fenced block in the wrong place, a script block that is not `lua`, or a second code block in one script section. |
| P0007 | A list item that does not follow a field. |
| P0008 | A fenced block that is never closed. |
| P0009 | A field with no value. |
| P0010 | A key used twice in one section or inline record. |
| P0011 | Two sections of the same kind with the same name. |
| P0020 | The language version is missing or is not one this toolchain reads. |
| P0021 | The namespace is missing or is not a dotted name. |
| P0022 | An unknown header field. |
| P0023 | An unknown field in a section whose fields are fixed. |
| P0024 | A field whose value has the wrong kind (a list where a string is needed, …). |
| P0025 | A required field is missing. |
| P0030 | An import or export section requires the import-enabled document format. |
| P0031 | An import declaration has an invalid alias or fields. |
| P0032 | A library's explicit export or document surface is invalid. |
| P0033 | An import has no matching resolved package module. |
| P0101 | A value is expected (an empty list item, an empty bullet). |
| P0102 | A number that is out of range. |
| P0103 | A malformed quoted string. |
| P0104 | A malformed reference. |
| P0105 | A list or inline record that is not closed or is missing a separator, or unquoted text in one that holds `:`, `[` or `{`. |
| P0106 | A malformed key in an inline record. |
| P0107 | Text after a complete value. |
| P0108 | A malformed type in a schema, or one nested more than 64 deep. |
| P0109 | Lists and inline records nested more than 64 deep. |

## P1xxx — script syntax

| Code | Meaning |
| --- | --- |
| P1001 | A character that cannot start a token. |
| P1002 | An unfinished string or long comment. |
| P1003 | A malformed number. |
| P1004 | An invalid escape sequence in a string. |
| P1010 | A token other than the one the grammar needs. |
| P1011 | A construct that is not closed (`end`, `)`, `]`, `}`, `until`). |
| P1012 | Code nested more deeply than the parser accepts (200 levels). |
| P1013 | A statement after `return` in the same block. |
| P1014 | An unknown attribute in a `local` declaration. |
| P1015 | An assignment to something that cannot be assigned. |
| P1016 | An expression used as a statement. |

## P2xxx — script meaning

| Code | Meaning |
| --- | --- |
| P2000 | A script section without code. |
| P2001 | A name that is not declared. Prio has no implicit globals. |
| P2002 | A library or host function that does not exist. |
| P2003 | A namespace (`string`, `db`, …) used as a value or assigned to. |
| P2004 | A host function used as a value. Host functions can only be called. |
| P2005 | A call of something that is a number. |
| P2010 | A Lua facility Prio does not have (`setmetatable`, `require`, `io`, …). |
| P2011 | A variadic function or `...`. |
| P2012 | `goto` or a label. |
| P2013 | A `<close>` variable. |
| P2014 | `break` outside a loop. |
| P2015 | An assignment to a `<const>` variable. |
| P2016 | `return` at the top level of a module. |
| P2020 | A module function declared twice. |
| P2021 | An assignment to a module function. |
| P2031 | A library function called with too few or too many arguments. |
| P2032 | A host function called with too few or too many arguments. |
| P2033 | An import alias or its exported function is invalid in this expression or binding. |
| P2034 | An importable library has invalid top-level initialization or state. |

## P3xxx — contracts, schemas, records, index declarations

| Code | Meaning |
| --- | --- |
| P3001 | Code the subagent can run calls a host function that needs a capability the contract does not request. |
| P3002 | A subagent version that is not `MAJOR.MINOR.PATCH`. |
| P3003 | A malformed dependency. |
| P3004 | An unknown capability, a capability missing its argument, or one with an argument it does not take. |
| P3005 | `state` names something that is not a requested capability, or a resumable subagent declares no state. |
| P3006 | A malformed error kind. |
| P3007 | *(warning)* A capability requested twice. |
| P3008 | A value that is not one of the allowed choices (`lifecycle`, `cancellation`). |
| P3009 | A malformed duration or size. |
| P3010 | The entry point is not a function declared at the top level, or is reassigned. |
| P3011 | The entry point takes more than one parameter. |
| P3012 | `input` or `output` names a schema the document does not have. |
| P3013 | *(warning)* A capability is requested but nothing the subagent can run needs it. |
| P3100 | An unknown index source. |
| P3101 | An index declaration is missing a field its source needs, or has one that belongs to another source. |
| P3102 | An unknown extractor, kind of work evidence or visibility. |
| P3200 | A schema field without a type. |
| P3201 | A schema refers to a schema the document does not have. |
| P3300 | A record names a schema the document does not have. |
| P3301 | A record does not conform to its schema. |
| P3302 | *(warning)* A reference does not name a record of the document. |

## P9xxx — from the Rust compiler

`prio build` compiles the generated Rust with rustc, and rustc analyses it.
Where a finding falls on code that came from a statement or declaration of
the program, it is reported in Prio's terms, with a note that names the lint
and the position in the generated file. Findings on code that Prio added
itself say nothing about the program and are not shown; the compiler's
complete output is in `rustc-diagnostics.jsonl` beside the build.

| Code | rustc lint | Meaning |
| --- | --- | --- |
| P9000 | *(any error)* | **The Rust compiler rejected the generated code.** This is a defect in Prio, not in the program. The message quotes the compiler and points to the nearest Prio source. |
| P9001 | `unused_variables` | A local is never used. Names that start with `_`, parameters and loop variables are exempt. |
| P9002 | `unused_assignments` | A value assigned to a local is never read. |
| P9003 | `unreachable_code` | A statement can never run. |
| P9004 | `dead_code` | A function is never called, or a module variable is never read. |

A function that calls itself without end is not reported by the compiler:
every Prio call can fail (the call depth is limited), so no recursion is
unconditional. It ends at run time with a `stack overflow` error.

These are warnings (except P9000). They appear only when a document is built,
not when it is only checked, because they come from the compiler.

## Index runtime errors

The host reports an error `kind` separately from compiler diagnostic codes.
The [index API](spec/host-interface.md#the-index) uses these kinds.

| Kind | Meaning |
| --- | --- |
| `host.unavailable` | The host has no configured index, lacks the checked document context required by the call, or has no GitHub transport for a GitHub source. |
| `index.unavailable` | The configured store cannot be reached or its schema was installed by a newer host. |
| `index.error` | A database operation in the index failed. |
| `host.bad_argument` | A positional argument, filter key or filter value is invalid. |
| `capability.denied` | The run lacks a request or grant for the index or source operation. |
| `index.unknown_declaration` | The calling document has no index declaration with that name. |
| `index.bad_declaration` | The host cannot use the declaration, for example because a path pattern is malformed. |
| `index.bad_record` | A checked record cannot be stored in PostgreSQL. |
| `index.conflict` | Another document owns the same declaration identity. |
| `index.busy` | A concurrent operation holds the source lock. The error is retryable. |
| `index.scan_failed` | A source could not be scanned. When an attempt started, the error identifies its source and scan. |
| `index.repository_changed` | The host could not confirm the same GitHub repository identity after acquisition. The scan publishes no content or work observations from that attempt. |
| `cancelled` | Cancellation stopped the run. |

Inspect `index.sources()` for the last attempt and its coverage problems or
failure reason. File read and extraction outcomes appear under
`extraction` on `index.documents()` and `index.read()`. A Prio extractor
failure can include the first frontend diagnostic and line. File read
failures and GitHub listing problems can appear in a committed result.
A failed operation raises an error instead of returning an empty result.
