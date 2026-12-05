//! The tables of the index, in PostgreSQL.
//!
//! They are created and brought up to date by the migration set
//! `prio_index`, with the mechanism of `db.migrate`: each step runs once, in
//! a transaction of its own, and a step that was applied and has changed
//! since is refused. A change to the tables is a new step; applied history is
//! not rewritten.
//!
//! The tables are in a schema of their own, `prio_index`, so that the index
//! can share a database with other tables without taking their names. They
//! keep apart the kinds of information the index holds: the text of
//! documents (`documents`), the structure extractors found in it
//! (`extracts`), what documents declare (`records`), and observations of the
//! state of things outside (`observations`).

use serde_json::{Value as Json, json};

/// The name of the migration set.
pub const SET: &str = "prio_index";

/// The longest text, in bytes, that the search covers whole.
///
/// PostgreSQL holds at most a mebibyte of words and positions in one
/// `tsvector`, and a text written to be expensive needs about three times
/// its own size there: words that are all different and hyphenated into
/// parts that are all different give each word three entries. Measured with
/// PostgreSQL 17, such a text no longer fits at a size between 320 and 384
/// KiB. A text that does not fit would keep its document from being stored,
/// and with it the whole scan, so of a longer text the search covers a part
/// that fits whatever it holds.
pub const SEARCHED_BYTES: usize = 196_608;

/// How many characters of a longer text the search covers: as many as fit
/// in [`SEARCHED_BYTES`] however long each character is in UTF-8.
pub const SEARCHED_CHARACTERS: usize = SEARCHED_BYTES / 4;

/// The first step: every table of the index.
const TABLES: &str = r#"
create schema prio_index;

-- One row per index declaration of a namespace, as it was last scanned.
create table prio_index.sources (
    id bigint generated always as identity primary key,
    namespace text not null,
    name text not null,
    kind text not null check (kind in ('fs', 'github')),
    -- For fs, the directory read: absolute, normalised.
    location text not null,
    visibility text not null check (visibility in ('private', 'public')),
    -- The document that declares the source.
    declared_in text not null,
    declaration jsonb not null,
    unique (namespace, name)
);

-- One row per scan of a source.
create table prio_index.scans (
    id bigint generated always as identity primary key,
    source bigint not null references prio_index.sources (id) on delete cascade,
    run_id text not null,
    configuration jsonb not null default '{}',
    coverage jsonb,
    started_at timestamptz not null default clock_timestamp(),
    ended_at timestamptz,
    status text not null check (status in ('running', 'complete', 'partial', 'failed')),
    -- Whether the walk read the whole tree; known for a scan that finished.
    complete boolean,
    seen bigint not null default 0,
    added bigint not null default 0,
    changed bigint not null default 0,
    unchanged bigint not null default 0,
    deleted bigint not null default 0,
    unreadable bigint not null default 0,
    unconfirmed bigint not null default 0,
    -- What kept the walk from being complete.
    problems text[] not null default '{}',
    -- Why a failed scan failed.
    reason text,
    check ((status = 'running') = (ended_at is null)),
    check ((status in ('complete', 'partial')) = (complete is not null)),
    check ((status = 'failed') = (reason is not null))
);
create index scans_of_source on prio_index.scans (source, id);

-- The current state of each path of a source.
create table prio_index.documents (
    id bigint generated always as identity primary key,
    source bigint not null references prio_index.sources (id) on delete cascade,
    -- Relative to the root, with '/' between its parts.
    path text not null,
    state text not null check (state in ('present', 'deleted')),
    -- What the latest scan that saw it could do with its content.
    status text not null check (status in ('read', 'too-large', 'unsupported', 'unreadable')),
    reason text,
    bytes bigint,
    -- The content, as it was when it was last read: its hash, whether it
    -- is binary, its text when it is text, and when it was read. BINARY is
    -- a word of SQL, so the column's name is always quoted.
    sha256 text,
    "binary" boolean,
    text text,
    revision text,
    scope text not null,
    visibility text not null check (visibility in ('private', 'public')),
    retrieved_at timestamptz,
    first_seen bigint not null references prio_index.scans (id),
    last_seen bigint not null references prio_index.scans (id),
    verified_by bigint references prio_index.scans (id),
    deleted_by bigint references prio_index.scans (id),
    search tsvector,
    unique (source, path),
    check ((state = 'deleted') = (deleted_by is not null)),
    check ((status = 'read') = (reason is null)),
    check ((sha256 is null) = ("binary" is null) and (sha256 is null) = (retrieved_at is null)),
    check (text is null or not "binary")
);
create index documents_search on prio_index.documents using gin (search);
create view prio_index.document_state as
    select d.*, (d.state = 'present' and
        (d.verified_by is null or d.verified_by is distinct from latest.id)) as stale
    from prio_index.documents d
    left join lateral (
        select id from prio_index.scans
        where source = d.source and status <> 'running' order by id desc limit 1
    ) latest on true;
