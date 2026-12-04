-- Retained attempt references never expose global sequence numbers.
alter table prio_index.scans add column public_ref uuid not null default gen_random_uuid() unique;

-- The database operator controls this switch and both authorization tables.
-- An authenticated role is matched by its OID and exact name, so dropping
-- and recreating a login with the same name does not inherit its grants.
create table prio_index.policy_mode (
    singleton boolean primary key default true check (singleton),
    require_scoped boolean not null default false,
    revision uuid not null default gen_random_uuid()
);
insert into prio_index.policy_mode default values;

create table prio_index.worker_grant (
    id uuid primary key default gen_random_uuid(),
    revision uuid not null default gen_random_uuid(),
    principal text collate "C" not null check (octet_length(principal) between 1 and 128),
    database_role name not null,
    role_oid oid not null,
    namespace text collate "C" not null,
    binding text collate "C" not null,
    owner_document text collate "C" not null,
    document_sha256 text collate "C" not null check (document_sha256 ~ '^[0-9a-f]{64}$'),
    acquisition_capabilities text[] not null,
    max_items integer not null check (max_items between 1 and 1000000),
    max_bytes bigint not null check (max_bytes between 1 and 2147483648),
    max_seconds integer not null check (max_seconds between 1 and 3600),
    interval_seconds integer not null check (interval_seconds between 1 and 604800),
    enabled boolean not null default true,
    unique (database_role, principal, namespace, binding)
);

create table prio_index.worker_queue (
    grant_id uuid primary key references prio_index.worker_grant,
    policy_revision uuid not null,
    pending bigint not null default 0 check (pending >= 0),
    completed bigint not null default 0 check (completed between 0 and pending),
    claimed bigint check (claimed > completed and claimed <= pending),
    due timestamptz not null default clock_timestamp(),
    retry_after timestamptz not null default '-infinity'
);

create table prio_index.reader_grant (
    id uuid primary key default gen_random_uuid(),
    database_role name not null,
    role_oid oid not null,
    owner_document text collate "C" not null,
    document_sha256 text collate "C" not null check (document_sha256 ~ '^[0-9a-f]{64}$'),
    namespace text collate "C" not null,
    binding text collate "C" not null,
    read_current boolean not null default true,
    read_history boolean not null default false,
    revision uuid not null default gen_random_uuid()
);
create unique index reader_grant_binding on prio_index.reader_grant
    (database_role, md5(owner_document), document_sha256, md5(namespace), md5(binding));

create function prio_index.rotate_policy_revision() returns trigger
language plpgsql set search_path = pg_catalog, prio_index, pg_temp as $$
begin
    new.revision := gen_random_uuid();
    return new;
end
$$;
create trigger worker_policy_revision before update on prio_index.worker_grant
    for each row execute function prio_index.rotate_policy_revision();
create trigger reader_policy_revision before update on prio_index.reader_grant
    for each row execute function prio_index.rotate_policy_revision();
create trigger policy_mode_revision before update on prio_index.policy_mode
    for each row execute function prio_index.rotate_policy_revision();

create function prio_index.read_policy(wanted_namespace text, wanted_binding text,
    document_path text, document_pin text, current_requested boolean, history_requested boolean)
returns table (allowed boolean, mode_revision uuid, grant_revision uuid)
language sql stable security definer set search_path = pg_catalog, prio_index, pg_temp as $$
    select not m.require_scoped or (g.revision is not null and
           (inet_client_addr() is null or exists (select from pg_catalog.pg_stat_ssl where pid = pg_backend_pid() and ssl))), m.revision,
           case when m.require_scoped then g.revision end
    from prio_index.policy_mode m
    left join prio_index.reader_grant g on g.database_role = session_user
        and g.role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)
        and g.owner_document = document_path and g.document_sha256 = document_pin
        and g.namespace = wanted_namespace and g.binding = wanted_binding
        and (not current_requested or g.read_current) and (not history_requested or g.read_history)
    where m.singleton
