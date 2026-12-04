//! Targeted host, storage and session evidence for a provisioned publisher.
//! The caller fences the exact binding with operator policy before it invokes
//! this module. A capture has no authority to discover additional bindings.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, StatxFlags, fstat, open, openat, statx};
use rustix::io::Errno;
use serde_json::{Map, Value as Json, json};

use crate::error::HostError;
use crate::index::scan_fs::open_root;

const MAX_AGE_SECONDS: i64 = 86_400;
const MAX_IDENTITY_BYTES: usize = 129;
const MAX_REPORT_BYTES: usize = 4_096;
const VOLUME_MARKER: &str = ".prio-volume-id";

/// A checked acquisition definition. Paths, authority selectors and external
/// subject identities come only from the operator's pinned definition.
pub struct Binding {
    project: String,
    max_age: i64,
    source: Source,
}

enum Source {
    Host {
        host: String,
        identity_file: PathBuf,
        identity: Identity,
    },
    Storage {
        host: String,
        volume: String,
        path: PathBuf,
        identity: Identity,
        require_mount: bool,
    },
    Session {
        checkout: String,
        session: String,
        path: PathBuf,
        owner_uid: u32,
    },
}

struct Identity {
    value: String,
    owner_uid: u32,
}

impl Binding {
    /// Validate a closed acquisition profile without opening any source.
    pub fn parse(input: &Json) -> Result<Self, HostError> {
        let fields = input
            .as_object()
            .ok_or_else(|| invalid("expected an acquisition record"))?;
        let kind = text(fields, "kind")?;
        let specific = match kind {
            "host" => &["host", "identity_file", "identity", "owner_uid"][..],
            "storage" => &[
                "host",
                "volume",
                "path",
                "identity",
                "owner_uid",
                "require_mount",
            ],
            "session" => &["checkout", "session", "path", "owner_uid"],
            _ => return Err(invalid("unknown catalogue acquisition kind")),
        };
        if fields.keys().any(|key| {
            !matches!(key.as_str(), "kind" | "project" | "max_age_seconds")
                && !specific.contains(&key.as_str())
        }) {
            return Err(invalid(
                "unexpected field in the catalogue acquisition definition",
            ));
        }
        let project = text(fields, "project")?;
        if !valid_project(project) {
            return Err(invalid("the binding needs a stable project ID"));
        }
        let max_age = fields
            .get("max_age_seconds")
            .and_then(Json::as_i64)
            .filter(|seconds| (1..=MAX_AGE_SECONDS).contains(seconds))
            .ok_or_else(|| invalid("max_age_seconds must be an integer from 1 to 86400"))?;
        let owner_uid = fields
            .get("owner_uid")
            .and_then(Json::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|uid| *uid != u32::MAX)
            .ok_or_else(|| invalid("owner_uid must be a valid Unix user ID"))?;
        let identity = || {
            Ok::<_, HostError>(Identity {
                value: key(fields, "identity")?,
                owner_uid,
            })
        };
        let source = match kind {
            "host" => Source::Host {
                host: key(fields, "host")?,
                identity_file: path(fields, "identity_file")?,
                identity: identity()?,
            },
            "storage" => Source::Storage {
                host: key(fields, "host")?,
                volume: key(fields, "volume")?,
                path: path(fields, "path")?,
                identity: identity()?,
                require_mount: match fields.get("require_mount") {
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| invalid("require_mount must be a boolean"))?,
                    None => false,
                },
            },
            _ => Source::Session {
                checkout: key(fields, "checkout")?,
                session: key(fields, "session")?,
                path: path(fields, "path")?,
                owner_uid,
            },
        };
        Ok(Self {
            project: project.to_owned(),
            max_age,
            source,
        })
    }

    /// The exact independent acquisition grant to check before capture and
    /// again at the publication fence.
    pub fn capability(&self) -> String {
        match &self.source {
            Source::Host { host, .. } => format!("catalogue.host:{host}"),
            Source::Storage { volume, .. } => format!("catalogue.storage:{volume}"),
            Source::Session { session, .. } => format!("catalogue.session:{session}"),
        }
    }
}

fn invalid(message: impl Into<String>) -> HostError {
    HostError::new("catalogue.bad_binding", message)
}

