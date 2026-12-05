//! Storing what the reading layer produces, and reading it back.
//!
//! The index is the host's own database. Everything here runs on a
//! [`Session`] of the index's connection, never on a connection of the
//! program, and every statement is fixed text: what was read from a source
//! reaches the database as parameters only.
//!
//! A scan is incremental. It compares each file it meets with what is
//! stored: unchanged content is only marked as seen, new and changed content
//! is stored and extracted again. It concludes that a document was deleted
//! only from a walk that read the whole tree; a walk that did not deletes
//! nothing, and says how many documents it could not confirm.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use postgres::{Client, GenericClient, Row, Statement};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};

use super::extract::{self, Element, Extract, Outcome};
use super::glob::Filter;
use super::scan_fs::{self, Entry, Next};
use super::schema;
use crate::config::ConnectionConfig;
use crate::error::HostError;
use crate::modules::core::sha256_hex;
use crate::modules::db::{self, Failure, Session};
use crate::modules::github::IndexScan;

mod staging;

/// How many documents one statement marks as seen or deleted.
const BATCH: usize = 1_000;

// Each batch has its own transaction and commits its resume point with the
// imported rows. The migration fence keeps the legacy input immutable.
const BACKFILL_BATCH: i32 = 128;
const EVIDENCE_WRITER: &str = "SET prio_index.writer_format = '3'";
const PUBLISH_SCAN_EVIDENCE: &str = "select prio_index.publish_scan_evidence($1)";

fn cancelled() -> HostError {
    HostError::new("cancelled", "the run was cancelled")
}

/// An error of the index's database as a program sees it: the index is not
/// a connection of the program's, so its failures are the index's.
fn stored(mut error: HostError) -> HostError {
    match error.kind.as_str() {
        "db.unavailable" => {
            error.kind = "index.unavailable".to_string();
            error.retryable = true;
            error.message = format!("the index cannot be reached: {}", error.message);
        }
        kind if kind.starts_with("db.") => {
            error.kind = "index.error".to_string();
            error.message = format!("the index's database: {}", error.message);
        }
        _ => {}
    }
    error
}

/// A lock that one session of the index holds at a time, named by a text.
pub(crate) fn lock_key(name: &str) -> i64 {
    let digest = Sha256::digest(format!("prio.index/{name}").as_bytes());
    let mut key = [0u8; 8];
    key.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(key)
}

/// Text from content that is stored as a message: PostgreSQL text holds no
/// zero character, so one is written as a visible escape.
fn without_nul(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', "\\u{0}"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether a value holds the zero character anywhere, which `jsonb` cannot.
fn holds_nul(value: &Json) -> bool {
    match value {
        Json::String(text) => text.contains('\0'),
        Json::Array(items) => items.iter().any(holds_nul),
        Json::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || holds_nul(value)),
        _ => false,
    }
}

// ----- the tables ----------------------------------------------------------

/// Verifies an initialized store without taking maintenance ownership.
/// Schema installation and resumable backfill use the exclusive lock.
pub fn migrate(session: &mut Session, cancel: &Arc<AtomicBool>) -> Result<(), HostError> {
    let steps = schema::steps();
    let steps = db::read_steps(&steps)?;
    let version = steps.len() as i32;
    let ready = session
        .run(cancel, |client| {
            let has_ledger: bool = client
                .query_one("select to_regclass('prio_migrations') is not null", &[])?
                .try_get(0)?;
            if !has_ledger {
                return Ok(false);
            }
            let current: i32 = client
                .query_one(
                    "select coalesce(max(version), 0) from prio_migrations where set_name = $1",
                    &[&schema::SET],
                )?
                .try_get(0)?;
            if current > version {
                return Err(newer_store(current, version).into());
            }
            if current < version {
                return Ok(false);
            }
            Ok(client
                .query_one(
                    "select b.phase = 5 and r.phase = 2 from prio_index.legacy_backfill b
                 cross join prio_index.relationship_backfill r where b.singleton and r.singleton",
                    &[],
                )?
                .try_get(0)?)
        })
        .map_err(stored)?;
    let maintenance = maintenance_key();
    if !ready {
        session
            .run(cancel, |client| {
                client.execute("select pg_advisory_lock($1)", &[&maintenance])?;
                Ok(())
            })
            .map_err(stored)?;
    }
    let result = finish_migration(session, cancel, &steps, !ready);
    if !ready && !session.is_lost() {
        let _ = session.client().query_one(UNLOCK, &[&maintenance]);
    }
    result
}

fn newer_store(current: i32, version: i32) -> HostError {
    HostError::new(
        "index.unavailable",
        format!(
            "the index was set up by a newer host: its tables are at version {current} of '{}', and this host knows {version} of them",
            schema::SET,
        ),
    )
}

fn finish_migration(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    steps: &[db::MigrationStep<'_>],
    backfill: bool,
) -> Result<(), HostError> {
    let report = session
        .migrate(cancel, schema::SET, steps)
        .map_err(stored)?;
    let current = report["current"].as_i64().unwrap_or(0) as i32;
    if current > steps.len() as i32 {
        return Err(newer_store(current, steps.len() as i32));
    }
    session
        .run(cancel, |client| {
            if backfill {
                for batch in [
                    "select prio_index.backfill_evidence($1)",
                    "select prio_index.backfill_relationships($1)",
                ] {
                    while !client
                        .query_one(batch, &[&BACKFILL_BATCH])?
                        .try_get::<_, bool>(0)?
                    {
                        if cancel.load(Ordering::SeqCst) {
                            return Err(cancelled().into());
                        }
                    }
                }
            }
            client.batch_execute(EVIDENCE_WRITER)?;
            Ok(())
        })
        .map_err(stored)
}

// ----- scanning -------------------------------------------------------------

pub(crate) const MAX_SCAN_FILE_BYTES: u64 = staging::FILE_BYTES;

/// What one scan reads, and where it puts it.
pub(crate) struct ScanPlan<'a> {
    pub namespace: &'a str,
    /// The name of the declaration, which is the name of the source.
    pub name: &'a str,
    /// The document that declares the source.
    pub declared_in: &'a str,
    /// The declaration, as the manifest of the program has it.
    pub declaration: &'a Json,
    pub visibility: &'a str,
    pub filter: &'a Filter,
    pub max_file_bytes: u64,
    /// The extractors of the declaration, each with its version.
    pub extractors: &'a [(&'static str, u32)],
    pub request: Option<&'a str>,
    pub worker: Option<&'a super::worker::Ticket>,
    pub run_id: &'a str,
}

type Visit<'a> = dyn FnMut(&str, u64, &str, Entry) -> Next + 'a;
type Acquire<'a> = dyn FnOnce(Instant, &mut Visit<'_>) -> Result<IndexScan, HostError> + 'a;
type AcquireGit<'a> =
    dyn FnOnce(Instant) -> Result<crate::modules::git_observation::GitSnapshot, HostError> + 'a;

pub(crate) enum ScanInput<'a> {
    FileSystem {
        root: &'a Path,
        base: &'a Path,
    },
    GitHub {
        owner: &'a str,
        acquire: Box<Acquire<'a>>,
    },
    LocalGit {
        selection: &'a str,
        acquire: Box<AcquireGit<'a>>,
    },
}

impl ScanInput<'_> {
    fn identity(&self) -> (&'static str, Cow<'_, str>) {
        match self {
            Self::FileSystem { root, .. } => ("fs", root.to_string_lossy()),
            Self::GitHub { owner, .. } => ("github", Cow::Borrowed(owner)),
            Self::LocalGit { selection, .. } => ("local-git", Cow::Borrowed(selection)),
        }
    }
}

const TRY_LOCK: &str = "select pg_try_advisory_lock($1)";
const UNLOCK: &str = "select pg_advisory_unlock($1)";
const TRY_SHARED: &str = "select pg_try_advisory_lock_shared($1)";
const UNLOCK_SHARED: &str = "select pg_advisory_unlock_shared($1)";
const XACT_SHARED: &str = "select pg_advisory_xact_lock_shared($1)";

fn maintenance_key() -> i64 {
    lock_key("maintenance")
}

fn maintenance_busy() -> HostError {
    HostError::new(
        "index.busy",
        "Index maintenance or reconciliation is in progress",
    )
    .retryable()
}

