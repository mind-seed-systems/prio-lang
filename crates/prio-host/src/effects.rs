//! The ledger of external effects.
//!
//! A write to another system cannot be rolled back and must not be repeated
//! by accident. Before the host sends one, it records the write here under
//! the idempotency key the program chose; when the answer is known it records
//! that too. A key whose outcome is not known is never sent again: the
//! program has to look at the other system and settle the key first.
//!
//! A key is a program's own. The ledger keeps every record under the program
//! that made it, its *scope*, so that the keys of two programs never meet:
//! one program cannot read, replay or settle what another recorded.
//!
//! The ledger is a trait, so that it can live in memory ([`MemoryLedger`]),
//! in a file ([`FileLedger`]) or in a database.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value as Json, json};

use crate::error::HostError;

/// What the ledger knows about one effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectState {
    /// Recorded and about to be sent. A record that is still in this state
    /// was left by a run that ended before it learned the outcome.
    Intended,
    /// The other system answered that the effect happened.
    Confirmed,
    /// The other system answered that it did not happen, or nothing was sent.
    Failed,
    /// No answer, or an answer that does not settle it.
    Unknown,
}

impl EffectState {
    pub fn as_str(self) -> &'static str {
        match self {
            EffectState::Intended => "intended",
            EffectState::Confirmed => "confirmed",
            EffectState::Failed => "failed",
            EffectState::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<EffectState> {
        [
            EffectState::Intended,
            EffectState::Confirmed,
            EffectState::Failed,
            EffectState::Unknown,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }

    /// Whether the effect may or may not have happened. Such a record has to
    /// be settled before its key can be used again.
    pub fn is_unsettled(self) -> bool {
        matches!(self, EffectState::Intended | EffectState::Unknown)
    }
}

/// One external effect, as the ledger remembers it.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectRecord {
    /// The program the effect is of: the namespace and the subagent its
    /// manifest names, `<namespace>/<subagent>`. A key means something only
    /// within its scope.
    pub scope: String,
    /// The idempotency key the program chose.
    pub key: String,
    /// What kind of effect it is, for example `github.issue_create`.
    pub kind: String,
    /// What it applies to, for example `example-org/alpha#12`.
    pub target: String,
    /// SHA-256 of the canonical request: the same key with another hash is
    /// another write.
    pub request_hash: String,
    pub state: EffectState,
    /// What the effect produced, once it is confirmed.
    pub result: Option<Json>,
    /// How many times the effect was attempted.
    pub attempts: u32,
    /// Why the record is in its state, where that needs saying.
    pub detail: Option<String>,
}

impl EffectRecord {
    /// The record as a program sees it. The scope is the program's own name,
    /// and the request hash the host's own bookkeeping; neither is part of
    /// it.
    pub fn to_value(&self) -> Json {
        json!({
            "key": self.key,
            "kind": self.kind,
            "target": self.target,
            "state": self.state.as_str(),
            "result": self.result,
            "attempts": self.attempts,
            "detail": self.detail,
        })
    }

    fn to_stored(&self) -> Json {
        json!({
            "scope": self.scope,
            "key": self.key,
            "kind": self.kind,
            "target": self.target,
            "request_hash": self.request_hash,
            "state": self.state.as_str(),
            "result": self.result,
            "attempts": self.attempts,
            "detail": self.detail,
        })
    }

    fn from_stored(value: &Json) -> Result<EffectRecord, String> {
        const FIELDS: [&str; 9] = [
            "scope",
            "key",
            "kind",
            "target",
            "request_hash",
            "state",
            "result",
            "attempts",
            "detail",
        ];
        let object = value.as_object().ok_or("an effect is not a record")?;
        if let Some(unknown) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(format!("an effect has the unknown field '{unknown}'"));
        }
        let text = |name: &str| {
            object
                .get(name)
                .and_then(Json::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("an effect has no '{name}'"))
        };
        let key = text("key")?;
        let state = text("state")?;
        let state = EffectState::parse(&state)
            .ok_or_else(|| format!("the effect '{key}' has the unknown state '{state}'"))?;
        let attempts = object
            .get("attempts")
            .and_then(Json::as_u64)
            .and_then(|attempts| u32::try_from(attempts).ok())
            .ok_or_else(|| format!("the effect '{key}' has no count of attempts"))?;
        let result = match object.get("result") {
            None | Some(Json::Null) => None,
            Some(result @ Json::Object(_)) => Some(result),
            Some(_) => {
                return Err(format!(
                    "the effect '{key}' has a result that is not a record"
                ));
            }
        };
        if state == EffectState::Confirmed && result.is_none() {
            return Err(format!("the effect '{key}' is confirmed but has no result"));
        }
        let detail = match object.get("detail") {
            None | Some(Json::Null) => None,
            Some(Json::String(detail)) => Some(detail.clone()),
            Some(_) => return Err(format!("the effect '{key}' has a detail that is not text")),
        };
        Ok(EffectRecord {
            scope: text("scope")?,
            kind: text("kind")?,
            target: text("target")?,
            request_hash: text("request_hash")?,
            key,
            state,
            result: result.cloned(),
            attempts,
            detail,
        })
    }
}

/// Where effects are remembered.
///
/// `put` returns without an error only when the record will be found again
/// after a crash: the host sends a write only after its intention is recorded
/// that way. When `put` fails, the ledger holds what it held before or the
/// new record, and the caller does not know which.
pub trait Ledger {
    /// The record of a key in a scope, if the program of that scope ever
    /// used the key.
    fn get(&mut self, scope: &str, key: &str) -> Result<Option<EffectRecord>, HostError>;

