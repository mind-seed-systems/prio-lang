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
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use postgres::{Client, Statement};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};

use super::extract::{self, Body, Element, Extract, Outcome};
use super::glob::Filter;
use super::scan_fs::{self, Entry, Next, Unread};
use super::schema;
use crate::config::ConnectionConfig;
use crate::error::HostError;
use crate::modules::core::sha256_hex;
use crate::modules::db::{self, Failure, Session};

/// How many documents one statement marks as seen or deleted.
const BATCH: usize = 1_000;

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
fn lock_key(name: &str) -> i64 {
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

/// Creates the tables of the index, or brings them up to date. An index that
/// a newer host set up is not used: its tables may be other than this host
/// knows.
pub fn migrate(session: &mut Session, cancel: &Arc<AtomicBool>) -> Result<(), HostError> {
    let steps = schema::steps();
    let steps = db::read_steps(&steps)?;
    let report = session
        .migrate(cancel, schema::SET, &steps)
        .map_err(stored)?;
    let current = report["current"].as_i64().unwrap_or(0);
    if current > steps.len() as i64 {
        return Err(HostError::new(
            "index.unavailable",
            format!(
                "the index was set up by a newer host: its tables are at version {current} of '{}', and this host knows {} of them",
                schema::SET,
                steps.len()
            ),
        ));
    }
    Ok(())
}

// ----- scanning -------------------------------------------------------------

/// What one scan reads, and where it puts it.
pub struct ScanPlan<'a> {
    pub namespace: &'a str,
    /// The name of the declaration, which is the name of the source.
    pub name: &'a str,
    /// The document that declares the source.
    pub declared_in: &'a str,
    /// The declaration, as the manifest of the program has it.
    pub declaration: &'a Json,
    pub visibility: &'a str,
    /// The directory to read: absolute and normalised.
    pub root: &'a Path,
    /// The granted directory the root is opened from: the root itself, or a
    /// directory above it.
    pub base: &'a Path,
    pub filter: &'a Filter,
    pub max_file_bytes: u64,
    /// The extractors of the declaration, each with its version.
    pub extractors: &'a [(&'static str, u32)],
    pub run_id: &'a str,
}

impl ScanPlan<'_> {
    fn location(&self) -> Cow<'_, str> {
        self.root.to_string_lossy()
    }
}

/// What went wrong in a scan.
enum ScanFailure {
    Database(postgres::Error),
    Cancelled,
    /// The root could not be opened.
    Root(String),
}

impl From<postgres::Error> for ScanFailure {
    fn from(error: postgres::Error) -> ScanFailure {
        ScanFailure::Database(error)
    }
}

const TRY_LOCK: &str = "select pg_try_advisory_lock($1)";
const UNLOCK: &str = "select pg_advisory_unlock($1)";
const UPSERT_SOURCE: &str = "insert into prio_index.sources \
     (namespace, name, kind, location, visibility, declared_in, declaration) \
     values ($1, $2, 'fs', $3, $4, $5, $6) \
     on conflict (namespace, name) do update set kind = excluded.kind, location = excluded.location, \
     visibility = excluded.visibility, declaration = excluded.declaration \
     where prio_index.sources.declared_in = excluded.declared_in \
     returning id";
const DECLARED_IN: &str =
    "select declared_in from prio_index.sources where namespace = $1 and name = $2";
// With the lock of the source held, a scan of it that is still `running`
// belongs to a host that stopped before it could finish.
const ABANDONED: &str = "update prio_index.scans set status = 'failed', ended_at = clock_timestamp(), \
     reason = 'the scan did not finish: the host that ran it stopped before it could record an outcome' \
     where source = $1 and status = 'running'";
const START: &str =
    "insert into prio_index.scans (source, run_id, status) values ($1, $2, 'running') returning id";
const FINISH: &str = "update prio_index.scans set status = $2, complete = $3, ended_at = clock_timestamp(), \
     seen = $4, added = $5, changed = $6, unchanged = $7, deleted = $8, unreadable = $9, \
     unconfirmed = $10, problems = $11 where id = $1";
