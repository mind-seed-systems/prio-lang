-- A catalogue publisher owns one private retained source. Its receipt is
-- committed with the resource, through the same retained ledger as scans.
alter table prio_index.source drop constraint source_connector_check;
alter table prio_index.source add constraint source_connector_check
    check (connector in ('fs', 'github', 'checked-document', 'catalogue-publisher'));

create table prio_index.catalogue_receipt (
    source_id uuid not null references prio_index.source,
    request_key text collate "C" not null check (octet_length(request_key) between 1 and 128),
    published_at bigint not null references prio_index.publication,
    result jsonb not null,
    primary key (source_id, request_key)
);

create function prio_index.record_catalogue_batch(source_key uuid, root_key uuid,
    generation bigint, checked_second bigint, body text) returns uuid
language plpgsql set search_path = pg_catalog, prio_index, pg_temp as $$
declare
    evidence prio_index.resource_evidence;
begin
    evidence.source_id := source_key;
    evidence.root_id := root_key;
    evidence.kind := 'record';
    evidence.durable_key := 'catalogue-observation/1';
    evidence.locator := 'record:observations';
    evidence.original_locator := evidence.locator;
    evidence.publication := generation;
    evidence.retrieved_at := timestamptz 'epoch' + checked_second * interval '1 second';
    evidence.outcome := 'read';
    evidence.classification := 'private';
    evidence.origin := 'connector';
    evidence.body := body;
    evidence.encoding := 'application/prio+json';
    evidence.fresh := true;
    return prio_index.record_evidence(evidence);
end
$$;