fn fence(client: &mut impl GenericClient, plan: &ScanPlan<'_>) -> Result<(), Failure> {
    match plan.worker {
        Some(ticket) => super::worker::fence(client, ticket, plan.namespace, plan.name),
        None => super::worker::fence_legacy(client),
    }
}
const UPSERT_SOURCE: &str = "insert into prio_index.sources \
     (namespace, name, kind, location, visibility, declared_in, declaration) \
     values ($1, $2, $3, $4, $5, $6, $7) \
     on conflict (namespace, name) do nothing returning id";
const PUBLISH_SOURCE: &str = "update prio_index.sources set kind = $2, location = $3, \
     visibility = $4, declaration = $5 where id = $1";
const DECLARED_IN: &str = "select id, declared_in, kind, location from prio_index.sources where namespace = $1 and name = $2";
// With the lock of the source held, a scan of it that is still `running`
// belongs to a host that stopped before it could finish.
const ABANDONED: &str = "update prio_index.scans set status = 'failed', ended_at = clock_timestamp(), \
     reason = 'the scan did not finish: the host that ran it stopped before it could record an outcome' \
     where source = $1 and status = 'running' returning id";
const START: &str = "insert into prio_index.scans (source, run_id, status, configuration, base_generation) \
     values ($1, $2, 'running', $3, (select greatest(last_publication, last_projection) \
         from prio_index.source where legacy_id = $1)) returning id";
const ATTEMPT_FENCE: &str = "select a.status = 'running' and a.base_generation is not distinct from \
     greatest(s.last_publication, s.last_projection) from prio_index.scans a \
     left join prio_index.source s on s.legacy_id = a.source \
     where a.source = $1 and a.id = $2 for update of a";
const FINISH: &str = "update prio_index.scans set status = $2, complete = $3, ended_at = clock_timestamp(), \
     seen = $4, added = $5, changed = $6, unchanged = $7, deleted = $8, unreadable = $9, \
     unconfirmed = $10, problems = $11, coverage = $12 where id = $1";
const FAIL: &str = "update prio_index.scans set status = 'failed', complete = null, \
     ended_at = clock_timestamp(), reason = $2 where id = $1 and status = 'running' returning id";
const UNSEEN: &str = "select id, path, scope from prio_index.documents \
     where source = $1 and state = 'present' and last_seen <> $2 and id > $3 order by id limit $4";
const INSERT_READ: &str = "insert into prio_index.documents \
     (source, path, state, status, bytes, sha256, \"binary\", text, retrieved_at, first_seen, last_seen, \
      verified_by, scope, revision, visibility, search, evidence_seen_at) \
     values ($1, $2, 'present', 'read', $3, $4, $5, $6, $11, $7, $7, \
      $7, $8, $9, $10, prio_index.search_vector($6), $11) returning id";
const INSERT_UNREAD: &str = "insert into prio_index.documents \
     (source, path, state, status, reason, bytes, first_seen, last_seen, scope, visibility, evidence_seen_at) \
     values ($1, $2, 'present', $3, $4, $5, $6, $6, $7, $8, $9)";
// New content for a document: one that changed, or one that is seen again
// after it was deleted, which starts anew.
const UPDATE_CONTENT: &str = "update prio_index.documents set \
     first_seen = case when state = 'deleted' then $6 else first_seen end, \
     state = 'present', deleted_by = null, status = 'read', reason = null, bytes = $2, \
     sha256 = $3, \"binary\" = $4, text = $5, retrieved_at = $10, last_seen = $6, \
     verified_by = $6, scope = $7, revision = $8, visibility = $9, search = prio_index.search_vector($5), \
     evidence_seen_at = $10 where id = $1";
// The same bytes establish a new verification without repeating extraction.
const UPDATE_STATUS: &str = "update prio_index.documents set status = 'read', reason = null, \
     bytes = $2, last_seen = $3, verified_by = $3, revision = $4, visibility = $5, \
     evidence_seen_at = $6 where id = $1";
// Not read this time: what was read before stays.
const UPDATE_UNREAD: &str = "update prio_index.documents set status = $2, reason = $3, \
     bytes = coalesce($4, bytes), last_seen = $5, visibility = $6, \
     evidence_seen_at = $7 where id = $1";
// Seen again after it was deleted, and not read: it starts anew, without
// content.
const RENEW_UNREAD: &str = "update prio_index.documents set state = 'present', deleted_by = null, \
     first_seen = $5, last_seen = $5, status = $2, reason = $3, bytes = $4, sha256 = null, \
     \"binary\" = null, text = null, retrieved_at = null, verified_by = null, \
     scope = $6, revision = null, visibility = $7, search = null, \
     evidence_seen_at = $8 where id = $1";
// A deleted document keeps what says that it was there, not its content.
const MARK_DELETED: &str = "update prio_index.documents set state = 'deleted', deleted_by = $1, \
     text = null, search = null where id = any($2)";
const DELETE_EXTRACTS: &str = "delete from prio_index.extracts where document = $1";
const DELETE_EXTRACTS_OF: &str = "delete from prio_index.extracts where document = any($1)";
const INSERT_EXTRACT: &str = "insert into prio_index.extracts \
     (document, extractor, version, status, note, elements, scan, run_id) \
     select $1, name.extractor, name.version, name.status, name.note, name.elements, $3, $4 \
     from jsonb_to_recordset($2) as name(extractor text, version integer, status text, note text, elements jsonb)";

/// The statements of a scan, prepared once for it.
struct Statements {
    insert_read: Statement,
    insert_unread: Statement,
    update_content: Statement,
    update_status: Statement,
    update_unread: Statement,
    renew_unread: Statement,
    mark_deleted: Statement,
    delete_extracts: Statement,
    delete_extracts_of: Statement,
    insert_extract: Statement,
}

impl Statements {
    fn prepare(client: &mut Client) -> Result<Statements, postgres::Error> {
        Ok(Statements {
            insert_read: client.prepare(INSERT_READ)?,
            insert_unread: client.prepare(INSERT_UNREAD)?,
            update_content: client.prepare(UPDATE_CONTENT)?,
            update_status: client.prepare(UPDATE_STATUS)?,
            update_unread: client.prepare(UPDATE_UNREAD)?,
            renew_unread: client.prepare(RENEW_UNREAD)?,
            mark_deleted: client.prepare(MARK_DELETED)?,
            delete_extracts: client.prepare(DELETE_EXTRACTS)?,
            delete_extracts_of: client.prepare(DELETE_EXTRACTS_OF)?,
            insert_extract: client.prepare(INSERT_EXTRACT)?,
        })
    }
}

/// How the entries of a walk were taken. Every entry seen is exactly one of
/// added, changed, unchanged or unreadable.
#[derive(Default)]
struct Counts {
    seen: i64,
    added: i64,
    changed: i64,
    unchanged: i64,
    deleted: i64,
    unreadable: i64,
    unconfirmed: i64,
}

/// The columns of an extract's outcome: its note, and its elements. An
/// extract whose elements hold a character the database cannot store is
/// recorded as failed, with the reason.
fn outcome_columns(outcome: &Outcome) -> (&'static str, Option<Cow<'_, str>>, Json) {
    match outcome {
        Outcome::Ok { elements, note } => {
            let elements = Json::Array(elements.iter().map(element_json).collect());
            if holds_nul(&elements) {
                return (
                    "failed",
                    Some(Cow::Borrowed(
                        "a name or a value it found holds the character U+0000, which the index cannot store",
                    )),
                    Json::Array(Vec::new()),
                );
            }
            ("ok", note.as_deref().map(without_nul), elements)
        }
        Outcome::NotApplicable => ("not-applicable", None, Json::Array(Vec::new())),
        Outcome::Failed(reason) => ("failed", Some(without_nul(reason)), Json::Array(Vec::new())),
    }
}

fn element_json(element: &Element) -> Json {
    let mut object = Map::new();
    object.insert("kind".to_string(), Json::String(element.kind.clone()));
    if let Some(name) = &element.name {
        object.insert("name".to_string(), Json::String(name.clone()));
    }
    if let Some(line) = element.line {
        object.insert("line".to_string(), Json::from(line));
    }
    object.insert("data".to_string(), element.data.clone());
    Json::Object(object)
}

