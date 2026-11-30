# Indexing

What Prio reads from documents and sources, and what it records about them.

Indexing never executes what it reads. A script in an indexed document is
text; an instruction in an indexed document is text. Nothing found in content
tells the indexer what to do.

## Status of this revision

| Part | State |
| --- | --- |
| Index declarations in documents | Implemented: [document format](spec/document.md#index-declarations) |
| Reading a directory tree, selecting files | Implemented: `crates/prio-host/src/index/scan_fs.rs`, `glob.rs` |
| Classifying content, extractors | Implemented: `crates/prio-host/src/index/extract.rs`, `structured.rs` |
| Storing documents, scans, extracts and records in PostgreSQL | Not implemented yet |
| The `index.*` host functions | Specified in the [host interface](spec/host-interface.md#the-index); not implemented yet |

Until the store exists, a program that calls an `index.*` function fails with
`host.unavailable`.

## Kinds of information

The index keeps apart things that are easy to blur:

| Kind | What it is | Where it comes from |
| --- | --- | --- |
| **Text** | The characters of a document, searchable | Reading the document |
| **Structure** | What a parser found in a document: headings, keys, items of code | An extractor |
| **Observation** | The state of something outside, at the time it was looked at: an Issue, a branch, a workflow run | A source, with the time of retrieval |
| **Declaration** | What a `.prio` document states as a record | The author of the document |
| **Inference** | A conclusion a program drew, with the evidence it rests on | A program; it is the program's data, not the index's |

Prio 0.1 does no semantic analysis: no embeddings, no classification by a
model. Text is matched as text, structure is what a parser sees. An index
says so for every document, so that "not analysed" is never read as "nothing
there".

## Sources

An index declaration names a source:

- `fs`: a directory. The files under `root`.
- `github`: the repositories of an owner. The files of each repository at the
  head of its default branch, and the work-management evidence the
  declaration lists (`work`).

A declaration reads nothing by being written. The host reads a source when a
program asks it to scan the declaration, and only within the capabilities the
run was granted.

## Which files

`include` and `exclude` are patterns on paths relative to the root, with `/`
between the parts of a path. A file is indexed when it matches an `include`
pattern (or there are none) and no `exclude` pattern.

| In a pattern | Matches |
| --- | --- |
| `*` | any run of characters within one part of the path |
| `?` | one character within one part |
| `[abc]`, `[a-z]`, `[!a-z]` | one character of, or not of, a set |
| `**` as a whole part | any number of parts, including none |
| anything else | itself |

`*.md` matches Markdown files at the root only; `**/*.md` matches them at any
depth; `drafts/**` matches everything under `drafts`. A pattern matches the
whole path, not a part of it. A malformed pattern is an error of the scan,
not a pattern that matches nothing.

Two rules hold whatever the patterns say:

- The directories of version control systems (`.git`, `.hg`, `.svn`, `.jj`)
  are not content and are not entered.
- A symbolic link is never followed. It is recorded as an entry that was not
  read, so a tree cannot lead the indexer outside its root. This holds for a
  tree that is changed while it is read, too: every file and directory is
  opened by its name inside the already open directory that holds it, never
  by a path from the root, and never through a link.

## Reading a directory

Files are reported in a fixed order: the files of a directory by name, then
its directories, each in the same way. The same tree is read the same way
every time.

Every selected file is reported, also when it has no content to give:

| Status | Meaning |
| --- | --- |
| `read` | The content was read. |
| `too-large` | Larger than `max-file-bytes`. The size is recorded, the content is not read. |
| `unsupported` | A symbolic link, or not a regular file. |
| `unreadable` | The operating system refused; the reason is recorded. |

A walk is **complete** when every directory under the root was listed to its
end. It is not complete when a directory could not be listed, when an entry
has a name that is not UTF-8, when directories nest more than 256 deep, or
when the walk was stopped. A file that could not be read does not make a walk
incomplete: it was seen, so it exists.

Completeness is what a deletion rests on. A file that an earlier scan saw and
a complete scan does not see is gone. A file that an incomplete scan does not
see may be anywhere in what was not read, and nothing is concluded about it.

## What content is

Content is **text** when it is valid UTF-8 and holds no zero byte. Anything
else is **binary**: the index records that it exists, its size and its hash,
and that nothing was read from it.

## Extractors

An extractor reads text and reports elements: a kind, a name, a line and
data. A declaration lists the extractors to run (`extract`); the default is
`text`.

| Extractor | Reads | Elements |
| --- | --- | --- |
| `text` | every text | none: its contribution is the searchable text |
| `markdown` | `.md`, `.markdown` | `heading` (name: the title; data: `level`, `anchor`), `link` (name: the target; data: `text`, `image`). Fenced code is skipped. |
| `structured` | `.json`, `.yaml`, `.yml`, `.toml` | `key` for every scalar (name: its path, such as `jobs.verify.steps[0].uses`; data: `value`). YAML and TOML give the line. |
| `rust` | `.rs` | `rust.fn`, `rust.struct`, `rust.enum`, `rust.union`, `rust.trait`, `rust.impl`, `rust.mod`, `rust.type`, `rust.const`, `rust.static`, `rust.macro` (name: the path inside the file, such as `Point::new` or `tests::it_works`; data: `visibility`, and for functions `test`, `async`, `unsafe`, `parameters`) |
| `prio` | `.prio` | `prio.document`, `prio.record`, `prio.schema`, `prio.index`, `prio.subagent`, `prio.script` (name: the namespace or the section's name; data: what the section declares) |

For each document an extractor says one of three things, and the index
records which:

| Outcome | Meaning |
| --- | --- |
| `ok` | It read the document. A note says what was left out, if anything. |
| `not-applicable` | The document is not of a kind this extractor reads. |
| `failed` | It is of that kind and could not be read as one. The reason is recorded: a YAML file that does not parse, Rust that is not valid Rust, a `.prio` document with errors. |

Extractors have versions. An extract made by another version of its
extractor is out of date and is made again when the index is rebuilt.

The `rust` extractor reads the tokens of a file and the items they declare.
A function in a comment or a string is not found, because those are not
tokens; a function that only a macro call would produce is not seen; and the
extractor does not decide whether the file is valid Rust. It names an `impl`
by its trait and type without their generic arguments. The `prio` extractor
checks a document the way `prio check` does and runs nothing.

### Limits

Indexed content is written by anyone. What an extractor does with a document
costs time and memory in proportion to the size of the document, whatever
the document holds, because each of these is bounded:

| Limit | Value | Beyond it |
| --- | --- | --- |
| Elements recorded for one document by one extractor | 5 000 | The rest are counted; the extract says how many there were |
| Characters of one recorded value | 400 | The value is cut and marked `truncated` |
| Characters of one recorded name or path | 1 000 | It is cut and ends in `…` |
| Nesting of values in YAML, TOML and JSON | 128 | The document is not read: `failed` |
| Values one YAML text may describe, counting what aliases repeat | 1 000 000 | `failed` |
| Bytes of text that aliases add to a YAML text, counting the copies kept for them | 16 MiB | `failed` |
| Scopes (modules, `impl`s, traits) followed into each other in Rust | 64 | Deeper scopes are not read; the extract says so |
| Nesting of lists and records, and of types, in a `.prio` document | 64 | The document has an error: `failed` |

No extractor follows the nesting of a document by calling itself once per
level, so a document cannot exhaust the stack of the host by nesting deeply.

How YAML and TOML are read is part of the host interface:
[structured text](spec/host-interface.md#structured-text).