fn text<'a>(fields: &'a Map<String, Json>, name: &str) -> Result<&'a str, HostError> {
    fields
        .get(name)
        .and_then(Json::as_str)
        .ok_or_else(|| invalid(format!("the acquisition needs a string '{name}'")))
}

fn key(fields: &Map<String, Json>, name: &str) -> Result<String, HostError> {
    let value = text(fields, name)?;
    if !valid_key(value) {
        return Err(invalid(format!(
            "the acquisition needs an opaque key '{name}'"
        )));
    }
    Ok(value.to_owned())
}

fn valid_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_project(project: &str) -> bool {
    if let Some(key) = project.strip_prefix("local:") {
        return valid_key(key);
    }
    project
        .strip_prefix("forge:")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(issuer, key)| {
            valid_key(issuer)
                && valid_key(key)
                && !issuer.bytes().any(|byte| byte.is_ascii_uppercase())
        })
}

fn path(fields: &Map<String, Json>, name: &str) -> Result<PathBuf, HostError> {
    let value = text(fields, name)?;
    let path = Path::new(value);
    if value.contains('\0')
        || !path.is_absolute()
        || path.file_name().is_none()
        || path
            .components()
            .skip(1)
            .any(|component| !matches!(component, Component::Normal(_)))
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
    {
        return Err(invalid(format!(
            "the acquisition needs an absolute, normalized '{name}'"
        )));
    }
    Ok(path.to_owned())
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), HostError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(HostError::new(
            "cancelled",
            "the catalogue acquisition was cancelled",
        ));
    }
    Ok(())
}

/// Capture one approved subject. Unverified acquisition returns an unavailable
/// batch without observations so the publisher can retain previous evidence.
/// A verified missing volume returns an available acquisition with an
/// unavailable volume observation. The input clock is supplied by the host.
pub fn capture(binding: &Binding, now: i64, cancel: &AtomicBool) -> Result<Json, HostError> {
    check_cancelled(cancel)?;
    let expires = now
        .checked_add(binding.max_age)
        .filter(|_| now >= 0)
        .ok_or_else(|| {
            HostError::new(
                "catalogue.capture_clock",
                "the acquisition clock is out of range",
            )
        })?;
    let project = &binding.project;
    let (kind, observation) = match &binding.source {
        Source::Host {
            host,
            identity_file,
            identity,
        } => {
            let available =
                approved_file(identity_file, identity.owner_uid, MAX_IDENTITY_BYTES, false)
                    .is_some_and(|bytes| identity_matches(&bytes, identity));
            (
                "availability",
                available.then(|| {
                    json!({
                        "kind": "availability", "subject": "host", "project": project, "host": host,
                        "availability": "available", "observed_at": now, "expires_at": expires,
                    })
                }),
            )
        }
        Source::Storage {
            host,
            volume,
            path,
            identity,
            require_mount,
        } => {
            let available = volume_availability(path, identity, *require_mount);
            ("availability", available.map(|availability| json!({
                "kind": "availability", "subject": "volume", "project": project, "host": host,
                "volume": volume, "availability": availability, "observed_at": now, "expires_at": expires,
            })))
        }
        Source::Session {
            checkout,
            session,
            path,
            owner_uid,
        } => {
            let report =
                approved_file(path, *owner_uid, MAX_REPORT_BYTES, true).and_then(|bytes| {
                    session_observation(&bytes, project, checkout, session, now, binding.max_age)
                });
            ("session", report)
        }
    };
    check_cancelled(cancel)?;
    Ok(json!({
        "version": "catalogue-observation/1", "kind": kind, "checked_at": now,
        "state": if observation.is_some() { "available" } else { "unavailable" },
        "observations": observation.into_iter().collect::<Vec<_>>(),
    }))
}

