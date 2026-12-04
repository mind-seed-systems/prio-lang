-- Wait for no legacy writers and install the storage fence in the same
-- transaction as the schema version. An old host already connected will
-- still meet the fence on its next statement. Retry migration after stopping
-- any live legacy writer.
lock table prio_index.sources, prio_index.scans, prio_index.documents,
    prio_index.extracts, prio_index.records, prio_index.schemas,
    prio_index.observations in share row exclusive mode nowait;

create table prio_index.instance (
    singleton boolean primary key default true check (singleton),
    id uuid not null unique default gen_random_uuid(),
    serving_epoch uuid not null default gen_random_uuid(),
    cursor_key bytea not null default (uuid_send(gen_random_uuid()) || uuid_send(gen_random_uuid()))
        check (octet_length(cursor_key) = 32),
    view_version bigint not null default 0 check (view_version >= 0),
    recipe text not null default 'index-evidence-1'
);
insert into prio_index.instance default values;

create table prio_index.publication (
    version bigint primary key check (version > 0),
    operation text not null,
    recorded_at timestamptz not null default clock_timestamp(),
    legacy_scan_id bigint unique references prio_index.scans,
    recipe text not null
);

create table prio_index.source (
    id uuid primary key default gen_random_uuid(),
    legacy_id bigint unique references prio_index.sources,
    namespace text collate "C" not null,
    binding text collate "C" not null,
    owner_document text not null,
    connector text not null check (connector in ('fs', 'github', 'checked-document')),
    classification text not null check (classification in ('private', 'public')),
    last_publication bigint references prio_index.publication,
    unique (namespace, binding)
);

create index applied_source_of_document on prio_index.source (md5(owner_document)) where connector = 'checked-document';

create table prio_index.root (
    id uuid primary key default gen_random_uuid(),
    source_id uuid not null references prio_index.source,
    scope_key text collate "C" not null,
    scope_fingerprint bytea not null check (scope_fingerprint = sha256(convert_to(scope_key, 'UTF8'))),
    epoch bigint not null default 1 check (epoch > 0),
    locator text not null,
    unique (source_id, scope_fingerprint, epoch),
    unique (source_id, id)
);

create table prio_index.resource (
    id uuid primary key default gen_random_uuid(),
    source_id uuid not null references prio_index.source,
    kind text collate "C" not null check (kind in ('document', 'observation', 'record', 'schema')),
    durable_key text collate "C",
    durable_fingerprint bytea,
    unique (source_id, id),
    unique (source_id, durable_fingerprint),
    check (durable_fingerprint is not distinct from sha256(convert_to(durable_key, 'UTF8')))
);

create table prio_index.location (
    source_id uuid not null,
    root_id uuid not null,
    resource_id uuid not null,
    locator text collate "C" not null,
    locator_fingerprint bytea not null check (locator_fingerprint = sha256(convert_to(locator, 'UTF8'))),
    original_locator text not null,
    opened_at bigint not null references prio_index.publication,
    closed_at bigint references prio_index.publication,
    primary key (root_id, locator_fingerprint, opened_at),
    foreign key (source_id, root_id) references prio_index.root (source_id, id),
    foreign key (source_id, resource_id) references prio_index.resource (source_id, id),
    check (closed_at is null or closed_at > opened_at)
);
create unique index one_live_occupant on prio_index.location (root_id, locator_fingerprint)
    where closed_at is null;
create unique index one_live_location on prio_index.location (resource_id)
    where closed_at is null;

create table prio_index.payload (
    id uuid primary key default gen_random_uuid(),
    disclosure_domain text collate "C" not null,
    encoding text not null,
    sha256 bytea not null check (octet_length(sha256) = 32),
    bytes bigint not null check (bytes >= 0),
    body text not null,
    check (bytes = octet_length(convert_to(body, 'UTF8')))
);
create index payload_candidates on prio_index.payload (disclosure_domain, encoding, sha256, bytes);

create table prio_index.revision (
    resource_id uuid not null references prio_index.resource,
    sequence bigint not null check (sequence > 0),
    published_at bigint not null references prio_index.publication,
    payload_id uuid references prio_index.payload,
    sha256 bytea check (octet_length(sha256) = 32),
    bytes bigint check (bytes >= 0),
    content_state text not null check (content_state in ('retained', 'metadata-only', 'expired')),
    primary key (resource_id, sequence),
    check ((content_state = 'retained') = (payload_id is not null))
);

create table prio_index.acquisition (
    id uuid primary key default gen_random_uuid(),
    resource_id uuid not null,
    source_id uuid not null,
    root_id uuid not null,
    publication bigint not null references prio_index.publication,
    legacy_scan_id bigint references prio_index.scans,
    revision_sequence bigint,
    locator text collate "C" not null,
    provider_revision text,
    observed_bytes bigint check (observed_bytes >= 0),
    retrieved_at timestamptz,
    outcome text not null check (outcome in ('read', 'too-large', 'unsupported', 'unreadable', 'deleted')),
    classification text not null check (classification in ('private', 'public')),
    reason text,
    origin text not null check (origin in ('connector', 'checked-apply', 'legacy-import')),
    foreign key (source_id, root_id) references prio_index.root (source_id, id),
    foreign key (source_id, resource_id) references prio_index.resource (source_id, id),
    foreign key (resource_id, revision_sequence) references prio_index.revision (resource_id, sequence),
    unique (resource_id, id)
);
create index acquisition_history on prio_index.acquisition (resource_id, publication, id);