const FAIL: &str = "update prio_index.scans set status = 'failed', complete = null, \
     ended_at = clock_timestamp(), reason = $2 where id = $1 and status = 'running'";
const KNOWN: &str = "select d.id, d.path, d.state = 'present', d.status = 'read', d.sha256, \
     coalesce((select jsonb_object_agg(x.extractor, x.version) from prio_index.extracts x \
     where x.document = d.id), '{}'::jsonb) \
     from prio_index.documents d where d.source = $1";
const INSERT_READ: &str = "insert into prio_index.documents \
     (source, path, state, status, bytes, sha256, \"binary\", text, retrieved_at, first_seen, last_seen) \
     values ($1, $2, 'present', 'read', $3, $4, $5, $6, clock_timestamp(), $7, $7) returning id";
const INSERT_UNREAD: &str = "insert into prio_index.documents \
     (source, path, state, status, reason, bytes, first_seen, last_seen) \
     values ($1, $2, 'present', $3, $4, $5, $6, $6)";
// New content for a document: one that changed, or one that is seen again
// after it was deleted, which starts anew.
const UPDATE_CONTENT: &str = "update prio_index.documents set \
     first_seen = case when state = 'deleted' then $6 else first_seen end, \
     state = 'present', deleted_by = null, status = 'read', reason = null, bytes = $2, \
     sha256 = $3, \"binary\" = $4, text = $5, retrieved_at = clock_timestamp(), last_seen = $6 \
     where id = $1";
// The stored content, read again after a scan that could not read it.
const UPDATE_STATUS: &str = "update prio_index.documents set status = 'read', reason = null, \
     bytes = $2, last_seen = $3 where id = $1";
// Not read this time: what was read before stays.
const UPDATE_UNREAD: &str = "update prio_index.documents set status = $2, reason = $3, \
     bytes = coalesce($4, bytes), last_seen = $5 where id = $1";
// Seen again after it was deleted, and not read: it starts anew, without
// content.
const RENEW_UNREAD: &str = "update prio_index.documents set state = 'present', deleted_by = null, \
     first_seen = $5, last_seen = $5, status = $2, reason = $3, bytes = $4, sha256 = null, \
     \"binary\" = null, text = null, retrieved_at = null where id = $1";
const TOUCH: &str = "update prio_index.documents set last_seen = $1 where id = any($2)";
// A deleted document keeps what says that it was there, not its content.
const MARK_DELETED: &str = "update prio_index.documents set state = 'deleted', deleted_by = $1, \
     text = null where id = any($2)";
const DELETE_EXTRACTS: &str = "delete from prio_index.extracts where document = $1";
const DELETE_EXTRACTS_OF: &str = "delete from prio_index.extracts where document = any($1)";
const INSERT_EXTRACT: &str = "insert into prio_index.extracts \
     (document, extractor, version, status, note, elements, scan, run_id) \
     values ($1, $2, $3, $4, $5, $6, $7, $8)";

/// The statements of a scan, prepared once for it.
struct Statements {
    insert_read: Statement,
    insert_unread: Statement,
    update_content: Statement,
    update_status: Statement,
    update_unread: Statement,
    renew_unread: Statement,
    touch: Statement,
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
            touch: client.prepare(TOUCH)?,
            mark_deleted: client.prepare(MARK_DELETED)?,
            delete_extracts: client.prepare(DELETE_EXTRACTS)?,
            delete_extracts_of: client.prepare(DELETE_EXTRACTS_OF)?,
            insert_extract: client.prepare(INSERT_EXTRACT)?,
        })
    }
}

/// A document of the source as the index has it before the scan.
struct Known {
    id: i64,
    present: bool,
    /// Its content was read by the latest scan that saw it.
    read: bool,
    /// The hash of the stored content.
    sha256: Option<String>,
    /// The extracts stored for it: extractor and version.
    extractors: BTreeMap<String, i32>,
}

