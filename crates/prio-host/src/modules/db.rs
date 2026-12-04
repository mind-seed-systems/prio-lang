//! The `db` namespace: PostgreSQL through connections the host configures.
//!
//! A program names a connection; the host holds what is behind the name. A
//! connection handle is good for the run that opened it. When the run ends,
//! however it ends, every open transaction is rolled back and every
//! connection is closed.
//!
//! The host keeps three things true that a database client alone would not:
//!
//! * **It knows whether a transaction is open.** Transactions are opened and
//!   ended by `db.begin`, `db.commit` and `db.rollback` only; the same
//!   statements written in SQL are refused. The host refuses external
//!   effects while a transaction is open, and can do so because no
//!   transaction is open behind its back.
//! * **A commit that did not happen is an error.** PostgreSQL answers
//!   `COMMIT` in a failed transaction by rolling back, without an error.
//!   Here that is a failed commit.
//! * **A cancelled run stops its statement.** While a statement runs, a
//!   thread watches the run's cancellation flag and asks the server to cancel.
//!
//! Use a Unix socket or an explicitly configured verified TLS connection.
//! PostgreSQL sessions and their cancellation channel use the same transport.

mod convert;
mod numeric;
mod sql;
mod transport;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use postgres::error::{Severity, SqlState};
use postgres::types::ToSql;
use postgres::{CancelToken, Client};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

pub use convert::{
    Param, check_columns, check_data, column_names, row_to_json, rows_to_json, to_param, to_params,
    type_name,
};

use super::core::sha256_hex;
use super::{Context, Module};
use crate::config::ConnectionConfig;
use crate::error::{HostError, arg_list, arg_str, bad_argument};
use transport::Transport;

/// The class of a connection handle.
const HANDLE_CLASS: &str = "db.conn";

/// How often the watcher looks at the cancellation flag while a statement
/// runs.
const POLL: Duration = Duration::from_millis(20);

/// How long the watcher waits before it asks again. A request that reaches
/// the server between two messages of a statement is dropped there, so one
/// request is not enough.
const RESEND: Duration = Duration::from_millis(250);

/// How often a rollback is tried again when a cancel request that was meant
/// for an earlier statement hits it instead.
const ROLLBACK_ATTEMPTS: usize = 4;

const CREATE_MIGRATIONS: &str = "create table if not exists prio_migrations (\
     set_name text not null, \
     version integer not null, \
     name text not null, \
     checksum text not null, \
     applied_at timestamptz not null default now(), \
     primary key (set_name, version))";
const HAS_MIGRATIONS: &str = "select to_regclass('prio_migrations') is not null";
// The casts make the host independent of how a table it did not create
// declares these columns.
const RECORDED: &str =
    "select version::integer, checksum::text from prio_migrations where set_name = $1";
const RECORDED_STEP: &str =
    "select checksum::text from prio_migrations where set_name = $1 and version = $2";
const RECORD: &str =
    "insert into prio_migrations (set_name, version, name, checksum) values ($1, $2, $3, $4)";
const LOCK_SET: &str = "select pg_advisory_xact_lock($1)";
// The transaction a step runs in, by its ID. Asking for the ID gives the
// transaction one; asking afterwards whether one is assigned does not, so a
// transaction that ended (even with AND CHAIN) is told from the one that was
// begun.
const OPENED_TRANSACTION: &str = "select pg_current_xact_id()::text";
const CURRENT_TRANSACTION: &str = "select pg_current_xact_id_if_assigned()::text";

fn cancelled() -> HostError {
    HostError::new("cancelled", "the run was cancelled")
}

/// The kind of an error the server reports, and whether the same call may
/// succeed if it is made again.
fn kind_of(sqlstate: &str) -> (&'static str, bool) {
    match sqlstate {
        // Serialization failure, deadlock.
        "40001" | "40P01" => ("db.serialization", true),
        // Query cancelled. Whether by the timeout or by a cancelled run is
        // decided by who looks at the error.
        "57014" => ("db.timeout", false),
        // Shutdown, crash recovery, starting up.
        "57P01" | "57P02" | "57P03" => ("db.unavailable", true),
        _ => match sqlstate.get(..2).unwrap_or_default() {
            "23" => ("db.constraint", false),
            "42" => ("db.syntax", false),
            "08" => ("db.unavailable", true),
            _ => ("db.error", false),
        },
    }
}

/// Whether a client error says that the server could not be talked to, as
/// opposed to the server or the client refusing something.
fn is_communication_failure(error: &postgres::Error) -> bool {
    if error.as_db_error().is_some() {
        return false;
    }
    if error.is_closed() {
        return true;
    }
    // A value the client could not convert has a cause, and it is not the
    // operating system's. An error without a cause is the protocol gone
    // wrong.
    std::error::Error::source(error).is_none_or(|cause| cause.is::<std::io::Error>())
}

