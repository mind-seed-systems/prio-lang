-- The dedicated operator is provisioned in PostgreSQL by the schema owner.
-- Authenticated login identity is checked again inside each maintenance call.
create table prio_index.maintenance_operator (
    role_id oid primary key,
    role_name name not null unique
);

create table prio_index.retention_policy (
    source_id uuid not null references prio_index.source,
    version integer not null check (version > 0),
    min_age_seconds integer not null check (min_age_seconds between 0 and 315576000),
    keep_revisions integer not null check (keep_revisions between 1 and 1000000),
    author name not null,
    reason text not null,
    installed_at timestamptz not null default clock_timestamp(),
    primary key (source_id, version)
);

create table prio_index.retention_pin (
    id uuid primary key,
    resource_id uuid not null,
    revision_sequence bigint not null,
    author name not null,
    reason text not null,
    hold_seconds integer check (hold_seconds between 1 and 315576000),
    pinned_at timestamptz not null,
    expires_at timestamptz,
    released_by name,
    release_reason text,
    released_at timestamptz,
    foreign key (resource_id, revision_sequence) references prio_index.revision,
    check ((hold_seconds is null) = (expires_at is null)),
    check ((released_by is null) = (released_at is null) and (release_reason is null) = (released_at is null))
);
create index retention_pin_revision on prio_index.retention_pin (resource_id, revision_sequence)
    where released_at is null;

create table prio_index.retention_run (
    id uuid primary key,
    source_id uuid not null,
    policy_version integer not null,
    batch_limit integer not null,
    author name not null,
    reason text not null,
    publication bigint references prio_index.publication,
    recorded_at timestamptz not null default clock_timestamp(),
    result jsonb not null,
    foreign key (source_id, policy_version) references prio_index.retention_policy
);

create table prio_index.retention_event (
    run_id uuid not null references prio_index.retention_run,
    resource_id uuid not null,
    revision_sequence bigint not null,
    sha256 bytea not null check (octet_length(sha256) = 32),
    bytes bigint not null check (bytes >= 0),
    primary key (run_id, resource_id, revision_sequence),
    foreign key (resource_id, revision_sequence) references prio_index.revision
);
create index revision_payload_ref on prio_index.revision (payload_id) where payload_id is not null;

-- Keep the producer's selected immutable output even if a projection needs
-- to be restored. A null extraction records retirement of an extractor.
create table prio_index.extraction_selection (
    generation bigint generated always as identity primary key,
    resource_id uuid not null references prio_index.resource,
    extractor text collate "C" not null,
    extraction_id uuid,
    foreign key (resource_id, extraction_id) references prio_index.extraction (resource_id, id)
);
create index extraction_selection_head on prio_index.extraction_selection
    (resource_id, extractor, generation desc);

insert into prio_index.extraction_selection (resource_id, extractor, extraction_id)
select resource_id, extractor, extraction_id from prio_index.active_extraction
order by resource_id, extractor;

create function prio_index.record_selection() returns trigger
language plpgsql security definer set search_path = pg_catalog, prio_index, pg_temp as $$
begin
    if current_setting('prio_index.maintenance_replay', true) is distinct from 'on' then
        if tg_op = 'DELETE' then
            insert into prio_index.extraction_selection (resource_id, extractor, extraction_id)
            values (old.resource_id, old.extractor, null);
        elsif tg_op = 'INSERT' or new.extraction_id is distinct from old.extraction_id then
            insert into prio_index.extraction_selection (resource_id, extractor, extraction_id)
            values (new.resource_id, new.extractor, new.extraction_id);
        end if;
    end if;
    return null;
end
$$;
revoke all on function prio_index.record_selection() from public;

create trigger record_extraction_selection after insert or update or delete
on prio_index.active_extraction for each row execute function prio_index.record_selection();

create function prio_index.expirable_payloads(source_key uuid, policy_version integer,
    batch_limit integer, at_time timestamptz)
