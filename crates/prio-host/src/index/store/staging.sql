create temporary table prio_scan_documents (
    batch bigint not null,
    ordinal integer not null,
    path text collate "C" not null unique,
    scope text not null,
    revision text,
    retrieved_us bigint not null,
    previous bigint,
    present boolean not null,
    comparable boolean not null,
    unchanged boolean not null,
    status text not null,
    reason text,
    bytes bigint,
    hash text,
    body text,
    extracts jsonb,
    primary key (batch, ordinal)
) on commit preserve rows;

create temporary table prio_scan_observations (
    ordinal bigint primary key,
    repository text not null,
    kind text not null,
    remote_key text not null,
    key text not null,
    state text,
    revision text not null,
    retrieved_at timestamptz not null,
    data jsonb not null,
    unique (repository, kind, remote_key)
) on commit preserve rows;