/// The error a program sees for a failure of the PostgreSQL client.
///
/// An error from the server keeps its message and carries `sqlstate`; its
/// kind follows from the SQLSTATE. A failure to talk to the server is
/// `db.unavailable`.
pub fn error_from(error: &postgres::Error) -> HostError {
    let Some(server) = error.as_db_error() else {
        let cause = std::error::Error::source(error)
            .map(|cause| format!(": {cause}"))
            .unwrap_or_default();
        let message = format!("{error}{cause}");
        return if is_communication_failure(error) {
            HostError::new("db.unavailable", message).retryable()
        } else {
            HostError::new("db.error", message)
        };
    };
    let sqlstate = server.code().code();
    let (kind, retryable) = kind_of(sqlstate);
    let mut host = HostError::new(kind, server.message()).with("sqlstate", sqlstate);
    host.retryable = retryable;
    if kind == "db.constraint"
        && let Some(constraint) = server.constraint()
    {
        host = host.with("constraint", constraint);
    }
    if let Some(detail) = server.detail() {
        host = host.with("detail", detail);
    }
    host
}

/// Opens a client for a configured connection and sets the statement
/// timeout of its session. A failure is `db.unavailable`.
pub fn open_client(config: &ConnectionConfig) -> Result<Client, HostError> {
    open_transport(config).map(|(client, _)| client)
}

fn open_transport(config: &ConnectionConfig) -> Result<(Client, Transport), HostError> {
    let settings = config.client_config().map_err(|problem| {
        HostError::new(
            "db.unavailable",
            format!("the connection cannot be used: {problem}"),
        )
    })?;
    let unavailable = |error: postgres::Error| {
        let mut host = error_from(&error);
        host.kind = "db.unavailable".to_string();
        host.retryable = true;
        host.message = format!("cannot connect: {}", host.message);
        host
    };
    let transport = Transport::configured(config.tls_ca_file.as_deref())?;
    let mut client = transport.connect(&settings).map_err(unavailable)?;
    client
        .batch_execute(&format!(
            "SET statement_timeout = {}",
            config.statement_timeout_ms
        ))
        .map_err(unavailable)?;
    Ok((client, transport))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the watcher of a connection is told.
#[derive(Default)]
struct Watch {
    /// The cancellation flag of the run, while a statement may be running.
    armed: Option<Arc<AtomicBool>>,
    /// When the server was last asked to cancel that statement.
    asked: Option<Instant>,
    /// The connection is closing.
    stop: bool,
}

/// The thread that cancels the statement of a connection when the run is
/// cancelled. It lives exactly as long as the connection: dropping the
/// watcher stops the thread and waits for it.
struct Watcher {
    shared: Arc<(Mutex<Watch>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn start(token: CancelToken, transport: Transport) -> std::io::Result<Watcher> {
        let shared = Arc::new((Mutex::new(Watch::default()), Condvar::new()));
        let theirs = shared.clone();
        let thread = std::thread::Builder::new()
            .name("prio-db-cancel".to_string())
            .spawn(move || watch(&theirs, &token, &transport))?;
        Ok(Watcher {
            shared,
            thread: Some(thread),
        })
    }

    /// A statement is about to run. The watcher watches until what this
    /// returns is dropped.
    fn arm(&self, cancel: &Arc<AtomicBool>) -> Armed<'_> {
        let mut watch = lock(&self.shared.0);
        watch.armed = Some(cancel.clone());
        watch.asked = None;
        drop(watch);
        self.shared.1.notify_one();
        Armed(self)
    }
}

/// A watcher that is watching.
struct Armed<'a>(&'a Watcher);