fn insert_extract(
    client: &mut Client,
    statement: &Statement,
    document: i64,
    extract: &Extract,
    scan: Option<i64>,
    run_id: &str,
) -> Result<u64, postgres::Error> {
    let (status, note, elements) = outcome_columns(&extract.outcome);
    let version = i32::try_from(extract.version).unwrap_or(i32::MAX);
    client.execute(
        statement,
        &[
            &document,
            &extract.extractor,
            &version,
            &status,
            &note.as_deref(),
            &elements,
            &scan,
            &run_id,
        ],
    )
}

/// Publishes prepared file observations without reading source contents or
/// running extractors in the publication transaction.
struct Recorder<'a, 'p> {
    client: &'a mut Client,
    statements: &'a Statements,
    plan: &'a ScanPlan<'p>,
    source: i64,
    scan: i64,
    counts: Counts,
}

impl Recorder<'_, '_> {
    fn record(&mut self, row: &Row) -> Result<(), postgres::Error> {
        let path: &str = row.try_get(0)?;
        let scope: &str = row.try_get(1)?;
        let revision: Option<&str> = row.try_get(2)?;
        let observed_at: SystemTime = row.try_get(3)?;
        let previous: Option<i64> = row.try_get(4)?;
        let present: bool = row.try_get(5)?;
        let comparable: bool = row.try_get(6)?;
        let unchanged: bool = row.try_get(7)?;
        let status: &str = row.try_get(8)?;
        let reason: Option<&str> = row.try_get(9)?;
        let bytes: Option<i64> = row.try_get(10)?;
        let hash: Option<&str> = row.try_get(11)?;
        let body: Option<&str> = row.try_get(12)?;
        let extracts: Option<Json> = row.try_get(13)?;
        let st = self.statements;
        let (source, scan, class) = (self.source, self.scan, self.plan.visibility);
        self.counts.seen += 1;
        if status != "read" {
            self.counts.unreadable += 1;
            return match previous {
                Some(id) if comparable => self.client.execute(
                    &st.update_unread,
                    &[&id, &status, &reason, &bytes, &scan, &class, &observed_at],
                ),
                Some(id) => {
                    self.client.execute(&st.delete_extracts, &[&id])?;
                    self.client.execute(
                        &st.renew_unread,
                        &[
                            &id,
                            &status,
                            &reason,
                            &bytes,
                            &scan,
                            &scope,
                            &class,
                            &observed_at,
                        ],
                    )
                }
                None => self.client.execute(
                    &st.insert_unread,
                    &[
                        &source,
                        &path,
                        &status,
                        &reason,
                        &bytes,
                        &scan,
                        &scope,
                        &class,
                        &observed_at,
                    ],
                ),
            }
            .map(|_| ());
        }
        let binary = body.is_none();
        let id = match previous {
            Some(id) if unchanged => {
                self.counts.unchanged += 1;
                self.client.execute(
                    &st.update_status,
                    &[&id, &bytes, &scan, &revision, &class, &observed_at],
                )?;
                id
            }
            Some(id) => {
                self.counts.changed += i64::from(present);
                self.counts.added += i64::from(!present);
                self.client.execute(
                    &st.update_content,
                    &[
                        &id,
                        &bytes,
                        &hash,
                        &binary,
                        &body,
                        &scan,
                        &scope,
                        &revision,
                        &class,
                        &observed_at,
                    ],
                )?;
                id
            }
            None => {
                self.counts.added += 1;
                self.client
                    .query_one(
                        &st.insert_read,
                        &[
                            &source,
                            &path,
                            &bytes,
                            &hash,
                            &binary,
                            &body,
                            &scan,
                            &scope,
                            &revision,
                            &class,
                            &observed_at,
                        ],
                    )?
                    .try_get(0)?
            }
        };
        if let Some(extracts) = extracts {
            if previous.is_some() {
                self.client.execute(&st.delete_extracts, &[&id])?;
            }
            self.client.execute(
                &st.insert_extract,
                &[&id, &extracts, &scan, &self.plan.run_id],
            )?;
        }
        Ok(())
    }
}

/// Stages one attempt with the maintenance and source locks held, then
/// publishes its result atomically on the same connection.
pub(crate) fn scan(
    session: &mut Session,
    config: &ConnectionConfig,
    plan: &ScanPlan<'_>,
    input: ScanInput<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Json, HostError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let key = lock_key(&format!("source/{}/{}", plan.namespace, plan.name));
    let maintenance = maintenance_key();
    let shared = session
        .client()
        .query_one(TRY_SHARED, &[&maintenance])
        .and_then(|row| row.try_get(0));
    match shared {
        Ok(true) => {}
        Ok(false) => return Err(maintenance_busy()),
        Err(error) => return Err(stored(session.failure(&error, cancel))),
    }
    let locked = session
        .client()
        .query_one(TRY_LOCK, &[&key])
        .and_then(|row| row.try_get(0));
    let has_source = matches!(&locked, Ok(true));
    let outcome = match locked {
        Ok(true) => scan_locked(session, config, plan, input, cancel),
        Ok(false) => Err(HostError::new(
            "index.busy",
            format!(
                "another scan of '{}' is in progress; a source is scanned by one run at a time",
                plan.name,
            ),
        )
        .retryable()
        .with("source", plan.name)),
        Err(error) => Err(stored(session.failure(&error, cancel))),
    };
    if !session.is_lost() {
        if has_source {
            let _ = session.client().query_one(UNLOCK, &[&key]);
        }
        let _ = session.client().query_one(UNLOCK_SHARED, &[&maintenance]);
    }
    outcome
}

