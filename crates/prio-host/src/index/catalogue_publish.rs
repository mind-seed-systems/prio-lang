//! The durable sink for trusted catalogue observation adapters. Publication
//! uses the same source locks, worker policy fence and evidence ledger as
//! the Index. A publisher never applies or overwrites authored declarations.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use postgres::{GenericClient, Row};
use serde_json::{Value as Json, json};
use uuid::Uuid;

use super::{store, worker};
use crate::config::ConnectionConfig;
use crate::error::HostError;
use crate::modules::db::{Failure, Session};

const MAX_BATCH_BYTES: usize = 65_536;
const MAX_CLAIMS: usize = 64;

fn denied() -> HostError {
    HostError::new(
        "index.policy_denied",
        "the Index policy did not authorize this publisher",
    )
}

fn conflict() -> HostError {
    HostError::new(
        "index.conflict",
        "the catalogue scope already has a different pinned owner or definition",
    )
}

fn invalid() -> HostError {
    HostError::new(
        "catalogue.invalid_observation",
        "the publisher returned an invalid observation batch",
    )
}

fn normalize_error(error: HostError) -> HostError {
    match error.kind.as_str() {
        "db.unavailable" | "db.timeout" => HostError::new(
            "index.unavailable",
            "the catalogue publisher could not reach its store",
        )
        .retryable(),
        kind if kind.starts_with("db.") => {
            HostError::new("index.error", "the catalogue publication failed")
        }
        _ => error,
    }
}

fn unix_now() -> Result<i64, HostError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .ok_or_else(|| {
            HostError::new(
                "catalogue.clock",
                "the publisher clock cannot timestamp observations",
            )
        })
}

const FIND_SOURCE: &str =
    "select id, owner_document, connector from prio_index.source where namespace=$1 and binding=$2";
const FIND_RECEIPT: &str =
    "select result from prio_index.catalogue_receipt where source_id=$1 and request_key=$2";
const PRIOR_BATCH: &str = "select p.body from prio_index.resource_current c
    join prio_index.revision r on r.resource_id=c.resource_id and r.sequence=c.revision_sequence
    join prio_index.payload p on p.id=r.payload_id
    where c.source_id=$1 and c.locator='record:observations' and c.presence='present'";

fn admitted_source(
    row: Row,
    binding: &worker::Binding<'_>,
    identity: &str,
    db: &mut impl GenericClient,
) -> Result<Uuid, Failure> {
    let source: Uuid = row.try_get(0)?;
    let owner: &str = row.try_get(1)?;
    let connector: &str = row.try_get(2)?;
    if Some(owner) != binding.document.to_str() || connector != "catalogue-publisher" {
        return Err(conflict().into());
    }
    let correct: bool = db
        .query_one(
            "select exists(select from prio_index.root where source_id=$1 and scope_key=$2)",
            &[&source, &identity],
        )?
        .try_get(0)?;
    if !correct {
        return Err(conflict().into());
    }
    Ok(source)
}

fn lock(db: &mut impl GenericClient, binding: &worker::Binding<'_>) -> Result<(), Failure> {
    let shared: bool = db
        .query_one(
            "select pg_try_advisory_lock_shared($1)",
            &[&store::lock_key("maintenance")],
        )?
        .try_get(0)?;
    let key = store::lock_key(&format!("source/{}/{}", binding.namespace, binding.source));
    if !shared
        || !db
            .query_one("select pg_try_advisory_lock($1)", &[&key])?
            .try_get::<_, bool>(0)?
    {
        return Err(HostError::new(
            "index.busy",
            "Index maintenance or this publisher is already active",
        )
        .retryable()
        .into());
    }
    Ok(())
}

fn kind_of(capability: &str) -> Option<&'static str> {
    match capability.split_once(':')?.0 {
        "catalogue.host" | "catalogue.storage" => Some("availability"),
        "git.read" => Some("git"),
        "catalogue.session" => Some("session"),
        _ => None,
    }
}

fn fields(value: &serde_json::Map<String, Json>, required: &[&str], optional: &[&str]) -> bool {
    required
        .iter()
        .all(|key| value.get(*key).is_some_and(|field| !field.is_null()))
        && value
            .keys()
            .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str()))
}

fn validate_subject(claim: &Json, capability: &str) -> bool {
    let Some((class, key)) = capability.split_once(':') else {
        return false;
    };
    match class {
        "catalogue.host" => {
            claim["subject"] == "host"
                && claim["host"] == key
                && claim["volume"].is_null()
                && claim["checkout"].is_null()
        }
        "catalogue.storage" => {
            claim["subject"] == "volume"
                && claim["volume"] == key
                && claim["host"].is_string()
                && claim["checkout"].is_null()
        }
        "git.read" => {
            claim["checkout"] == key && claim["dirty"].is_boolean() && claim["shallow"].is_boolean()
        }
        "catalogue.session" => {
            claim["session"] == key
                && claim["checkout"].is_string()
                && claim["state"].as_str().is_some_and(|state| {
                    matches!(
                        state,
                        "active" | "paused" | "completed" | "failed" | "unknown"
                    )
                })
        }
        _ => false,
    }
}

