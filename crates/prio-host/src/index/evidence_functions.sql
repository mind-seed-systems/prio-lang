create function prio_index.publish_evidence(operation text, scan_id bigint default null)
returns bigint language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    published bigint;
    current_recipe text;
begin
    update prio_index.instance set view_version = view_version + 1
    returning view_version, recipe into strict published, current_recipe;
    insert into prio_index.publication (version, operation, legacy_scan_id, recipe)
    values (published, operation, scan_id, current_recipe);
    return published;
end
$$;

create function prio_index.ensure_source(legacy_source bigint) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    source_key uuid;
begin
    insert into prio_index.source (legacy_id, namespace, binding, owner_document, connector, classification)
    select id, namespace, name, declared_in, kind, visibility from prio_index.sources where id = legacy_source
    on conflict (legacy_id) do update set connector = excluded.connector, classification = excluded.classification
        where (source.connector, source.classification) is distinct from (excluded.connector, excluded.classification)
    returning id into source_key;
    if source_key is null then
        select id into strict source_key from prio_index.source where legacy_id = legacy_source;
    end if;
    return source_key;
end
$$;

create function prio_index.ensure_applied_source(namespace text, owner_path text) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    source_key uuid;
    binding_name text := 'applied:' || encode(sha256(convert_to(owner_path, 'UTF8')), 'hex');
begin
    insert into prio_index.source (namespace, binding, owner_document, connector, classification)
    values (namespace, binding_name, owner_path, 'checked-document', 'private')
    on conflict on constraint source_namespace_binding_key do nothing
    returning id into source_key;
    if source_key is null then
        select s.id into strict source_key from prio_index.source s
        where s.namespace = ensure_applied_source.namespace and s.binding = binding_name
            and s.owner_document = owner_path and s.connector = 'checked-document';
    end if;
    return source_key;
end
$$;

create function prio_index.ensure_root(source_key uuid, scope_name text, root_locator text) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    root_key uuid;
    fingerprint bytea := sha256(convert_to(scope_name, 'UTF8'));
begin
    insert into prio_index.root (source_id, scope_key, scope_fingerprint, locator)
    values (source_key, scope_name, fingerprint, root_locator)
    on conflict (source_id, scope_fingerprint, epoch) do update set locator = excluded.locator
        where root.scope_key = excluded.scope_key and root.locator is distinct from excluded.locator
    returning id into root_key;
    if root_key is null then
        select id into root_key from prio_index.root
        where source_id = source_key and scope_fingerprint = fingerprint and scope_key = scope_name and epoch = 1;
        if root_key is null then
            raise exception 'Index root fingerprint conflicts with a different scope' using errcode = '22000';
        end if;
    end if;
    return root_key;
end
$$;

create type prio_index.resource_evidence as (
    resource_id uuid,
    source_id uuid,
    root_id uuid,
    kind text,
    durable_key text,
    locator text,
    original_locator text,
    publication bigint,
    legacy_scan_id bigint,
    provider_revision text,
    retrieved_at timestamptz,
    outcome text,
    classification text,
    reason text,
    origin text,
    body text,
    encoding text,
    hash bytea,
    bytes bigint,
    fresh boolean,
    unconfirmed boolean
);

create function prio_index.record_evidence(e prio_index.resource_evidence) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    resource_key uuid;
    previous prio_index.resource_current%rowtype;
    previous_revision prio_index.revision%rowtype;
    old_locator text;
    payload_key uuid;
    verified_key uuid;
    evidence_key uuid;
    seq bigint;
    body_bytes bigint := case when e.body is null then e.bytes else octet_length(convert_to(e.body, 'UTF8')) end;
    domain text := e.source_id::text || ':' || e.classification;
    locator_digest bytea := sha256(convert_to(e.locator, 'UTF8'));
    durable_digest bytea := sha256(convert_to(e.durable_key, 'UTF8'));
    known_hash bytea := coalesce(e.hash, sha256(convert_to(e.body, 'UTF8')));
    is_deleted boolean := e.outcome = 'deleted';
    is_retained boolean := e.body is not null;