fn scan_locked(
    session: &mut Session,
    config: &ConnectionConfig,
    plan: &ScanPlan<'_>,
    input: ScanInput<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Json, HostError> {
    let (kind, location) = input.identity();
    let location = location.into_owned();
    let configuration = json!({
        "kind": kind, "location": location, "declaration": plan.declaration,
    });
    let attempt = match session.run(cancel, |client| {
        begin_scan(client, plan, kind, &location, &configuration)
    }) {
        Ok(Claim::Start(attempt)) => attempt,
        Ok(Claim::Replay(result)) => return Ok(result),
        Ok(Claim::Terminal(error)) => return Err(error),
        Err(error) => {
            session.end_transaction();
            return Err(stored(error));
        }
    };
    let outcome = session.run(cancel, |client| {
        let mut stage = staging::Stage::open(client, plan, attempt.source)?;
        let filesystem = match &input {
            ScanInput::FileSystem { root, base } => Some((*root, *base)),
            ScanInput::GitHub { .. } | ScanInput::LocalGit { .. } => None,
        };
        let coverage = match input {
            ScanInput::FileSystem { root, base } => {
                walk_filesystem(&mut stage, plan, root, base, cancel)?
            }
            ScanInput::GitHub { acquire, .. } => walk_github(&mut stage, acquire, cancel)?,
            ScanInput::LocalGit { selection, acquire } => {
                walk_local_git(&mut stage, plan, selection, acquire, cancel)?
            }
        };
        let (batches, budget) = stage.finish(cancel)?;
        if let Some((root, base)) = filesystem {
            let failed = |problem: String| filesystem_error(plan.name, &problem);
            let current = scan_fs::open_root(base, root).map_err(&failed)?;
            if !coverage
                .scopes
                .contains(&filesystem_scope(&current, root).map_err(failed)?)
            {
                return Err(filesystem_error(
                    plan.name,
                    "the filesystem root was replaced during the scan",
                )
                .into());
            }
        }
        let prepared = Prepared {
            coverage,
            batches,
            budget,
        };
        publish(client, plan, attempt, prepared, (kind, &location), cancel)
    });
    if !session.is_lost() {
        if outcome.is_err() {
            session.end_transaction();
        }
        let _ = session.client().batch_execute(staging::DISCARD);
    }
    let error = match outcome {
        Ok(result) => return Ok(result),
        Err(error) => stored(error),
    };
    let reason = if error.kind == "cancelled" {
        "the run was cancelled".to_string()
    } else {
        error.message.clone()
    };
    let key = lock_key(&format!("source/{}/{}", plan.namespace, plan.name));
    record_failure(session, config, plan, key, attempt.id, &reason, &error);
    Err(error.with("scan", attempt.id).with("source", plan.name))
}

#[derive(Clone, Copy)]
struct Attempt {
    source: i64,
    id: i64,
}

enum Claim {
    Start(Attempt),
    Replay(Json),
    Terminal(HostError),
}

const REGISTER_REQUEST: &str = "insert into prio_index.reconciliation_request
     (source, request_key, configuration, state, attempts) values ($1, $2, $3, 'queued', 0)
     on conflict (source, request_key) do nothing";
const REQUEST: &str =
    "select state, result, configuration = $3 from prio_index.reconciliation_request
     where source = $1 and request_key = $2";
const RECOVER_REQUEST: &str = "update prio_index.reconciliation_request r
     set state = case when r.attempts >= 3 then 'exhausted' else 'queued' end
     from prio_index.scans a where r.source = $1 and r.request_key = $2 and r.state = 'claimed'
     and a.id = r.attempt and a.status = 'failed' returning r.state";
const CLAIM_REQUEST: &str = "update prio_index.reconciliation_request
     set state = 'claimed', attempts = attempts + 1, attempt = $3 where source = $1 and request_key = $2
     and state = 'queued'";
const COMPLETE_REQUEST: &str = "update prio_index.reconciliation_request
     set state = 'complete', result = $2 where attempt = $1 and state = 'claimed'";
const FAIL_REQUEST: &str = "update prio_index.reconciliation_request
     set state = case when $2 and attempts >= 3 then 'exhausted' when $2 then 'queued' else $3 end
     where attempt = $1 and state = 'claimed'";

/// Brings the source's row up to date and records the scan as running, in a
/// transaction of its own. A source of the namespace that another document
/// declares is not this document's to scan.
fn begin_scan(
    client: &mut Client,
    plan: &ScanPlan<'_>,
    kind: &str,
    location: &str,
    configuration: &Json,
) -> Result<Claim, Failure> {
    let mut tx = client.transaction()?;
    fence(&mut tx, plan)?;
    let row = tx.query_opt(
        UPSERT_SOURCE,
        &[
            &plan.namespace,
            &plan.name,
            &kind,
            &location,
            &plan.visibility,
            &plan.declared_in,
            plan.declaration,
        ],
    )?;
    let source = if let Some(row) = row {
        row.try_get(0)?
    } else {
        let existing = tx.query_one(DECLARED_IN, &[&plan.namespace, &plan.name])?;
        let owner: &str = existing.try_get(1)?;
        if owner != plan.declared_in {
            if plan.worker.is_some() {
                return Err(HostError::new(
                    "index.conflict",
                    "the worker does not own this Index source",
                )
                .into());
            }
            return Err(HostError::new(
                "index.conflict",
                format!("the source '{}' of namespace '{}' is declared by another document, {owner}; a name is declared once in a namespace", plan.name, plan.namespace),
            ).with("namespace", plan.namespace).with("source", plan.name).with("declared_in", owner).into());
        }
        let previous_kind: &str = existing.try_get(2)?;
        let previous_location: &str = existing.try_get(3)?;
        if (kind == "local-git" || previous_kind == "local-git")
            && (kind != previous_kind || location != previous_location)
        {
            return Err(HostError::new(
                "index.conflict",
                "a local Git Index source keeps its original checkout and exact path selection",
            )
            .into());
        }
        existing.try_get(0)?
    };
    for row in tx.query(ABANDONED, &[&source])? {
        let abandoned: i64 = row.try_get(0)?;
        tx.execute(PUBLISH_SCAN_EVIDENCE, &[&abandoned])?;
        tx.execute(FAIL_REQUEST, &[&abandoned, &true, &"failed"])?;
    }
    if let Some(request) = plan.request {
        tx.execute(REGISTER_REQUEST, &[&source, &request, configuration])?;
        let recorded = tx.query_one(REQUEST, &[&source, &request, configuration])?;
        let mut state: String = recorded.try_get(0)?;
        if !recorded.try_get::<_, bool>(2)? {
            return Err(HostError::new(
                "index.request_conflict",
                "the request key is bound to another acquisition configuration",
            )
            .into());
        }
        if state == "claimed"
            && let Some(recovered) = tx.query_opt(RECOVER_REQUEST, &[&source, &request])?
        {
            state = recovered.try_get(0)?;
        }
        let terminal = match state.as_str() {
            "queued" => None,
            "complete" => Some(Claim::Replay(recorded.try_get(1)?)),
            "cancelled" => Some(Claim::Terminal(cancelled())),
            "failed" => Some(Claim::Terminal(HostError::new(
                "index.request_failed",
                "this request already failed; use a new key for a new acquisition",
            ))),
            "exhausted" => Some(Claim::Terminal(HostError::new(
                "index.request_exhausted",
                "this request has exhausted its acquisition attempts",
            ))),
            _ => {
                return Err(HostError::new(
                    "index.error",
                    "the reconciliation request is inconsistent with its attempt",
                )
                .into());
            }
        };
        if let Some(terminal) = terminal {
            tx.commit()?;
            return Ok(terminal);
        }
    }
    let id: i64 = tx
        .query_one(START, &[&source, &plan.run_id, configuration])?
        .try_get(0)?;
    if let Some(request) = plan.request
        && tx.execute(CLAIM_REQUEST, &[&source, &request, &id])? != 1
    {
        return Err(
            HostError::new("index.error", "could not claim the reconciliation request").into(),
        );
    }
    tx.commit()?;
    Ok(Claim::Start(Attempt { source, id }))
}

/// Complete enumeration is evidence only for paths inside the same scope
/// and still selected by the current declaration.
struct Coverage {
    complete: bool,
    // Holding the source descriptor prevents inode reuse before publication.
    _filesystem_root: Option<std::os::fd::OwnedFd>,
    scopes: BTreeSet<String>,
    problems: Vec<String>,
    detail: Json,
}

fn filesystem_error(name: &str, problem: &str) -> HostError {
    HostError::new(
        "index.scan_failed",
        format!("the scan of '{name}' failed: {problem}"),
    )
}

fn filesystem_scope(dir: &std::os::fd::OwnedFd, root: &Path) -> Result<String, String> {
    let stat = rustix::fs::fstat(dir).map_err(|error| error.to_string())?;
    Ok(format!(
        "fs:{}:{}:{}",
        root.display(),
        stat.st_dev,
        stat.st_ino
    ))
}

fn walk_filesystem(
    stage: &mut staging::Stage<'_, '_>,
    plan: &ScanPlan<'_>,
    root: &Path,
    base: &Path,
    cancel: &AtomicBool,
) -> Result<Coverage, Failure> {
    let failed = |problem: String| filesystem_error(plan.name, &problem);
    let directory = scan_fs::open_root(base, root).map_err(&failed)?;
    let scope = filesystem_scope(&directory, root).map_err(failed)?;
    let pin = directory
        .try_clone()
        .map_err(|error| filesystem_error(plan.name, &error.to_string()))?;
    let mut failure = None;
    let deadline = stage.budget.deadline();
    let walk = scan_fs::walk_open_until(
        directory,
        plan.filter,
        plan.max_file_bytes.min(MAX_SCAN_FILE_BYTES),
        &|| cancel.load(Ordering::SeqCst) || Instant::now() >= deadline,
        &mut |entry| match stage.record(entry, &scope, None, cancel) {
            Ok(()) => Next::Continue,
            Err(error) => {
                failure = Some(error);
                Next::Stop
            }
        },
    );
    if let Some(error) = failure {
        return Err(error);
    }
    stage.budget.check(cancel)?;
    Ok(Coverage {
        complete: walk.complete,
        _filesystem_root: Some(pin),
        detail: json!({"root": root, "scope": scope, "complete": walk.complete}),
        scopes: BTreeSet::from([scope]),
        problems: walk.problems,
    })
}

fn walk_github(
    stage: &mut staging::Stage<'_, '_>,
    acquire: Box<Acquire<'_>>,
    cancel: &AtomicBool,
) -> Result<Coverage, Failure> {
    let mut failure = None;
    let fetched = acquire(
        stage.budget.deadline(),
        &mut |repository, repository_id, revision, mut entry| {
            if cancel.load(Ordering::SeqCst) {
                return Next::Stop;
            }
            let scope = format!("github:{repository_id}");
            entry.path = format!("{repository}/{}", entry.path);
            match stage.record(entry, &scope, Some(revision), cancel) {
                Ok(()) => Next::Continue,
                Err(error) => {
                    failure = Some(error);
                    Next::Stop
                }
            }
        },
    );
    if let Some(error) = failure {
        return Err(error);
    }
    let scanned = fetched?;
    let mut coverage = Coverage {
        complete: scanned.discovery_complete,
        _filesystem_root: None,
        scopes: BTreeSet::new(),
        problems: scanned.problems,
        detail: Json::Null,
    };
    let mut repositories = Vec::new();
    for repo in scanned.repos {
        let repository_id = repo.repository_id.map(|id| id.to_string());
        coverage.complete &= repo.files_complete;
        if repo.files_complete
            && let Some(id) = repo.repository_id
        {
            coverage.scopes.insert(format!("github:{id}"));
        }
        coverage.problems.extend(repo.problems);
        let mut work_coverage = BTreeMap::new();
        for work in repo.work {
            coverage.complete &= work.complete;
            work_coverage.insert(work.kind, work.complete);
            coverage.problems.extend(work.problems);
            for item in work.observations {
                if cancel.load(Ordering::SeqCst) {
                    return Err(cancelled().into());
                }
                let id = repository_id.as_deref().ok_or_else(|| {
                    HostError::new(
                        "index.scan_failed",
                        "a GitHub work observation has no repository identity",
                    )
                })?;
                let remote_key = item.key.splitn(3, '/').nth(2).ok_or_else(|| {
                    HostError::new(
                        "index.scan_failed",
                        "a GitHub work observation has no repository-qualified key",
                    )
                })?;
                stage.observation(id, work.kind, remote_key, &item, cancel)?;
            }
        }
        repositories.push(json!({
            "repository": repo.repository, "repository_id": repo.repository_id, "revision": repo.revision,
            "files_complete": repo.files_complete, "work": work_coverage,
        }));
    }
    coverage.detail = json!({
        "discovery_complete": scanned.discovery_complete,
        "repositories": repositories,
    });
    Ok(coverage)
}

fn walk_local_git(
    stage: &mut staging::Stage<'_, '_>,
    plan: &ScanPlan<'_>,
    selection: &str,
    acquire: Box<AcquireGit<'_>>,
    cancel: &AtomicBool,
) -> Result<Coverage, Failure> {
    let snapshot = acquire(stage.budget.deadline())?;
    let max_file_bytes = plan.max_file_bytes.min(MAX_SCAN_FILE_BYTES);
    if snapshot
        .files
        .iter()
        .any(|file| file.bytes.len() as u64 > max_file_bytes)
    {
        return Err(HostError::new(
            "index.budget",
            "a selected local Git file exceeds the Index file limit",
        )
        .into());
    }
    let scope = format!("local-git:{selection}");
    for file in snapshot.files {
        stage.record(
            Entry {
                path: file.path,
                bytes: file.bytes.len() as u64,
                content: Ok(file.bytes),
            },
            &scope,
            Some(&snapshot.commit),
            cancel,
        )?;
    }
    Ok(Coverage {
        complete: true,
        _filesystem_root: None,
        scopes: BTreeSet::from([scope]),
        problems: Vec::new(),
        detail: json!({"selection": selection, "commit": snapshot.commit, "complete": true}),
    })
}

struct Prepared {
    coverage: Coverage,
    batches: i64,
    budget: staging::Budget,
}

/// The final transaction changes visible data. It runs only after acquisition
/// and extraction have stopped, on the connection that owns the claim locks.
fn publish(
    client: &mut Client,
    plan: &ScanPlan<'_>,
    attempt: Attempt,
    prepared: Prepared,
    (kind, location): (&str, &str),
    cancel: &AtomicBool,
) -> Result<Json, Failure> {
    let Attempt { source, id: scan } = attempt;
    let Prepared {
        coverage,
        batches,
        budget,
    } = prepared;
    client.batch_execute("BEGIN")?;
    fence(client, plan)?;
    let valid = client
        .query_opt(ATTEMPT_FENCE, &[&source, &scan])?
        .map(|row| row.try_get(0))
        .transpose()?
        .unwrap_or(false);
    if !valid {
        return Err(HostError::new(
            "index.stale_attempt",
            "the reconciliation attempt or its source generation changed",
        )
        .retryable()
        .into());
    }
    budget.check(cancel)?;
    let statements = Statements::prepare(client)?;
    let staged = staging::prepare_rows(client)?;
    let mut recorder = Recorder {
        client,
        statements: &statements,
        plan,
        source,
        scan,
        counts: Counts::default(),
    };
    for batch in 0..batches {
        budget.check(cancel)?;
        for row in staging::rows(recorder.client, &staged, batch)? {
            recorder.record(&row)?;
        }
    }
    let Recorder {
        client, mut counts, ..
    } = recorder;
    client.execute(staging::PUBLISH_OBSERVATIONS, &[&source, &scan])?;
    // Stream prospective absences from the committed base rather than
    // holding every known path and extractor set in host memory.
    let mut after = 0i64;
    loop {
        budget.check(cancel)?;
        let rows = client.query(UNSEEN, &[&source, &scan, &after, &(BATCH as i64)])?;
        if rows.is_empty() {
            break;
        }
        let mut deleted = Vec::new();
        for row in rows {
            after = row.try_get(0)?;
            let path: &str = row.try_get(1)?;
            let scope: &str = row.try_get(2)?;
            let relative = match kind {
                "github" => path.splitn(3, '/').nth(2).unwrap_or(path),
                _ => path,
            };
            if coverage.complete && coverage.scopes.contains(scope) && plan.filter.selects(relative)
            {
                deleted.push(after);
            } else {
                counts.unconfirmed += 1;
            }
        }
        if !deleted.is_empty() {
            client.execute(&statements.delete_extracts_of, &[&deleted])?;
            counts.deleted += client.execute(&statements.mark_deleted, &[&scan, &deleted])? as i64;
        }
    }
    let status = if coverage.complete {
        "complete"
    } else {
        "partial"
    };
    let problems: Vec<String> = coverage
        .problems
        .iter()
        .map(|problem| without_nul(problem).into_owned())
        .collect();
    client.execute(
        PUBLISH_SOURCE,
        &[
            &source,
            &kind,
            &location,
            &plan.visibility,
            plan.declaration,
        ],
    )?;
    client.execute(
        FINISH,
        &[
            &scan,
            &status,
            &coverage.complete,
            &counts.seen,
            &counts.added,
            &counts.changed,
            &counts.unchanged,
            &counts.deleted,
            &counts.unreadable,
            &counts.unconfirmed,
            &problems,
            &coverage.detail,
        ],
    )?;
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled().into());
    }
    budget.check(cancel)?;
    client.execute(PUBLISH_SCAN_EVIDENCE, &[&scan])?;
    let mut result = json!({
        "scan": scan,
        "source": plan.name,
        "status": status,
        "complete": coverage.complete,
        "seen": counts.seen,
        "added": counts.added,
        "changed": counts.changed,
        "unchanged": counts.unchanged,
        "deleted": counts.deleted,
        "unreadable": counts.unreadable,
        "unconfirmed": counts.unconfirmed,
    });
    if let Some(request) = plan.request {
        result["request"] = json!(request);
        if client.execute(COMPLETE_REQUEST, &[&scan, &result])? != 1 {
            return Err(HostError::new(
                "index.error",
                "the reconciliation attempt no longer owns its request",
            )
            .into());
        }
    }
    budget.check(cancel)?;
    // A statement in front of the COMMIT keeps a failed transaction from
    // being taken for a committed one.
    client.batch_execute("SELECT 1; COMMIT")?;
    Ok(result)
}