fn validate_claim(claim: &Json, kind: &str, capability: &str, checked: i64) -> bool {
    let Some(value) = claim.as_object() else {
        return false;
    };
    let required = match kind {
        "availability" => &[
            "kind",
            "project",
            "subject",
            "host",
            "availability",
            "observed_at",
            "expires_at",
        ][..],
        "git" => &[
            "kind",
            "project",
            "checkout",
            "dirty",
            "shallow",
            "observed_at",
            "expires_at",
        ],
        "session" => &[
            "kind",
            "project",
            "checkout",
            "session",
            "state",
            "observed_at",
            "expires_at",
        ],
        _ => return false,
    };
    let optional = match kind {
        "availability" => &["volume", "checkout"][..],
        "git" => &["branch", "revision", "divergence", "source_time"],
        "session" => &["task"],
        _ => &[],
    };
    if matches!(kind, "availability")
        && !claim["availability"]
            .as_str()
            .is_some_and(|state| matches!(state, "available" | "unavailable" | "unknown"))
    {
        return false;
    }
    let divergence = claim.get("divergence").filter(|value| !value.is_null());
    if let Some(value) = divergence
        && !value.as_object().is_some_and(|record| {
            fields(record, &["tracking_ref", "ahead", "behind"], &[])
                && value["tracking_ref"].is_string()
                && value["ahead"].as_u64().is_some()
                && value["behind"].as_u64().is_some()
        })
    {
        return false;
    }
    let times = claim["observed_at"]
        .as_i64()
        .zip(claim["expires_at"].as_i64());
    fields(value, required, optional)
        && claim["kind"] == kind
        && claim["project"].is_string()
        && validate_subject(claim, capability)
        && optional
            .iter()
            .filter(|name| **name != "divergence")
            .all(|name| claim[*name].is_null() || claim[*name].is_string())
        && times.is_some_and(|(observed, expires)| {
            observed >= 0
                && observed <= checked
                && expires
                    .checked_sub(observed)
                    .is_some_and(|ttl| (1..=86_400).contains(&ttl))
        })
}

fn validate_batch(
    batch: &Json,
    kind: &str,
    capability: &str,
    checked: i64,
    ticket: &worker::Ticket,
) -> Result<bool, HostError> {
    let body = batch.as_object().ok_or_else(invalid)?;
    if !fields(
        body,
        &["version", "kind", "state", "checked_at", "observations"],
        &[],
    ) || batch["version"] != "catalogue-observation/1"
        || batch["kind"] != kind
        || batch["checked_at"] != checked
    {
        return Err(invalid());
    }
    let observations = batch["observations"].as_array().ok_or_else(invalid)?;
    let unavailable = batch["state"] == "unavailable";
    if (!unavailable && batch["state"] != "available")
        || (unavailable && !observations.is_empty())
        || observations.len() > MAX_CLAIMS.min(ticket.max_items)
        || !observations
            .iter()
            .all(|value| validate_claim(value, kind, capability, checked))
    {
        return Err(invalid());
    }
    if batch.to_string().len() > MAX_BATCH_BYTES.min(ticket.max_bytes) {
        return Err(HostError::new(
            "index.budget",
            "the catalogue observation exceeds its byte budget",
        ));
    }
    Ok(unavailable)
}

fn older_session(previous: &Json, incoming: &Json) -> bool {
    previous["kind"] == "session"
        && previous["observations"][0]["observed_at"]
            .as_i64()
            .zip(incoming["observations"][0]["observed_at"].as_i64())
            .is_some_and(|(retained, received)| received < retained)
}

fn prior_batch(
    db: &mut impl GenericClient,
    source: Uuid,
    now: i64,
) -> Result<Option<Json>, Failure> {
    let Some(row) = db.query_opt(PRIOR_BATCH, &[&source])? else {
        return Ok(None);
    };
    let payload: &str = row.try_get(0)?;
    let envelope: Json = serde_json::from_str(payload).map_err(|_| invalid())?;
    let previous = envelope.get("data").ok_or_else(invalid)?;
    if previous["checked_at"]
        .as_i64()
        .is_none_or(|before| before > now)
    {
        return Err(HostError::new(
            "catalogue.clock",
            "the publisher clock precedes its last retained publication",
        )
        .into());
    }
    Ok(Some(previous.clone()))
}

/// The exact independent acquisition grant and stable evidence subject.
/// The identity digest excludes refresh parameters and physical locators.
pub struct Acquisition<'a> {
    pub capability: &'a str,
    pub identity: &'a str,
}