create function prio_index.search_vector(text) returns tsvector
language sql immutable strict as $$
    select to_tsvector('simple'::regconfig,
        case when octet_length($1) <= 196608 then $1 else left($1, 49152) end)
$$;

-- What each extractor found in each document.
create table prio_index.extracts (
    document bigint not null references prio_index.documents (id) on delete cascade,
    extractor text not null,
    version integer not null,
    status text not null check (status in ('ok', 'not-applicable', 'failed')),
    -- What was left out, or why it failed.
    note text,
    -- [{kind, name, line, data}]
    elements jsonb not null default '[]',
    -- The scan that made it; none when a rebuild made it again.
    scan bigint references prio_index.scans (id),
    run_id text not null,
    made_at timestamptz not null default clock_timestamp(),
    primary key (document, extractor)
);

-- The records documents declare.
create table prio_index.records (
    namespace text not null,
    id text not null,
    schema text,
    -- As the document has it, fields in its order.
    data json not null,
    declared_in text not null,
    -- The run that stored it as it is.
    run_id text not null,
    source_revision text,
    applied_at timestamptz not null default clock_timestamp(),
    primary key (namespace, id)
);
create index records_of_document on prio_index.records (declared_in);

create table prio_index.schemas (
    namespace text not null,
    name text not null,
    data json not null,
    declared_in text not null,
    source_revision text,
    run_id text not null,
    primary key (namespace, name)
);
create index schemas_of_document on prio_index.schemas (declared_in);

-- The state of something outside a source, when it was looked at.
create table prio_index.observations (
    id bigint generated always as identity primary key,
    source bigint not null references prio_index.sources (id) on delete cascade,
    repository_id text not null,
    kind text not null,
    remote_key text not null,
    key text not null,
    state text,
    remote_version text,
    retrieved_at timestamptz not null,
    scan bigint not null references prio_index.scans (id),
    data json not null default '{}',
    unique (source, repository_id, kind, remote_key)
);
"#;

/// The steps of the set, in order: `(name, sql)`.
const STEPS: &[(&str, &str)] = &[
    ("the tables of the index", TABLES),
    (
        "retained index identities and evidence",
        include_str!("evidence_schema.sql"),
    ),
    (
        "publish and import retained evidence",
        include_str!("evidence_functions.sql"),
    ),
    (
        "durable reconciliation requests",
        include_str!("reconciliation.sql"),
    ),
    (
        "scoped projection publication",
        include_str!("reextract.sql"),
    ),
    (
        "operator policy and durable worker queues",
        include_str!("worker_policy.sql"),
    ),
    ("bounded staged reconciliation", include_str!("staging.sql")),
    (
        "retained projection and payload maintenance",
        include_str!("maintenance.sql"),
    ),
    (
        "revision-bound entities and references",
        include_str!("relationships.sql"),
    ),
    (
        "durable catalogue observation publishers",
        include_str!("catalogue_publishers.sql"),
    ),
    (
        "operator-pinned local Git sources",
        include_str!("local_git.sql"),
    ),
];

/// The steps in the form `db.migrate` reads them.
pub fn steps() -> Vec<Json> {
    STEPS
        .iter()
        .enumerate()
        .map(|(index, (name, sql))| json!({ "version": index + 1, "name": name, "sql": sql }))
        .collect()
}

pub(super) fn checksums() -> &'static [String] {
    static CHECKSUMS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CHECKSUMS.get_or_init(|| {
        STEPS
            .iter()
            .map(|(_, sql)| crate::modules::core::sha256_hex(sql.as_bytes()))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_steps_are_steps_a_migration_takes() {
        let steps = steps();
        let read = crate::modules::db::read_steps(&steps).unwrap();
        assert_eq!(read.len(), STEPS.len());
        assert_eq!(read[0].version, 1);
    }

    #[test]
    fn the_search_bound_is_the_one_the_table_uses() {
        let bound = format!(
            "case when octet_length($1) <= {SEARCHED_BYTES} then $1 else left($1, {SEARCHED_CHARACTERS}) end"
        );
        assert!(TABLES.contains(&bound), "{bound}");
    }
}
