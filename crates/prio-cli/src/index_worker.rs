//! Host-side scheduled reconciliation for an explicitly checked declaration.

use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use prio_host::index::{glob::Filter, watch, worker};
use prio_host::modules::github::{GhCli, GitHub};
use prio_host::modules::index::Index;
use prio_host::policy::normalize_path;
use prio_host::{HostConfig, HostError, MemoryLedger};
use prio_lang::diag::printable;

use crate::commands::{CommandResult, Options};
use crate::driver;

fn explain(error: HostError) -> String {
    format!("{}: {}", printable(&error.kind), printable(&error.message))
}

pub fn run(args: &[String], out: &mut dyn Write, cancel: Arc<AtomicBool>) -> CommandResult {
    let options = Options::parse(
        args,
        &["config", "worker", "source", "github"],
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
            .map_err(explain)
    };
    let mut watcher = if persistent { subscribe()? } else { None };
    let listen = || worker::listen(connection, &binding, &cancel).map_err(explain);
    let confirm = || worker::confirm(connection, &binding, &cancel);
    let mut wake = persistent.then(listen).transpose()?;
    if persistent {
        worker::invalidate(connection, &binding, &cancel).map_err(explain)?;
    }
    while !cancel.load(Ordering::Relaxed) {
        if let Some(listener) = &wake {
            if listener.disconnected() {
                wake = Some(listen()?);
                worker::invalidate(connection, &binding, &cancel).map_err(explain)?;
            } else {
                listener.acknowledge();
            }
        }
        let result = worker::tick(connection, &binding, &cancel, |ticket, key| {
            index.reconcile_worker(ticket, &binding, declaration.clone(), key, &cancel)
        });
        if cancel.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let delay = match result {
            Ok(worker::Tick::Idle { wait_seconds }) if persistent => wait_seconds.max(1),
            Ok(worker::Tick::Idle { .. }) => return Ok(0),
            Ok(worker::Tick::Published(result)) => {
                writeln!(out, "{}", printable(&result.to_string()))
                    .map_err(|error| error.to_string())?;
                if persistent {
                    // Drain notifications that arrived during the acquisition.
                    let hint = if let Some(active) =
                        watcher.as_ref().filter(|active| watch::pending(active))
                    {
                        confirm().map_err(explain)?;
                        active.drain()
                    } else {
                        watch::Hint::default()
                    };
                    if watcher.is_none() || hint.topology {
                        watcher = subscribe()?;
                    }
                    if hint.dirty {
                        worker::invalidate(connection, &binding, &cancel).map_err(explain)?;
                    }
                    continue;
                }
                return Ok(0);
            }
            Ok(worker::Tick::Deferred(error)) | Err(error) if persistent && error.retryable => {
                writeln!(out, "{}", explain(error)).map_err(|error| error.to_string())?;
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
                writeln!(out, "{}", explain(error)).map_err(|error| error.to_string())?;
                watcher = None;
                continue;
            }
            Ok(worker::Tick::Failed(error) | worker::Tick::Deferred(error)) | Err(error) => {
                return Err(explain(error));
            }
        };
        let hint = watch::wait_authorized(watcher.as_ref(), wake.as_ref(), delay, &cancel, confirm)
            .map_err(explain)?;
        if !cancel.load(Ordering::Relaxed) && hint.dirty {
            worker::invalidate(connection, &binding, &cancel).map_err(explain)?;
            if hint.topology {
                watcher = subscribe()?;
            }
        }
    }
    Ok(0)
}