begin
    if e.resource_id is not null then
        resource_key := e.resource_id;
    else
        select resource_id, original_locator into resource_key, old_locator
        from prio_index.location where root_id = e.root_id and locator_fingerprint = locator_digest
            and locator = e.locator and closed_at is null;
        if resource_key is null then
            if is_deleted and e.origin <> 'legacy-import' then
                return null;
            end if;
            if e.durable_key is not null then
                select id into resource_key from prio_index.resource
                where source_id = e.source_id and durable_fingerprint = durable_digest and durable_key = e.durable_key;
            end if;
            if resource_key is null then
                insert into prio_index.resource (source_id, kind, durable_key, durable_fingerprint)
                values (e.source_id, e.kind, e.durable_key, durable_digest) returning id into resource_key;
            end if;
            if not is_deleted then
                insert into prio_index.location (source_id, root_id, resource_id, locator, locator_fingerprint, original_locator, opened_at)
                values (e.source_id, e.root_id, resource_key, e.locator, locator_digest, e.original_locator, e.publication);
            end if;
        elsif is_deleted or old_locator is distinct from e.original_locator then
            update prio_index.location set closed_at = e.publication
            where root_id = e.root_id and locator_fingerprint = locator_digest and locator = e.locator and closed_at is null;
            if not is_deleted then
                insert into prio_index.location (source_id, root_id, resource_id, locator, locator_fingerprint, original_locator, opened_at)
                values (e.source_id, e.root_id, resource_key, e.locator, locator_digest, e.original_locator, e.publication);
            end if;
        end if;
    end if;
    select * into previous from prio_index.resource_current where resource_id = resource_key;
    seq := previous.revision_sequence;
    verified_key := previous.last_verified_acquisition;
    if e.outcome = 'read' then
        if is_retained then
            if known_hash <> sha256(convert_to(e.body, 'UTF8')) then
                raise exception 'retained Index payload does not match its stored digest' using errcode = '22000';
            end if;
            if e.bytes is not null and e.bytes <> body_bytes then
                raise exception 'retained Index payload does not match its stored length' using errcode = '22000';
            end if;
            select id into payload_key from prio_index.payload
            where disclosure_domain = domain and encoding = e.encoding and sha256 = known_hash
                and bytes = body_bytes and body = e.body collate "C" order by id limit 1;
            if payload_key is null then
                insert into prio_index.payload (disclosure_domain, encoding, sha256, bytes, body)
                values (domain, e.encoding, known_hash, body_bytes, e.body) returning id into payload_key;
            end if;
        end if;
        select * into previous_revision from prio_index.revision
        where resource_id = resource_key and sequence = seq;
        if seq is null or previous_revision.sha256 is distinct from known_hash
            or previous_revision.bytes is distinct from body_bytes
            or previous_revision.content_state is distinct from (case when is_retained then 'retained' else 'metadata-only' end)
            or (is_retained and not exists (
                select from prio_index.payload where id = previous_revision.payload_id and body = e.body collate "C"
            )) then
            seq := coalesce(seq, 0) + 1;
            insert into prio_index.revision (resource_id, sequence, published_at, payload_id, sha256, bytes, content_state)
            values (resource_key, seq, e.publication, payload_key, known_hash, body_bytes,
                case when is_retained then 'retained' else 'metadata-only' end);
        end if;
    end if;
    insert into prio_index.acquisition (resource_id, source_id, root_id, publication, legacy_scan_id,
        revision_sequence, locator, provider_revision, observed_bytes, retrieved_at, outcome, classification, reason, origin)
    values (resource_key, e.source_id, e.root_id, e.publication, e.legacy_scan_id,
        case when e.outcome = 'read' then seq end,
        e.original_locator, e.provider_revision, body_bytes, e.retrieved_at, e.outcome, e.classification, e.reason, e.origin)
    returning id into evidence_key;
    if e.outcome = 'read' then
        verified_key := evidence_key;
    end if;
    insert into prio_index.resource_current (resource_id, source_id, root_id, locator, locator_fingerprint, revision_sequence,
        latest_acquisition, last_verified_acquisition, presence, outcome, classification, updated_at, fresh)
    values (resource_key, e.source_id, e.root_id, e.locator, locator_digest, seq, evidence_key, verified_key,
        case when is_deleted then 'deleted' when e.unconfirmed then 'unconfirmed' else 'present' end, e.outcome, e.classification, e.publication, e.fresh)
    on conflict (resource_id) do update set root_id = excluded.root_id, locator = excluded.locator,
        locator_fingerprint = excluded.locator_fingerprint, revision_sequence = excluded.revision_sequence, latest_acquisition = excluded.latest_acquisition,
        last_verified_acquisition = excluded.last_verified_acquisition, presence = excluded.presence,
        outcome = excluded.outcome, classification = excluded.classification, updated_at = excluded.updated_at,
        fresh = excluded.fresh;
    return resource_key;