    /// Records an effect, replacing what its key held in its scope.
    fn put(&mut self, record: &EffectRecord) -> Result<(), HostError>;
}

/// The record of a key in a scope, among records.
fn find<'a>(records: &'a [EffectRecord], scope: &str, key: &str) -> Option<&'a EffectRecord> {
    records
        .iter()
        .find(|record| record.scope == scope && record.key == key)
}

fn store(records: &mut Vec<EffectRecord>, record: &EffectRecord) {
    match records
        .iter_mut()
        .find(|existing| existing.scope == record.scope && existing.key == record.key)
    {
        Some(existing) => *existing = record.clone(),
        None => records.push(record.clone()),
    }
}

/// A ledger that lives as long as the host process: for tests, and for runs
/// whose effects need not be remembered afterwards.
#[derive(Debug, Default)]
pub struct MemoryLedger {
    records: Vec<EffectRecord>,
}

impl MemoryLedger {
    pub fn new() -> MemoryLedger {
        MemoryLedger::default()
    }

    /// A ledger that already holds records, as an earlier run would have
    /// left them.
    pub fn with_records(records: Vec<EffectRecord>) -> MemoryLedger {
        MemoryLedger { records }
    }
}

impl Ledger for MemoryLedger {
    fn get(&mut self, scope: &str, key: &str) -> Result<Option<EffectRecord>, HostError> {
        Ok(find(&self.records, scope, key).cloned())
    }

    fn put(&mut self, record: &EffectRecord) -> Result<(), HostError> {
        store(&mut self.records, record);
        Ok(())
    }
}

/// The ledger cannot be read, written or locked. The message names no path:
/// it reaches the program, which has no business knowing where the host
/// keeps its files.
fn unavailable(problem: impl std::fmt::Display) -> HostError {
    HostError::new(
        "effect.ledger_unavailable",
        format!("the effect ledger cannot be used: {problem}"),
    )
}

/// The ledger holds something this host cannot read as a ledger.
fn corrupt(problem: impl std::fmt::Display) -> HostError {
    HostError::new(
        "effect.ledger_corrupt",
        format!(
            "the effect ledger cannot be read as a ledger ({problem}); it is not taken to be empty, because that could repeat a write"
        ),
    )
}

const FORMAT: &str = "prio-effect-ledger";
const VERSION: u64 = 1;

/// Options for a file of the ledger: the ledger itself, its lock and its
/// temporary files. One that is created can be read by its owner only: a
/// ledger names repositories and addresses, which are private when the
/// repositories are. And a symbolic link at the name is never followed: the
/// open fails instead, so that nothing put at one of the ledger's names
/// leads the host to read or write another file.
fn ledger_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    options
}

/// Whether an open failed because the name is a symbolic link.
fn is_a_link(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

/// The user the host runs as: the owner of the files it creates.
fn current_user() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Why a directory cannot hold a ledger, if it cannot: it belongs to another
/// user than the one the host runs as, or others than its owner may create,
/// rename and remove files in it. Either could put a file of their choosing
/// in place of the ledger or of a file beside it.
fn unsafe_directory(owner: u32, mode: u32, user: u32) -> Option<&'static str> {
    if owner != user {
        Some(
            "its directory belongs to another user; a ledger is kept in a directory of the user the host runs as",
        )
    } else if mode & 0o022 != 0 {
        Some(
            "others than its owner may write in its directory; make the directory writable by its owner only, for example with chmod go-w",
        )
    } else {
        None
    }
}

/// A file beside the ledger: its name with something after it.
fn beside(directory: &Path, name: &OsStr, suffix: &str) -> PathBuf {
    let mut file = name.to_os_string();
    file.push(suffix);
    directory.join(file)
}

/// Numbers the temporary files this process makes, so that each has a name
/// of its own.
static TEMPORARIES: AtomicU64 = AtomicU64::new(0);

/// Whether a file name is one a temporary file of a ledger has:
/// `<ledger>.<process>-<count>.tmp`.
fn is_temporary_of(ledger: &OsStr, candidate: &OsStr) -> bool {
    let digits = |text: &[u8]| !text.is_empty() && text.iter().all(u8::is_ascii_digit);
    candidate
        .as_bytes()
        .strip_prefix(ledger.as_bytes())
        .and_then(|rest| rest.strip_prefix(b"."))
        .and_then(|rest| rest.strip_suffix(b".tmp"))
        .and_then(|rest| {
            let dash = rest.iter().position(|byte| *byte == b'-')?;
            Some((&rest[..dash], &rest[dash + 1..]))
        })
        .is_some_and(|(process, count)| digits(process) && digits(count))
}