fn known_documents(
    client: &mut Client,
    source: i64,
) -> Result<HashMap<String, Known>, postgres::Error> {
    let mut known = HashMap::new();
    for row in client.query(KNOWN, &[&source])? {
        let extractors: Json = row.try_get(5)?;
        let extractors = extractors
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, version)| Some((name.clone(), i32::try_from(version.as_i64()?).ok()?)))
            .collect();
        known.insert(
            row.try_get::<_, String>(1)?,
            Known {
                id: row.try_get(0)?,
                present: row.try_get(2)?,
                read: row.try_get(3)?,
                sha256: row.try_get(4)?,
                extractors,
            },
        );
    }
    Ok(known)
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
) -> Result<(), postgres::Error> {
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
    )?;
    Ok(())
}

/// Takes the entries of one walk into the index.
struct Recorder<'a, 'p> {
    client: &'a mut Client,
    statements: &'a Statements,
    plan: &'a ScanPlan<'p>,
    source: i64,
    scan: i64,
    known: HashMap<String, Known>,
    counts: Counts,
    /// Unchanged documents, to be marked as seen together.
    touched: Vec<i64>,
}

impl Recorder<'_, '_> {
    fn record(&mut self, entry: Entry) -> Result<(), postgres::Error> {
        self.counts.seen += 1;
        let previous = self.known.remove(&entry.path);
        match entry.content {
            Ok(bytes) => self.read(&entry.path, bytes, previous),
            Err(unread) => self.unread(&entry.path, entry.bytes, &unread, previous),
        }
    }

    /// The extractors a document with this content is to have extracts of.
    fn expected(&self, text: bool) -> BTreeMap<String, i32> {
        if !text {
            return BTreeMap::new();
        }
        self.plan
            .extractors
            .iter()
            .map(|(name, version)| (name.to_string(), i32::try_from(*version).unwrap_or(i32::MAX)))
            .collect()
    }

    fn read(
        &mut self,
        path: &str,
        bytes: Vec<u8>,
        previous: Option<Known>,
    ) -> Result<(), postgres::Error> {
        let size = bytes.len() as i64;
        let sha256 = sha256_hex(&bytes);
        let body = extract::body(bytes);
        let text = match &body {
            Body::Text(text) => Some(text.as_str()),
            Body::Binary => None,
        };
        let binary = text.is_none();
        let statements = self.statements;
        match previous {
            Some(known) if known.present && known.sha256.as_deref() == Some(sha256.as_str()) => {
                self.counts.unchanged += 1;
                if known.read {
                    self.touched.push(known.id);
                } else {
                    self.client
                        .execute(&statements.update_status, &[&known.id, &size, &self.scan])?;
                }
                // The content is in hand: extracts that are not the ones the
                // declaration asks for now are made again from it.
                if known.extractors != self.expected(text.is_some()) {
                    self.extract(known.id, path, text, false)?;
                }
            }
            Some(known) => {
                if known.present {
                    self.counts.changed += 1;
                } else {
                    self.counts.added += 1;
                }
                self.client.execute(
                    &statements.update_content,
                    &[&known.id, &size, &sha256, &binary, &text, &self.scan],
                )?;
                self.extract(known.id, path, text, false)?;
            }
            None => {
                self.counts.added += 1;
                let id: i64 = self
                    .client
                    .query_one(
                        &statements.insert_read,
                        &[
                            &self.source,
                            &path,
                            &size,
                            &sha256,
                            &binary,
                            &text,
                            &self.scan,
                        ],
                    )?
                    .try_get(0)?;
                self.extract(id, path, text, true)?;
            }
        }
        Ok(())
    }