returns table (resource_id uuid, sequence bigint, payload_id uuid, sha256 bytea, bytes bigint)
language sql stable set search_path = pg_catalog, prio_index, pg_temp as $$
    select v.resource_id, v.sequence, v.payload_id, v.sha256, v.bytes
    from prio_index.retention_policy policy
    join prio_index.resource r on r.source_id = policy.source_id
    join prio_index.resource_current c on c.resource_id = r.id
    join prio_index.revision v on v.resource_id = r.id and v.content_state = 'retained'
    join prio_index.publication publication on publication.version = v.published_at
    left join prio_index.acquisition verified on verified.id = c.last_verified_acquisition
    where policy.source_id = source_key and policy.version = policy_version
        and v.sequence <= c.revision_sequence - policy.keep_revisions
        and v.sequence is distinct from verified.revision_sequence
        and publication.recorded_at <= at_time - make_interval(secs => policy.min_age_seconds)
        and not exists (select from prio_index.retention_pin pin
            where pin.resource_id = v.resource_id and pin.revision_sequence = v.sequence
              and pin.released_at is null and (pin.expires_at is null or pin.expires_at > at_time))
        and not exists (select from prio_index.active_extraction active
            join prio_index.extraction output on output.id = active.extraction_id
            where active.resource_id = v.resource_id and output.revision_sequence = v.sequence)
        and not exists (select from prio_index.relationship rel
            where rel.asserting_resource = v.resource_id and rel.asserting_sequence = v.sequence)
        and not exists (select from prio_index.acquisition a
            join prio_index.relationship_evidence proof on proof.acquisition_id = a.id
            where a.resource_id = v.resource_id and a.revision_sequence = v.sequence)
    order by v.published_at, v.resource_id, v.sequence
    limit batch_limit
$$;
revoke all on function prio_index.expirable_payloads(uuid, integer, integer, timestamptz) from public;

create function prio_index.replay_projections(source_key uuid, only_resource uuid, maximum integer)
returns jsonb language plpgsql set search_path = pg_catalog, prio_index, pg_temp as $$
declare
    selected uuid[];
    pointers bigint;
    inserted bigint;
    vectors bigint;
    writer_format text;
    published bigint;
begin
    select array_agg(id) into selected from (
        select r.id from prio_index.resource r where r.source_id = source_key
            and (only_resource is null or r.id = only_resource)
        order by r.id limit maximum + 1
    ) bounded;
    if only_resource is not null and selected is null then
        raise exception 'unknown resource in maintenance scope' using errcode = '22023';
    end if;
    if cardinality(selected) > maximum then
        raise exception 'projection replay exceeds the resource budget; narrow the scope' using errcode = '54000';
    end if;

    perform set_config('prio_index.maintenance_replay', 'on', true);
    with expected as materialized (
        select selection.resource_id, selection.extractor, selection.extraction_id from
        (select distinct on (h.resource_id, h.extractor) h.resource_id, h.extractor, h.extraction_id
         from prio_index.extraction_selection h where h.resource_id = any(selected)
         order by h.resource_id, h.extractor, h.generation desc) selection
        join prio_index.extraction output on output.id = selection.extraction_id
            and output.resource_id = selection.resource_id and output.extractor = selection.extractor
        join prio_index.resource_current c on c.resource_id = selection.resource_id
            and c.revision_sequence = output.revision_sequence and c.presence <> 'deleted'
        join prio_index.revision revision on revision.resource_id = c.resource_id
            and revision.sequence = c.revision_sequence and revision.content_state = 'retained'
    ), removed as (
        delete from prio_index.active_extraction pointer where pointer.resource_id = any(selected)
        and not exists (select from expected where expected.resource_id = pointer.resource_id
            and expected.extractor = pointer.extractor)
        returning 1
    ), repaired as (
        insert into prio_index.active_extraction (resource_id, extractor, extraction_id)
        select resource_id, extractor, extraction_id from expected
        on conflict (resource_id, extractor) do update set extraction_id = excluded.extraction_id
            where active_extraction.extraction_id is distinct from excluded.extraction_id
        returning 1
    )
    select (select count(*) from removed), (select count(*) from repaired) into pointers, inserted;

    perform set_config('prio_index.maintenance_replay', 'off', true);

    -- The compatibility search projection indexes verified document text.
    -- Its input is the exact retained revision. The scoped search operation
    -- separately checks active text extractor eligibility.
    -- Enable just the compatibility write inside the authorized replay.
    writer_format := current_setting('prio_index.writer_format', true);
    perform set_config('prio_index.writer_format', '3', true);
    with expected as materialized (
        select d.id, prio_index.search_vector(payload.body) as vector
        from prio_index.resource_current c
        join prio_index.source s on s.id = c.source_id
        join prio_index.root root on root.id = c.root_id
        join prio_index.acquisition a on a.id = c.last_verified_acquisition
        join prio_index.documents d on d.source = s.legacy_id and d.path = a.locator collate "default"
            and d.scope = root.scope_key and d.verified_by = a.legacy_scan_id and d.state = 'present'
        join prio_index.revision revision on revision.resource_id = c.resource_id and revision.sequence = c.revision_sequence
        join prio_index.payload payload on payload.id = revision.payload_id
        where c.resource_id = any(selected) and c.presence <> 'deleted'
    )
    update prio_index.documents d set search = expected.vector from expected
    where d.id = expected.id and d.search is distinct from expected.vector;
    get diagnostics vectors = row_count;
    perform set_config('prio_index.writer_format', coalesce(writer_format, ''), true);

    if pointers + inserted + vectors > 0 then
        published := prio_index.publish_evidence('projection-replay');
        update prio_index.source set last_projection = published where id = source_key;
    end if;
    return jsonb_build_object('resources', coalesce(cardinality(selected), 0),
        'removed_pointers', pointers, 'restored_pointers', inserted, 'restored_search', vectors);