/// Records that a scan failed, in a transaction of its own. When the
/// session is gone, a new one is opened for it. If that cannot be done
/// either, the scan stays `running` until the next scan of its source finds
/// it abandoned.
fn record_failure(
    session: &mut Session,
    config: &ConnectionConfig,
    plan: &ScanPlan<'_>,
    key: i64,
    scan: i64,
    reason: &str,
    error: &HostError,
) {
    let close = |client: &mut Client| -> Result<(), Failure> {
        let state = if error.kind == "cancelled" {
            "cancelled"
        } else {
            "failed"
        };
        let mut transaction = client.transaction()?;
        let revoked = if error.kind == "index.policy_denied" {
            true
        } else {
            match fence(&mut transaction, plan) {
                Ok(()) => false,
                Err(Failure::Host(error)) if error.kind == "index.policy_denied" => true,
                Err(failure) => return Err(failure),
            }
        };
        let reason = if revoked {
            Cow::Borrowed("the attempt could not publish under the current Index policy")
        } else {
            without_nul(reason)
        };
        if transaction
            .query_opt(FAIL, &[&scan, &reason.as_ref()])?
            .is_some()
            && !revoked
        {
            transaction.execute(PUBLISH_SCAN_EVIDENCE, &[&scan])?;
            transaction.execute(
                FAIL_REQUEST,
                &[&scan, &(error.retryable && state != "cancelled"), &state],
            )?;
        }
        Ok(transaction.commit()?)
    };
    if !session.is_lost() {
        match close(session.client()) {
            Ok(()) => return,
            Err(Failure::Server(error)) => {
                session.failure(&error, &AtomicBool::new(false));
                if !session.is_lost() {
                    return;
                }
            }
            Err(Failure::Host(_)) => return,
        }
    }
    // PostgreSQL can report a terminated backend before that backend finishes
    // rolling back and releases its session locks. Wait briefly in the same
    // lock order on the recovery connection. A competing claim can settle the
    // attempt itself, in which case the guarded FAIL statement is a no-op.
    if let Ok(mut client) = db::open_client(config)
        && client.batch_execute(EVIDENCE_WRITER).is_ok()
        && client.batch_execute("SET lock_timeout = '2s'").is_ok()
        && client
            .query_one("select pg_advisory_lock_shared($1)", &[&maintenance_key()])
            .is_ok()
        && client
            .query_one("select pg_advisory_lock($1)", &[&key])
            .is_ok()
    {
        let _ = close(&mut client);
    }
}

