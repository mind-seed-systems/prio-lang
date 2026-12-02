# Indexing

What Prio reads from documents and sources, and what it records about them.

Indexing treats scripts and instructions in a document as text. It uses
the same checked document representation as the compiler and never invokes
the execution pipeline for indexed content.

## Status of this revision

| Part | State |
| --- | --- |
| Index declarations in documents | Implemented: [document format](spec/document.md#index-declarations) |
| Reading a directory tree, selecting files | Implemented: `crates/prio-host/src/index/scan_fs.rs`, `glob.rs` |
| Classifying content, extractors | Implemented: `crates/prio-host/src/index/extract.rs`, `structured.rs` |
| PostgreSQL store, filesystem and GitHub scans, declaration application, rebuild | Implemented through a [host-owned connection](host-configuration.md#the-index) |
| The `index.*` host functions | Implemented and specified in the [host interface](spec/host-interface.md#the-index) |

The index is milestone **v0.0.3**. The package version is `0.1.0`, the
document format is `0.1`, the host interface is `0.2`, and the wire protocol
is `1`. The `prio_index` PostgreSQL migration set starts at step `1` and is
versioned independently. See the [runnable example](../examples/README.md#persistent-index)
for the host configuration and separate runs that populate, query and rebuild
the same store.

## Kinds of information

The index keeps apart things that are easy to blur:

| Kind | What it is | Where it comes from |
| --- | --- | --- |
| **Text** | The characters of a document, searchable | Reading the document |
| **Structure** | What a parser found in a document: headings, keys, items of code | An extractor |
| **Observation** | The state of something outside, at the time it was looked at: an Issue, a branch, a workflow run | A source, with the time of retrieval |
| **Declaration** | What a `.prio` document states as a record | The author of the document |
| **Inference** | A conclusion a program drew, with the evidence it rests on | A program; it is the program's data, not the index's |

Prio matches text with PostgreSQL full-text search. Extraction records what
each parser found and the outcome of running it. Semantic retrieval is a
[separate proposal](future-language.md#66-semantic-retrieval).

## Sources

An index declaration names a source:

- `fs`: a directory. The files under `root`.
- `github`: named repositories or the repositories visible to the host
  under an owner, plus the work-management evidence the declaration lists
  (`work`). Each repository's default branch resolves to one commit for
  that scan. The host reads that commit's tree and the blobs the tree names.
  It records symbolic links and submodules as unsupported entries.

A declaration is inert until a program passes its name to `index.scan`. The
host resolves the declaration from the calling program's checked document.
A filesystem root is relative to that document. A GitHub scan needs a read
grant for each repository, and wildcard discovery also needs the owner-wide
grant. See [the host interface](spec/host-interface.md#the-index).

A source is identified by its namespace and declaration name and owned by
the declaring document. A second document claiming that source is a conflict.
The store keeps each scan attempt and the configuration and coverage used
for it. Documents are identified by source and relative path. A GitHub path
also includes the lowercase repository, as `owner/repo/path`, and the
document's revision is its verified commit SHA. A locally scanned document
has a content hash and retrieval time.

GitHub work observations have singular kinds `issue`, `pull`, `branch`,
`run`, `release` and `milestone`. The store keys an observation by source,
immutable repository ID, kind and provider item. The displayed key uses
`owner/repo/<item>`. The item is an Issue, pull request or milestone
number, a branch name, or a run or release ID. `remote_version` uses the
branch tip SHA, the item's update time, or a `sha256:` fingerprint of the
indexed fields when there is no provider version. `state` holds the recorded
provider state or workflow status. For releases it is `draft` or `published`.
Branches have no `state`. Observation data includes the repository name
and numeric ID. `retrieved_at` dates acquisition separately from scan
publication and file revision. An omitted work item retains its last recorded
observation. Check the retrieval time and scan coverage when using these
rows as evidence of current provider state.

The [proposed Index architecture](spec/index.md) extends this baseline with
stable identities and durable evidence. Its [PostgreSQL model](spec/index-postgresql.md)
and [implementation roadmap](index-roadmap.md) cover storage, migration and
acceptance.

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
end and checked for changes during the walk. An inaccessible or changed
directory, an unclassified directory entry, a name that is not UTF-8,
more than 256 directory levels, or a stopped walk makes coverage incomplete.
A seen file can have an unreadable outcome in a complete walk.

## Scan publication and freshness

Each attempt has an identifier and a state. `running` identifies an open
attempt. `complete` and `partial` identify committed results, with counts and
the problems that limited coverage. `failed` records an unsuccessful attempt
and a reason. The scan publishes its document changes, work observations,
derived data, counts and terminal state together. A failed or cancelled scan
rolls back its content changes. If a host is lost while an attempt is running,
the next scan of that source can mark the attempt failed once it acquires
the source lock and establishes that no writer holds it.

Deletion requires a successful listing over comparable coverage. For the
filesystem, the opened root must match the earlier document's scope and the
current filters must still select that path. Changing or replacing a root
or excluding a path leaves the prior path unconfirmed. For GitHub, the
stored repository ID must match and the repository and path must be covered.
An explicitly empty Git repository counts as covered. A truncated tree,
missing listing page or failed enumeration leaves the scan partial. A
partial scan can publish what it read and leaves previously present unseen
paths unconfirmed.
The host rechecks filesystem root identity and GitHub repository identity
before publication. If it cannot confirm the same identity, the attempt fails.

Presence and content freshness are separate. A file that a scan saw but
could not read is `present`, with the reason under `extraction`. It may have
text, a hash and a retrieval time from an earlier read. Rereading the same
bytes verifies them again and retains the time when those bytes were stored.
A present path whose content the latest terminal scan failed to verify is
`stale`, including a path that has never been read successfully. Search and
element queries only use current content. Reading the path directly exposes
the freshness flag along with any retained text. Confirmed deletions leave
a `deleted` row with metadata and no text.

Repeated scans use the content hash to avoid re-extracting unchanged text
when its requested extractors and versions still match. Source mutations
are serialized against rebuilds. A rebuild uses retained text of present
documents to regenerate search data and reconstruct the requested extracts.
It only replaces extract rows whose version, outcome or content changed.
Rebuild preserves retrieval and freshness evidence and needs no source read.

## What content is

Content is **text** when it is valid UTF-8 and holds no zero byte. Anything
else is **binary**: the index stores the byte count and hash. Text is stored
for reads and rebuilds. Search covers all text through 192 KiB; the search
vector for a longer document uses its first 49,152 characters. This bound
keeps large documents within PostgreSQL's vector size limit.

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
uses the `prio check` frontend. Unsupported versions and unrecognized
document syntax, including the proposed [PNBS](decisions/0004-native-block-syntax.md)
format, produce a `failed` extraction with a diagnostic note.

## Declared records

`index.apply()` stores the checked records and schemas of the calling
document with their declaration path and source SHA-256. It reconciles that
document's previous declarations atomically. An unchanged apply reports no
changes. Removing a declaration only removes a row belonging to that
document. A conflicting `namespace/kind/name` identity fails the whole
operation. The `prio` extractor produces structure for `index.extracts`.
Applying a declaration is a separate, capability-checked call.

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
