-- A rebuilt projection changes graph answers without claiming a source read.
alter table prio_index.source add column last_projection bigint references prio_index.publication;

create function prio_index.refresh_extracts(document_id bigint, selected_extractor text) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    resource_key uuid;
    source_key uuid;
    before_ids uuid[];
    after_ids uuid[];
begin
    select c.resource_id, s.id into resource_key, source_key
    from prio_index.documents d
    join prio_index.source s on s.legacy_id = d.source
    join prio_index.resource_current c on c.source_id = s.id and c.presence = 'present'
    join prio_index.root root on root.id = c.root_id and root.scope_key = d.scope
    join prio_index.acquisition a on a.id = c.last_verified_acquisition and a.legacy_scan_id = d.verified_by
    where d.id = document_id and c.locator = prio_index.document_locator(d.path, d.scope)
        and a.locator = d.path;
    if resource_key is null then
        return null;
    end if;
    select array_agg(extraction_id order by extractor) into before_ids
    from prio_index.active_extraction where resource_id = resource_key;
    perform prio_index.record_extracts(resource_key, document_id, selected_extractor);
    select array_agg(extraction_id order by extractor) into after_ids
    from prio_index.active_extraction where resource_id = resource_key;
    return case when before_ids is distinct from after_ids then source_key end;
end
$$;