fn session_observation(
    bytes: &[u8],
    project: &str,
    checkout: &str,
    session: &str,
    now: i64,
    max_age: i64,
) -> Option<Json> {
    let report: Json = serde_json::from_slice(bytes).ok()?;
    let fields = report.as_object()?;
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "version" | "project" | "checkout" | "session" | "observed_at" | "state" | "task"
        )
    }) || fields.get("version")?.as_str()? != "catalogue-session-report/1"
        || fields.get("project")?.as_str()? != project
        || fields.get("checkout")?.as_str()? != checkout
        || fields.get("session")?.as_str()? != session
    {
        return None;
    }
    let observed = fields
        .get("observed_at")?
        .as_i64()
        .filter(|time| (0..=now).contains(time))?;
    let state = fields.get("state")?.as_str()?;
    if !matches!(
        state,
        "active" | "paused" | "completed" | "failed" | "unknown"
    ) {
        return None;
    }
    let mut observation = json!({
        "kind": "session", "project": project, "checkout": checkout, "session": session,
        "state": state, "observed_at": observed, "expires_at": observed.checked_add(max_age)?,
    });
    if let Some(task) = fields.get("task") {
        observation["task"] = json!(task.as_str().filter(|key| valid_key(key))?);
    }
    Some(observation)
}

fn identity_matches(bytes: &[u8], identity: &Identity) -> bool {
    bytes.strip_suffix(b"\n").unwrap_or(bytes) == identity.value.as_bytes()
}

fn open_parent(path: &Path) -> Option<OwnedFd> {
    open_root(Path::new("/"), path.parent()?).ok()
}

fn same_inode(left: &Stat, right: &Stat) -> bool {
    (left.st_dev, left.st_ino) == (right.st_dev, right.st_ino)
}

fn same_version(left: &Stat, right: &Stat) -> bool {
    same_inode(left, right)
        && (left.st_size, left.st_mode, left.st_uid) == (right.st_size, right.st_mode, right.st_uid)
        && (left.st_mtime, left.st_mtime_nsec) == (right.st_mtime, right.st_mtime_nsec)
        && (left.st_ctime, left.st_ctime_nsec) == (right.st_ctime, right.st_ctime_nsec)
}