$$;
revoke all on function prio_index.read_policy(text, text, text, text, boolean, boolean) from public;

-- Worker SQL roles can read their own policies and update their own queue,
-- while operator grants and policy mode are writable only by provisioning.
alter table prio_index.worker_grant enable row level security;
create policy worker_own_grant on prio_index.worker_grant for select using (
    database_role = session_user and role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)
);
alter table prio_index.worker_queue enable row level security;
create policy worker_own_queue on prio_index.worker_queue using (exists (
    select from prio_index.worker_grant g where g.id = grant_id and g.database_role = session_user
        and g.role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)
));

-- PostgreSQL requires UPDATE privilege for a direct SELECT FOR SHARE. The
-- definer acquires just the policy row lock without giving a worker UPDATE
-- on its own grant. Its identity checks use the authenticated session role.
create function prio_index.worker_policy_fence(worker_id uuid, worker_revision uuid,
    wanted_namespace text, wanted_binding text, document_path text, document_pin text)
returns boolean language sql security definer set search_path = pg_catalog, prio_index, pg_temp as $$
    select coalesce((select true from prio_index.worker_grant g
        where g.id = worker_id and g.revision = worker_revision and g.enabled
            and g.namespace = wanted_namespace and g.binding = wanted_binding
            and g.owner_document = document_path and g.document_sha256 = document_pin
            and g.database_role = session_user
            and g.role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)
        for share), false)
$$;
revoke all on function prio_index.worker_policy_fence(uuid, uuid, text, text, text, text) from public;

create function prio_index.legacy_write_allowed()
returns boolean language sql security definer set search_path = pg_catalog, prio_index, pg_temp as $$
    select coalesce((select not require_scoped from prio_index.policy_mode where singleton for share), false)
$$;
revoke all on function prio_index.legacy_write_allowed() from public;

-- A checked author can publish only the exact manifest the operator pinned.
-- This allows declaration and observation publishers under shared policy
-- without restoring the legacy broad grant or source-acquisition authority.
create table prio_index.author_grant (
    id uuid primary key default gen_random_uuid(),
    database_role name not null,
    role_oid oid not null,
    owner_document text collate "C" not null,
    document_sha256 text collate "C" not null check (document_sha256 ~ '^[0-9a-f]{64}$'),
    namespace text collate "C" not null,
    enabled boolean not null default true
);
create unique index author_grant_binding on prio_index.author_grant
    (database_role, md5(owner_document), document_sha256, md5(namespace));

create function prio_index.author_write_allowed(wanted_namespace text, document_path text, document_pin text)
returns boolean language plpgsql security definer set search_path = pg_catalog, prio_index, pg_temp as $$
declare
    scoped boolean;
begin
    select require_scoped into strict scoped from prio_index.policy_mode where singleton for share;
    if not scoped then
        return true;
    end if;
    return coalesce((select true from prio_index.author_grant g
        where g.namespace = wanted_namespace and g.owner_document = document_path
            and g.document_sha256 = document_pin and g.enabled and g.database_role = session_user
            and g.role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)
            and (inet_client_addr() is null or exists (select from pg_catalog.pg_stat_ssl where pid = pg_backend_pid() and ssl))
        for share), false);
end
$$;
revoke all on function prio_index.author_write_allowed(text, text, text) from public;

-- A worker's opaque grant ID names its wake channel. Notifications are
-- hints with empty payloads. Queue state is the durable source of work.
create function prio_index.wake_worker_after_policy_change() returns trigger
language plpgsql set search_path = pg_catalog, prio_index, pg_temp as $$
begin
    perform pg_notify('prio_worker_' || replace(old.id::text, '-', ''), '');
    return null;
end
$$;
create trigger worker_policy_wakeup after update or delete on prio_index.worker_grant
    for each row execute function prio_index.wake_worker_after_policy_change();