/// Removes the temporary files that hosts before this one left beside the
/// ledger, when they ended between writing one and renaming it into place.
/// The lock is held, so no other host is writing one now, and the directory
/// is the user's own, so nobody else made them. Removing a symbolic link
/// removes the link, never what it leads to. What cannot be removed stays
/// where it is; it is never read.
fn remove_leftovers(directory: &Path, name: &OsStr) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if is_temporary_of(name, &entry.file_name()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn parse(bytes: &[u8]) -> Result<Vec<EffectRecord>, String> {
    let document: Json =
        serde_json::from_slice(bytes).map_err(|error| format!("it is not valid JSON: {error}"))?;
    let object = document.as_object().ok_or("it is not a record")?;
    if object.get("format").and_then(Json::as_str) != Some(FORMAT) {
        return Err(format!("it is not marked as a {FORMAT}"));
    }
    if object.get("version").and_then(Json::as_u64) != Some(VERSION) {
        return Err(format!(
            "its version is not {VERSION}, the one this host reads"
        ));
    }
    if let Some(unknown) = object
        .keys()
        .find(|key| !["format", "version", "effects"].contains(&key.as_str()))
    {
        return Err(format!("it has the unknown field '{unknown}'"));
    }
    let effects = object
        .get("effects")
        .and_then(Json::as_array)
        .ok_or("it has no list of effects")?;
    let mut records: Vec<EffectRecord> = Vec::with_capacity(effects.len());
    for effect in effects {
        let record = EffectRecord::from_stored(effect)?;
        if find(&records, &record.scope, &record.key).is_some() {
            return Err(format!(
                "the key '{}' of {} is recorded twice",
                record.key, record.scope
            ));
        }
        records.push(record);
    }
    Ok(records)
}

fn render(records: &[EffectRecord]) -> Result<String, HostError> {
    let document = json!({
        "format": FORMAT,
        "version": VERSION,
        "effects": records.iter().map(EffectRecord::to_stored).collect::<Vec<_>>(),
    });
    let mut text = serde_json::to_string_pretty(&document)
        .map_err(|error| unavailable(format!("it cannot be encoded: {error}")))?;
    text.push('\n');
    Ok(text)
}

/// A held advisory lock. A concurrently spawned child can briefly inherit
/// the open file description before close-on-exec runs. Release the lock
/// explicitly at the end of ownership so a reopening host need not wait for
/// that child. The file descriptor still guards process-crash cleanup.
struct LedgerLock(File);

impl Drop for LedgerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A ledger in one JSON document on disk.
///
/// Every `put` writes the whole ledger to a new temporary file beside it,
/// under a name no file had, synchronises that file, renames it over the
/// ledger and synchronises the directory, so that a crash leaves the old
/// ledger or the new one and never part of one. A ledger that exists but
/// cannot be read is an error, never an empty ledger.
///
/// The ledger is locked while it is open. Two hosts writing one ledger would
/// each overwrite what the other recorded, and a lost record is a write that
/// can be repeated; the second host is refused instead. The lock is a file
/// beside the ledger, named after it with `.lock` at the end, and stays there.
///
/// A ledger is one file under one name, in a directory that exists, that
/// belongs to the user the host runs as and in which nobody else may write.
/// None of its files is opened through a symbolic link.
pub struct FileLedger {
    path: PathBuf,
    directory: PathBuf,
    /// The ledger's file name, which the files beside it are named after.
    name: OsString,
    records: Vec<EffectRecord>,
    _lock: LedgerLock,
}

impl FileLedger {
    /// Opens the ledger at a path, or starts an empty one when nothing is
    /// there yet. The directory has to exist: one made here would have to be
    /// made to last as well, and a mistyped path should not grow directories.
    pub fn open(path: impl Into<PathBuf>) -> Result<FileLedger, HostError> {
        FileLedger::open_as(path.into(), current_user())
    }

    /// [`FileLedger::open`], for a host that runs as `user`.
    fn open_as(path: PathBuf, user: u32) -> Result<FileLedger, HostError> {
        let Some(name) = path.file_name().map(|name| name.to_os_string()) else {
            return Err(unavailable("its path does not name a file"));
        };
        let directory = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        // Whoever may write in the directory can put a file of their own in
        // place of the ledger or of its lock, so the directory has to be the
        // user's and nobody else's. Nothing is made in it before that holds.
        let found = std::fs::metadata(&directory)
            .map_err(|error| unavailable(format!("its directory cannot be used: {error}")))?;
        if let Some(problem) = unsafe_directory(found.uid(), found.mode(), user) {
            return Err(unavailable(problem));
        }
        // Every write is made to last by synchronising the directory. A place
        // where that cannot be done cannot hold a ledger, and that is better
        // known now than after a write has been sent.
        File::open(&directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| unavailable(format!("its directory cannot be used: {error}")))?;
        // Writing replaces the file under this name. Under a second name, a
        // symbolic link, the file the link leads to would stay as it was and
        // be another ledger from then on.
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.file_type().is_symlink() => {
                return Err(unavailable(
                    "it is a symbolic link; name the file it leads to",
                ));
            }
            Ok(found) if !found.is_file() => return Err(unavailable("it is not a file")),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(unavailable(format!("it cannot be looked at: {error}"))),
        }
        // The lock is on a file of its own: the ledger itself is replaced by
        // every write, and a lock on a replaced file guards nothing.
        let lock = ledger_file()
            .create(true)
            .append(true)
            .open(beside(&directory, &name, ".lock"))
            .map_err(|error| {
                if is_a_link(&error) {
                    unavailable("its lock file is a symbolic link, which is not followed")
                } else {
                    unavailable(format!("it cannot be locked: {error}"))
                }
            })?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(unavailable(
                    "another host is using it; one ledger serves one run at a time",
                ));
            }
            Err(TryLockError::Error(error)) => {
                return Err(unavailable(format!("it cannot be locked: {error}")));
            }
        }
        let lock = LedgerLock(lock);
        remove_leftovers(&directory, &name);
        // Read without following a link: the name was looked at above, and
        // what is there now is what is read.
        let records = match ledger_file().read(true).open(&path) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|error| unavailable(format!("it cannot be read: {error}")))?;
                parse(&bytes).map_err(corrupt)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) if is_a_link(&error) => {
                return Err(unavailable(
                    "it is a symbolic link; name the file it leads to",
                ));
            }
            Err(error) => return Err(unavailable(format!("it cannot be read: {error}"))),
        };
        Ok(FileLedger {
            path,
            directory,
            name,
            records,
            _lock: lock,
        })
    }

    /// Creates a temporary file beside the ledger, under a name no file had:
    /// `<ledger>.<process>-<count>.tmp`. It is created new, so that whatever
    /// is already at a name, a file left behind or a symbolic link that
    /// leads elsewhere, is never written through; the next name is taken
    /// instead.
    fn create_temporary(&self) -> std::io::Result<(PathBuf, File)> {
        let process = std::process::id();
        let mut taken = 0;
        loop {
            let count = TEMPORARIES.fetch_add(1, Ordering::Relaxed);
            let path = beside(
                &self.directory,
                &self.name,
                &format!(".{process}-{count}.tmp"),
            );
            match ledger_file().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                // Something is at the name, a link among others: it is not
                // touched, and the next name is tried.
                Err(error)
                    if (error.kind() == std::io::ErrorKind::AlreadyExists || is_a_link(&error))
                        && taken < 64 =>
                {
                    taken += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Writes new content beside the ledger and renames it into place. The
    /// temporary file does not remain, whatever happens.
    fn replace(&self, content: &[u8]) -> std::io::Result<()> {
        let (temporary, mut file) = self.create_temporary()?;
        let written = file
            .write_all(content)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all());
        drop(file);
        let replaced = written.and_then(|()| std::fs::rename(&temporary, &self.path));
        if replaced.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        replaced
    }
}

impl Ledger for FileLedger {
    fn get(&mut self, scope: &str, key: &str) -> Result<Option<EffectRecord>, HostError> {
        // The lock makes this host the only writer, so what it holds in
        // memory is what the file holds.
        Ok(find(&self.records, scope, key).cloned())
    }

    fn put(&mut self, record: &EffectRecord) -> Result<(), HostError> {
        let mut records = self.records.clone();
        store(&mut records, record);
        let text = render(&records)?;
        if let Err(error) = self.replace(text.as_bytes()) {
            return Err(unavailable(format!("it cannot be written: {error}")));
        }
        // The file holds the new records from here on, whatever follows.
        self.records = records;
        // The rename itself must survive a crash too. If only this fails, the
        // record is in the file and may not last; the caller is told that
        // it is not certain.
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| unavailable(format!("its directory cannot be synchronised: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// A directory for one test, under the workspace's `target/`.
    /// A directory for one test, under the workspace's `target/`: the user's
    /// own and nobody else's to write in, whatever the umask is.
    fn scratch(name: &str) -> PathBuf {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/prio-tests")
            .join(format!("ledger-{name}"));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        set_mode(&directory, 0o700);
        directory
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A file outside the ledger's directory that a symbolic link can lead
    /// to, and what it holds.
    fn victim(name: &str) -> (PathBuf, &'static str) {
        let directory = scratch(&format!("{name}-elsewhere"));
        let path = directory.join("victim.txt");
        std::fs::write(&path, "the victim's own content\n").unwrap();
        (path, "the victim's own content\n")
    }

    /// The program the records of these tests are of.
    const SCOPE: &str = "test.ledger/writer";

    fn record(key: &str, state: EffectState) -> EffectRecord {
        record_of(SCOPE, key, state)
    }

    /// A record of the program of a scope.
    fn record_of(scope: &str, key: &str, state: EffectState) -> EffectRecord {
        EffectRecord {
            scope: scope.to_string(),
            key: key.to_string(),
            kind: "github.issue_create".to_string(),
            target: "example-org/alpha".to_string(),
            request_hash: "0f".repeat(32),
            state,
            result: (state == EffectState::Confirmed).then(|| {
                json!({
                    "key": key,
                    "number": 7,
                    "url": "https://github.com/example-org/alpha/issues/7",
                    "updated_at": "2026-11-30T02:04:05Z",
                })
            }),
            attempts: 1,
            detail: (state == EffectState::Unknown).then(|| "no response".to_string()),
        }
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn states_have_names() {
        for state in [
            EffectState::Intended,
            EffectState::Confirmed,
            EffectState::Failed,
            EffectState::Unknown,
        ] {
            assert_eq!(EffectState::parse(state.as_str()), Some(state));
        }
        assert_eq!(EffectState::parse("done"), None);
        assert!(EffectState::Intended.is_unsettled());
        assert!(EffectState::Unknown.is_unsettled());
        assert!(!EffectState::Confirmed.is_unsettled());
        assert!(!EffectState::Failed.is_unsettled());
    }

    #[test]
    fn a_program_sees_a_record_without_its_scope_and_request_hash() {
        assert_eq!(
            record("k", EffectState::Unknown).to_value(),
            json!({
                "key": "k",
                "kind": "github.issue_create",
                "target": "example-org/alpha",
                "state": "unknown",
                "result": null,
                "attempts": 1,
                "detail": "no response",
            })
        );
    }

    #[test]
    fn a_memory_ledger_keeps_the_latest_record_of_a_key() {
        let mut ledger = MemoryLedger::new();
        assert_eq!(ledger.get(SCOPE, "a").unwrap(), None);
        ledger.put(&record("a", EffectState::Intended)).unwrap();
        ledger.put(&record("b", EffectState::Failed)).unwrap();
        ledger.put(&record("a", EffectState::Confirmed)).unwrap();
        assert_eq!(
            ledger.get(SCOPE, "a").unwrap(),
            Some(record("a", EffectState::Confirmed))
        );
        assert_eq!(
            ledger.get(SCOPE, "b").unwrap(),
            Some(record("b", EffectState::Failed))
        );
        let mut loaded = MemoryLedger::with_records(vec![record("c", EffectState::Unknown)]);
        assert_eq!(
            loaded.get(SCOPE, "c").unwrap().map(|record| record.state),
            Some(EffectState::Unknown)
        );
    }

    #[test]
    fn the_same_key_of_two_programs_names_two_effects() {
        const OTHER: &str = "test.other/writer";
        let mut ledger = MemoryLedger::new();
        ledger.put(&record("k", EffectState::Unknown)).unwrap();
        // Another program's record under the same key replaces nothing.
        ledger
            .put(&record_of(OTHER, "k", EffectState::Confirmed))
            .unwrap();
        assert_eq!(
            ledger.get(SCOPE, "k").unwrap(),
            Some(record("k", EffectState::Unknown))
        );
        assert_eq!(
            ledger.get(OTHER, "k").unwrap(),
            Some(record_of(OTHER, "k", EffectState::Confirmed))
        );
        // A scope is one name, not a prefix of others.
        assert_eq!(ledger.get("test.ledger", "k").unwrap(), None);
        assert_eq!(ledger.get("test.ledger/writer2", "k").unwrap(), None);
        assert_eq!(ledger.get("", "k").unwrap(), None);

        // A file keeps them apart too, across a reopening.
        let directory = scratch("scopes");
        let path = directory.join("ledger.json");
        let mut file = FileLedger::open(&path).unwrap();
        file.put(&record("k", EffectState::Intended)).unwrap();
        file.put(&record_of(OTHER, "k", EffectState::Failed))
            .unwrap();
        file.put(&record("k", EffectState::Unknown)).unwrap();
        drop(file);
        let mut reopened = FileLedger::open(&path).unwrap();
        assert_eq!(
            reopened.get(SCOPE, "k").unwrap(),
            Some(record("k", EffectState::Unknown))
        );
        assert_eq!(
            reopened.get(OTHER, "k").unwrap(),
            Some(record_of(OTHER, "k", EffectState::Failed))
        );
        let document: Json = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let stored: Vec<(&str, &str)> = document["effects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|effect| {
                (
                    effect["scope"].as_str().unwrap(),
                    effect["key"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(stored, [(SCOPE, "k"), (OTHER, "k")]);
    }

    #[test]
    fn a_file_ledger_round_trips_and_survives_reopening() {
        let directory = scratch("round-trip");
        let path = directory.join("ledger.json");
        let mut ledger = FileLedger::open(&path).unwrap();
        // Nothing is written until something is recorded.
        assert!(!path.exists());
        assert_eq!(ledger.get(SCOPE, "first").unwrap(), None);

        ledger.put(&record("first", EffectState::Intended)).unwrap();
        ledger.put(&record("second", EffectState::Unknown)).unwrap();
        ledger
            .put(&record("first", EffectState::Confirmed))
            .unwrap();
        assert_eq!(
            ledger.get(SCOPE, "first").unwrap(),
            Some(record("first", EffectState::Confirmed))
        );
        drop(ledger);

        // The file is a marked, versioned document with the records in the
        // order their keys were first used.
        let document: Json = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(document["format"], "prio-effect-ledger");
        assert_eq!(document["version"], 1);
        let keys: Vec<&str> = document["effects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|effect| effect["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["first", "second"]);

        let mut reopened = FileLedger::open(&path).unwrap();
        assert_eq!(
            reopened.get(SCOPE, "first").unwrap(),
            Some(record("first", EffectState::Confirmed))
        );
        assert_eq!(
            reopened.get(SCOPE, "second").unwrap(),
            Some(record("second", EffectState::Unknown))
        );
        assert_eq!(reopened.get(SCOPE, "third").unwrap(), None);
        reopened.put(&record("third", EffectState::Failed)).unwrap();
        drop(reopened);
        let mut again = FileLedger::open(&path).unwrap();
        assert_eq!(
            again.get(SCOPE, "third").unwrap(),
            Some(record("third", EffectState::Failed))
        );
        assert_eq!(
            again.get(SCOPE, "first").unwrap(),
            Some(record("first", EffectState::Confirmed))
        );
    }

    #[test]
    fn a_corrupt_ledger_is_an_error_and_never_an_empty_ledger() {
        let directory = scratch("corrupt");
        let good = render(&[
            record("a", EffectState::Confirmed),
            record("b", EffectState::Unknown),
        ])
        .unwrap();
        let entry = |edit: &dyn Fn(&mut Json)| {
            let mut stored = record("a", EffectState::Confirmed).to_stored();
            edit(&mut stored);
            json!({"format": FORMAT, "version": VERSION, "effects": [stored]}).to_string()
        };
        let samples: Vec<(&str, String)> = vec![
            ("empty", String::new()),
            ("not json", "ledger".to_string()),
            ("cut short", good[..good.len() / 2].to_string()),
            ("a list", "[]".to_string()),
            ("unmarked", json!({"version": 1, "effects": []}).to_string()),
            (
                "another format",
                json!({"format": "other", "version": 1, "effects": []}).to_string(),
            ),
            (
                "another version",
                json!({"format": FORMAT, "version": 2, "effects": []}).to_string(),
            ),
            (
                "no effects",
                json!({"format": FORMAT, "version": 1}).to_string(),
            ),
            (
                "an unknown field",
                json!({"format": FORMAT, "version": 1, "effects": [], "extra": 1}).to_string(),
            ),
            (
                "an unknown state",
                entry(&|stored| stored["state"] = json!("done")),
            ),
            (
                "confirmed without a result",
                entry(&|stored| stored["result"] = Json::Null),
            ),
            (
                "a result that is not a record",
                entry(&|stored| stored["result"] = json!("made")),
            ),
            (
                "no request hash",
                entry(&|stored| {
                    stored.as_object_mut().unwrap().remove("request_hash");
                }),
            ),
            (
                "no scope",
                entry(&|stored| {
                    stored.as_object_mut().unwrap().remove("scope");
                }),
            ),
            (
                "an empty scope",
                entry(&|stored| stored["scope"] = json!("")),
            ),
            (
                "an unknown field in an effect",
                entry(&|stored| stored["note"] = json!("x")),
            ),
            (
                "attempts that are not a count",
                entry(&|stored| stored["attempts"] = json!(-1)),
            ),
            (
                "a key recorded twice",
                json!({
                    "format": FORMAT,
                    "version": VERSION,
                    "effects": [
                        record("a", EffectState::Failed).to_stored(),
                        record("a", EffectState::Unknown).to_stored(),
                    ],
                })
                .to_string(),
            ),
        ];
        for (what, content) in samples {
            let path = directory.join("ledger.json");
            std::fs::write(&path, &content).unwrap();
            let error = match FileLedger::open(&path) {
                Ok(_) => panic!("a ledger that is {what} was opened"),
                Err(error) => error,
            };
            assert_eq!(error.kind, "effect.ledger_corrupt", "{what}: {error}");
            // The message is for the program too: it names no path.
            assert!(!error.message.contains("ledger.json"), "{what}: {error}");
            // Refusing a ledger does not touch it.
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content, "{what}");
        }
        // The same document, intact, opens.
        let path = directory.join("ledger.json");
        std::fs::write(&path, &good).unwrap();
        let mut ledger = FileLedger::open(&path).unwrap();
        assert_eq!(
            ledger.get(SCOPE, "b").unwrap(),
            Some(record("b", EffectState::Unknown))
        );
        drop(ledger);
        // One key in two scopes is two records, not one recorded twice.
        let two = render(&[
            record("a", EffectState::Failed),
            record_of("test.other/writer", "a", EffectState::Unknown),
        ])
        .unwrap();
        std::fs::write(&path, &two).unwrap();
        let mut ledger = FileLedger::open(&path).unwrap();
        assert_eq!(
            ledger
                .get("test.other/writer", "a")
                .unwrap()
                .map(|record| record.state),
            Some(EffectState::Unknown)
        );
    }

    #[test]
    fn something_that_is_not_a_file_is_not_an_empty_ledger() {
        let directory = scratch("not-a-file");
        let path = directory.join("ledger.json");
        std::fs::create_dir(&path).unwrap();
        let error = FileLedger::open(&path).err().expect("an error");
        assert_eq!(error.kind, "effect.ledger_unavailable");
    }

    #[test]
    fn the_temporary_file_never_remains() {
        let directory = scratch("temporary");
        let path = directory.join("ledger.json");
        let mut ledger = FileLedger::open(&path).unwrap();
        for index in 0..5 {
            ledger
                .put(&record(&format!("key-{index}"), EffectState::Intended))
                .unwrap();
            ledger
                .put(&record(&format!("key-{index}"), EffectState::Confirmed))
                .unwrap();
            assert_eq!(names(&directory), ["ledger.json", "ledger.json.lock"]);
        }

        // A write that fails leaves the ledger as it was and nothing beside
        // it. A directory in the ledger's place makes the rename fail.
        let other = directory.join("other.json");
        let mut failing = FileLedger::open(&other).unwrap();
        failing.put(&record("kept", EffectState::Failed)).unwrap();
        let before = std::fs::read(&other).unwrap();
        std::fs::remove_file(&other).unwrap();
        std::fs::create_dir(&other).unwrap();
        let error = failing
            .put(&record("lost", EffectState::Intended))
            .unwrap_err();
        assert_eq!(error.kind, "effect.ledger_unavailable");
        assert!(!error.message.contains("other.json"), "{error}");
        assert_eq!(
            names(&directory),
            [
                "ledger.json",
                "ledger.json.lock",
                "other.json",
                "other.json.lock"
            ]
        );
        // What was not written is not remembered either.
        assert_eq!(failing.get(SCOPE, "lost").unwrap(), None);
        assert_eq!(
            failing.get(SCOPE, "kept").unwrap(),
            Some(record("kept", EffectState::Failed))
        );
        // Once the obstacle is gone, the ledger is written again, whole.
        std::fs::remove_dir(&other).unwrap();
        failing.put(&record("lost", EffectState::Intended)).unwrap();
        drop(failing);
        let mut reopened = FileLedger::open(&other).unwrap();
        assert_eq!(
            reopened.get(SCOPE, "kept").unwrap(),
            Some(record("kept", EffectState::Failed))
        );
        assert_eq!(
            reopened.get(SCOPE, "lost").unwrap(),
            Some(record("lost", EffectState::Intended))
        );
        assert_ne!(std::fs::read(&other).unwrap(), before);
    }

    #[test]
    fn a_temporary_file_left_by_a_crash_does_no_harm() {
        // A host that died between writing the temporary file and renaming
        // it leaves the old ledger and a stray file. The old ledger is what
        // counts, and the next host to open the ledger removes the stray
        // file. What is not named like one is left alone.
        let directory = scratch("crash");
        let path = directory.join("ledger.json");
        let mut ledger = FileLedger::open(&path).unwrap();
        ledger
            .put(&record("before", EffectState::Intended))
            .unwrap();
        drop(ledger);
        std::fs::write(
            directory.join("ledger.json.4242-17.tmp"),
            "{\"format\": \"prio-eff",
        )
        .unwrap();
        let (target, content) = victim("crash");
        std::os::unix::fs::symlink(&target, directory.join("ledger.json.4242-18.tmp")).unwrap();
        let others = [
            "ledger.json.tmp",
            "ledger.json.4242.tmp",
            "ledger.json.4242-x.tmp",
            "ledger.json.-1.tmp",
            "ledger.json.1-1.tmp.keep",
            "other.json.4242-17.tmp",
        ];
        for other in others {
            std::fs::write(directory.join(other), "not the ledger's").unwrap();
        }

        let mut reopened = FileLedger::open(&path).unwrap();
        assert_eq!(
            reopened.get(SCOPE, "before").unwrap(),
            Some(record("before", EffectState::Intended))
        );
        // The link was removed, and what it led to is as it was.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        for other in others {
            std::fs::remove_file(directory.join(other)).unwrap();
        }
        reopened.put(&record("after", EffectState::Failed)).unwrap();
        assert_eq!(names(&directory), ["ledger.json", "ledger.json.lock"]);
        drop(reopened);
        let mut last = FileLedger::open(&path).unwrap();
        assert_eq!(
            last.get(SCOPE, "after").unwrap(),
            Some(record("after", EffectState::Failed))
        );
    }

    #[test]
    fn one_ledger_serves_one_host_at_a_time() {
        let directory = scratch("lock");
        let path = directory.join("ledger.json");
        let mut first = FileLedger::open(&path).unwrap();
        first.put(&record("a", EffectState::Intended)).unwrap();
        let refused = FileLedger::open(&path).err().expect("a refusal");
        assert_eq!(refused.kind, "effect.ledger_unavailable");
        assert!(refused.message.contains("another host"), "{refused}");
        // The first host is not disturbed, and the ledger is free again when
        // it is done.
        first.put(&record("a", EffectState::Unknown)).unwrap();
        drop(first);
        let mut second = FileLedger::open(&path).unwrap();
        assert_eq!(
            second.get(SCOPE, "a").unwrap(),
            Some(record("a", EffectState::Unknown))
        );
    }

    #[test]
    fn closing_a_ledger_releases_its_lock_while_a_child_may_still_hold_the_descriptor() {
        let directory = scratch("lock-inherited-description");
        let path = directory.join("ledger.json");
        let first = FileLedger::open(&path).unwrap();
        // A forked child's descriptor refers to the same open file
        // description until exec. A dup models that without a timing race.
        let inherited = first._lock.0.try_clone().unwrap();
        assert!(FileLedger::open(&path).is_err());
        drop(first);
        let second = FileLedger::open(&path).unwrap();
        drop(inherited);
        assert!(FileLedger::open(&path).is_err());
        drop(second);
    }

    #[cfg(unix)]
    #[test]
    fn a_ledger_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = scratch("mode");
        let path = directory.join("ledger.json");
        let mut ledger = FileLedger::open(&path).unwrap();
        ledger.put(&record("a", EffectState::Intended)).unwrap();
        for name in ["ledger.json", "ledger.json.lock"] {
            let mode = std::fs::metadata(directory.join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_ledger_is_one_file_under_one_name_in_a_directory_that_exists() {
        let directory = scratch("place");
        // No directory is made for a ledger: a mistyped path stays a mistake,
        // and a directory made here would not be known to last.
        let error = FileLedger::open(directory.join("not/there/ledger.json"))
            .err()
            .expect("a refusal");
        assert_eq!(error.kind, "effect.ledger_unavailable");
        assert!(!directory.join("not").exists());

        // A symbolic link is a second name. Writing through it would replace
        // the link and leave the file it leads to behind as another ledger.
        let real = directory.join("real.json");
        let mut ledger = FileLedger::open(&real).unwrap();
        ledger.put(&record("a", EffectState::Unknown)).unwrap();
        drop(ledger);
        let link = directory.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = FileLedger::open(&link).err().expect("a refusal");
        assert_eq!(error.kind, "effect.ledger_unavailable");
        assert!(error.message.contains("symbolic link"), "{error}");
        // The refusal left the link a link, and took no lock for it.
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!directory.join("link.json.lock").exists());
        let mut again = FileLedger::open(&real).unwrap();
        assert_eq!(
            again.get(SCOPE, "a").unwrap(),
            Some(record("a", EffectState::Unknown))
        );
    }

    fn is_link(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink())
    }

    #[test]
    fn a_file_of_the_ledger_is_never_opened_through_a_link() {
        let directory = scratch("not-through-links");
        let (target, content) = victim("not-through-links");
        let nowhere = target.with_file_name("made-through-a-link.txt");
        let link = directory.join("ledger.json.1-1.tmp");
        let dangling = directory.join("ledger.json.1-2.tmp");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();
        for at in [&link, &dangling] {
            // A file made new is not made where a link leads, nor through a
            // link that leads nowhere: the name is taken.
            let refused = ledger_file()
                .write(true)
                .create_new(true)
                .open(at)
                .expect_err("a file made through a link");
            assert!(
                refused.kind() == std::io::ErrorKind::AlreadyExists || is_a_link(&refused),
                "{}: {refused}",
                at.display()
            );
            // Reading, and opening to append as the lock is opened, fail at
            // the link.
            assert!(is_a_link(&ledger_file().read(true).open(at).unwrap_err()));
            assert!(is_a_link(
                &ledger_file()
                    .create(true)
                    .append(true)
                    .open(at)
                    .unwrap_err()
            ));
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        assert!(!nowhere.exists());
        assert!(is_link(&link) && is_link(&dangling));
    }

    #[test]
    fn a_symbolic_link_at_a_name_of_the_ledger_is_never_followed() {
        let directory = scratch("links");
        let path = directory.join("ledger.json");
        let (target, content) = victim("links");
        let nowhere = target.with_file_name("made-through-a-link.txt");

        // At the lock's name, whether the link leads to a file or to
        // nothing: the ledger is refused, nothing is locked or made where the
        // link leads, and the link stays a link.
        let lock = directory.join("ledger.json.lock");
        for leads_to in [&target, &nowhere] {
            std::os::unix::fs::symlink(leads_to, &lock).unwrap();
            let error = FileLedger::open(&path).err().expect("a refusal");
            assert_eq!(error.kind, "effect.ledger_unavailable");
            assert!(
                error.message.contains("lock file is a symbolic link"),
                "{error}"
            );
            assert!(is_link(&lock));
            std::fs::remove_file(&lock).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        assert!(!nowhere.exists());

        // At the name the temporary file used to have, and at the names the
        // next temporary files of this process are given: every write goes
        // to a file made new under a name of its own, and what the links lead
        // to stays as it was.
        let old = directory.join("ledger.json.tmp");
        std::os::unix::fs::symlink(&target, &old).unwrap();
        let mut ledger = FileLedger::open(&path).unwrap();
        let next = TEMPORARIES.load(Ordering::Relaxed);
        for count in next..next + 3 {
            std::os::unix::fs::symlink(
                &target,
                directory.join(format!("ledger.json.{}-{count}.tmp", std::process::id())),
            )
            .unwrap();
        }
        ledger.put(&record("a", EffectState::Intended)).unwrap();
        ledger.put(&record("a", EffectState::Confirmed)).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        drop(ledger);
        // Opening the ledger again removes the links at temporary names; the
        // file they lead to stays, and so does the link at the old name,
        // which no ledger file has any more.
        let mut reopened = FileLedger::open(&path).unwrap();
        assert_eq!(
            reopened.get(SCOPE, "a").unwrap(),
            Some(record("a", EffectState::Confirmed))
        );
        assert_eq!(
            names(&directory),
            ["ledger.json", "ledger.json.lock", "ledger.json.tmp"]
        );
        assert!(is_link(&old));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
    }

    #[test]
    fn a_temporary_name_is_the_ledgers_name_a_process_and_a_count() {
        let ledger = OsStr::new("ledger.json");
        for name in ["ledger.json.1-0.tmp", "ledger.json.4242-17.tmp"] {
            assert!(is_temporary_of(ledger, OsStr::new(name)), "{name}");
        }
        for name in [
            "ledger.json",
            "ledger.json.lock",
            "ledger.json.tmp",
            "ledger.json.1.tmp",
            "ledger.json.-1.tmp",
            "ledger.json.1-.tmp",
            "ledger.json.1-x.tmp",
            "ledger.json.1-1-1.tmp",
            "ledger.json.1-1.tmp.keep",
            "ledger.json1-1.tmp",
            "other.json.1-1.tmp",
            ".ledger.json.1-1.tmp",
        ] {
            assert!(!is_temporary_of(ledger, OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn a_ledger_is_kept_only_where_nobody_else_can_write() {
        // The rule: the directory is the user's own, and only its owner may
        // write in it. Reading and searching are not writing.
        for mode in [0o40700, 0o40750, 0o40755, 0o40711, 0o40500] {
            assert_eq!(unsafe_directory(1000, mode, 1000), None, "{mode:o}");
        }
        for mode in [
            0o40770, 0o40720, 0o40702, 0o40777, 0o41777, 0o40730, 0o40703,
        ] {
            let problem = unsafe_directory(1000, mode, 1000).expect("a refusal");
            assert!(problem.contains("others than its owner"), "{mode:o}");
        }
        for (owner, user) in [(0, 1000), (1000, 0), (1000, 1001)] {
            let problem = unsafe_directory(owner, 0o40700, user).expect("a refusal");
            assert!(problem.contains("another user"), "{owner} {user}");
        }

        // The user the host runs as is the owner of what it makes.
        let directory = scratch("permissions");
        assert_eq!(std::fs::metadata(&directory).unwrap().uid(), current_user());

        // A real directory in which others may write is refused, and nothing
        // is made in it.
        let path = directory.join("ledger.json");
        for mode in [0o770, 0o720, 0o702, 0o777, 0o1777] {
            set_mode(&directory, mode);
            let error = FileLedger::open(&path).err().expect("a refusal");
            assert_eq!(error.kind, "effect.ledger_unavailable", "{mode:o}");
            assert!(error.message.contains("chmod go-w"), "{mode:o}: {error}");
            // The message can reach a program: it names no path.
            assert!(!error.message.contains("prio-tests"), "{error}");
            assert!(names(&directory).is_empty(), "{mode:o}");
        }
        // So is a directory of another user, however private it is.
        set_mode(&directory, 0o700);
        let error = FileLedger::open_as(path.clone(), current_user().wrapping_add(1))
            .err()
            .expect("a refusal");
        assert_eq!(error.kind, "effect.ledger_unavailable");
        assert!(error.message.contains("another user"), "{error}");
        assert!(names(&directory).is_empty());
        // The user's own, which others may read, holds a ledger.
        set_mode(&directory, 0o755);
        let mut ledger = FileLedger::open(&path).unwrap();
        ledger.put(&record("a", EffectState::Intended)).unwrap();
        assert_eq!(names(&directory), ["ledger.json", "ledger.json.lock"]);
    }
}
