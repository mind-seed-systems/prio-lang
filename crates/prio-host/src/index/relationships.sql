-- Entities have resource-local stable keys. Occurrences and source lines
-- belong to one immutable extraction result, not to the current resource.
create table prio_index.entity (
    id uuid primary key default gen_random_uuid(),
    resource_id uuid not null references prio_index.resource,
    stable_key text collate "C" not null,
    fingerprint bytea not null check (fingerprint = sha256(convert_to(stable_key, 'UTF8'))),
    unique (resource_id, id),
    unique (resource_id, fingerprint)
);

create table prio_index.entity_version (
    resource_id uuid not null,
    entity_id uuid not null,
    extraction_id uuid not null,
    ordinal integer not null check (ordinal > 0),
    kind text collate "C" not null,
    namespace text collate "C" not null,
    name text collate "C" not null,
    line integer check (line > 0),
    properties jsonb not null,
    primary key (extraction_id, ordinal),
    unique (entity_id, extraction_id),
    foreign key (resource_id, entity_id) references prio_index.entity (resource_id, id),
    foreign key (resource_id, extraction_id) references prio_index.extraction (resource_id, id)
);
create index entity_declaration_selector on prio_index.entity_version
    (md5(namespace), md5(name), resource_id) where kind = 'prio.record';

alter table prio_index.relationship
    add column from_entity uuid,
    add column to_entity uuid,
    add foreign key (from_resource, from_entity) references prio_index.entity (resource_id, id),
    add foreign key (to_resource, to_entity) references prio_index.entity (resource_id, id),
    add check (to_entity is null or target_kind = 'exact');
create unique index authored_relationship_occurrence
    on prio_index.relationship (asserting_resource, asserting_sequence, occurrence)
    where extraction_id is null;

create function prio_index.declared_entity(resource_key uuid, section_key text) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    key_hash bytea := sha256(convert_to(section_key, 'UTF8'));
    entity_key uuid;
begin
    select id into entity_key from prio_index.entity
    where resource_id = resource_key and fingerprint = key_hash and stable_key = section_key;
    if entity_key is null then
        -- A bucket collision fails its unique constraint. It cannot confer
        -- the identity or evidence of the different section.
        insert into prio_index.entity (resource_id, stable_key, fingerprint)
        values (resource_key, section_key, key_hash) returning id into entity_key;
    end if;
    return entity_key;
end
$$;

create function prio_index.normalize_prio_extraction(extracted prio_index.extraction) returns void
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    fact record;
    document_namespace text;
    endpoint uuid;
    assertion uuid;
    predicate text;
    target_tag text;
    target_resource uuid;
    target_entity uuid;
    selector jsonb;
    token text;
begin
    if extracted.extractor <> 'prio' or extracted.status <> 'ok' then
        return;
    end if;
    select value ->> 'name' into document_namespace
    from jsonb_array_elements(extracted.elements) where value ->> 'kind' = 'prio.document' limit 1;
    if document_namespace is null then
        return;
    end if;
    for fact in
        select value ->> 'kind' as kind, value ->> 'name' as name, value -> 'data' as properties,
            (value ->> 'line')::integer as line, ordinality::integer as occurrence
        from jsonb_array_elements(extracted.elements) with ordinality
        where value ->> 'kind' in ('prio.record', 'prio.schema', 'prio.subagent', 'prio.index', 'prio.script',
            'prio.import', 'prio.export', 'prio.reference') and value ->> 'name' is not null
        order by ordinality
    loop
        if fact.kind = 'prio.reference' then
            select entity_id into endpoint from prio_index.entity_version
            where extraction_id = extracted.id and kind = 'prio.record' and name = fact.properties ->> 'record';
            if endpoint is null then
                continue;
            end if;
            predicate := 'prio.reference';
            target_tag := 'selector';
            target_resource := null;
            target_entity := null;
            selector := jsonb_build_object('record_namespace', fact.properties ->> 'namespace',
                'record_name', fact.properties ->> 'target');
            token := fact.name;
        else
            endpoint := null;
            target_entity := prio_index.declared_entity(extracted.resource_id,
                json_build_array(document_namespace, fact.kind, fact.name)::text);
            insert into prio_index.entity_version (resource_id, entity_id, extraction_id, ordinal,
                kind, namespace, name, line, properties)
            values (extracted.resource_id, target_entity, extracted.id, fact.occurrence,
                fact.kind, document_namespace, fact.name, fact.line, fact.properties)
            on conflict (extraction_id, ordinal) do nothing;
            predicate := 'contains';
            target_tag := 'exact';
            target_resource := extracted.resource_id;
            selector := null;
            token := null;
        end if;
        insert into prio_index.relationship (asserting_resource, asserting_sequence, extraction_id, occurrence,
            from_resource, from_entity, predicate, target_kind, to_resource, to_entity, target_spec, original_token)
        values (extracted.resource_id, extracted.revision_sequence, extracted.id, fact.occurrence,
            extracted.resource_id, endpoint, predicate, target_tag, target_resource, target_entity, selector, token)
        on conflict (extraction_id, occurrence) do nothing returning id into assertion;
        if assertion is not null and extracted.acquisition_id is not null then
            insert into prio_index.relationship_evidence (relationship_id, resource_id, acquisition_id, role, line)
            values (assertion, extracted.resource_id, extracted.acquisition_id, 'asserted', fact.line);
        end if;
    end loop;
end
$$;

create function prio_index.normalize_prio_extraction_on_insert() returns trigger
language plpgsql set search_path = pg_catalog, prio_index as $$
begin
    perform prio_index.normalize_prio_extraction(new);
    return new;
