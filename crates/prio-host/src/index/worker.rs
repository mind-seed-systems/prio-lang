//! Operator-provisioned reconciliation workers and durable invalidation.
//! Worker identity is authenticated by PostgreSQL and pinned to one checked
//! document and source. Queue state is separate from the publication result.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use postgres::fallible_iterator::FallibleIterator;

use postgres::{GenericClient, Row};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::ConnectionConfig;
use crate::error::HostError;
use crate::modules::db::{Failure, Session};
use crate::modules::git_observation::valid_binding;
use crate::policy::Capabilities;

/// The exact source an operator starts or marks dirty.
pub struct Binding<'a> {
    pub principal: &'a str,
    pub namespace: &'a str,
    pub source: &'a str,
    pub document: &'a Path,
    pub digest: &'a str,
}

/// An authorization snapshot issued by a database role on an exact source.
/// The backend compares its identity and revision again before publication.
pub struct Ticket {
    id: Uuid,
    revision: Uuid,
    doc: String,
    digest: String,
    pub(crate) max_items: usize,
    pub(crate) max_bytes: usize,
    pub(crate) max_seconds: u64,
    interval_seconds: i64,
    pub(crate) capabilities: Capabilities,
}

impl Ticket {
    /// Recheck the exact independent acquisition grant for an operator publisher.
    pub fn require_acquisition(&self, capability: &str) -> Result<(), HostError> {
        if self
            .capabilities
            .to_strings()
            .iter()
            .any(|grant| grant == capability)
        {
            return Ok(());
        }
        Err(denied())
    }

    pub(crate) fn require_binding(&self, binding: &Binding<'_>) -> Result<(), HostError> {
        if binding.document.to_str() != Some(self.doc.as_str()) || binding.digest != self.digest {
            return Err(denied());
        }
        Ok(())
    }
}

const AUTHORIZED: &str = "database_role = session_user
    and role_oid = (select oid from pg_catalog.pg_roles where rolname = session_user)";

fn denied() -> HostError {
    HostError::new(
        "index.policy_denied",
        "the Index policy did not authorize this operation",
    )
}

fn unavailable(problem: &str) -> HostError {
    HostError::new("index.unavailable", problem).retryable()
}

fn map_error(error: HostError) -> HostError {
    if matches!(error.kind.as_str(), "db.unavailable" | "db.timeout") {
        return unavailable("the Index worker could not reach its store");
    }
    if error.kind.starts_with("db.") {
        return HostError::new("index.error", "the Index worker could not access its store");
    }
    error
}

/// Worker connections use peer credentials on an operator-configured Unix
/// socket or authenticated PostgreSQL TLS over TCP.
pub fn verify_transport(connection: &ConnectionConfig) -> Result<(), HostError> {
    let settings = connection.client_config().map_err(|_| denied())?;
    if connection.tls_ca_file.is_none()
        && (settings
            .get_hosts()
            .iter()
            .any(|host| matches!(host, postgres::config::Host::Tcp(_)))
            || !settings.get_hostaddrs().is_empty())
    {
        return Err(HostError::new(
            "index.policy_denied",
            "an Index worker TCP connection requires verified TLS",
        ));
    }
    Ok(())
}

/// Verify the versioned schema on an existing, least-privilege connection.
/// Migration is an operator operation, so a worker never attempts DDL here.
pub(crate) fn require_schema(db: &mut impl GenericClient) -> Result<(), Failure> {
    let rows = db.query(
        "select version, checksum from prio_migrations where set_name = $1 order by version",
        &[&super::schema::SET],
    )?;
    if rows.len() != super::schema::checksums().len() {
        return Err(unavailable("the Index migration ledger does not match this host").into());
    }
    for (n, (row, checksum)) in rows.iter().zip(super::schema::checksums()).enumerate() {
        if row.try_get::<_, i32>(0)? != n as i32 + 1 || row.try_get::<_, &str>(1)? != checksum {
            return Err(unavailable("the Index migration ledger does not match this host").into());
        }
    }
    let readiness = db.query_one(
        "select b.phase, r.phase from prio_index.legacy_backfill b
        cross join prio_index.relationship_backfill r where b.singleton and r.singleton",
        &[],
    )?;
    if readiness.try_get::<_, i32>(0)? != 5 || readiness.try_get::<_, i32>(1)? != 2 {
        return Err(unavailable("the Index migration is incomplete").into());
    }
    Ok(())
}