fn mount_id(descriptor: &OwnedFd) -> Option<u64> {
    let info = statx(descriptor, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID).ok()?;
    (info.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(info.stx_mnt_id)
}

fn same_directory(left: &OwnedFd, right: &OwnedFd) -> Option<bool> {
    Some(same_inode(&fstat(left).ok()?, &fstat(right).ok()?) && mount_id(left) == mount_id(right))
}

fn open_directory(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

fn volume_availability(
    path: &Path,
    identity: &Identity,
    require_mount: bool,
) -> Option<&'static str> {
    let parent = open_parent(path)?;
    let name = path.file_name()?;
    let volume = match open_directory(&parent, name) {
        Ok(directory) => directory,
        Err(Errno::NOENT) if same_directory(&parent, &open_parent(path)?)? => {
            return Some("unavailable");
        }
        Err(_) => return None,
    };
    let availability = if require_mount && mount_id(&parent)? == mount_id(&volume)? {
        // A bare mount point can still be a readable directory.
        "unavailable"
    } else {
        let bytes = verified_file(
            &volume,
            OsStr::new(VOLUME_MARKER),
            identity.owner_uid,
            MAX_IDENTITY_BYTES,
            false,
        )?;
        if !identity_matches(&bytes, identity) {
            return None;
        }
        "available"
    };
    let current_parent = open_parent(path)?;
    let current = open_directory(&current_parent, name).ok()?;
    (same_directory(&parent, &current_parent)? && same_directory(&volume, &current)?)
        .then_some(availability)
}

fn approved_file(path: &Path, owner_uid: u32, limit: usize, private: bool) -> Option<Vec<u8>> {
    let parent = open_parent(path)?;
    let bytes = verified_file(&parent, path.file_name()?, owner_uid, limit, private)?;
    same_directory(&parent, &open_parent(path)?)?.then_some(bytes)
}

fn metadata_handle(parent: &OwnedFd, name: &OsStr) -> Option<OwnedFd> {
    openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()
}

fn verified_file(
    parent: &OwnedFd,
    name: &OsStr,
    owner_uid: u32,
    limit: usize,
    private: bool,
) -> Option<Vec<u8>> {
    let descriptor = metadata_handle(parent, name)?;
    let before = fstat(&descriptor).ok()?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_uid != owner_uid
        || before.st_mode & 0o022 != 0
        || (private && before.st_mode & 0o007 != 0)
        || usize::try_from(before.st_size).ok()? > limit
    {
        return None;
    }
    // O_PATH validates the inode without opening a device or FIFO. Reopen
    // that exact descriptor for bytes after checking type and producer.
    let path = format!("/proc/self/fd/{}", descriptor.as_raw_fd());
    let file = File::from(open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?);
    let mut bytes = Vec::new();
    (&file)
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let after = fstat(&file).ok()?;
    let named = fstat(metadata_handle(parent, name)?).ok()?;
    if bytes.len() > limit
        || bytes.len() != usize::try_from(before.st_size).ok()?
        || !same_version(&before, &after)
        || !same_version(&before, &named)
    {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    const NOW: i64 = 10_000;
    const PROJECT: &str = "local:survey";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "prio-catalogue-capture-{}-{id}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn write(&self, path: &Path, body: impl AsRef<[u8]>) {
            fs::write(path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn uid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn observed(binding: &Binding, now: i64) -> Json {
        capture(binding, now, &AtomicBool::new(false)).unwrap()
    }

    fn assert_unverified(batch: Json, kind: &str, now: i64) {
        assert_eq!(
            batch,
            json!({
                "version":"catalogue-observation/1", "kind":kind, "state":"unavailable",
                "checked_at":now, "observations":[],
            })
        );
    }

    #[test]
    fn checked_bindings_select_one_capability_without_opening_a_source() {
        let binding = json!({
            "kind":"session", "project":"forge:forge.example:42", "max_age_seconds":30,
            "checkout":"beech-review", "session":"survey-17", "owner_uid":uid(),
            "path":"/synthetic/not-provisioned/report.json",
        });
        assert_eq!(
            Binding::parse(&binding).unwrap().capability(),
            "catalogue.session:survey-17"
        );
        for (field, invalid_value) in [
            ("path", json!("../../other/report.json")),
            ("path", json!("/synthetic/./report.json")),
            ("session", json!("*")),
            ("project", json!("forge:Forge.example:42")),
            ("max_age_seconds", json!(86_401)),
            ("owner_uid", json!(-1)),
            ("extra", json!("ignored?")),
        ] {
            let mut invalid = binding.clone();
            invalid[field] = invalid_value;
            assert!(
                matches!(Binding::parse(&invalid), Err(error) if error.kind == "catalogue.bad_binding")
            );
        }
    }

    #[test]
    fn a_local_heartbeat_requires_its_approved_identity_file() {
        let fixture = Fixture::new();
        let identity_file = fixture.0.join("local-host-marker");
        fixture.write(&identity_file, "beech-host-proof\n");
        let definition = json!({
            "kind":"host", "project":PROJECT, "max_age_seconds":10, "host":"beech",
            "identity_file":identity_file, "identity":"beech-host-proof", "owner_uid":uid(),
        });
        let binding = Binding::parse(&definition).unwrap();
        assert_eq!(binding.capability(), "catalogue.host:beech");
        let batch = observed(&binding, NOW);
        assert_eq!(
            batch["observations"],
            json!([{
                "kind":"availability", "subject":"host", "project":PROJECT, "host":"beech",
                "availability":"available", "observed_at":NOW, "expires_at":NOW + 10,
            }])
        );
        assert!(!batch.to_string().contains("beech-host-proof"));
        assert!(!batch.to_string().contains(identity_file.to_str().unwrap()));

        let original = fixture.0.join("alternate-name");
        fs::rename(&identity_file, &original).unwrap();
        symlink(&original, &identity_file).unwrap();
        assert_unverified(observed(&binding, NOW + 1), "availability", NOW + 1);
        fs::remove_file(&identity_file).unwrap();
        fs::rename(&original, &identity_file).unwrap();
        fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o622)).unwrap();
        assert_unverified(observed(&binding, NOW + 2), "availability", NOW + 2);
        let mut wrong_owner = definition;
        wrong_owner["owner_uid"] = json!(uid() ^ 1);
        fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_unverified(
            observed(&Binding::parse(&wrong_owner).unwrap(), NOW + 3),
            "availability",
            NOW + 3,
        );
    }

    #[test]
    fn volume_checks_distinguish_absence_and_unverified_replacement() {
        let fixture = Fixture::new();
        let volume = fixture.0.join("volume");
        let parked = fixture.0.join("parked");
        fs::create_dir(&volume).unwrap();
        fixture.write(&volume.join(VOLUME_MARKER), "approved-storage\n");
        let definition = json!({
            "kind":"storage", "project":PROJECT, "max_age_seconds":20, "host":"beech",
            "volume":"research", "path":volume, "identity":"approved-storage", "owner_uid":uid(),
        });
        let binding = Binding::parse(&definition).unwrap();
        assert_eq!(binding.capability(), "catalogue.storage:research");
        let available = observed(&binding, NOW);
        assert_eq!(available["observations"][0]["availability"], "available");

        fs::rename(&volume, &parked).unwrap();
        let offline = observed(&binding, NOW + 1);
        assert_eq!(offline["state"], "available");
        assert_eq!(offline["observations"][0]["availability"], "unavailable");
        assert_eq!(offline["observations"][0]["observed_at"], NOW + 1);

        fs::create_dir(&volume).unwrap();
        fixture.write(&volume.join(VOLUME_MARKER), "different-storage\n");
        assert_unverified(observed(&binding, NOW + 2), "availability", NOW + 2);
        let replacement = fixture.0.join("replacement");
        fs::rename(&volume, replacement).unwrap();
        symlink(&parked, &volume).unwrap();
        assert_unverified(observed(&binding, NOW + 3), "availability", NOW + 3);
        fs::remove_file(&volume).unwrap();
        fs::rename(&parked, &volume).unwrap();
        assert_eq!(
            observed(&binding, NOW + 4)["observations"][0]["availability"],
            "available"
        );

        let mut mount = definition;
        mount["require_mount"] = json!(true);
        let mounted = observed(&Binding::parse(&mount).unwrap(), NOW + 5);
        let parent = open_parent(&volume).unwrap();
        if mount_id(&parent).is_some() {
            assert_eq!(mounted["observations"][0]["availability"], "unavailable");
        } else {
            assert_unverified(mounted, "availability", NOW + 5);
        }
    }

    #[test]
    fn session_evidence_is_bounded_and_keeps_its_source_timestamp() {
        let fixture = Fixture::new();
        let source = fixture.0.join("report.json");
        let binding = Binding::parse(&json!({
            "kind":"session", "project":PROJECT, "max_age_seconds":30, "checkout":"beech-review",
            "session":"survey-17", "path":source, "owner_uid":uid(),
        }))
        .unwrap();
        let report = json!({
            "version":"catalogue-session-report/1", "project":PROJECT, "checkout":"beech-review",
            "session":"survey-17", "observed_at":NOW - 90, "state":"active", "task":"task-7",
        });
        fixture.write(&source, report.to_string());
        let batch = observed(&binding, NOW);
        assert_eq!(batch["checked_at"], NOW);
        assert_eq!(
            batch["observations"],
            json!([{
                "kind":"session", "project":PROJECT, "checkout":"beech-review", "session":"survey-17",
                "observed_at":NOW - 90, "expires_at":NOW - 60, "state":"active", "task":"task-7",
            }])
        );
        for (field, value) in [
            ("session", json!("other-session")),
            ("checkout", json!("other-checkout")),
            ("project", json!("local:other")),
            ("observed_at", json!(NOW + 1)),
            ("state", json!("unrecognized")),
            ("credential", json!("not-evidence")),
        ] {
            let mut bad = report.clone();
            bad[field] = value;
            fixture.write(&source, bad.to_string());
            assert_unverified(observed(&binding, NOW), "session", NOW);
        }
        fixture.write(&source, vec![b' '; MAX_REPORT_BYTES + 1]);
        assert_unverified(observed(&binding, NOW), "session", NOW);
        fixture.write(&source, report.to_string());
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
        assert_unverified(observed(&binding, NOW), "session", NOW);
        fs::remove_file(&source).unwrap();
        assert_unverified(observed(&binding, NOW), "session", NOW);
        assert_eq!(
            capture(&binding, NOW, &AtomicBool::new(true))
                .unwrap_err()
                .kind,
            "cancelled"
        );
    }
}