end
$$;
create trigger normalize_prio_extraction after insert on prio_index.extraction
for each row when (new.extractor = 'prio' and new.status = 'ok')
execute function prio_index.normalize_prio_extraction_on_insert();

-- Only checked record values use this reserved representation. The Prio
-- grammar does not admit a field key '$ref'. A JSON or other extractor
-- supplying the same spelling is never dispatched to this function.
create function prio_index.normalize_checked_references(evidence prio_index.acquisition) returns void
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    body json;
    fact record;
    assertion uuid;
    occurrence_number integer := 0;
begin
    if evidence.outcome <> 'read' or evidence.revision_sequence is null
        or evidence.origin not in ('checked-apply', 'legacy-import') then
        return;
    end if;
    select p.body::json -> 'data' into body
    from prio_index.resource r join prio_index.revision v on v.resource_id = r.id
    join prio_index.payload p on p.id = v.payload_id
    where r.id = evidence.resource_id and r.kind = 'record' and v.sequence = evidence.revision_sequence
        and p.encoding = 'application/prio+json';
    if body is null or exists (select from prio_index.relationship e
        where e.asserting_resource = evidence.resource_id and e.asserting_sequence = evidence.revision_sequence
            and e.extraction_id is null and e.predicate = 'prio.reference') then
        return;
    end if;
    for fact in
        with recursive parts(route, value) as (
            select array[]::bigint[], body
            union all
            select array_append(parts.route, child.ordinality), child.value
            from parts, lateral (
                select object.value, object.ordinality
                from json_each(case json_typeof(parts.value) when 'object' then parts.value else '{}'::json end)
                    with ordinality object
                union all
                select list.value, list.ordinality
                from json_array_elements(case json_typeof(parts.value) when 'array' then parts.value else '[]'::json end)
                    with ordinality list
            ) child
        )
        select split_part(value ->> '$ref', '/', 1) as namespace, split_part(value ->> '$ref', '/', 2) as name
        from parts
        where json_typeof(value -> '$ref') = 'string'
            and (value ->> '$ref') ~ '^[A-Za-z_][A-Za-z0-9_.-]*/[A-Za-z_][A-Za-z0-9_.-]*$'
        order by route
    loop
        occurrence_number := occurrence_number + 1;
        insert into prio_index.relationship (asserting_resource, asserting_sequence, occurrence,
            from_resource, predicate, target_kind, target_spec)
        values (evidence.resource_id, evidence.revision_sequence, occurrence_number, evidence.resource_id,
            'prio.reference', 'selector', jsonb_build_object('record_namespace', fact.namespace, 'record_name', fact.name))
        on conflict (asserting_resource, asserting_sequence, occurrence) where extraction_id is null
        do nothing returning id into assertion;
        if assertion is not null then
            insert into prio_index.relationship_evidence (relationship_id, resource_id, acquisition_id, role)
            values (assertion, evidence.resource_id, evidence.id, 'asserted');
        end if;
    end loop;
end
$$;

create function prio_index.normalize_checked_references_on_insert() returns trigger
language plpgsql set search_path = pg_catalog, prio_index as $$
begin
    perform prio_index.normalize_checked_references(new);
    return new;
end
$$;
create trigger normalize_checked_references after insert on prio_index.acquisition
for each row when (new.outcome = 'read' and new.origin in ('checked-apply', 'legacy-import'))
execute function prio_index.normalize_checked_references_on_insert();

-- Backfill only assertions derivable from facts already retained in this
-- store. Earlier Prio extractor results have section facts but no raw tokens.
-- Each bounded call commits its checkpoint with the derived rows.
create table prio_index.relationship_backfill (
    singleton boolean primary key default true check (singleton),
    phase integer not null default 0 check (phase between 0 and 2),
    after_id uuid
);
insert into prio_index.relationship_backfill default values;

create index prio_extraction_replay on prio_index.extraction (id)
    where extractor = 'prio' and status = 'ok';
create index checked_acquisition_replay on prio_index.acquisition (id)
    where outcome = 'read' and origin in ('checked-apply', 'legacy-import');

create function prio_index.backfill_relationships(batch_size integer) returns boolean
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    progress prio_index.relationship_backfill%rowtype;
    fact prio_index.extraction%rowtype;
    observed prio_index.acquisition%rowtype;
    seen integer := 0;
begin
    select * into strict progress from prio_index.relationship_backfill for update;
    if progress.phase = 2 then
        return true;
    end if;
    if progress.phase = 0 then
        for fact in select * from prio_index.extraction x
            where x.extractor = 'prio' and x.status = 'ok' and (progress.after_id is null or x.id > progress.after_id)
            order by x.id limit batch_size
        loop
            perform prio_index.normalize_prio_extraction(fact);
            progress.after_id := fact.id;
            seen := seen + 1;
        end loop;
    else
        for observed in select a.* from prio_index.acquisition a join prio_index.resource r on r.id = a.resource_id
            where r.kind = 'record' and a.outcome = 'read' and a.origin in ('checked-apply', 'legacy-import')
                and (progress.after_id is null or a.id > progress.after_id)
            order by a.id limit batch_size
        loop
            perform prio_index.normalize_checked_references(observed);
            progress.after_id := observed.id;
            seen := seen + 1;
        end loop;
    end if;
    if seen < batch_size then
        progress.phase := progress.phase + 1;
        progress.after_id := null;
    end if;
    update prio_index.relationship_backfill set phase = progress.phase, after_id = progress.after_id;
    return progress.phase = 2;
end
$$;