end
$$;

create function prio_index.document_locator(path text, scope_key text) returns text
language sql immutable strict set search_path = pg_catalog, prio_index as $$
    select case when starts_with(scope_key, 'github:')
        then regexp_replace(path collate "C", '^[^/]+/[^/]+/', '') else path end
$$;

-- A legacy scope can contain the filesystem root in addition to the file
-- locator. Index fixed-width lookup buckets and confirm exact text below.
create index documents_by_connector_locator on prio_index.documents
    (source, md5(scope), md5(prio_index.document_locator(path, scope)), last_seen desc, id desc);

-- Relative Markdown paths use the recorded connector-relative locator.
-- URI decoding, fragments and unproven path interpretations are deferred.
create function prio_index.markdown_target(source_locator text, token text, source_line integer)
returns text language plpgsql immutable strict set search_path = pg_catalog, prio_index as $$
declare
    parts text[] := string_to_array(source_locator, '/');
    width integer := cardinality(parts) - 1;
    part text;
begin
    if source_line < 1 or token = '' or octet_length(token) > 4096
        or left(token, 1) = '/' or token ~ '[#?%[:cntrl:]]' or strpos(token, chr(92)) > 0
        or token ~ '^[A-Za-z][A-Za-z0-9+.-]*:' then
        return null;
    end if;
    foreach part in array string_to_array(token, '/') loop
        if part = '.' or part = '' then
            continue;
        elsif part = '..' then
            if width = 0 then
                return null;
            end if;
            width := width - 1;
        else
            width := width + 1;
            parts[width] := part;
        end if;
    end loop;
    return nullif(array_to_string(parts[1:width], '/'), '');
end
$$;

create function prio_index.record_extracts(resource_key uuid, document_id bigint, selected_extractor text default null)
returns void language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    current_version prio_index.resource_current%rowtype;
    fact record;
    target jsonb;
    target_locator text;
    link_id uuid;
