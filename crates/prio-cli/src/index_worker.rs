//! Host-side scheduled reconciliation for an explicitly checked declaration.

use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use prio_host::index::{glob::Filter, watch, worker};
use prio_host::modules::git_observation::GitObservation;
use prio_host::modules::github::{GhCli, GitHub};
use prio_host::modules::index::Index;
use prio_host::policy::normalize_path;
use prio_host::{ConnectionConfig, HostConfig, HostError, MemoryLedger};
use prio_lang::diag::printable;

use crate::commands::{CommandResult, Options};
use crate::driver;

fn explain(error: HostError) -> String {
    format!("{}: {}", printable(&error.kind), printable(&error.message))
}

pub fn run(args: &[String], out: &mut dyn Write, cancel: Arc<AtomicBool>) -> CommandResult {
    let options = Options::parse(
        args,
        &[
            "config",
            "worker",
            "source",
            "github",
            "git-content-binding-sha256",
        ],
        &["watch", "hint"],
    )?;
    let required = |key| {
        options
            .value(key)
            .ok_or_else(|| format!("index-worker requires --{key}"))
    };
    if options.flag("watch") && options.flag("hint") {
        return Err("index-worker accepts either --watch or --hint".to_string());
    }
    let config = HostConfig::load(Path::new(required("config")?))?;
    let git = config.git.clone().map(|git| {
        GitObservation::new(git.checkouts, git.program, git.runtime_files).with_content(git.content)
    });
    if let Some(binding) = options.value("git-content-binding-sha256") {
        if !options.positional.is_empty()
            || options.value("worker").is_some()
            || options.value("source").is_some()
            || options.value("github").is_some()
            || options.flag("watch")
            || options.flag("hint")
        {
            return Err(
                "--git-content-binding-sha256 takes a configured selection and no worker options"
                    .to_string(),
            );
        }
        let git = git.ok_or_else(|| "the host has no configured Git bindings".to_string())?;
        let digest = git.content_binding_sha256(binding).map_err(explain)?;
        writeln!(out, "{digest}").map_err(|error| error.to_string())?;
        return Ok(0);
    }
    let connection = config
        .index_connection()
        .ok_or_else(|| "index-worker needs a configured Index connection".to_string())?;
    worker::verify_transport(connection).map_err(explain)?;
    let document = options
        .one_file("index-worker")?
        .canonicalize()
        .map_err(|error| format!("cannot resolve the worker declaration: {error}"))?;
    let loaded = driver::read(&document).map_err(|error| error.render())?;
    let source = required("source")?;
    let declaration = loaded
        .checked
        .indexes
        .iter()
        .find(|index| index.name == source)
        .ok_or_else(|| "the worker's document has no matching Index source".to_string())?;
    if declaration.source == "local-git" && options.flag("watch") {
        return Err("a local Git Index source uses one-shot reconciliation".to_string());
    }
    let binding = worker::Binding {
        principal: required("worker")?,
        namespace: &loaded.checked.namespace,
        source,
        document: &document,
        digest: &loaded.sha256,
    };
    if options.flag("hint") {
        worker::invalidate(connection, &binding, &cancel).map_err(explain)?;
        return Ok(0);
    }
    let mut index = Index::new(connection.clone());
    if let Some(git) = git {
        index = index.with_local_git(git);
    }
    match options.value("github").unwrap_or("off") {
        "gh" => {
            let driver =
                GhCli::discover().ok_or_else(|| "index-worker cannot find gh".to_string())?;
            index = index.with_github(Rc::new(RefCell::new(GitHub::new(
                Box::new(driver),
                Box::new(MemoryLedger::new()),
            ))));
        }
        "off" => {}
        _ => return Err("index-worker --github expects gh or off".to_string()),
    }
    let filter = Filter::new(&declaration.include, &declaration.exclude)?;
    let declaration = driver::json_of(&declaration.to_data());
    let root = declaration
        .get("root")
        .and_then(serde_json::Value::as_str)
        .filter(|_| declaration["source"] == "fs")
        .map(|path| normalize_path(&document.parent().unwrap_or(Path::new("/")).join(path)));
    let persistent = options.flag("watch");
    let subscribe = || {
        root.as_deref()
            .map(|root| watch::subscribe_selected(connection, &binding, root, &filter, &cancel))
            .transpose()
            .map(Option::flatten)
    };
    run_schedule(
        Schedule {
            connection,
            binding: &binding,
            cancel: &cancel,
            persistent,
            acquisition: None,
        },
        out,
        subscribe,
        |ticket, key| index.reconcile_worker(ticket, &binding, declaration.clone(), key, &cancel),
    )
}

