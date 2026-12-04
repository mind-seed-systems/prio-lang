-- Explicit reconciliation requests are scoped to a single source. The
-- attempt and its result belong to the same source; legacy scans still
-- use the existing API without a caller key.
alter table prio_index.scans add unique (source, id);

create table prio_index.reconciliation_request (
    source bigint not null references prio_index.sources,
    request_key text collate "C" not null check (octet_length(request_key) between 1 and 128),
    configuration jsonb not null,
    state text not null check (state in ('queued', 'claimed', 'complete', 'failed', 'cancelled', 'exhausted')),
    attempts integer not null check (attempts between 0 and 3),
    attempt bigint unique,
    result jsonb,
    primary key (source, request_key),
    foreign key (source, attempt) references prio_index.scans (source, id),
    check ((attempts = 0) = (attempt is null)),
    check ((state = 'complete') = (result is not null))
);