    fn unread(
        &mut self,
        path: &str,
        size: u64,
        unread: &Unread,
        previous: Option<Known>,
    ) -> Result<(), postgres::Error> {
        self.counts.unreadable += 1;
        let status = unread.status();
        let reason = unread.detail();
        let reason = without_nul(&reason);
        // Only a file that is too large has a size that was looked at.
        let size: Option<i64> = matches!(unread, Unread::TooLarge).then_some(size as i64);
        let statements = self.statements;
        match previous {
            Some(known) if known.present => self.client.execute(
                &statements.update_unread,
                &[&known.id, &status, &reason, &size, &self.scan],
            )?,
            Some(known) => self.client.execute(
                &statements.renew_unread,
                &[&known.id, &status, &reason, &size, &self.scan],
            )?,
            None => self.client.execute(
                &statements.insert_unread,
                &[&self.source, &path, &status, &reason, &size, &self.scan],
            )?,
        };
        Ok(())
    }

    /// Replaces the extracts of a document with what the declaration's
    /// extractors find in its text. Binary content has none.
    fn extract(
        &mut self,
        document: i64,
        path: &str,
        text: Option<&str>,
        fresh: bool,
    ) -> Result<(), postgres::Error> {
        if !fresh {
            self.client
                .execute(&self.statements.delete_extracts, &[&document])?;
        }
        let Some(text) = text else {
            return Ok(());
        };
        for (name, _) in self.plan.extractors {
            if let Some(extract) = extract::extract(name, path, text) {
                insert_extract(
                    self.client,
                    &self.statements.insert_extract,
                    document,
                    &extract,
                    Some(self.scan),
                    self.plan.run_id,
                )?;
            }
        }
        Ok(())
    }
}

/// Scans a source: walks it and stores what changed, in one transaction.
///
/// Only one scan of a source runs at a time; another one fails with
/// `index.busy`. A scan that fails changes nothing but its own row, which
/// says why.
pub fn scan(
    session: &mut Session,
    config: &ConnectionConfig,
    plan: &ScanPlan<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Json, HostError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let key = lock_key(&format!("source/{}/{}", plan.namespace, plan.name));
    let locked = session
        .client()
        .query_one(TRY_LOCK, &[&key])
        .and_then(|row| row.try_get::<_, bool>(0));
    match locked {
        Ok(true) => {}
        Ok(false) => {
            return Err(HostError::new(
                "index.busy",
                format!(
                    "another scan of '{}' is in progress; a source is scanned by one run at a time",
                    plan.name
                ),
            )
            .retryable()
            .with("source", plan.name));
        }
        Err(error) => return Err(stored(session.failure(&error, cancel))),
    }
    let outcome = scan_locked(session, config, plan, cancel);
    if !session.is_lost() {
        let _ = session.client().query_one(UNLOCK, &[&key]);
    }
    outcome
}

fn scan_locked(
    session: &mut Session,
    config: &ConnectionConfig,
    plan: &ScanPlan<'_>,
    cancel: &Arc<AtomicBool>,
) -> Result<Json, HostError> {
    let (source, scan) = match begin_scan(session.client(), plan) {
        Ok(started) => started,
        Err(failure) => {
            let error = match failure {
                Failure::Server(error) => stored(session.failure(&error, cancel)),
                Failure::Host(error) => error,
            };
            session.end_transaction();
            return Err(error);
        }
    };
    let error = match walk_into(session.client(), plan, source, scan, cancel) {
        Ok(result) => return Ok(result),
        Err(ScanFailure::Database(error)) => stored(session.failure(&error, cancel)),
        Err(ScanFailure::Cancelled) => cancelled(),
        Err(ScanFailure::Root(problem)) => HostError::new(
            "index.scan_failed",
            format!("the scan of '{}' failed: {problem}", plan.name),
        ),
    };
    // Nothing of the walk stays.
    session.end_transaction();
    let reason = if error.kind == "cancelled" {
        "the run was cancelled".to_string()
    } else {
        error.message.clone()
    };
    record_failure(session, config, scan, &reason);
    Err(error.with("scan", scan).with("source", plan.name))
}