end
$$;
revoke all on function prio_index.replay_projections(uuid, uuid, integer) from public;

create function prio_index.maintain(scope text, operation text, input jsonb)
returns jsonb language plpgsql security definer set search_path = pg_catalog, prio_index, pg_temp as $$
declare
    source_key uuid;
    configured prio_index.retention_policy%rowtype;
    previous_run prio_index.retention_run%rowtype;
    previous_pin prio_index.retention_pin%rowtype;
    requested_version integer;
    batch_limit integer;
    object_key uuid;
    revision_key bigint;
    operation_key uuid;
    minimum_age integer;
    keep_count integer;
    seconds_to_hold integer;
    decision_reason text;
    allowed text[];
    published bigint;
    at_time timestamptz;
    candidates jsonb;
    payload_keys uuid[];
    expired_count integer;
    removed_payload_count bigint;
    outcome jsonb;
    max_replay_resources constant integer := 10000;
    -- First 8 bytes of SHA-256('prio.index/maintenance'), signed big-endian.
    fence constant bigint := ('x' || substr(encode(sha256(convert_to('prio.index/maintenance', 'UTF8')), 'hex'), 1, 16))::bit(64)::bigint;
begin
    -- Keep authorization and a concurrent revocation ordered for this call.
    perform from prio_index.maintenance_operator permitted
        join pg_catalog.pg_roles operator_role on operator_role.oid = permitted.role_id and operator_role.rolname = permitted.role_name
        where operator_role.rolname = session_user for share of permitted;
    if not found then
        raise exception 'Index maintenance requires a provisioned operator login' using errcode = '42501';
    end if;
    if jsonb_typeof(input) is distinct from 'object' then
        raise exception 'Index maintenance input must be an object' using errcode = '22023';
    end if;
    allowed := case operation
        when 'policy' then array['version', 'min_age_seconds', 'keep_revisions', 'reason']
        when 'pin' then array['request_id', 'resource_id', 'revision', 'hold_seconds', 'reason']
        when 'unpin' then array['request_id', 'reason']
        when 'preview' then array['version', 'limit']
        when 'expire' then array['version', 'limit', 'request_id', 'reason']
        when 'replay' then array['resource_id', 'limit']
    end;
    if allowed is null or exists (select from jsonb_object_keys(input) as item(key) where not item.key = any(allowed)) then
        raise exception 'unknown Index maintenance operation or field' using errcode = '22023';
    end if;
    if exists (select from jsonb_each(input) item where jsonb_typeof(item.value) <> 'null'
        and jsonb_typeof(item.value) <> case
            when item.key in ('request_id', 'resource_id', 'reason') then 'string' else 'number' end) then
        raise exception 'incorrect Index maintenance input field type' using errcode = '22023';
    end if;
    if not pg_try_advisory_xact_lock(fence) then
        raise exception 'Index maintenance is busy' using errcode = '55P03';
    end if;
    if not exists (select from prio_index.legacy_backfill where singleton and phase = 5) then
        raise exception 'Index maintenance requires completed backfill' using errcode = '55000';
    end if;
    select s.id into source_key from prio_index.source s
    where s.namespace = split_part(scope, '/', 1) and s.binding = split_part(scope, '/', 2)
        and split_part(scope, '/', 3) = '' and s.namespace || '/' || s.binding = scope;
    if source_key is null then
        raise exception 'unknown Index maintenance scope' using errcode = '22023';
    end if;
    at_time := clock_timestamp();
    decision_reason := input ->> 'reason';
    if operation in ('policy', 'pin', 'unpin', 'expire')
        and (decision_reason is null or octet_length(decision_reason) not between 1 and 512) then
        raise exception 'Index maintenance requires a reason of 1–512 bytes' using errcode = '22023';
    end if;

    case operation
    when 'policy' then
        requested_version := (input ->> 'version')::integer;
        minimum_age := (input ->> 'min_age_seconds')::integer;
        keep_count := (input ->> 'keep_revisions')::integer;
        select * into configured from prio_index.retention_policy p where p.source_id = source_key and p.version = requested_version;
        if found then
            if (configured.min_age_seconds, configured.keep_revisions, configured.author, configured.reason)
                is distinct from (minimum_age, keep_count, session_user, decision_reason) then
                raise exception 'Index retention policy version already records a different decision' using errcode = '22023';
            end if;
        else
            if requested_version is distinct from (select coalesce(max(p.version), 0) + 1
                from prio_index.retention_policy p where p.source_id = source_key) then
                raise exception 'Index retention policy must use the next version' using errcode = '22023';
            end if;
            insert into prio_index.retention_policy (source_id, version, min_age_seconds, keep_revisions, author, reason)
            values (source_key, requested_version, minimum_age, keep_count, session_user, decision_reason);
        end if;
        return jsonb_build_object('version', requested_version);
    when 'pin', 'unpin' then
        operation_key := (input ->> 'request_id')::uuid;
        if operation_key is null then
            raise exception 'Index pin operations require a request ID' using errcode = '22023';
        end if;
        select pin.* into previous_pin from prio_index.retention_pin pin where pin.id = operation_key;
        if operation = 'pin' then
            object_key := (input ->> 'resource_id')::uuid;
            revision_key := (input ->> 'revision')::bigint;
            seconds_to_hold := (input ->> 'hold_seconds')::integer;
            if previous_pin.id is not null then
                if (previous_pin.resource_id, previous_pin.revision_sequence, previous_pin.author,
                    previous_pin.reason, previous_pin.hold_seconds) is distinct from
                    (object_key, revision_key, session_user, decision_reason, seconds_to_hold)
                    or not exists (select from prio_index.resource r where r.id = object_key and r.source_id = source_key) then
                    raise exception 'Index retention pin ID already records a different decision' using errcode = '22023';
                end if;
                return jsonb_build_object('pin', operation_key, 'released', previous_pin.released_at is not null);
            end if;
            if not exists (select from prio_index.revision v join prio_index.resource r on r.id = v.resource_id
                where v.resource_id = object_key and v.sequence = revision_key and v.content_state = 'retained' and r.source_id = source_key) then
                raise exception 'Index retention pin needs a retained revision in the selected scope' using errcode = '22023';
            end if;
            insert into prio_index.retention_pin (id, resource_id, revision_sequence, author, reason, hold_seconds, pinned_at, expires_at)
            values (operation_key, object_key, revision_key, session_user, decision_reason, seconds_to_hold, at_time,
                at_time + make_interval(secs => seconds_to_hold));
            return jsonb_build_object('pin', operation_key, 'released', false);
        end if;
        if not exists (select from prio_index.resource r where r.id = previous_pin.resource_id and r.source_id = source_key) then
            raise exception 'unknown Index retention pin in maintenance scope' using errcode = '22023';
        end if;
        if previous_pin.released_at is not null and (previous_pin.released_by, previous_pin.release_reason)
            is distinct from (session_user, decision_reason) then
            raise exception 'Index retention pin already records a different release' using errcode = '22023';
        end if;
        update prio_index.retention_pin set released_at = at_time, released_by = session_user, release_reason = decision_reason
        where id = operation_key and released_at is null;
        return jsonb_build_object('pin', operation_key, 'released', true);
    when 'preview', 'expire' then
        requested_version := (input ->> 'version')::integer;
        batch_limit := coalesce((input ->> 'limit')::integer, 100);
        operation_key := (input ->> 'request_id')::uuid;
        if batch_limit not between 1 and 1000 or (operation = 'expire' and operation_key is null) then
            raise exception 'Index retention requires a limit of 1–1000 and a request ID for expiry' using errcode = '22023';
        end if;
        if operation = 'expire' then
            select * into previous_run from prio_index.retention_run t where t.id = operation_key;
            if found then
                if (previous_run.source_id, previous_run.policy_version, previous_run.batch_limit,
                    previous_run.author, previous_run.reason) is distinct from
                    (source_key, requested_version, batch_limit, session_user, decision_reason) then
                    raise exception 'Index retention request ID already records a different decision' using errcode = '22023';
                end if;
                return previous_run.result;
            end if;
        end if;
        if requested_version is null or requested_version is distinct from
            (select max(p.version) from prio_index.retention_policy p where p.source_id = source_key) then
            raise exception 'Index retention requires the current configured policy version' using errcode = '22023';
        end if;
        select coalesce(jsonb_agg(jsonb_build_object('resource_id', c.resource_id, 'revision', c.sequence) order by c.resource_id, c.sequence), '[]'),
                array_agg(distinct c.payload_id)
        into candidates, payload_keys from prio_index.expirable_payloads(source_key, requested_version, batch_limit, at_time) c;
        expired_count := jsonb_array_length(candidates);
        if operation = 'preview' then
            return jsonb_build_object('version', requested_version, 'candidates', candidates);
        end if;
        if expired_count > 0 then
            published := prio_index.publish_evidence('payload-expiry');
        end if;
        insert into prio_index.retention_run (id, source_id, policy_version, batch_limit, author, reason, publication, result)
        values (operation_key, source_key, requested_version, batch_limit, session_user, decision_reason, published, '{}');
        insert into prio_index.retention_event (run_id, resource_id, revision_sequence, sha256, bytes)
        select operation_key, v.resource_id, v.sequence, v.sha256, v.bytes from prio_index.revision v
        join jsonb_to_recordset(candidates) c(resource_id uuid, revision bigint) on c.resource_id = v.resource_id and c.revision = v.sequence;
        update prio_index.revision v set content_state = 'expired', payload_id = null
        from jsonb_to_recordset(candidates) c(resource_id uuid, revision bigint)
        where c.resource_id = v.resource_id and c.revision = v.sequence;
        delete from prio_index.payload p where p.id = any(payload_keys)
            and not exists (select from prio_index.revision v where v.payload_id = p.id);
        get diagnostics removed_payload_count = row_count;
        if published is not null then
            update prio_index.source set last_projection = published where id = source_key;
        end if;
        outcome := jsonb_build_object('version', requested_version, 'expired', expired_count,
            'released_payloads', removed_payload_count, 'request_id', operation_key);
        update prio_index.retention_run set result = outcome where id = operation_key;
        return outcome;
    when 'replay' then
        object_key := (input ->> 'resource_id')::uuid;
        batch_limit := coalesce((input ->> 'limit')::integer, max_replay_resources);
        if batch_limit not between 1 and max_replay_resources then
            raise exception 'Index projection replay needs a limit of 1–10000' using errcode = '22023';
        end if;
        return prio_index.replay_projections(source_key, object_key, batch_limit);
    else
        raise exception 'unknown Index maintenance operation' using errcode = '22023';
    end case;
end
$$;
revoke all on function prio_index.maintain(text, text, jsonb) from public;
