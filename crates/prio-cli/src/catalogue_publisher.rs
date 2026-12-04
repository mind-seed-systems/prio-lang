//! Operator entry point for one pinned catalogue acquisition source.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::config::GitObservationConfig;
use prio_host::index::{catalogue_capture, catalogue_git, catalogue_publish, watch, worker};
use prio_host::modules::core::sha256_hex;
use prio_host::{ConnectionConfig, HostConfig, HostError};
use prio_lang::diag::printable;
use serde_json::{Value as Json, json};

use crate::commands::{CommandResult, Options};
use crate::index_worker::{Schedule, run_schedule};

const MAX_DEFINITION: usize = 65_536;

fn describe(error: HostError) -> String {
    format!("{}: {}", printable(&error.kind), printable(&error.message))
}

fn read_definition(path: &Path) -> Result<Vec<u8>, String> {
    let input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|error| format!("cannot open the publisher definition: {error}"))?;
    if !input
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("the publisher definition must be a regular file".to_string());
    }
    let mut bytes = Vec::new();
    input
        .take(MAX_DEFINITION as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_DEFINITION {
        return Err("the publisher definition exceeds 65536 bytes".to_string());
    }
    Ok(bytes)
}

enum Acquire<'a> {
    Git(catalogue_git::Binding, &'a GitObservationConfig),
    Local(catalogue_capture::Binding),
}

impl Acquire<'_> {
    fn capability(&self) -> String {
        match self {
            Self::Git(git, _) => git.capability(),
            Self::Local(local) => local.capability(),
        }
    }

    fn capture(
        &self,
        ticket: &worker::Ticket,
        now: i64,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Json, HostError> {
        match self {
            Self::Git(git, config) => catalogue_git::capture(git, config, ticket, now, cancel),
            Self::Local(local) => catalogue_capture::capture(local, now, cancel),
        }
    }

    fn subscribe(
        &self,
        connection: &ConnectionConfig,
        binding: &worker::Binding<'_>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<watch::Watch>, HostError> {
        match self {
            Self::Git(git, config) => {
                catalogue_git::subscribe(connection, binding, git, config, cancel)
            }
            Self::Local(_) => Ok(None),
        }
    }
}

fn subject_digest(shape: &Json) -> String {
    let members = match shape["kind"].as_str() {
        Some("git") => &["checkout", "checkout_kind"][..],
        Some("host") => &["host", "identity"],
        Some("storage") => &["host", "volume", "identity"],
        Some("session") => &["checkout", "session"],
        _ => &[],
    };
    let id = json!([
        shape["kind"],
        shape["project"],
        members.iter().map(|name| &shape[*name]).collect::<Vec<_>>()
    ]);
    sha256_hex(id.to_string().as_bytes())
}

pub fn run(args: &[String], out: &mut dyn Write, cancel: Arc<AtomicBool>) -> CommandResult {
    let options = Options::parse(
        args,
        &["config", "worker", "git-binding-sha256"],
        &["watch", "hint"],
    )?;
    let required = |key| {
        options
            .value(key)
            .ok_or_else(|| format!("catalogue-publish requires --{key}"))
    };
    if options.flag("watch") && options.flag("hint") {
        return Err("catalogue-publish accepts either --watch or --hint".to_string());
    }
    let config = HostConfig::load(Path::new(required("config")?))?;
    if let Some(checkout) = options.value("git-binding-sha256") {
        if !options.positional.is_empty()
            || options.value("worker").is_some()
            || options.flag("watch")
            || options.flag("hint")
        {
            return Err(
                "--git-binding-sha256 takes a configured checkout and no publisher options"
                    .to_string(),
            );
        }
        let git = config
            .git
            .as_ref()
            .ok_or_else(|| "the host has no configured Git bindings".to_string())?;
        let digest = catalogue_git::binding_sha256(git, checkout).map_err(describe)?;
        writeln!(out, "{digest}").map_err(|error| error.to_string())?;
        return Ok(0);
    }
    let connection = config
        .index_connection()
        .ok_or_else(|| "catalogue-publish needs the reserved Index connection".to_string())?;
    worker::verify_transport(connection).map_err(describe)?;
    let path = options
        .one_file("catalogue-publish")?
        .canonicalize()
        .map_err(|error| format!("cannot resolve the publisher definition: {error}"))?;
    let bytes = read_definition(&path)?;
    let digest = sha256_hex(&bytes);
    let definition: Json = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid publisher definition: {error}"))?;
    let fields = definition
        .as_object()
        .filter(|fields| fields.len() == 3 && fields.contains_key("acquire"))
        .ok_or_else(|| {
            "the publisher definition expects namespace, source and acquire".to_string()
        })?;
    let name = |field: &str| {
        fields
            .get(field)
            .and_then(Json::as_str)
            .filter(|value| value.len() <= 128 && prio_lang::doc::is_name(value))
            .ok_or_else(|| {
                format!("the publisher '{field}' must be a Prio name of at most 128 bytes")
            })
    };
    let namespace = name("namespace")?;
    let source = format!("catalogue:{}", name("source")?);
    let binding = worker::Binding {
        principal: required("worker")?,
        namespace,
        source: &source,
        document: &path,
        digest: &digest,
    };
    let shape = &definition["acquire"];
    let acquisition = match shape.get("kind").and_then(Json::as_str) {
        Some("git") => Acquire::Git(
            catalogue_git::Binding::parse(shape).map_err(describe)?,
            config.git.as_ref().ok_or_else(|| {
                "a Git publisher needs operator-configured Git bindings".to_string()
            })?,
        ),
        _ => Acquire::Local(catalogue_capture::Binding::parse(shape).map_err(describe)?),
    };
    let capability = acquisition.capability();
    let identity = subject_digest(shape);
    let grant = catalogue_publish::Acquisition {
        capability: &capability,
        identity: &identity,
    };
    if options.flag("hint") {
        worker::confirm_acquisition(connection, &binding, &capability, &cancel)
            .map_err(describe)?;
        worker::invalidate(connection, &binding, &cancel).map_err(describe)?;
        return Ok(0);
    }
    run_schedule(
        Schedule {
            connection,
            binding: &binding,
            cancel: &cancel,
            persistent: options.flag("watch"),
            acquisition: Some(&capability),
        },
        out,
        || acquisition.subscribe(connection, &binding, &cancel),
        |ticket, key| {
            catalogue_publish::publish(connection, &binding, ticket, key, &grant, &cancel, |now| {
                acquisition.capture(ticket, now, &cancel)
            })
        },
    )
}