/// Brings the source's row up to date and records the scan as running, in a
/// transaction of its own. A source of the namespace that another document
/// declares is not this document's to scan.
fn begin_scan(client: &mut Client, plan: &ScanPlan<'_>) -> Result<(i64, i64), Failure> {
    client.batch_execute("BEGIN")?;
    let location = plan.location();
    let row = client.query_opt(
        UPSERT_SOURCE,
        &[
            &plan.namespace,
            &plan.name,
            &location.as_ref(),
            &plan.visibility,
            &plan.declared_in,
            plan.declaration,
        ],
    )?;
    let Some(row) = row else {
        let other: String = client
            .query_one(DECLARED_IN, &[&plan.namespace, &plan.name])?
            .try_get(0)?;
        return Err(HostError::new(
            "index.conflict",
            format!(
                "the source '{}' of namespace '{}' is declared by another document, {other}; \
                 a name is declared once in a namespace",
                plan.name, plan.namespace
            ),
        )
        .with("namespace", plan.namespace)
        .with("source", plan.name)
        .with("declared_in", other)
        .into());
    };
    let source: i64 = row.try_get(0)?;
    client.execute(ABANDONED, &[&source])?;
    let scan: i64 = client
        .query_one(START, &[&source, &plan.run_id])?
        .try_get(0)?;
    client.batch_execute("SELECT 1; COMMIT")?;
    Ok((source, scan))
}

/// The walk, and what it changes, in one transaction that commits only when
/// everything was recorded.
fn walk_into(
    client: &mut Client,
    plan: &ScanPlan<'_>,
    source: i64,
    scan: i64,
    cancel: &AtomicBool,
) -> Result<Json, ScanFailure> {
    let directory = scan_fs::open_root(plan.base, plan.root).map_err(ScanFailure::Root)?;
    client.batch_execute("BEGIN")?;
    let statements = Statements::prepare(client)?;
    let known = known_documents(client, source)?;
    let mut recorder = Recorder {
        client,
        statements: &statements,
        plan,
        source,
        scan,
        known,
        counts: Counts::default(),
        touched: Vec::new(),
    };
    let mut failure = None;
    let walk = scan_fs::walk_open(directory, plan.filter, plan.max_file_bytes, &mut |entry| {
        if cancel.load(Ordering::SeqCst) {
            failure = Some(ScanFailure::Cancelled);
            return Next::Stop;
        }
        match recorder.record(entry) {
            Ok(()) => Next::Continue,
            Err(error) => {
                failure = Some(ScanFailure::Database(error));
                Next::Stop
            }
        }
    });
    if let Some(failure) = failure {
        return Err(failure);
    }
    let Recorder {
        client,
        known,
        mut counts,
        touched,
        ..
    } = recorder;
    for chunk in touched.chunks(BATCH) {
        client.execute(&statements.touch, &[&scan, &chunk])?;
    }
    // What the walk did not see.
    let missing: Vec<i64> = known
        .values()
        .filter(|known| known.present)
        .map(|known| known.id)
        .collect();
    if walk.complete {
        // The whole tree was read: what is not in it is gone.
        for chunk in missing.chunks(BATCH) {
            client.execute(&statements.delete_extracts_of, &[&chunk])?;
            counts.deleted += client.execute(&statements.mark_deleted, &[&scan, &chunk])? as i64;
        }
    } else {
        // It may be in what was not read. Nothing is concluded about it.
        counts.unconfirmed = missing.len() as i64;
    }
    let status = if walk.complete { "complete" } else { "partial" };
    let problems: Vec<String> = walk
        .problems
        .iter()
        .map(|problem| without_nul(problem).into_owned())
        .collect();
    client.execute(
        FINISH,
        &[
            &scan,
            &status,
            &walk.complete,
            &counts.seen,
            &counts.added,
            &counts.changed,
            &counts.unchanged,
            &counts.deleted,
            &counts.unreadable,
            &counts.unconfirmed,
            &problems,
        ],
    )?;
    if cancel.load(Ordering::SeqCst) {
        return Err(ScanFailure::Cancelled);
    }
    // A statement in front of the COMMIT keeps a failed transaction from
    // being taken for a committed one.
    client.batch_execute("SELECT 1; COMMIT")?;
    Ok(json!({
        "scan": scan,
        "source": plan.name,
        "status": status,
        "complete": walk.complete,
        "seen": counts.seen,
        "added": counts.added,
        "changed": counts.changed,
        "unchanged": counts.unchanged,
        "deleted": counts.deleted,
        "unreadable": counts.unreadable,
        "unconfirmed": counts.unconfirmed,
    }))
}

