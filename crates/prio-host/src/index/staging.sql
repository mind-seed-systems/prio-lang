-- A still-connected host compiled before staged reconciliation lacks the
-- maintenance fence and cannot mutate the compatibility projection. Refuse
-- cutover while an old writer has a transaction open on one of these tables.
lock table prio_index.sources, prio_index.scans, prio_index.documents,
    prio_index.extracts, prio_index.records, prio_index.schemas,
    prio_index.observations in share row exclusive mode nowait;

alter table prio_index.scans add column base_generation bigint references prio_index.publication;
create index documents_of_source_by_id on prio_index.documents (source, id);

create or replace function prio_index.require_evidence_writer() returns trigger
language plpgsql set search_path = pg_catalog, prio_index as $$
begin
    if current_setting('prio_index.writer_format', true) is distinct from '3'
        or not exists (select from prio_index.legacy_backfill where phase = 5) then
        raise exception 'this Index requires the staged evidence writer and a completed migration'
            using errcode = '55000';
    end if;
    return null;
end
$$;