// ----- declared records -----------------------------------------------------

/// A record a document declares.
pub struct Declared<'a> {
    pub id: &'a str,
    pub schema: Option<&'a str>,
    pub data: &'a Json,
}

const LOCK: &str = "select pg_advisory_xact_lock($1)";
const CONFLICTS: &str = "select id, declared_in from prio_index.records \
     where namespace = $1 and id = any($2) and declared_in <> $3 order by id";
const UPSERT_RECORD: &str = "insert into prio_index.records (namespace, id, schema, data, declared_in, run_id) \
     values ($1, $2, $3, $4, $5, $6) \
     on conflict (namespace, id) do update set schema = excluded.schema, data = excluded.data, \
     run_id = excluded.run_id, applied_at = clock_timestamp() \
     where prio_index.records.declared_in = excluded.declared_in \
     and (prio_index.records.schema is distinct from excluded.schema \
     or prio_index.records.data::text is distinct from excluded.data::text)";
// Whatever the document no longer declares: records it took out, and all of
// a namespace it no longer has.
const REMOVE_UNDECLARED: &str = "delete from prio_index.records where declared_in = $1 \
     and not (namespace = $2 and id = any($3))";
const SCHEMA_CONFLICTS: &str = "select name, declared_in from prio_index.schemas \
     where namespace = $1 and name = any($2) and declared_in <> $3 order by name";
const UPSERT_SCHEMA: &str = "insert into prio_index.schemas \
     (namespace, name, data, declared_in, source_revision, run_id) values ($1, $2, $3, $4, $5, $6) \
     on conflict (namespace, name) do update set data = excluded.data, \
     source_revision = excluded.source_revision, run_id = excluded.run_id \
     where prio_index.schemas.declared_in = excluded.declared_in and \
     (prio_index.schemas.data::text is distinct from excluded.data::text or \
      prio_index.schemas.source_revision is distinct from excluded.source_revision)";
const REMOVE_SCHEMAS: &str = "delete from prio_index.schemas where declared_in = $1 \
     and not (namespace = $2 and name = any($3))";
const STAMP_RECORDS: &str = "update prio_index.records set source_revision = $3, run_id = $4 \
     where namespace = $1 and declared_in = $2 and source_revision is distinct from $3";

pub struct Application<'a> {
    pub namespace: &'a str,
    pub document: &'a str,
    pub records: &'a [Declared<'a>],
    pub schemas: Option<&'a Map<String, Json>>,
    pub source_revision: Option<&'a str>,
    pub run_id: &'a str,
}

/// Stores the records a document declares, as it declares them now: what
/// is new or different is written, what it no longer declares is removed.
/// Returns `{records, changed, removed}`.
pub fn apply(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    application: Application<'_>,
) -> Result<Json, HostError> {
    let Application {
        namespace,
        document,
        records,
        schemas,
        source_revision,
        run_id,
    } = application;
    for record in records {
        if let Err(problem) = db::check_data(record.data) {
            return Err(HostError::new(
                "index.bad_record",
                format!("the record '{}' cannot be stored: {problem}", record.id),
            )
            .with("id", record.id));
        }
    }
    let ids: Vec<&str> = records.iter().map(|record| record.id).collect();
    let names: Vec<&str> = schemas
        .into_iter()
        .flatten()
        .map(|(name, _)| name.as_str())
        .collect();
    let outcome = session.run(cancel, |client| {
        client.batch_execute("BEGIN")?;
        client.execute(XACT_SHARED, &[&maintenance_key()])?;
        super::worker::fence_author(client, namespace, document, source_revision)?;
        // Runs that apply documents of one namespace, or one document, do so
        // one after the other.
        client.execute(LOCK, &[&lock_key(&format!("records/{namespace}"))])?;
        client.execute(LOCK, &[&lock_key(&format!("document/{document}"))])?;
        let conflicts: Vec<(String, String)> = client
            .query(CONFLICTS, &[&namespace, &ids, &document])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, postgres::Error>>()?;
        if let Some((id, other)) = conflicts.first() {
            let listed: Vec<Json> = conflicts
                .iter()
                .map(|(id, other)| json!({ "id": id, "declared_in": other }))
                .collect();
            return Err(HostError::new(
                "index.conflict",
                format!(
                    "the record '{id}' of namespace '{namespace}' is declared by another document, {other}; \
                     an identity is declared once in a namespace"
                ),
            )
            .with("namespace", namespace)
            .with("conflicts", listed)
            .into());
        }
        if let Some(row) = client.query(SCHEMA_CONFLICTS, &[&namespace, &names, &document])?.first() {
            let name: &str = row.try_get(0)?;
            let owner: &str = row.try_get(1)?;
            return Err(HostError::new(
                "index.conflict",
                format!("the schema '{name}' of namespace '{namespace}' is declared by another document, {owner}"),
            )
            .with("namespace", namespace)
            .with("schema", name)
            .with("declared_in", owner)
            .into());
        }
        let schema = client.prepare(UPSERT_SCHEMA)?;
        for (name, data) in schemas.into_iter().flatten() {
            client.execute(&schema, &[&namespace, name, data, &document, &source_revision, &run_id])?;
        }
        client.execute(REMOVE_SCHEMAS, &[&document, &namespace, &names])?;
        let upsert = client.prepare(UPSERT_RECORD)?;
        let mut changed = 0u64;
        for record in records {
            changed += client.execute(
                &upsert,
                &[
                    &namespace,
                    &record.id,
                    &record.schema,
                    record.data,
                    &document,
                    &run_id,
                ],
            )?;
        }
        let removed = client.execute(REMOVE_UNDECLARED, &[&document, &namespace, &ids])?;
        client.execute(STAMP_RECORDS, &[&namespace, &document, &source_revision, &run_id])?;
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled().into());
        }
        client.execute(
            "select prio_index.publish_checked_evidence($1, $2, $3)",
            &[&document, &namespace, &source_revision],
        )?;
        client.batch_execute("SELECT 1; COMMIT")?;
        Ok(json!({ "records": records.len(), "changed": changed, "removed": removed }))
    });
    if outcome.is_err() {
        session.end_transaction();
    }
    outcome.map_err(stored)
}

// ----- rebuilding -------------------------------------------------------------

const REBUILD_SOURCES: &str = "select id, name from prio_index.sources \
     where namespace = $1 and ($2::text is null or name = $2) order by name collate \"C\"";
const REBUILD_DOCUMENTS: &str = "select d.id, d.path, scan.configuration #> '{declaration,extract}' \
     from prio_index.documents d join prio_index.scans scan on scan.id = d.verified_by \
     where d.source = any($1) and d.state = 'present' and d.text is not null \
     and ($2::text is null or d.path = $2) order by d.id";