fn ticket(db: &mut impl GenericClient, binding: &Binding<'_>) -> Result<Ticket, Failure> {
    let path = binding.document.to_str().ok_or_else(denied)?;
    let sql = format!("select id, revision, acquisition_capabilities, max_items, max_bytes, max_seconds, interval_seconds
       from prio_index.worker_grant where principal = $1 and namespace = $2 and binding = $3
       and owner_document = $4 and document_sha256 = $5 and enabled and {AUTHORIZED}");
    let row = db
        .query_opt(
            &sql,
            &[
                &binding.principal,
                &binding.namespace,
                &binding.source,
                &path,
                &binding.digest,
            ],
        )?
        .ok_or_else(denied)?;
    let mut capabilities = row.try_get::<_, Vec<String>>(2)?;
    if capabilities
        .iter()
        .any(|grant| match grant.split_once(':') {
            Some(("fs.read", path)) => !Path::new(path).is_absolute(),
            Some(("git.content", binding)) => !valid_binding(binding),
            Some((
                "github.read" | "git.read" | "catalogue.host" | "catalogue.storage"
                | "catalogue.session",
                subject,
            )) => subject.is_empty(),
            _ => true,
        })
    {
        return Err(denied().into());
    }
    capabilities.push("index.write".to_string());
    Ok(Ticket {
        id: row.try_get(0)?,
        revision: row.try_get(1)?,
        doc: path.to_owned(),
        digest: binding.digest.to_owned(),
        max_items: row.try_get::<_, i32>(3)? as usize,
        max_bytes: row.try_get::<_, i64>(4)? as usize,
        max_seconds: row.try_get::<_, i32>(5)? as u64,
        interval_seconds: i64::from(row.try_get::<_, i32>(6)?),
        capabilities: Capabilities::parse(&capabilities),
    })
}

/// Ordered against revocation by a row lock held through publication.
pub(crate) fn fence(
    db: &mut impl GenericClient,
    ticket: &Ticket,
    namespace: &str,
    name: &str,
) -> Result<(), Failure> {
    if !db
        .query_one(
            "select prio_index.worker_policy_fence($1, $2, $3, $4, $5, $6)",
            &[
                &ticket.id,
                &ticket.revision,
                &namespace,
                &name,
                &ticket.doc,
                &ticket.digest,
            ],
        )?
        .try_get::<_, bool>(0)?
    {
        return Err(denied().into());
    }
    Ok(())
}

pub(crate) fn fence_legacy(db: &mut impl GenericClient) -> Result<(), Failure> {
    if !db
        .query_one("select prio_index.legacy_write_allowed()", &[])?
        .try_get::<_, bool>(0)?
    {
        return Err(denied().into());
    }
    Ok(())
}

pub(crate) fn fence_author(
    db: &mut impl GenericClient,
    namespace: &str,
    path: &str,
    digest: Option<&str>,
) -> Result<(), Failure> {
    if !db
        .query_one(
            "select prio_index.author_write_allowed($1, $2, $3)",
            &[&namespace, &path, &digest],
        )?
        .try_get::<_, bool>(0)?
    {
        return Err(denied().into());
    }
    Ok(())
}

pub(crate) fn legacy_enabled(db: &mut impl GenericClient) -> Result<(), Failure> {
    if db
        .query_one(
            "select require_scoped from prio_index.policy_mode where singleton",
            &[],
        )?
        .try_get(0)?
    {
        return Err(denied().into());
    }
    Ok(())
}

pub(crate) fn enable_writer(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
) -> Result<(), HostError> {
    session
        .run(cancel, |db| {
            require_schema(db)?;
            db.batch_execute("SET prio_index.writer_format = '3'")?;
            Ok(())
        })
        .map_err(map_error)
}

fn grant_lock(id: Uuid) -> i64 {
    let hash = Sha256::digest(format!("prio.index/worker/{id}").as_bytes());
    i64::from_be_bytes(hash[..8].try_into().expect("SHA-256 has 32 bytes"))
}

const QUEUE: &str =
    "insert into prio_index.worker_queue (grant_id, policy_revision) values ($1, $2)
    on conflict (grant_id) do update set policy_revision = excluded.policy_revision,
      pending = 0, completed = 0, claimed = null, due = clock_timestamp(), retry_after = '-infinity'
    where worker_queue.policy_revision is distinct from excluded.policy_revision";
const HINT: &str = "update prio_index.worker_queue
    set pending = greatest(pending, coalesce(claimed, completed) + 1)
    where grant_id = $1 and policy_revision = $2
      and pending < coalesce(claimed, completed) + 1";
const STATE: &str = "select pending, completed, claimed, due <= clock_timestamp(),
      retry_after > clock_timestamp(),
      greatest(ceil(extract(epoch from (case when retry_after > clock_timestamp() then retry_after else due end - clock_timestamp()))), 0)::bigint
    from prio_index.worker_queue where grant_id = $1 and policy_revision = $2 for update";
const CLAIM: &str =
    "update prio_index.worker_queue set pending = greatest(pending, $3), claimed = $3
    where grant_id = $1 and policy_revision = $2";
const DONE: &str = "update prio_index.worker_queue set completed = $3, claimed = null,
      retry_after = '-infinity', due = clock_timestamp() + $4::bigint * interval '1 second'
    where grant_id = $1 and policy_revision = $2 and claimed = $3";
const RETRY: &str = "update prio_index.worker_queue set retry_after = clock_timestamp() + $4::bigint * interval '1 second'
    where grant_id = $1 and policy_revision = $2 and claimed = $3";

/// What an invocation observed while processing its operator-authorized queue.
pub enum Tick {
    Idle { wait_seconds: u64 },
    Published(Json),
    Deferred(HostError),
    Failed(HostError),
}

fn next(row: &Row) -> Result<(Option<i64>, u64), postgres::Error> {
    let pending = row.try_get::<_, i64>(0)?;
    let completed = row.try_get::<_, i64>(1)?;
    let claimed = row.try_get::<_, Option<i64>>(2)?;
    let due = row.try_get::<_, bool>(3)?;
    let cooling = row.try_get::<_, bool>(4)?;
    let generation = (due || pending > completed)
        .then_some(claimed.unwrap_or_else(|| pending.max(completed + 1)));
    Ok((
        generation.filter(|_| !cooling),
        row.try_get::<_, i64>(5)?.max(0) as u64,
    ))
}

pub(crate) fn authorize(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Ticket, HostError> {
    verify_transport(config)?;
    let mut session = Session::open(config).map_err(map_error)?;
    session
        .run(cancel, |db| {
            require_schema(db)?;
            ticket(db, binding)
        })
        .map_err(map_error)
}

fn channel(id: Uuid) -> String {
    format!("prio_worker_{}", id.simple())
}

/// The listener is a wakeup optimization. A restart always reconciles a
/// fresh view and a dead listener forces the supervisor to resubscribe.
pub struct Wake {
    hint: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Wake {
    pub fn pending(&self) -> bool {
        self.hint.load(Ordering::Acquire)
    }

    pub fn acknowledge(&self) {
        self.hint.swap(false, Ordering::AcqRel);
    }

    pub fn disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn listen(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Wake, HostError> {
    verify_transport(config)?;
    let mut session = Session::open(config).map_err(map_error)?;
    let id = session
        .run(cancel, |db| {
            require_schema(db)?;
            let grant = ticket(db, binding)?;
            // Identifier derives only from an allocated UUID and an ASCII prefix.
            db.batch_execute(&format!("listen {}", channel(grant.id)))?;
            Ok(grant.id)
        })
        .map_err(map_error)?;
    let mut wake = Wake {
        hint: Arc::new(AtomicBool::new(false)),
        disconnected: Arc::new(AtomicBool::new(false)),
        stop: Arc::new(AtomicBool::new(false)),
        thread: None,
    };
    let (hint, disconnected, stop) = (
        wake.hint.clone(),
        wake.disconnected.clone(),
        wake.stop.clone(),
    );
    let expected = channel(id);
    wake.thread = Some(
        std::thread::Builder::new()
            .name("prio-index-wake".to_string())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let mut notifications = session.client().notifications();
                    match notifications.timeout_iter(Duration::from_secs(1)).next() {
                        Ok(Some(notification)) if notification.channel() == expected => {
                            hint.store(true, Ordering::Release)
                        }
                        Ok(_) => {}
                        Err(_) => {
                            disconnected.store(true, Ordering::Release);
                            hint.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            })
            .map_err(|_| unavailable("the Index could not start a wake listener"))?,
    );
    Ok(wake)
}

pub fn confirm(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), HostError> {
    authorize(config, binding, cancel).map(drop)
}

/// Reauthorize observation of one publisher's acquisition source before a
/// watched hint is read. A queue grant alone confers no acquisition access.
pub fn confirm_acquisition(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    capability: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), HostError> {
    authorize(config, binding, cancel)?.require_acquisition(capability)
}

/// Publish a coalesced invalidation without accessing the source. It may
/// arrive while a different process owns the outstanding claim.
pub fn invalidate(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), HostError> {
    verify_transport(config)?;
    let mut session = Session::open(config).map_err(map_error)?;
    session
        .run(cancel, |client| {
            let mut tx = client.transaction()?;
            require_schema(&mut tx)?;
            let ticket = ticket(&mut tx, binding)?;
            fence(&mut tx, &ticket, binding.namespace, binding.source)?;
            tx.execute(QUEUE, &[&ticket.id, &ticket.revision])?;
            if tx.execute(HINT, &[&ticket.id, &ticket.revision])? > 0 {
                tx.query_one("select pg_notify($1, '')", &[&channel(ticket.id)])?;
            }
            tx.commit()?;
            Ok(())
        })
        .map_err(map_error)
}

/// Claim one item, run its authorized reconciliation and settle the queue.
/// An unreliable acknowledgement leaves the claimed generation in place;
/// the next worker resubmits exactly the same idempotency key.
pub fn tick(
    config: &ConnectionConfig,
    binding: &Binding<'_>,
    cancel: &Arc<AtomicBool>,
    scan: impl FnOnce(&Ticket, &str) -> Result<Json, HostError>,
) -> Result<Tick, HostError> {
    verify_transport(config)?;
    let mut session = Session::open(config).map_err(map_error)?;
    let (ticket, claim, wait) = session
        .run(cancel, |client| {
            let mut tx = client.transaction()?;
            require_schema(&mut tx)?;
            let ticket = ticket(&mut tx, binding)?;
            if !tx
                .query_one("select pg_try_advisory_lock($1)", &[&grant_lock(ticket.id)])?
                .try_get::<_, bool>(0)?
            {
                return Err(HostError::new(
                    "index.worker_busy",
                    "another worker owns this reconciliation queue",
                )
                .retryable()
                .into());
            }
            fence(&mut tx, &ticket, binding.namespace, binding.source)?;
            tx.execute(QUEUE, &[&ticket.id, &ticket.revision])?;
            let row = tx.query_one(STATE, &[&ticket.id, &ticket.revision])?;
            let (generation, wait) = next(&row)?;
            if let Some(generation) = generation {
                tx.execute(CLAIM, &[&ticket.id, &ticket.revision, &generation])?;
            }
            tx.commit()?;
            Ok((ticket, generation, wait))
        })
        .map_err(map_error)?;
    let Some(claim) = claim else {
        return Ok(Tick::Idle { wait_seconds: wait });
    };
    let key = format!(
        "worker:{}:{}:{claim}",
        ticket.id.simple(),
        ticket.revision.simple()
    );
    let result = scan(&ticket, &key);
    // Cancellation ends the claim durably if the connection is still usable.
    let settling = Arc::new(AtomicBool::new(false));
    session
        .run(&settling, |client| {
            let mut tx = client.transaction()?;
            fence(&mut tx, &ticket, binding.namespace, binding.source)?;
            let retry = result.as_ref().is_err_and(|error| error.retryable);
            let delay = if retry {
                ticket.interval_seconds.min(30)
            } else {
                ticket.interval_seconds
            };
            let changed = tx.execute(
                if retry { RETRY } else { DONE },
                &[&ticket.id, &ticket.revision, &claim, &delay],
            )?;
            if changed != 1 {
                return Err(HostError::new("index.error", "the work claim was replaced").into());
            }
            tx.commit()?;
            Ok(())
        })
        .map_err(map_error)?;
    match result {
        Ok(value) => Ok(Tick::Published(value)),
        Err(error) if error.retryable => Ok(Tick::Deferred(error)),
        Err(error) => Ok(Tick::Failed(error)),
    }
}