create table prio_index.resource_current (
    resource_id uuid primary key,
    source_id uuid not null,
    root_id uuid not null,
    locator text collate "C" not null,
    locator_fingerprint bytea not null check (locator_fingerprint = sha256(convert_to(locator, 'UTF8'))),
    revision_sequence bigint,
    latest_acquisition uuid,
    last_verified_acquisition uuid,
    presence text not null check (presence in ('present', 'deleted', 'unconfirmed')),
    outcome text not null check (outcome in ('read', 'too-large', 'unsupported', 'unreadable', 'deleted')),
    classification text not null check (classification in ('private', 'public')),
    updated_at bigint not null references prio_index.publication,
    fresh boolean not null,
    foreign key (source_id, root_id) references prio_index.root (source_id, id),
    foreign key (source_id, resource_id) references prio_index.resource (source_id, id),
    foreign key (resource_id, revision_sequence) references prio_index.revision (resource_id, sequence),
    foreign key (resource_id, latest_acquisition) references prio_index.acquisition (resource_id, id),
    foreign key (resource_id, last_verified_acquisition) references prio_index.acquisition (resource_id, id)
);
create index resource_current_in_scope on prio_index.resource_current (source_id, locator_fingerprint, resource_id);
create index resource_current_at_locator on prio_index.resource_current (root_id, locator_fingerprint, resource_id);

create table prio_index.extraction (
    id uuid primary key default gen_random_uuid(),
    resource_id uuid not null,
    revision_sequence bigint not null,
    extractor text collate "C" not null,
    version integer not null,
    context text collate "C" not null,
    context_fingerprint bytea not null check (context_fingerprint = sha256(convert_to(context, 'UTF8'))),
    status text not null check (status in ('ok', 'not-applicable', 'failed')),
    note text,
    elements jsonb not null,
    acquisition_id uuid,
    recorded_at timestamptz not null,
    foreign key (resource_id, revision_sequence) references prio_index.revision (resource_id, sequence),
    foreign key (resource_id, acquisition_id) references prio_index.acquisition (resource_id, id),
    unique (resource_id, id),
    unique (resource_id, revision_sequence, extractor, version, context_fingerprint)
);
create table prio_index.active_extraction (
    resource_id uuid not null,
    extractor text collate "C" not null,
    extraction_id uuid not null,
    primary key (resource_id, extractor),
    foreign key (resource_id, extraction_id) references prio_index.extraction (resource_id, id)
);

create table prio_index.relationship (
    id uuid primary key default gen_random_uuid(),
    asserting_resource uuid not null,
    asserting_sequence bigint not null,
    extraction_id uuid,
    occurrence integer not null check (occurrence > 0),
    from_resource uuid not null references prio_index.resource,
    predicate text collate "C" not null,
    target_kind text not null check (target_kind in ('exact', 'selector', 'external')),
    to_resource uuid references prio_index.resource,
    target_spec jsonb,
    original_token text,
    foreign key (asserting_resource, asserting_sequence)
        references prio_index.revision (resource_id, sequence),
    foreign key (asserting_resource, extraction_id) references prio_index.extraction (resource_id, id),
    unique (extraction_id, occurrence),
    check ((target_kind = 'exact') = (to_resource is not null)),
    check ((target_kind <> 'exact') = (target_spec is not null))
);
create index relationship_outgoing on prio_index.relationship (from_resource, predicate, id);
create index relationship_incoming on prio_index.relationship (to_resource, predicate, id)
    where to_resource is not null;
create table prio_index.relationship_evidence (
    relationship_id uuid not null references prio_index.relationship,
    resource_id uuid not null,
    acquisition_id uuid not null,
    role text collate "C" not null,
    line integer check (line > 0),
    primary key (relationship_id, acquisition_id, role),
    foreign key (resource_id, acquisition_id) references prio_index.acquisition (resource_id, id)
);

create table prio_index.legacy_resource_map (
    document_id bigint primary key references prio_index.documents,
    resource_id uuid not null references prio_index.resource
);

create table prio_index.legacy_backfill (
    singleton boolean primary key default true check (singleton),
    phase integer not null default 0 check (phase between 0 and 5),
    last_id bigint not null default 0,
    last_namespace text collate "C" not null default '',
    last_key text collate "C" not null default '',
    publication bigint references prio_index.publication
);
insert into prio_index.legacy_backfill default values;

alter table prio_index.documents add column evidence_seen_at timestamptz;

create index documents_by_seen_scan on prio_index.documents (last_seen, id);
create index documents_by_deletion_scan on prio_index.documents (deleted_by, id)
    where deleted_by is not null;
create index observations_by_scan on prio_index.observations (scan, id);

-- Compatibility with PostgreSQL's role model: this is a writer version
-- fence, not a credential. Only the trusted host role should have DML.
create function prio_index.require_evidence_writer() returns trigger
language plpgsql set search_path = pg_catalog, prio_index as $$
begin
    if current_setting('prio_index.writer_format', true) is distinct from '2'
        or not exists (select from prio_index.legacy_backfill where phase = 5) then
        raise exception 'this Index requires the evidence writer and a completed migration'
            using errcode = '55000';
    end if;
    return null;
end
$$;

create trigger evidence_writer before insert or update or delete or truncate on prio_index.sources
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.scans
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.documents
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.extracts
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.records
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.schemas
    for each statement execute function prio_index.require_evidence_writer();
create trigger evidence_writer before insert or update or delete or truncate on prio_index.observations
    for each statement execute function prio_index.require_evidence_writer();