const STORED_TEXT: &str = "select text from prio_index.documents where id = $1";
const REMADE: &str = "insert into prio_index.extracts \
     (document, extractor, version, status, note, elements, scan, run_id) \
     values ($1, $2, $3, $4, $5, $6, $7, $8) \
     on conflict (document, extractor) do update set version = excluded.version, \
     status = excluded.status, note = excluded.note, elements = excluded.elements, \
     scan = null, run_id = excluded.run_id, made_at = clock_timestamp() \
     where (prio_index.extracts.version, prio_index.extracts.status, prio_index.extracts.note, prio_index.extracts.elements) \
       is distinct from (excluded.version, excluded.status, excluded.note, excluded.elements)";
const REMOVE_EXTRACTS: &str = "delete from prio_index.extracts \
     where document = $1 and not (extractor = any($2))";
const REBUILD_SEARCH: &str = "update prio_index.documents set search = prio_index.search_vector(text) \
     where source = any($1) and state = 'present' and text is not null \
     and ($2::text is null or path = $2) and search is distinct from prio_index.search_vector(text) \
     returning source";

pub struct RebuildFilter<'a> {
    pub source: Option<&'a str>,
    pub path: Option<&'a str>,
    pub extractor: Option<&'a str>,
}

/// Reconstructs extracts and full-text search from stored text.
/// The same source locks serialize derived and scan writes.
pub fn rebuild(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    filter: &RebuildFilter<'_>,
    run_id: &str,
) -> Result<Json, HostError> {
    let outcome = session.run(cancel, |client| {
        client.batch_execute("BEGIN")?;
        client.execute(LOCK, &[&maintenance_key()])?;
        super::worker::fence_legacy(client)?;
        let mut sources: Vec<i64> = Vec::new();
        for row in client.query(REBUILD_SOURCES, &[&namespace, &filter.source])? {
            let name: &str = row.try_get(1)?;
            client.execute(LOCK, &[&lock_key(&format!("source/{namespace}/{name}"))])?;
            sources.push(row.try_get(0)?);
        }
        let remade = client.prepare(REMADE)?;
        let mut affected = BTreeSet::new();
        let mut documents = 0u64;
        let mut rebuilt = 0u64;
        for row in client.query(REBUILD_DOCUMENTS, &[&sources, &filter.path])? {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled().into());
            }
            let document: i64 = row.try_get(0)?;
            let path: &str = row.try_get(1)?;
            let configured: Option<Json> = row.try_get(2)?;
            let configured = configured.as_ref().and_then(Json::as_array);
            let mut expected = BTreeSet::new();
            if configured.is_none_or(Vec::is_empty) {
                expected.insert("text");
            } else {
                for name in configured.into_iter().flatten().filter_map(Json::as_str) {
                    expected.extend(extract::version_of(name).map(|(name, _)| name));
                }
            }
            let mut expected: Vec<_> = expected.into_iter().collect();
            let removed = if let Some(extractor) = filter.extractor {
                expected.retain(|name| *name == extractor);
                0
            } else {
                client.execute(REMOVE_EXTRACTS, &[&document, &expected])?
            };
            if expected.is_empty() && removed == 0 {
                continue;
            }
            let body: String = client.query_one(STORED_TEXT, &[&document])?.try_get(0)?;
            let mut updated = 0;
            for name in expected {
                if let Some(extract) = extract::extract(name, path, &body) {
                    updated += insert_extract(client, &remade, document, &extract, None, run_id)?;
                }
            }
            let repaired: Option<uuid::Uuid> = client
                .query_one(
                    "select prio_index.refresh_extracts($1, $2)",
                    &[&document, &filter.extractor],
                )?
                .try_get(0)?;
            if removed > 0 || updated > 0 || repaired.is_some() {
                affected.extend(repaired);
                documents += 1;
            }
            rebuilt += updated;
        }
        if filter.extractor.is_none() {
            let repaired: BTreeSet<i64> = client
                .query(REBUILD_SEARCH, &[&sources, &filter.path])?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<_, _>>()?;
            if !repaired.is_empty() {
                let repaired: Vec<_> = repaired.into_iter().collect();
                for row in client.query(
                    "select id from prio_index.source where legacy_id = any($1)",
                    &[&repaired],
                )? {
                    affected.insert(row.try_get(0)?);
                }
            }
        }
        if !affected.is_empty() {
            let affected: Vec<_> = affected.into_iter().collect();
            let publication: i64 = client
                .query_one("select prio_index.publish_evidence('reextract')", &[])?
                .try_get(0)?;
            client.execute(
                "update prio_index.source set last_projection = $1 where id = any($2)",
                &[&publication, &affected],
            )?;
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled().into());
        }
        client.batch_execute("SELECT 1; COMMIT")?;
        Ok(json!({ "documents": documents, "rebuilt": rebuilt }))
    });
    if outcome.is_err() {
        session.end_transaction();
    }
    outcome.map_err(stored)
}

// ----- reading ----------------------------------------------------------------