begin
    select * into strict current_version from prio_index.resource_current where resource_id = resource_key;
    delete from prio_index.active_extraction a where a.resource_id = resource_key
      and (selected_extractor is null or a.extractor = selected_extractor) and not exists (
        select from prio_index.extracts x where x.document = document_id and x.extractor = a.extractor);
    if current_version.revision_sequence is null then
        return;
    end if;
    if exists (
        select from prio_index.extracts x join prio_index.extraction e
            on e.resource_id = resource_key and e.revision_sequence = current_version.revision_sequence
            and e.extractor = x.extractor and e.version = x.version
            and e.context_fingerprint = current_version.locator_fingerprint
        where x.document = document_id and e.context <> current_version.locator
    ) then
        raise exception 'Index extraction context fingerprint conflicts with a different context' using errcode = '22000';
    end if;
    for fact in
        with extracted as (
            insert into prio_index.extraction (resource_id, revision_sequence, extractor, version, context, context_fingerprint,
                status, note, elements, acquisition_id, recorded_at)
            select resource_key, current_version.revision_sequence, x.extractor, x.version, current_version.locator,
                current_version.locator_fingerprint, x.status, x.note, x.elements, current_version.last_verified_acquisition, x.made_at
            from prio_index.extracts x where x.document = document_id
                and (selected_extractor is null or x.extractor = selected_extractor)
            on conflict (resource_id, revision_sequence, extractor, version, context_fingerprint) do nothing
            returning id, extractor, elements
        ), active as (
            insert into prio_index.active_extraction (resource_id, extractor, extraction_id)
            select resource_key, extractor, id from extracted
            on conflict (resource_id, extractor) do update set extraction_id = excluded.extraction_id
        )
        select e.id, item.value ->> 'name' as token, item.ordinality::integer as occurrence,
            (item.value ->> 'line')::integer as line
        from extracted e, lateral jsonb_array_elements(e.elements) with ordinality item
        where e.extractor = 'markdown' and item.value ->> 'kind' = 'link'
    loop
        target := jsonb_build_object('token', fact.token);
        target_locator := prio_index.markdown_target(current_version.locator, fact.token, fact.line);
        if target_locator is not null then
            target := target || jsonb_build_object('root_id', current_version.root_id, 'locator', target_locator);
        end if;
        insert into prio_index.relationship (asserting_resource, asserting_sequence, extraction_id,
            occurrence, from_resource, predicate, target_kind, target_spec, original_token)
        values (resource_key, current_version.revision_sequence, fact.id, fact.occurrence, resource_key,
            'markdown.link', case when fact.token ~ '^[A-Za-z][A-Za-z0-9+.-]*:|^//' then 'external' else 'selector' end,
            target, fact.token) returning id into link_id;
        if current_version.last_verified_acquisition is not null then
            insert into prio_index.relationship_evidence (relationship_id, resource_id, acquisition_id, role, line)
            values (link_id, resource_key, current_version.last_verified_acquisition, 'asserted', fact.line);
        end if;
    end loop;
    -- Re-enabling an extractor can select a retained result without making
    -- a duplicate immutable extraction or relationship assertion.
    insert into prio_index.active_extraction (resource_id, extractor, extraction_id)
    select resource_key, x.extractor, e.id from prio_index.extracts x
    join prio_index.extraction e on e.resource_id = resource_key and e.extractor = x.extractor
        and e.revision_sequence = current_version.revision_sequence and e.version = x.version
        and e.context_fingerprint = current_version.locator_fingerprint and e.context = current_version.locator
    where x.document = document_id and (selected_extractor is null or x.extractor = selected_extractor)
    on conflict (resource_id, extractor) do update set extraction_id = excluded.extraction_id
    where active_extraction.extraction_id is distinct from excluded.extraction_id;
end
$$;

create function prio_index.record_document(source_key uuid, d prio_index.documents,
    published bigint, migrated boolean) returns uuid
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    e prio_index.resource_evidence;
    resource_key uuid;
    tombstone boolean := d.state = 'deleted';
    seen_outcome text := d.status;
    legacy_fresh boolean;
    scan_time timestamptz;