pub(crate) struct Schedule<'a> {
    pub(crate) connection: &'a ConnectionConfig,
    pub(crate) binding: &'a worker::Binding<'a>,
    pub(crate) cancel: &'a Arc<AtomicBool>,
    pub(crate) persistent: bool,
    pub(crate) acquisition: Option<&'a str>,
}

pub(crate) fn run_schedule(
    schedule: Schedule<'_>,
    out: &mut dyn Write,
    subscribe: impl Fn() -> Result<Option<watch::Watch>, HostError>,
    reconcile: impl FnMut(&worker::Ticket, &str) -> Result<serde_json::Value, HostError>,
) -> CommandResult {
    let cancel = schedule.cancel;
    match run_authorized_schedule(schedule, out, subscribe, reconcile) {
        Err(error) if error.kind == "cancelled" && cancel.load(Ordering::Relaxed) => Ok(0),
        result => result.map_err(explain),
    }
}

fn run_authorized_schedule(
    schedule: Schedule<'_>,
    out: &mut dyn Write,
    subscribe: impl Fn() -> Result<Option<watch::Watch>, HostError>,
    mut reconcile: impl FnMut(&worker::Ticket, &str) -> Result<serde_json::Value, HostError>,
) -> Result<u8, HostError> {
    let Schedule {
        connection,
        binding,
        cancel,
        persistent,
        acquisition,
    } = schedule;
    let mut watcher = if persistent { subscribe()? } else { None };
    let listen = || worker::listen(connection, binding, cancel);
    let confirm = || match acquisition {
        Some(capability) => worker::confirm_acquisition(connection, binding, capability, cancel),
        None => worker::confirm(connection, binding, cancel),
    };
    let mut wake = persistent.then(listen).transpose()?;
    if persistent {
        worker::invalidate(connection, binding, cancel)?;
    }
    while !cancel.load(Ordering::Relaxed) {
        if let Some(listener) = &wake {
            if listener.disconnected() {
                wake = Some(listen()?);
                worker::invalidate(connection, binding, cancel)?;
            } else {
                listener.acknowledge();
            }
        }
        let result = worker::tick(connection, binding, cancel, &mut reconcile);
        if cancel.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let delay = match result {
            Ok(worker::Tick::Idle { wait_seconds }) if persistent => wait_seconds.max(1),
            Ok(worker::Tick::Idle { .. }) => return Ok(0),
            Ok(worker::Tick::Published(result)) => {
                writeln!(out, "{}", printable(&result.to_string()))
                    .map_err(|error| HostError::new("host.output", error.to_string()))?;
                if persistent {
                    // Drain notifications that arrived during the acquisition.
                    let hint = if let Some(active) =
                        watcher.as_ref().filter(|active| watch::pending(active))
                    {
                        confirm()?;
                        active.drain()
                    } else {
                        watch::Hint::default()
                    };
                    let detached = watcher.is_none();
                    if detached || hint.topology {
                        watcher = subscribe()?;
                    }
                    // A change can occur between a recovery capture and its
                    // first successful reattachment. Catch up after subscribing.
                    if hint.dirty || (detached && watcher.is_some()) {
                        worker::invalidate(connection, binding, cancel)?;
                    }
                    continue;
                }
                return Ok(0);
            }
            Ok(worker::Tick::Deferred(error)) | Err(error) if persistent && error.retryable => {
                writeln!(out, "{}", explain(error))
                    .map_err(|error| HostError::new("host.output", error.to_string()))?;
                2
            }
            Ok(worker::Tick::Failed(error))
                if persistent
                    && matches!(
                        error.kind.as_str(),
                        "index.scan_failed"
                            | "index.request_failed"
                            | "index.request_exhausted"
                            | "index.budget"
                    ) =>
            {
                writeln!(out, "{}", explain(error))
                    .map_err(|error| HostError::new("host.output", error.to_string()))?;
                watcher = None;
                continue;
            }
            Ok(worker::Tick::Failed(error) | worker::Tick::Deferred(error)) | Err(error) => {
                return Err(error);
            }
        };
        let hint = watch::wait_authorized(watcher.as_ref(), wake.as_ref(), delay, cancel, confirm)?;
        if !cancel.load(Ordering::Relaxed) && hint.dirty {
            worker::invalidate(connection, binding, cancel)?;
            if hint.topology {
                watcher = subscribe()?;
            }
        }
    }
    Ok(0)
}