/// Acquire, authorize and commit one batch under a claimed worker ticket.
/// A retry of the same key returns the original receipt before acquisition.
/// Route `acquire` to an operator-configured adapter for `capability`.
pub fn publish(
    config: &ConnectionConfig,
    binding: &worker::Binding<'_>,
    ticket: &worker::Ticket,
    key: &str,
    acquisition: &Acquisition<'_>,
    cancel: &Arc<AtomicBool>,
    acquire: impl FnOnce(i64) -> Result<Json, HostError>,
) -> Result<Json, HostError> {
    ticket.require_binding(binding)?;
    ticket.require_acquisition(acquisition.capability)?;
    worker::verify_transport(config)?;
    let kind = kind_of(acquisition.capability).ok_or_else(denied)?;
    if !binding.source.starts_with("catalogue:") || binding.source == "catalogue:" {
        return Err(denied());
    }
    let owner = binding.document.to_str().ok_or_else(denied)?;
    let mut session = Session::open(config).map_err(normalize_error)?;
    let (source, replay) = session
        .run(cancel, |db| {
            worker::require_schema(db)?;
            lock(db, binding)?;
            let mut tx = db.transaction()?;
            worker::fence(&mut tx, ticket, binding.namespace, binding.source)?;
            let source = tx
                .query_opt(FIND_SOURCE, &[&binding.namespace, &binding.source])?
                .map(|row| admitted_source(row, binding, acquisition.identity, &mut tx))
                .transpose()?;
            let receipt = source
                .map(|source| tx.query_opt(FIND_RECEIPT, &[&source, &key]))
                .transpose()?
                .flatten()
                .map(|row| row.try_get::<_, Json>(0))
                .transpose()?;
            tx.commit()?;
            Ok((source, receipt))
        })
        .map_err(normalize_error)?;
    if let Some(replay) = replay {
        return Ok(replay);
    }
    let started = Instant::now();
    let now = unix_now()?;
    let mut batch = acquire(now)?;
    let unavailable = validate_batch(&batch, kind, acquisition.capability, now, ticket)?;
    if cancel.load(Ordering::Acquire) {
        return Err(HostError::new(
            "cancelled",
            "the catalogue acquisition was cancelled",
        ));
    }
    if started.elapsed().as_secs() >= ticket.max_seconds {
        return Err(HostError::new(
            "index.budget",
            "the catalogue acquisition exceeded its time budget",
        ));
    }
    session.run(cancel, |db| {
        let mut tx = db.transaction()?;
        worker::fence(&mut tx, ticket, binding.namespace, binding.source)?;
        let source = if let Some(source) = source {
            if let Some(previous) = prior_batch(&mut tx, source, now)?
                && (unavailable || older_session(&previous, &batch)) {
                batch["state"] = json!("unavailable");
                batch["observations"] = previous["observations"].clone();
            }
            source
        } else {
            tx.query_one("insert into prio_index.source (namespace,binding,owner_document,connector,classification)
                values ($1,$2,$3,'catalogue-publisher','private') returning id",
                &[&binding.namespace, &binding.source, &owner])?.try_get(0)?
        };
        let body = json!({"name":"observations","schema":"ObservationBatch","data":batch}).to_string();
        if body.len() > MAX_BATCH_BYTES.min(ticket.max_bytes) {
            return Err(HostError::new("index.budget", "the catalogue observation exceeds its retained payload budget").into());
        }
        let root: Uuid = tx.query_one("select prio_index.ensure_root($1,$2,'observations')", &[&source, &acquisition.identity])?.try_get(0)?;
        let publication: i64 = tx.query_one("select prio_index.publish_evidence('catalogue-observation')", &[])?.try_get(0)?;
        let resource: Uuid = tx.query_one("select prio_index.record_catalogue_batch($1,$2,$3,$4,$5)",
            &[&source, &root, &publication, &now, &body])?.try_get(0)?;
        tx.execute("update prio_index.source set last_publication=$1 where id=$2", &[&publication, &source])?;
        let revision: i64 = tx.query_one("select revision_sequence from prio_index.resource_current where resource_id=$1", &[&resource])?.try_get(0)?;
        let index: Uuid = tx.query_one("select id from prio_index.instance where singleton", &[])?.try_get(0)?;
        let result = json!({"scope":format!("{}/{}",binding.namespace,binding.source),
            "reference":{"index_id":index.to_string(),"resource_id":resource.to_string()},
            "revision":revision,"state":batch["state"],"checked_at":now});
        tx.execute("insert into prio_index.catalogue_receipt (source_id,request_key,published_at,result) values ($1,$2,$3,$4)",
            &[&source, &key, &publication, &result])?;
        tx.commit()?;
        Ok(result)
    }).map_err(normalize_error)
}