begin
    e.source_id := source_key;
    e.root_id := prio_index.ensure_root(source_key, d.scope,
        case when starts_with(d.scope, 'github:') then split_part(d.path, '/', 1) || '/' || split_part(d.path, '/', 2)
             when starts_with(d.scope, 'fs:') then regexp_replace(d.scope, '^fs:(.*):[^:]+:[^:]+$', '\1')
             else d.scope end);
    e.kind := 'document';
    e.locator := prio_index.document_locator(d.path, d.scope);
    e.original_locator := d.path;
    e.publication := published;
    e.classification := d.visibility;
    e.origin := case when migrated then 'legacy-import' else 'connector' end;
    e.encoding := 'utf-8';
    e.fresh := not tombstone and seen_outcome = 'read';
    if migrated then
        select not stale into strict legacy_fresh from prio_index.document_state where id = d.id;
        e.fresh := e.fresh and legacy_fresh;
        if not tombstone and starts_with(d.scope, 'github:') then
            e.unconfirmed := exists (
                select from prio_index.documents candidate
                where candidate.source = d.source and md5(candidate.scope) = md5(d.scope)
                    and candidate.scope = d.scope and candidate.state = 'present'
                    and (candidate.last_seen, candidate.id) > (d.last_seen, d.id)
                    and md5(prio_index.document_locator(candidate.path, candidate.scope)) = md5(e.locator)
                    and prio_index.document_locator(candidate.path, candidate.scope) = e.locator
            );
        end if;
        if tombstone or e.unconfirmed then
            -- A legacy tombstone has no recoverable occupancy interval. A
            -- second display name for the same provider locator preserves
            -- independent legacy evidence but cannot claim live occupancy.
            insert into prio_index.resource (source_id, kind)
            values (source_key, 'document') returning id into e.resource_id;
            e.fresh := false;
        end if;
    end if;
    if d.sha256 is not null and (seen_outcome = 'read' and not tombstone or migrated) then
        e.legacy_scan_id := d.verified_by;
        e.provider_revision := d.revision;
        e.retrieved_at := case when migrated then d.retrieved_at else d.evidence_seen_at end;
        e.outcome := 'read';
        e.body := d.text;
        e.hash := decode(d.sha256, 'hex');
        -- The old row's last unread size can belong to a failed acquisition.
        -- A retained text body gives its exact length even in that case.
        e.bytes := case when seen_outcome = 'read' then d.bytes
                        when d.text is not null then octet_length(convert_to(d.text, 'UTF8')) end;
        resource_key := prio_index.record_evidence(e);
        perform prio_index.record_extracts(resource_key, d.id);
    end if;
    if seen_outcome <> 'read' and not tombstone or tombstone then
        e.legacy_scan_id := case when tombstone then d.deleted_by else d.last_seen end;
        select ended_at into scan_time from prio_index.scans where id = e.legacy_scan_id;
        e.provider_revision := null;
        e.retrieved_at := case when migrated or tombstone then scan_time else d.evidence_seen_at end;
        e.outcome := case when tombstone then 'deleted' else seen_outcome end;
        e.reason := case when not tombstone then d.reason end;
        e.body := null;
        e.hash := null;
        e.bytes := case when not tombstone and seen_outcome = 'too-large' then d.bytes end;
        e.fresh := false;
        resource_key := prio_index.record_evidence(e);
    end if;
    return resource_key;
end
$$;

create function prio_index.record_observation(source_key uuid, o prio_index.observations,
    class text, published bigint, migrated boolean) returns void
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    e prio_index.resource_evidence;
begin
    e.source_id := source_key;
    e.root_id := prio_index.ensure_root(source_key, 'github-work:' || o.repository_id,
        coalesce(o.data ->> 'repository', o.repository_id));
    e.kind := 'observation';
    e.locator := o.kind || ':' || o.remote_key;
    e.durable_key := 'github-work:' || o.repository_id || ':' || e.locator;
    e.original_locator := e.locator;
    e.publication := published;
    e.legacy_scan_id := o.scan;
    e.provider_revision := o.remote_version;
    e.retrieved_at := o.retrieved_at;
    e.outcome := 'read';
    e.classification := class;
    e.origin := case when migrated then 'legacy-import' else 'connector' end;
    e.body := jsonb_build_object('key', o.key, 'state', o.state, 'data', o.data)::text;
    e.encoding := 'application/json';
    e.fresh := not migrated or o.scan = (select max(s.id) from prio_index.scans s where s.source = o.source
        and s.status <> 'running');
    perform prio_index.record_evidence(e);
end
$$;