/// Records that a scan failed, in a transaction of its own. When the
/// session is gone, a new one is opened for it. If that cannot be done
/// either, the scan stays `running` until the next scan of its source finds
/// it abandoned.
fn record_failure(session: &mut Session, config: &ConnectionConfig, scan: i64, reason: &str) {
    let reason = without_nul(reason);
    if !session.is_lost() {
        match session.client().execute(FAIL, &[&scan, &reason.as_ref()]) {
            Ok(_) => return,
            Err(error) => {
                session.failure(&error, &AtomicBool::new(false));
            }
        }
    }
    if let Ok(mut client) = db::open_client(config) {
        let _ = client.execute(FAIL, &[&scan, &reason.as_ref()]);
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

/// Stores the records a document declares, as it declares them now: what
/// is new or different is written, what it no longer declares is removed.
/// Returns `{records, changed, removed}`.
pub fn apply(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    document: &str,
    records: &[Declared<'_>],
    run_id: &str,
) -> Result<Json, HostError> {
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
    let outcome = session.run(cancel, |client| {
        client.batch_execute("BEGIN")?;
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
        client.batch_execute("SELECT 1; COMMIT")?;
        Ok(json!({ "records": records.len(), "changed": changed, "removed": removed }))
    });
    if outcome.is_err() {
        session.end_transaction();
    }
    outcome.map_err(stored)
}

// ----- rebuilding -------------------------------------------------------------

const OUT_OF_DATE: &str = "select x.document, x.extractor, x.version, d.path \
     from prio_index.extracts x \
     join prio_index.documents d on d.id = x.document \
     join prio_index.sources s on s.id = d.source \
     where s.namespace = $1 and ($2::text is null or s.name = $2) \
     and d.state = 'present' and d.text is not null \
     order by d.id, x.extractor";
const STORED_TEXT: &str = "select text from prio_index.documents where id = $1";
const REMADE: &str = "update prio_index.extracts set version = $3, status = $4, note = $5, \
     elements = $6, scan = null, run_id = $7, made_at = clock_timestamp() \
     where document = $1 and extractor = $2";

/// Makes again, from the stored text, every extract of the namespace's
/// sources (or of the one named) that another version of its extractor
/// made. Nothing is read from a source. Returns `{documents, rebuilt}`.
pub fn rebuild(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    source: Option<&str>,
    run_id: &str,
) -> Result<Json, HostError> {
    let outcome = session.run(cancel, |client| {
        client.batch_execute("BEGIN")?;
        let mut stale: Vec<(i64, String, String)> = Vec::new();
        for row in client.query(OUT_OF_DATE, &[&namespace, &source])? {
            let extractor: String = row.try_get(1)?;
            let version: i32 = row.try_get(2)?;
            // An extractor this host does not have cannot make it again.
            let current = extract::version_of(&extractor)
                .and_then(|(_, current)| i32::try_from(current).ok());
            if current.is_some_and(|current| current != version) {
                stale.push((row.try_get(0)?, extractor, row.try_get(3)?));
            }
        }
        let remade = client.prepare(REMADE)?;
        let mut documents = 0u64;
        let mut text: Option<(i64, String)> = None;
        for (document, extractor, path) in &stale {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled().into());
            }
            // One document's text at a time.
            if text.as_ref().map(|(id, _)| *id) != Some(*document) {
                let stored: String = client.query_one(STORED_TEXT, &[document])?.try_get(0)?;
                text = Some((*document, stored));
                documents += 1;
            }
            let Some((_, body)) = &text else { continue };
            let Some(extract) = extract::extract(extractor, path, body) else {
                continue;
            };
            let (status, note, elements) = outcome_columns(&extract.outcome);
            let version = i32::try_from(extract.version).unwrap_or(i32::MAX);
            client.execute(
                &remade,
                &[
                    document,
                    extractor,
                    &version,
                    &status,
                    &note.as_deref(),
                    &elements,
                    &run_id,
                ],
            )?;
        }
        client.batch_execute("SELECT 1; COMMIT")?;
        Ok(json!({ "documents": documents, "rebuilt": stale.len() }))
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
            let statement = client.prepare(sql)?;
            let rows = client.query(&statement, params)?;
            Ok(db::rows_to_json(statement.columns(), &rows)?)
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
     c.changed, c.unchanged, c.deleted, c.unreadable, c.unconfirmed, c.problems, c.reason \
     from prio_index.sources s \
     left join lateral (select * from prio_index.scans where source = s.id order by id desc limit 1) c on true \
     where s.namespace = $1 order by s.name";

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

/// The columns of a document, and the latest scans that finished.
const DOCUMENT: &str = "with latest as (select source, max(id) as scan from prio_index.scans \
     where status in ('complete', 'partial') group by source) \
     select s.name as source, d.path, d.state, d.sha256 as hash, d.revision, d.retrieved_at, \
     d.status, d.reason, d.bytes, d.\"binary\", \
     coalesce((select jsonb_object_agg(x.extractor, jsonb_strip_nulls(jsonb_build_object(\
     'status', x.status, 'version', x.version, 'note', x.note))) \
     from prio_index.extracts x where x.document = d.id), '{}'::jsonb) as extractors";
const DOCUMENTS_FROM: &str = " from prio_index.documents d \
     join prio_index.sources s on s.id = d.source \
     left join latest l on l.source = d.source \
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
    /// Present, and not seen by the latest scan of their source that
    /// finished.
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
         and ($4::boolean is null or (d.state = 'present' and d.last_seen is distinct from l.scan) = $4) \
         order by s.name, d.path"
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
     from prio_index.documents d \
     join prio_index.sources s on s.id = d.source \
     cross join websearch_to_tsquery('simple', $2) q \
     where s.namespace = $1 and ($3::text is null or s.name = $3) \
     and d.state = 'present' and d.search @@ q \
     and exists (select 1 from prio_index.extracts x where x.document = d.id \
     and x.extractor = 'text' and x.status = 'ok') \
     order by rank desc, s.name, d.path limit $4";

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
    let rows = rows(
        session,
        cancel,
        SEARCH,
        &[&namespace, &query.as_ref(), &source, &limit],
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
     join prio_index.documents d on d.id = x.document \
     join prio_index.sources s on s.id = d.source \
     cross join lateral jsonb_array_elements(x.elements) with ordinality as e(value, n) \
     where s.namespace = $1 and d.state = 'present' \
     and ($2::text is null or s.name = $2) and ($3::text is null or d.path = $3) \
     and ($4::text is null or e.value ->> 'kind' = $4) \
     order by s.name, d.path, x.extractor, e.n";

/// The elements the extractors found in present documents.
pub fn extracts(
    session: &mut Session,
    cancel: &Arc<AtomicBool>,
    namespace: &str,
    filter: &ExtractFilter<'_>,
) -> Result<Json, HostError> {
    let rows = rows(
        session,
        cancel,
        EXTRACTS,
        &[&namespace, &filter.source, &filter.path, &filter.kind],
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
     order by s.name, o.kind, o.key";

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
     and ($3::text is null or id = $3) order by namespace, id";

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
        assert_eq!((status, note.as_deref()), ("failed", Some("line 1: \\u{0}")));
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