impl Drop for Armed<'_> {
    /// The statement is over. The watcher asks the server with the lock
    /// held, so once this has run no request is on its way out of the host
    /// and none will follow.
    fn drop(&mut self) {
        lock(&self.0.shared.0).armed = None;
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        lock(&self.shared.0).stop = true;
        self.shared.1.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn watch(shared: &(Mutex<Watch>, Condvar), token: &CancelToken, transport: &Transport) {
    let (state, wake) = shared;
    let mut watch = lock(state);
    loop {
        if watch.stop {
            return;
        }
        let Some(cancel) = watch.armed.clone() else {
            watch = wake.wait(watch).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let due = watch.asked.is_none_or(|asked| asked.elapsed() >= RESEND);
        if due && cancel.load(Ordering::SeqCst) {
            // The server does not say whether a request arrived in time.
            // The statement ending is the answer.
            let _ = transport.cancel(token);
            watch.asked = Some(Instant::now());
        }
        watch = wake
            .wait_timeout(watch, POLL)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// What went wrong in a piece of work on a session.
pub enum Failure {
    /// The client or the server reported it.
    Server(postgres::Error),
    /// The host decided it.
    Host(HostError),
}

impl From<postgres::Error> for Failure {
    fn from(error: postgres::Error) -> Failure {
        Failure::Server(error)
    }
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Failure {
        Failure::Host(error)
    }
}

/// One step of a migration set.
pub struct MigrationStep<'a> {
    pub version: i32,
    pub name: &'a str,
    pub sql: &'a str,
}

fn bad_migration(message: String) -> HostError {
    HostError::new("db.bad_migration", message)
}

/// Reads the steps of a migration set in the form `db.migrate` takes them:
/// records `{version, name, sql}` whose versions count from 1 without gaps,
/// none of which opens or ends a transaction.
pub fn read_steps(list: &[Json]) -> Result<Vec<MigrationStep<'_>>, HostError> {
    let mut steps = Vec::with_capacity(list.len());
    for (index, item) in list.iter().enumerate() {
        let expected = index + 1;
        let fields = item.as_object().ok_or_else(|| {
            bad_migration(format!(
                "step {expected} must be a record with version, name and sql"
            ))
        })?;
        if let Some(unknown) = fields
            .keys()
            .find(|key| !matches!(key.as_str(), "version" | "name" | "sql"))
        {
            return Err(bad_migration(format!(
                "step {expected} has the field '{unknown}'; a step has version, name and sql"
            )));
        }
        let version = fields.get("version").and_then(Json::as_i64);
        if version != Some(expected as i64) {
            return Err(bad_migration(format!(
                "versions count from 1 without gaps: step {expected} has the version {}",
                version
                    .map(|version| version.to_string())
                    .unwrap_or_else(|| "nothing an integer can be".to_string())
            )));
        }
        let text = |field: &str| {
            fields
                .get(field)
                .and_then(Json::as_str)
                .ok_or_else(|| bad_migration(format!("step {expected} needs '{field}', a string")))
        };
        let version = i32::try_from(expected)
            .map_err(|_| bad_migration("a migration set has too many steps".to_string()))?;
        let (name, sql) = (text("name")?, text("sql")?);
        // A step runs in a transaction of the host's, together with the
        // record that it was applied. SQL that ends that transaction would
        // part the two.
        if let Some(keyword) = sql::transaction_control_in(sql) {
            return Err(bad_migration(format!(
                "step {expected} ('{name}') contains {keyword}, which opens or ends a transaction; \
                 a step runs in a transaction of its own, which commits it together with the record that it was applied"
            ))
            .with("version", version)
            .with("statement", keyword));
        }
        steps.push(MigrationStep { version, name, sql });
    }
    Ok(steps)
}

/// The advisory lock that serialises the runs migrating one set.
fn lock_key(set: &str) -> i64 {
    let digest = Sha256::digest(format!("prio.migrations/{set}").as_bytes());
    let mut key = [0u8; 8];
    key.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(key)
}

/// Refuses text the host must not send as the statement of `db.query` or
/// `db.exec`.
fn check_statement(sql: &str) -> Result<(), HostError> {
    check_text(sql)?;
    if let Some(keyword) = sql::transaction_control(sql) {
        return Err(HostError::new(
            "db.transaction_control",
            format!(
                "{keyword} opens or ends a transaction, and transactions belong to the host: \
                 use conn:transaction(function(tx) ... end), which commits when the function returns and rolls back when it raises"
            ),
        )
        .with("statement", keyword));
    }
    Ok(())
}

/// The protocol ends SQL text at a zero byte, so text cannot hold one.
fn check_text(sql: &str) -> Result<(), HostError> {
    if sql.contains('\0') {
        return Err(HostError::new(
            "db.syntax",
            "a statement cannot contain a zero byte",
        ));
    }
    Ok(())
}

fn borrowed(params: &[Param]) -> Vec<&(dyn ToSql + Sync)> {
    params
        .iter()
        .map(|param| param as &(dyn ToSql + Sync))
        .collect()
}

/// Runs a statement and returns its rows in the form of the host interface:
/// `{columns = [names], rows = [records]}`. The statement is prepared first,
/// so that the parameters are converted to the types the server reports and
/// a result the host cannot deliver is refused before anything runs.
pub fn query(client: &mut Client, sql: &str, params: &[Json]) -> Result<Json, HostError> {
    check_text(sql)?;
    query_in(client, sql, params).map_err(|failure| match failure {
        Failure::Server(error) => error_from(&error),
        Failure::Host(error) => error,
    })
}

/// Runs a statement and returns the number of rows it affected.
pub fn execute(client: &mut Client, sql: &str, params: &[Json]) -> Result<u64, HostError> {
    check_text(sql)?;
    execute_in(client, sql, params).map_err(|failure| match failure {
        Failure::Server(error) => error_from(&error),
        Failure::Host(error) => error,
    })
}

fn query_in(client: &mut Client, sql: &str, params: &[Json]) -> Result<Json, Failure> {
    let statement = client.prepare(sql)?;
    check_columns(statement.columns())?;
    let params = to_params(params, statement.params())?;
    let rows = client.query(&statement, &borrowed(&params))?;
    Ok(rows_to_json(statement.columns(), &rows)?)
}

fn execute_in(client: &mut Client, sql: &str, params: &[Json]) -> Result<u64, Failure> {
    let statement = client.prepare(sql)?;
    let params = to_params(params, statement.params())?;
    Ok(client.execute(&statement, &borrowed(&params))?)
}

fn migrations_table_exists(client: &mut Client) -> Result<bool, postgres::Error> {
    match client.query(HAS_MIGRATIONS, &[])?.first() {
        Some(row) => row.try_get(0),
        None => Ok(false),
    }
}

fn ensure_migrations_table(client: &mut Client) -> Result<(), Failure> {
    if migrations_table_exists(client)? {
        return Ok(());
    }
    match client.batch_execute(CREATE_MIGRATIONS) {
        Ok(()) => Ok(()),
        // Another run may have created the table at the same moment, and a
        // role that may not create it can still use one that exists.
        Err(error) => match migrations_table_exists(client) {
            Ok(true) => Ok(()),
            _ => Err(error.into()),
        },
    }
}

/// A session with a server: a client, and the thread that cancels its
/// statement when the run is cancelled. Each connection a program opens is
/// one, and the index, which is the host's own database, has one too.
pub struct Session {
    client: Client,
    watcher: Watcher,
    /// The session can no longer be used. Its transaction, if it had one,
    /// is gone with it.
    lost: bool,
}

impl Session {
    /// Opens a session for a configured connection. A failure is
    /// `db.unavailable`.
    pub fn open(config: &ConnectionConfig) -> Result<Session, HostError> {
        let (client, transport) = open_transport(config)?;
        let watcher = Watcher::start(client.cancel_token(), transport).map_err(|error| {
            HostError::new(
                "db.unavailable",
                format!("cannot watch the connection for cancellation: {error}"),
            )
            .retryable()
        })?;
        Ok(Session {
            client,
            watcher,
            lost: false,
        })
    }

    /// Whether the session can no longer be used: the server ended it, or it
    /// cannot be talked to any more.
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// The client, for work that a cancellation of the run does not
    /// interrupt. What a failure of that work means is [`Session::failure`]'s
    /// to say.
    pub fn client(&mut self) -> &mut Client {
        &mut self.client
    }

    /// What a failed client call means for the session and for the caller.
    /// The session is lost when the failure ended it. A statement that was
    /// cancelled because the run was is `cancelled`.
    pub fn failure(&mut self, error: &postgres::Error, cancel: &AtomicBool) -> HostError {
        let fatal = match error.as_db_error() {
            // The server ends the session after an error of these severities.
            Some(server) => match server.parsed_severity() {
                Some(severity) => matches!(severity, Severity::Fatal | Severity::Panic),
                None => matches!(server.severity(), "FATAL" | "PANIC"),
            },
            None => is_communication_failure(error),
        };
        if fatal || self.client.is_closed() {
            self.lost = true;
        }
        if error.code() == Some(&SqlState::QUERY_CANCELED) && cancel.load(Ordering::SeqCst) {
            return cancelled();
        }
        error_from(error)
    }

    /// Does work that a cancellation of the run may interrupt.
    pub fn run<T>(
        &mut self,
        cancel: &Arc<AtomicBool>,
        work: impl FnOnce(&mut Client) -> Result<T, Failure>,
    ) -> Result<T, HostError> {
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let armed = self.watcher.arm(cancel);
        let result = work(&mut self.client);
        drop(armed);
        result.map_err(|failure| match failure {
            Failure::Server(error) => self.failure(&error, cancel),
            Failure::Host(error) => error,
        })
    }

    /// Rolls back whatever transaction the session is in.
    fn rollback(&mut self) -> Result<(), postgres::Error> {
        let mut attempt = 1;
        loop {
            match self.client.batch_execute("ROLLBACK") {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.code() == Some(&SqlState::QUERY_CANCELED)
                        && attempt < ROLLBACK_ATTEMPTS =>
                {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Makes sure no transaction is left open: by rolling back, or, when
    /// that cannot be done, by giving the session up. The server ends the
    /// transaction of a session that closes.
    pub fn end_transaction(&mut self) {
        if !self.lost && self.rollback().is_err() {
            self.lost = true;
        }
    }

    /// Applies the steps of a migration set that are not applied yet, each
    /// in a transaction of its own, and returns `{applied, current}`. The
    /// session must have no transaction open. See `db.migrate` in the host
    /// interface.
    pub fn migrate(
        &mut self,
        cancel: &Arc<AtomicBool>,
        set: &str,
        steps: &[MigrationStep<'_>],
    ) -> Result<Json, HostError> {
        self.run(cancel, ensure_migrations_table)?;
        let mut recorded = self.run(cancel, |client| {
            let mut recorded = BTreeMap::new();
            for row in client.query(RECORDED, &[&set])? {
                recorded.insert(row.try_get::<_, i32>(0)?, row.try_get::<_, String>(1)?);
            }
            Ok(recorded)
        })?;
        let mut applied: Vec<i32> = Vec::new();
        for step in steps {
            let checksum = sha256_hex(step.sql.as_bytes());
            let on_record = match recorded.entry(step.version) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(entry) => match self.apply(cancel, set, step, &checksum) {
                    Ok(None) => {
                        applied.push(step.version);
                        entry.insert(checksum);
                        continue;
                    }
                    // Another run applied the step while this one waited.
                    Ok(Some(theirs)) => entry.insert(theirs).clone(),
                    Err(mut error) => {
                        if error.kind != "cancelled" {
                            error.message = format!(
                                "step {} ('{}') of migration set '{set}' failed: {}",
                                step.version, step.name, error.message
                            );
                        }
                        return Err(error
                            .with("set", set)
                            .with("version", step.version)
                            .with("applied", applied));
                    }
                },
            };
            if on_record != checksum {
                return Err(HostError::new(
                    "db.migration_changed",
                    format!(
                        "step {} ('{}') of migration set '{set}' was applied with other SQL than it has now; \
                         applied history is not rewritten, so add a new step instead",
                        step.version, step.name
                    ),
                )
                .with("set", set)
                .with("version", step.version)
                .with("applied", applied));
            }
        }
        let current = recorded.keys().next_back().copied().unwrap_or(0);
        Ok(json!({ "applied": applied, "current": current }))
    }

    /// Applies one step and records it, in one transaction. Returns the
    /// checksum on record instead when the step turns out to be applied.
    fn apply(
        &mut self,
        cancel: &Arc<AtomicBool>,
        set: &str,
        step: &MigrationStep<'_>,
        checksum: &str,
    ) -> Result<Option<String>, HostError> {
        check_text(step.sql)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let key = lock_key(set);
        let outcome = self.run(cancel, |client| {
            client.batch_execute("BEGIN")?;
            let opened: String = client.query_one(OPENED_TRANSACTION, &[])?.try_get(0)?;
            // Two runs may migrate the same set at once. The lock lasts
            // until the transaction ends, and what the other run did is
            // looked at only once it is held.
            client.execute(LOCK_SET, &[&key])?;
            if let Some(row) = client.query(RECORDED_STEP, &[&set, &step.version])?.first() {
                let theirs: String = row.try_get(0)?;
                client.batch_execute("COMMIT")?;
                return Ok(Some(theirs));
            }
            client.batch_execute(step.sql)?;
            // The steps were read for statements that end a transaction, and
            // this makes sure: a step that ended the transaction it ran in
            // some other way is not recorded, and what is left of it is
            // rolled back.
            let current: Option<String> = client.query_one(CURRENT_TRANSACTION, &[])?.try_get(0)?;
            if current.as_deref() != Some(opened.as_str()) {
                return Err(bad_migration(
                    "its SQL ended the transaction the step runs in, so the step and the record that it was applied \
                     cannot commit together: what the SQL did may be committed, in part or in whole, and the step is \
                     not recorded as applied; what could still be rolled back was"
                        .to_string(),
                )
                .into());
            }
            client.execute(RECORD, &[&set, &step.version, &step.name, &checksum])?;
            client.batch_execute("COMMIT")?;
            Ok(None)
        });
        if outcome.is_err() {
            self.end_transaction();
        }
        outcome
    }
}

/// One open connection of a run: a session that a program opened by the
/// name of a configured connection.
struct Connection {
    /// The name the program connected by.
    name: String,
    session: Session,
    /// A transaction begun with `db.begin` has not ended.
    in_transaction: bool,
}

impl Connection {
    /// An error as the program sees it: when the connection is gone, the
    /// message says what to do.
    fn told(&self, mut error: HostError) -> HostError {
        if self.session.lost && error.kind != "cancelled" {
            error
                .message
                .push_str("; the connection is closed, open a new one with db.connect");
        }
        error
    }

    /// Does work that a cancellation of the run may interrupt.
    fn run<T>(
        &mut self,
        cancel: &Arc<AtomicBool>,
        work: impl FnOnce(&mut Client) -> Result<T, Failure>,
    ) -> Result<T, HostError> {
        let result = self.session.run(cancel, work);
        result.map_err(|error| self.told(error))
    }

    fn query(
        &mut self,
        cancel: &Arc<AtomicBool>,
        sql: &str,
        params: &[Json],
    ) -> Result<Json, HostError> {
        check_statement(sql)?;
        self.run(cancel, |client| query_in(client, sql, params))
    }

    fn exec(
        &mut self,
        cancel: &Arc<AtomicBool>,
        sql: &str,
        params: &[Json],
    ) -> Result<u64, HostError> {
        check_statement(sql)?;
        self.run(cancel, |client| execute_in(client, sql, params))
    }

    fn begin(&mut self, cancel: &Arc<AtomicBool>) -> Result<(), HostError> {
        if self.in_transaction {
            return Err(HostError::new(
                "db.transaction_open",
                "the connection has a transaction open already; a connection has one at a time",
            ));
        }
        // Nothing is begun for a run that is cancelled already.
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        match self.run(cancel, |client| Ok(client.batch_execute("BEGIN")?)) {
            Ok(()) => {
                self.in_transaction = true;
                Ok(())
            }
            Err(error) => {
                self.session.end_transaction();
                Err(error)
            }
        }
    }

    fn commit(&mut self, cancel: &Arc<AtomicBool>) -> Result<(), HostError> {
        if !self.in_transaction {
            return Err(no_transaction());
        }
        // A cancelled run commits nothing more. Its transaction stays open
        // until the program rolls it back or the run ends.
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        // PostgreSQL answers COMMIT in a failed transaction by rolling back,
        // and reports success. A statement in front of the COMMIT fails in
        // such a transaction and keeps the COMMIT from being reached, so a
        // commit that could not happen is an error here.
        let committed = self.run(cancel, |client| {
            Ok(client.batch_execute("SELECT 1; COMMIT")?)
        });
        // Committed or not, the transaction is over.
        self.in_transaction = false;
        let Err(mut error) = committed else {
            return Ok(());
        };
        if self.session.lost {
            error.retryable = false;
            error.message.push_str(
                "; this happened while committing, so it is not known whether the transaction was committed",
            );
            return Err(error.with("outcome", "unknown"));
        }
        self.session.end_transaction();
        Err(error)
    }

    fn roll_back(&mut self, cancel: &Arc<AtomicBool>) -> Result<(), HostError> {
        if !self.in_transaction {
            return Err(no_transaction());
        }
        self.in_transaction = false;
        match self.session.rollback() {
            Ok(()) => Ok(()),
            Err(error) => {
                let host = self.session.failure(&error, cancel);
                let host = self.told(host);
                // A connection that cannot roll back is given up; that ends
                // the transaction too.
                self.session.lost = true;
                Err(host)
            }
        }
    }

    fn migrate(
        &mut self,
        cancel: &Arc<AtomicBool>,
        set: &str,
        steps: &[MigrationStep<'_>],
    ) -> Result<Json, HostError> {
        if self.in_transaction {
            return Err(HostError::new(
                "db.transaction_open",
                "each migration step runs in a transaction of its own; commit or roll back the open transaction first",
            ));
        }
        let result = self.session.migrate(cancel, set, steps);
        result.map_err(|error| self.told(error))
    }

    /// Rolls back an open transaction and closes the connection.
    fn close(mut self) {
        if self.in_transaction && !self.session.lost {
            let _ = self.session.rollback();
        }
    }
}

fn no_transaction() -> HostError {
    HostError::new(
        "db.no_transaction",
        "the connection has no transaction open",
    )
}

/// The connection a handle value names.
fn handle_id(args: &[Json], function: &str) -> Result<i64, HostError> {
    let fields = args.first().and_then(Json::as_object);
    let id = fields
        .filter(|fields| {
            fields.get("$prio").and_then(Json::as_str) == Some("handle")
                && fields.get("class").and_then(Json::as_str) == Some(HANDLE_CLASS)
        })
        .and_then(|fields| fields.get("id"))
        .and_then(Json::as_i64);
    id.ok_or_else(|| bad_argument(function, 0, "a database connection"))
}

/// The `db` namespace.
pub struct Db {
    /// The connections the host is configured with, by name.
    connections: BTreeMap<String, ConnectionConfig>,
    /// The connections of the run, by handle.
    open: BTreeMap<i64, Connection>,
    /// Handles of connections that were lost. They are closed.
    lost: BTreeSet<i64>,
    next_handle: i64,
}

impl Db {
    pub fn new(connections: BTreeMap<String, ConnectionConfig>) -> Db {
        Db {
            connections,
            open: BTreeMap::new(),
            lost: BTreeSet::new(),
            next_handle: 1,
        }
    }

    /// How many connections are open.
    pub fn open_connections(&self) -> usize {
        self.open.len()
    }

    fn connect(
        &mut self,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let name = arg_str(args, 0, "db.connect")?;
        // The capability comes before the lookup: a program learns nothing
        // about a connection it may not use, not even whether it exists.
        context.authority.require("db", Some(name))?;
        let config = self.connections.get(name).ok_or_else(|| {
            HostError::new(
                "db.unknown_connection",
                format!("the host has no connection named '{name}'"),
            )
            .with("connection", name)
        })?;
        if context.cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let session = Session::open(config).map_err(|error| error.with("connection", name))?;
        let id = self.next_handle;
        self.next_handle += 1;
        self.open.insert(
            id,
            Connection {
                name: name.to_string(),
                session,
                in_transaction: false,
            },
        );
        Ok(vec![
            json!({ "$prio": "handle", "class": HANDLE_CLASS, "id": id }),
        ])
    }

    fn on_connection(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let id = handle_id(args, function)?;
        let Some(connection) = self.open.get_mut(&id) else {
            if !self.lost.contains(&id) {
                return Err(HostError::new(
                    "db.bad_handle",
                    "the connection is closed, or was never opened in this run",
                ));
            }
            // The host closed it already; closing it again changes nothing.
            if function == "db.close" {
                self.lost.remove(&id);
                return Ok(Vec::new());
            }
            return Err(HostError::new(
                "db.bad_handle",
                "the connection was lost earlier in this run and is closed; open a new one with db.connect",
            ));
        };
        context
            .authority
            .require("db", Some(connection.name.as_str()))?;
        let cancel = context.cancel;
        let was_open = connection.in_transaction;
        let result = match function {
            "db.query" => arg_str(args, 1, function)
                .and_then(|sql| Ok((sql, arg_list(args, 2, function)?)))
                .and_then(|(sql, params)| connection.query(cancel, sql, params))
                .map(|rows| vec![rows]),
            "db.exec" => arg_str(args, 1, function)
                .and_then(|sql| Ok((sql, arg_list(args, 2, function)?)))
                .and_then(|(sql, params)| connection.exec(cancel, sql, params))
                .map(|count| vec![Json::from(count)]),
            "db.begin" => connection.begin(cancel).map(|()| Vec::new()),
            "db.commit" => connection.commit(cancel).map(|()| Vec::new()),
            "db.rollback" => connection.roll_back(cancel).map(|()| Vec::new()),
            "db.migrate" => arg_str(args, 1, function)
                .and_then(|set| Ok((set, read_steps(arg_list(args, 2, function)?)?)))
                .and_then(|(set, steps)| connection.migrate(cancel, set, &steps))
                .map(|report| vec![report]),
            // `db.close`: what closing means follows below.
            _ => Ok(Vec::new()),
        };
        let closing = function == "db.close";
        let lost = connection.session.lost;
        let is_open = connection.in_transaction && !lost && !closing;
        // The count of open transactions follows the connection, whatever
        // ended the transaction: a commit, a rollback, a failed commit, the
        // loss of the connection or its closing.
        match (was_open, is_open) {
            (false, true) => *context.open_transactions += 1,
            (true, false) => {
                *context.open_transactions = context.open_transactions.saturating_sub(1)
            }
            _ => {}
        }
        if (lost || closing)
            && let Some(connection) = self.open.remove(&id)
        {
            connection.close();
            if lost {
                self.lost.insert(id);
            }
        }
        result
    }
}

impl Module for Db {
    fn namespaces(&self) -> &'static [&'static str] {
        &["db"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        match function {
            "db.connect" => self.connect(args, context),
            "db.query" | "db.exec" | "db.begin" | "db.commit" | "db.rollback" | "db.migrate"
            | "db.close" => self.on_connection(function, args, context),
            // `db.transaction` is the program's runtime calling begin, the
            // body and commit; it never reaches a host.
            other => Err(HostError::new(
                "host.unavailable",
                format!("this host does not provide '{other}'"),
            )),
        }
    }

    fn finish(&mut self) {
        for (_, connection) in std::mem::take(&mut self.open) {
            connection.close();
        }
        self.lost.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_sqlstate() {
        assert_eq!(kind_of("23505"), ("db.constraint", false));
        assert_eq!(kind_of("23000"), ("db.constraint", false));
        assert_eq!(kind_of("40001"), ("db.serialization", true));
        assert_eq!(kind_of("40P01"), ("db.serialization", true));
        // Another error of class 40 is not a failure to serialise.
        assert_eq!(kind_of("40002"), ("db.error", false));
        assert_eq!(kind_of("57014"), ("db.timeout", false));
        assert_eq!(kind_of("42601"), ("db.syntax", false));
        assert_eq!(kind_of("42P01"), ("db.syntax", false));
        assert_eq!(kind_of("08006"), ("db.unavailable", true));
        assert_eq!(kind_of("57P01"), ("db.unavailable", true));
        assert_eq!(kind_of("57P03"), ("db.unavailable", true));
        assert_eq!(kind_of("57P05"), ("db.error", false));
        assert_eq!(kind_of("25P02"), ("db.error", false));
        assert_eq!(kind_of("22003"), ("db.error", false));
        assert_eq!(kind_of(""), ("db.error", false));
    }

    #[test]
    fn steps_count_from_one_without_gaps() {
        let good = [
            json!({"version": 1, "name": "one", "sql": "select 1"}),
            json!({"version": 2, "name": "two", "sql": ""}),
        ];
        let read = read_steps(&good).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!((read[1].version, read[1].name, read[1].sql), (2, "two", ""));
        assert!(read_steps(&[]).unwrap().is_empty());
        let problem = |list: &[Json]| {
            let error = read_steps(list).err().expect("a refused list of steps");
            assert_eq!(error.kind, "db.bad_migration");
            error.message
        };
        assert!(
            problem(&[json!({"version": 2, "name": "a", "sql": ""})])
                .contains("step 1 has the version 2")
        );
        assert!(
            problem(&[
                good[0].clone(),
                json!({"version": 3, "name": "a", "sql": ""})
            ])
            .contains("step 2 has the version 3")
        );
        assert!(problem(&[good[0].clone(), good[0].clone()]).contains("step 2 has the version 1"));
        assert!(problem(&[json!({"version": 1.0, "name": "a", "sql": ""})]).contains("step 1"));
        assert!(problem(&[json!({"name": "a", "sql": ""})]).contains("without gaps"));
        assert!(problem(&[json!({"version": 1, "sql": ""})]).contains("needs 'name'"));
        assert!(problem(&[json!({"version": 1, "name": "a"})]).contains("needs 'sql'"));
        assert!(problem(&[json!({"version": 1, "name": "a", "sql": 5})]).contains("needs 'sql'"));
        assert!(
            problem(&[json!({"version": 1, "name": "a", "sql": "", "down": ""})])
                .contains("has the field 'down'")
        );
        assert!(problem(&[json!("select 1")]).contains("must be a record"));
        assert!(problem(&[Json::Null]).contains("must be a record"));
        // A step may not end the transaction it runs in, however the
        // statement that would is tucked away.
        let sneaky = read_steps(&[
            good[0].clone(),
            json!({"version": 2, "name": "sneaky", "sql": "create table a (id int); -- done\ncommit"}),
        ])
        .err()
        .expect("a step that commits");
        assert_eq!(sneaky.kind, "db.bad_migration");
        assert!(
            sneaky.message.contains("step 2 ('sneaky') contains COMMIT"),
            "{}",
            sneaky.message
        );
        assert_eq!(sneaky.detail["version"], 2);
        assert_eq!(sneaky.detail["statement"], "COMMIT");
        assert!(
            read_steps(&[
                json!({"version": 1, "name": "words", "sql": "insert into t values ('commit')"})
            ])
            .is_ok()
        );
    }

    #[test]
    fn handles_are_told_from_other_values() {
        let handle = json!({"$prio": "handle", "class": "db.conn", "id": 7});
        assert_eq!(handle_id(&[handle], "db.query").unwrap(), 7);
        for other in [
            json!(7),
            json!("main"),
            json!({"class": "db.conn", "id": 7}),
            json!({"$prio": "handle", "class": "other", "id": 7}),
            json!({"$prio": "handle", "class": "db.conn", "id": "7"}),
            Json::Null,
        ] {
            let error = handle_id(&[other], "db.query").unwrap_err();
            assert_eq!(error.kind, "host.bad_argument");
        }
        assert_eq!(
            handle_id(&[], "db.close").unwrap_err().kind,
            "host.bad_argument"
        );
    }

    #[test]
    fn statements_the_host_must_not_send_are_refused() {
        assert!(check_statement("select 1").is_ok());
        assert!(check_statement("rollback to savepoint a").is_ok());
        let begin = check_statement(" BEGIN").unwrap_err();
        assert_eq!(begin.kind, "db.transaction_control");
        assert_eq!(begin.detail["statement"], "BEGIN");
        assert_eq!(check_statement("select 1\0").unwrap_err().kind, "db.syntax");
    }

    #[test]
    fn the_lock_of_a_migration_set_depends_on_its_name_only() {
        assert_eq!(lock_key("app"), lock_key("app"));
        assert_ne!(lock_key("app"), lock_key("app2"));
    }
}