create function prio_index.record_declaration(namespace text, owner_path text, kind text, name text,
    data json, schema_name text, manifest_revision text, observed_at timestamptz,
    published bigint, migrated boolean, removed boolean) returns void
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    e prio_index.resource_evidence;
begin
    e.source_id := prio_index.ensure_applied_source(namespace, owner_path);
    e.root_id := prio_index.ensure_root(e.source_id, 'checked-document', owner_path);
    e.kind := kind;
    e.locator := kind || ':' || name;
    e.durable_key := e.locator;
    e.original_locator := e.locator;
    e.publication := published;
    e.provider_revision := manifest_revision;
    e.retrieved_at := observed_at;
    e.outcome := case when removed then 'deleted' else 'read' end;
    e.classification := 'private';
    e.origin := case when migrated then 'legacy-import' else 'checked-apply' end;
    -- JSON text preserves the document field order, including nested fields.
    e.body := case when not removed then json_build_object('name', name, 'schema', schema_name, 'data', data)::text end;
    e.encoding := 'application/prio+json';
    e.fresh := not removed;
    perform prio_index.record_evidence(e);
    update prio_index.source set last_publication = published
    where id = e.source_id and last_publication is distinct from published;
end
$$;

create function prio_index.publish_scan_evidence(legacy_scan bigint)
returns void language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    attempt prio_index.scans%rowtype;
    published bigint;
    source_key uuid;
    class text;
    doc prio_index.documents%rowtype;
    work prio_index.observations%rowtype;
begin
    select * into strict attempt from prio_index.scans where id = legacy_scan and status <> 'running';
    source_key := prio_index.ensure_source(attempt.source);
    select classification into strict class from prio_index.source where id = source_key;
    published := prio_index.publish_evidence('scan-' || attempt.status, legacy_scan);
    if attempt.status in ('complete', 'partial') then
        for doc in select * from prio_index.documents where last_seen = legacy_scan order by id loop
            perform prio_index.record_document(source_key, doc, published, false);
        end loop;
        for doc in
            select d.* from prio_index.documents d where d.deleted_by = legacy_scan and not exists (
                -- The legacy locator contains the GitHub name. A renamed
                -- repository with a verified same ID and relative locator
                -- supplies new occupancy evidence, not deletion proof.
                select from prio_index.documents seen where seen.last_seen = legacy_scan
                    and md5(seen.scope) = md5(d.scope) and seen.scope = d.scope
                    and md5(prio_index.document_locator(seen.path, seen.scope)) =
                        md5(prio_index.document_locator(d.path, d.scope))
                    and prio_index.document_locator(seen.path, seen.scope) =
                        prio_index.document_locator(d.path, d.scope)
            ) order by d.id
        loop
            perform prio_index.record_document(source_key, doc, published, false);
        end loop;
        for work in select * from prio_index.observations where scan = legacy_scan order by id loop
            perform prio_index.record_observation(source_key, work, class, published, false);
        end loop;
    end if;
    update prio_index.source set last_publication = published where id = source_key;
end
$$;

create function prio_index.backfill_evidence(batch_size integer) returns boolean
language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    progress prio_index.legacy_backfill%rowtype;
    item record;
    doc prio_index.documents%rowtype;
    work prio_index.observations%rowtype;
    source_key uuid;
    class text;
    seen integer := 0;