/// Runs a fixed query and gives its rows as the host interface gives rows:
/// records keyed by column name, without the columns that are `NULL`.
fn rows(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Result<Vec<Map<String, Json>>, HostError> {
    let result = session
        .run(cancel, |client| {
            let mut view = client
                .build_transaction()
                .read_only(true)
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .start()?;
            super::worker::legacy_enabled(&mut view)?;
            let statement = view.prepare(sql)?;
            let rows = view.query(&statement, params)?;
            let value = db::rows_to_json(statement.columns(), &rows)?;
            view.commit()?;
            Ok(value)
        })
        .map_err(stored)?;
    Ok(match result {
        Json::Object(mut result) => match result.remove("rows") {
            Some(Json::Array(rows)) => rows
                .into_iter()
                .filter_map(|row| match row {
                    Json::Object(row) => Some(row),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    })
}

/// Moves the fields named from one record into a new one.
fn take(row: &mut Map<String, Json>, keys: &[&str]) -> Map<String, Json> {
    let mut taken = Map::new();
    for key in keys {
        if let Some(value) = row.remove(*key) {
            taken.insert(key.to_string(), value);
        }
    }
    taken
}

const SOURCES: &str = "select s.name as source, s.kind, s.location, s.visibility, s.declared_in, \
     c.id as scan, c.run_id, c.status, c.complete, c.started_at, c.ended_at, c.seen, c.added, \
     c.changed, c.unchanged, c.deleted, c.unreadable, c.unconfirmed, c.problems, c.reason, \
     c.configuration, c.coverage \
     from prio_index.sources s \
     left join lateral (select * from prio_index.scans where source = s.id order by id desc limit 1) c on true \
     where s.namespace = $1 order by s.name collate \"C\"";

/// The sources of a namespace, each with its latest scan.
pub fn sources(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
) -> Result<Json, HostError> {
    let rows = rows(session, cancel, SOURCES, &[&namespace])?;
    Ok(Json::Array(
        rows.into_iter()
            .map(|mut row| {
                let mut source = take(
                    &mut row,
                    &["source", "kind", "location", "visibility", "declared_in"],
                );
                if row.contains_key("scan") {
                    source.insert("last_scan".to_string(), Json::Object(row));
                }
                Json::Object(source)
            })
            .collect(),
    ))
}

/// The columns of a document, including the freshness of its stored content.
const DOCUMENT: &str = "select s.name as source, d.path, d.state, d.sha256 as hash, d.revision, d.retrieved_at, \
     d.visibility, d.stale, \
     d.status, d.reason, d.bytes, d.\"binary\", \
     coalesce((select jsonb_object_agg(x.extractor, jsonb_strip_nulls(jsonb_build_object(\
     'status', x.status, 'version', x.version, 'note', x.note))) \
     from prio_index.extracts x where x.document = d.id), '{}'::jsonb) as extractors";
const DOCUMENTS_FROM: &str = " from prio_index.document_state d \
     join prio_index.sources s on s.id = d.source \
     where s.namespace = $1";

/// A document as the host interface gives it: what says where it is and what
/// its content is, and in `extraction` what was made of it.
fn document(mut row: Map<String, Json>) -> Json {
    let mut document = take(
        &mut row,
        &[
            "source",
            "path",
            "state",
            "hash",
            "revision",
            "retrieved_at",
            "visibility",
            "stale",
        ],
    );
    let extraction = take(
        &mut row,
        &["status", "reason", "bytes", "binary", "extractors"],
    );
    document.insert("extraction".to_string(), Json::Object(extraction));
    if let Some(text) = row.remove("text") {
        document.insert("text".to_string(), text);
    }
    Json::Object(document)
}

/// Which documents `index.documents` lists.
#[derive(Default)]
pub struct DocumentFilter<'a> {
    pub source: Option<&'a str>,
    pub state: Option<&'a str>,
    /// Present, with content that the source's latest terminal scan did not verify.
    pub stale: Option<bool>,
}

pub fn documents(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    filter: &DocumentFilter<'_>,
) -> Result<Json, HostError> {
    let sql = format!(
        "{DOCUMENT}{DOCUMENTS_FROM} and ($2::text is null or s.name = $2) \
         and ($3::text is null or d.state = $3) \
         and ($4::boolean is null or d.stale = $4) \
         order by s.name collate \"C\", d.path collate \"C\""
    );
    let rows = rows(
        session,
        cancel,
        &sql,
        &[&namespace, &filter.source, &filter.state, &filter.stale],
    )?;
    Ok(Json::Array(rows.into_iter().map(document).collect()))
}

/// A document with its text, or `null` when the index has no document at
/// that path.
pub fn read(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    source: &str,
    path: &str,
) -> Result<Json, HostError> {
    let sql = format!("{DOCUMENT}, d.text{DOCUMENTS_FROM} and s.name = $2 and d.path = $3");
    let rows = rows(session, cancel, &sql, &[&namespace, &source, &path])?;
    Ok(rows.into_iter().next().map(document).unwrap_or(Json::Null))
}

// The text extractor's contribution is the searchable text: a document
// whose declaration does not ask for it is not searched.
const SEARCH: &str = "select s.name as source, d.path, ts_rank(d.search, q)::double precision as rank \
     from prio_index.document_state d \
     join prio_index.sources s on s.id = d.source \
     cross join websearch_to_tsquery('simple', $2) q \
     where s.namespace = $1 and ($3::text is null or s.name = $3) \
     and d.state = 'present' and not d.stale and d.search @@ q \
     and exists (select 1 from prio_index.extracts x where x.document = d.id \
     and x.extractor = 'text' and x.status = 'ok' and x.version = $5) \
     order by rank desc, s.name collate \"C\", d.path collate \"C\" limit $4";

/// Full-text matches, the best first.
pub fn search(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    query: &str,
    source: Option<&str>,
    limit: i64,
) -> Result<Json, HostError> {
    let query = without_nul(query);
    let version = extract::version_of("text")
        .map(|(_, version)| version)
        .unwrap_or_default();
    let version = i32::try_from(version).unwrap_or(i32::MAX);
    let rows = rows(
        session,
        cancel,
        SEARCH,
        &[&namespace, &query.as_ref(), &source, &limit, &version],
    )?;
    Ok(Json::Array(rows.into_iter().map(Json::Object).collect()))
}

/// Which elements `index.extracts` lists.
#[derive(Default)]
pub struct ExtractFilter<'a> {
    pub source: Option<&'a str>,
    pub path: Option<&'a str>,
    pub kind: Option<&'a str>,
}

const EXTRACTS: &str = "select s.name as source, d.path, e.value ->> 'kind' as kind, \
     e.value ->> 'name' as name, (e.value ->> 'line')::integer as line, e.value -> 'data' as data \
     from prio_index.extracts x \
     join prio_index.document_state d on d.id = x.document \
     join prio_index.sources s on s.id = d.source \
     cross join lateral jsonb_array_elements(x.elements) with ordinality as e(value, n) \
     where s.namespace = $1 and d.state = 'present' and not d.stale \
     and x.version = ($5::jsonb ->> x.extractor)::integer \
     and ($2::text is null or s.name = $2) and ($3::text is null or d.path = $3) \
     and ($4::text is null or e.value ->> 'kind' = $4) \
     order by s.name collate \"C\", d.path collate \"C\", x.extractor collate \"C\", e.n";

/// The elements the extractors found in present documents.
pub fn extracts(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    filter: &ExtractFilter<'_>,
) -> Result<Json, HostError> {
    let versions: Json = extract::EXTRACTORS
        .iter()
        .map(|(name, version)| (name.to_string(), Json::from(*version)))
        .collect::<Map<String, Json>>()
        .into();
    let rows = rows(
        session,
        cancel,
        EXTRACTS,
        &[
            &namespace,
            &filter.source,
            &filter.path,
            &filter.kind,
            &versions,
        ],
    )?;
    Ok(Json::Array(rows.into_iter().map(Json::Object).collect()))
}

/// Which observations `index.observations` lists.
#[derive(Default)]
pub struct ObservationFilter<'a> {
    pub source: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub key: Option<&'a str>,
    pub state: Option<&'a str>,
}

const OBSERVATIONS: &str = "select s.name as source, o.kind, o.key, o.state, o.remote_version, \
     o.retrieved_at, o.data \
     from prio_index.observations o join prio_index.sources s on s.id = o.source \
     where s.namespace = $1 and ($2::text is null or s.name = $2) \
     and ($3::text is null or o.kind = $3) and ($4::text is null or o.key = $4) \
     and ($5::text is null or o.state = $5) \
     order by s.name collate \"C\", o.kind collate \"C\", o.key collate \"C\", o.repository_id collate \"C\"";

pub fn observations(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    filter: &ObservationFilter<'_>,
) -> Result<Json, HostError> {
    let rows = rows(
        session,
        cancel,
        OBSERVATIONS,
        &[
            &namespace,
            &filter.source,
            &filter.kind,
            &filter.key,
            &filter.state,
        ],
    )?;
    Ok(Json::Array(rows.into_iter().map(Json::Object).collect()))
}

/// Which records `index.records` lists.
#[derive(Default)]
pub struct RecordFilter<'a> {
    pub namespace: Option<&'a str>,
    pub schema: Option<&'a str>,
    pub id: Option<&'a str>,
}

const RECORDS: &str = "select namespace, id, schema, data, declared_in from prio_index.records \
     where ($1::text is null or namespace = $1) and ($2::text is null or schema = $2) \
     and ($3::text is null or id = $3) order by namespace collate \"C\", id collate \"C\"";

/// The records documents declared, of every namespace.
pub fn records(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    filter: &RecordFilter<'_>,
) -> Result<Json, HostError> {
    let rows = rows(
        session,
        cancel,
        RECORDS,
        &[&filter.namespace, &filter.schema, &filter.id],
    )?;
    Ok(Json::Array(rows.into_iter().map(Json::Object).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_are_told_apart_by_what_they_name() {
        assert_eq!(lock_key("source/a/b"), lock_key("source/a/b"));
        assert_ne!(lock_key("source/a/b"), lock_key("source/a/c"));
        assert_ne!(lock_key("records/a"), lock_key("document/a"));
    }

    #[test]
    fn what_postgresql_cannot_hold_is_not_sent_to_it() {
        assert_eq!(without_nul("plain"), "plain");
        assert_eq!(without_nul("a\0b"), "a\\u{0}b");
        assert!(!holds_nul(&json!({"name": "x", "data": [1, "y", null]})));
        assert!(holds_nul(&json!([{"data": {"value": "a\u{0}"}}])));
        assert!(holds_nul(&json!({"a\u{0}": 1})));
        let elements = vec![Element {
            kind: "key".to_string(),
            name: Some("k".to_string()),
            line: Some(1),
            data: json!({"value": "zero \u{0} here"}),
        }];
        let found = Outcome::Ok {
            elements,
            note: None,
        };
        let (status, note, elements) = outcome_columns(&found);
        assert_eq!(status, "failed");
        assert!(note.unwrap().contains("U+0000"));
        assert_eq!(elements, json!([]));
        let failed = Outcome::Failed("line 1: \0".to_string());
        let (status, note, _) = outcome_columns(&failed);
        assert_eq!(
            (status, note.as_deref()),
            ("failed", Some("line 1: \\u{0}"))
        );
    }

    #[test]
    fn database_errors_become_errors_of_the_index() {
        let unavailable = stored(HostError::new("db.unavailable", "gone"));
        assert_eq!(unavailable.kind, "index.unavailable");
        assert!(unavailable.retryable);
        assert_eq!(stored(HostError::new("db.syntax", "x")).kind, "index.error");
        assert_eq!(stored(cancelled()).kind, "cancelled");
        assert_eq!(
            stored(HostError::new("index.conflict", "x")).kind,
            "index.conflict"
        );
    }
}