begin
    select * into strict progress from prio_index.legacy_backfill for update;
    if progress.phase = 5 then
        return true;
    end if;
    if progress.publication is null then
        if not (exists (select from prio_index.sources) or exists (select from prio_index.records)
            or exists (select from prio_index.schemas)) then
            update prio_index.legacy_backfill set phase = 5;
            return true;
        end if;
        progress.publication := prio_index.publish_evidence('legacy-import');
    end if;
    case progress.phase
    when 0 then
        for item in select id from prio_index.sources where id > progress.last_id order by id limit batch_size loop
            perform prio_index.ensure_source(item.id);
            update prio_index.source set last_publication = progress.publication
            where legacy_id = item.id and last_publication is distinct from progress.publication;
            progress.last_id := item.id;
            seen := seen + 1;
        end loop;
    when 1 then
        for doc in select * from prio_index.documents where id > progress.last_id order by id limit batch_size loop
            select id into strict source_key from prio_index.source where legacy_id = doc.source;
            insert into prio_index.legacy_resource_map (document_id, resource_id)
            values (doc.id, prio_index.record_document(source_key, doc, progress.publication, true));
            progress.last_id := doc.id;
            seen := seen + 1;
        end loop;
    when 2 then
        for work in select * from prio_index.observations where id > progress.last_id order by id limit batch_size loop
            select id, classification into strict source_key, class from prio_index.source where legacy_id = work.source;
            perform prio_index.record_observation(source_key, work, class, progress.publication, true);
            progress.last_id := work.id;
            seen := seen + 1;
        end loop;
    when 3 then
        for item in select * from prio_index.records
            where (namespace collate "C", id collate "C") > (progress.last_namespace, progress.last_key)
            order by namespace collate "C", id collate "C" limit batch_size
        loop
            perform prio_index.record_declaration(item.namespace, item.declared_in, 'record', item.id,
                item.data, item.schema, item.source_revision, item.applied_at, progress.publication, true, false);
            progress.last_namespace := item.namespace;
            progress.last_key := item.id;
            seen := seen + 1;
        end loop;
    when 4 then
        for item in select * from prio_index.schemas
            where (namespace collate "C", name collate "C") > (progress.last_namespace, progress.last_key)
            order by namespace collate "C", name collate "C" limit batch_size
        loop
            perform prio_index.record_declaration(item.namespace, item.declared_in, 'schema', item.name,
                item.data, null, item.source_revision, null, progress.publication, true, false);
            progress.last_namespace := item.namespace;
            progress.last_key := item.name;
            seen := seen + 1;
        end loop;
    end case;
    if seen < batch_size then
        progress.phase := progress.phase + 1;
        progress.last_id := 0;
        progress.last_namespace := '';
        progress.last_key := '';
    end if;
    if progress.phase = 5 and
        (select count(*) from prio_index.legacy_resource_map) <> (select count(*) from prio_index.documents) then
        raise exception 'Index migration did not map every legacy document' using errcode = '22000';
    end if;
    update prio_index.legacy_backfill set phase = progress.phase, last_id = progress.last_id,
        last_namespace = progress.last_namespace, last_key = progress.last_key, publication = progress.publication;
    return progress.phase = 5;
end
$$;

create function prio_index.publish_checked_evidence(owner_path text, applied_namespace text, applied_revision text)
returns void language plpgsql set search_path = pg_catalog, prio_index as $$
declare
    item record;
    published bigint;
begin
    for item in
        with latest as (
            select r.namespace, 'record' as kind, r.id as name, r.data, r.schema as schema_name,
                r.source_revision
            from prio_index.records r
            where r.declared_in = owner_path and r.namespace = applied_namespace
            union all
            select s.namespace, 'schema', s.name, s.data, null, s.source_revision
            from prio_index.schemas s where s.declared_in = owner_path and s.namespace = applied_namespace
        ), existing as (
            select s.namespace, r.kind, substring(c.locator from length(r.kind) + 2) as name,
                a.provider_revision, p.body
            from prio_index.source s
            join prio_index.resource_current c on c.source_id = s.id and c.presence = 'present'
            join prio_index.resource r on r.id = c.resource_id
            join prio_index.acquisition a on a.id = c.latest_acquisition
            join prio_index.revision v on v.resource_id = r.id and v.sequence = c.revision_sequence
            left join prio_index.payload p on p.id = v.payload_id
            where md5(s.owner_document) = md5(owner_path) and s.owner_document = owner_path and s.connector = 'checked-document'
        )
        select l.*, false as removed from latest l
        left join existing e using (namespace, kind, name)
        where e.body is distinct from json_build_object('name', l.name, 'schema', l.schema_name, 'data', l.data)::text
            or e.provider_revision is distinct from l.source_revision
        union all
        select e.namespace, e.kind, e.name, null, null, applied_revision, true
        from existing e left join latest l using (namespace, kind, name) where l.name is null
        order by namespace, kind, name
    loop
        if published is null then
            published := prio_index.publish_evidence('checked-apply');
        end if;
        perform prio_index.record_declaration(item.namespace, owner_path, item.kind, item.name,
            item.data, item.schema_name, item.source_revision, clock_timestamp(), published, false, item.removed);
    end loop;
end
$$;
