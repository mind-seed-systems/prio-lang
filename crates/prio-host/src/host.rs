//! Running a program: the host side of the protocol.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prio_rt::api::{self, Effect, INTERFACE_VERSION};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Map, Value as Json, json};

use crate::error::HostError;
use crate::modules::{Context, Module};
use crate::policy::{Authority, Capabilities, resolve_directory};
use crate::sandbox::{Isolation, Limits, launch};
use crate::schema::Schemas;

fn kill_run(child: &mut std::process::Child) {
    // The launcher enters a fresh session before it can create a namespace
    // supervisor. If it has yet to detach there are no descendants to kill.
    if let Some(group) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.kill();
}

/// Longest protocol message the host accepts, in bytes.
const MAX_MESSAGE: usize = 64 << 20;

/// How long a cancelled program has to reach its next host call before the
/// host kills it.
pub const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The entry point returned.
    Completed { values: Vec<Json> },
    /// The program ended with an error it did not catch.
    Failed {
        message: String,
        error: Option<Json>,
        traceback: Vec<Json>,
    },
    /// The run was cancelled and the program unwound or was killed.
    Cancelled,
    /// The wall-clock limit passed and the program was killed.
    TimedOut,
    /// The host would not start the program.
    Refused { reason: String },
    /// The program ended without reporting an outcome.
    Crashed { detail: String },
    /// The program completed, but its result broke its contract.
    ContractViolation { problems: Vec<String> },
}

/// What a run did.
#[derive(Debug, Clone)]
pub struct Report {
    pub run_id: String,
    pub outcome: Outcome,
    pub host_calls: u64,
    pub denied_calls: u64,
    pub duration: Duration,
    /// The confinement that was applied.
    pub isolation: Vec<String>,
    /// What the program wrote to its standard error.
    pub stderr: String,
    /// Observations about the contract that did not change the outcome.
    pub notes: Vec<String>,
}

impl Report {
    pub fn succeeded(&self) -> bool {
        matches!(self.outcome, Outcome::Completed { .. })
    }

    /// The process exit code that stands for the outcome.
    pub fn exit_code(&self) -> u8 {
        match self.outcome {
            Outcome::Completed { .. } => 0,
            Outcome::Failed { .. } => 1,
            Outcome::Cancelled => 130,
            Outcome::TimedOut => 124,
            Outcome::Refused { .. } => 126,
            Outcome::Crashed { .. } => 70,
            Outcome::ContractViolation { .. } => 65,
        }
    }
}

/// The settings of one run.
pub struct RunOptions {
    pub isolation: Isolation,
    pub limits: Limits,
    /// Use a cgroup scope when the system offers one.
    pub use_cgroup: bool,
    pub input: Json,
    /// Capabilities the host grants to this run.
    pub granted: Capabilities,
    pub out_dir: Option<PathBuf>,
    pub cancel: Arc<AtomicBool>,
    pub cancel_grace: Duration,
    /// The document the program was built from, when the host knows it: an
    /// absolute path with every symbolic link resolved. A directory that the
    /// contract requests with `fs.read` is read relative to the directory of
    /// this document, and so are the roots of its index declarations.
    pub document: Option<PathBuf>,
}

impl Default for RunOptions {
    fn default() -> RunOptions {
        RunOptions {
            isolation: Isolation::Bwrap,
            limits: Limits::default(),
            use_cgroup: true,
            input: Json::Null,
            granted: Capabilities::default(),
            out_dir: None,
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_grace: CANCEL_GRACE,
            document: None,
        }
    }
}

/// A host: the modules that implement the interface.
pub struct Host {
    modules: Vec<Box<dyn Module>>,
}

fn new_run_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let stamp = crate::modules::core::rfc3339(now.as_secs()).replace([':', '-'], "");
    format!(
        "run-{}-{:09}-{}",
        stamp,
        now.subsec_nanos(),
        std::process::id()
    )
}

fn subagent(manifest: &Json) -> &Json {
    manifest
        .get("program")
        .and_then(|program| program.get("subagent"))
        .unwrap_or(&Json::Null)
}

fn string_list(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl Host {
    pub fn new(modules: Vec<Box<dyn Module>>) -> Host {
        Host { modules }
    }

    /// Every function of the interface that some module of this host serves.
    pub fn serves(&self, function: &str) -> bool {
        let namespace = function
            .split_once('.')
            .map(|(namespace, _)| namespace)
            .unwrap_or("");
        self.modules
            .iter()
            .any(|module| module.namespaces().contains(&namespace))
    }

    fn dispatch(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let Some(definition) = api::host_function(function) else {
            return Err(HostError::new(
                "host.unknown_function",
                format!("'{function}' is not part of host interface {INTERFACE_VERSION}"),
            ));
        };
        if args.len() < definition.min_args as usize || args.len() > definition.max_args as usize {
            return Err(HostError::new(
                "host.bad_argument",
                format!("'{}' was called with {} arguments", function, args.len()),
            ));
        }
        if definition.effect == Effect::External && *context.open_transactions > 0 {
            return Err(HostError::new(
                "effect.in_transaction",
                format!(
                    "'{function}' changes a system that a database rollback cannot undo, so it cannot run inside a transaction; \
                     commit first, then perform the effect, then record its result"
                ),
            ));
        }
        let namespace = function
            .split_once('.')
            .map(|(namespace, _)| namespace)
            .unwrap_or("");
        match self
            .modules
            .iter_mut()
            .find(|module| module.namespaces().contains(&namespace))
        {
            Some(module) => module.call(function, args, context),
            None => Err(HostError::new(
                "host.unavailable",
                format!("this host does not provide '{function}'"),
            )),
        }
    }

    /// Runs a built program and reports what happened. `output` receives what
    /// the program prints.
    pub fn run(
        &mut self,
        executable: &Path,
        manifest: &Json,
        options: &RunOptions,
        output: &mut dyn Write,
    ) -> Report {
        let started = Instant::now();
        let run_id = new_run_id();
        let contract = subagent(manifest);
        // A contract names directories relative to its document.
        let mut requested = string_list(contract.get("capabilities"));
        if let Some(directory) = options.document.as_deref().and_then(Path::parent) {
            requested = requested
                .iter()
                .map(|capability| resolve_directory(capability, directory))
                .collect();
        }
        let authority = Authority {
            requested: Capabilities::parse(&requested),
            granted: options.granted.clone(),
        };
        let mut notes = Vec::new();
        let ungranted = authority.ungranted();
        if !ungranted.is_empty() {
            notes.push(format!(
                "requested but not granted in full (calls outside the grant fail): {}",
                ungranted.join(", ")
            ));
        }
        let report = |outcome: Outcome,
                      calls: (u64, u64),
                      isolation: Vec<String>,
                      stderr: String,
                      notes: Vec<String>| Report {
            run_id: run_id.clone(),
            outcome,
            host_calls: calls.0,
            denied_calls: calls.1,
            duration: started.elapsed(),
            isolation,
            stderr,
            notes,
        };
        let refuse = |reason: String| Outcome::Refused { reason };

        // The contract's limits apply unless the operator set stricter ones.
        let mut limits = options.limits.clone();
        if let Some(seconds) = contract.get("timeout_seconds").and_then(Json::as_u64) {
            limits.wall_seconds = limits.wall_seconds.min(seconds);
        }
        if let Some(bytes) = contract.get("memory_bytes").and_then(Json::as_u64) {
            limits.memory_bytes = limits.memory_bytes.min(bytes);
        }

        let empty = Map::new();
        let schema_map = manifest
            .get("schemas")
            .and_then(Json::as_object)
            .unwrap_or(&empty);
        let schemas = Schemas {
            schemas: schema_map,
        };
        if let Some(schema) = contract.get("input").and_then(Json::as_str) {
            let problems = schemas.check(schema, &options.input);
            if !problems.is_empty() {
                return report(
                    refuse(format!(
                        "the input is not a {}: {}",
                        schema,
                        problems.join("; ")
                    )),
                    (0, 0),
                    Vec::new(),
                    String::new(),
                    notes,
                );
            }
        }

        // The executable must be the one the manifest describes.
        let expected_hash = manifest
            .get("artifacts")
            .and_then(|artifacts| artifacts.get("executable"))
            .and_then(|artifact| artifact.get("sha256"))
            .and_then(Json::as_str);
        let actual_hash = std::fs::read(executable)
            .ok()
            .map(|bytes| crate::modules::core::sha256_hex(&bytes));
        if expected_hash.is_none() || expected_hash != actual_hash.as_deref() {
            return report(
                refuse(
                    "the executable is not the one its manifest describes; rebuild the program"
                        .to_string(),
                ),
                (0, 0),
                Vec::new(),
                String::new(),
                notes,
            );
        }

        let mut launched = match launch(executable, options.isolation, &limits, options.use_cgroup)
        {
            Ok(launched) => launched,
            Err(error) => {
                return report(
                    refuse(error.message),
                    (0, 0),
                    Vec::new(),
                    String::new(),
                    notes,
                );
            }
        };
        let isolation = launched.layers.clone();
        // The program gets a process group of its own. An interrupt typed at
        // a terminal goes to the terminal's foreground group, which is the
        // host's: it reaches the host, which cancels the run, and not the
        // program or the layers that confine it, which it would end where
        // they stand.
        let mut child = match launched
            .command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                return report(
                    refuse(format!("cannot start the program: {e}")),
                    (0, 0),
                    isolation,
                    String::new(),
                    notes,
                );
            }
        };
        let mut to_child = child.stdin.take();
        let from_child = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let child = Arc::new(Mutex::new(child));

        // Collect standard error, bounded.
        let stderr_thread = std::thread::spawn(move || {
            let mut collected = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(256 << 10).read_to_end(&mut collected);
            }
            String::from_utf8_lossy(&collected).into_owned()
        });

        // The watchdog enforces the wall-clock limit and the cancel grace.
        let finished = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let killed_for_cancel = Arc::new(AtomicBool::new(false));
        // Set when the run is to stop, because it was cancelled or because its
        // time is up. A module in the middle of a call for the program sees
        // it and gives the call up: without that, a call that takes long
        // would keep the host waiting after the program is gone.
        let stopping = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let (child, finished, timed_out, killed_for_cancel, stopping) = (
                child.clone(),
                finished.clone(),
                timed_out.clone(),
                killed_for_cancel.clone(),
                stopping.clone(),
            );
            let cancel = options.cancel.clone();
            let deadline = started + Duration::from_secs(limits.wall_seconds);
            // A contract that says `cancellation: immediate` is killed when
            // the run is cancelled; any other gets the grace period to reach
            // its next host call and unwind.
            let grace = match contract.get("cancellation").and_then(Json::as_str) {
                Some("immediate") => Duration::ZERO,
                _ => options.cancel_grace,
            };
            std::thread::spawn(move || {
                let mut cancelled_at: Option<Instant> = None;
                while !finished.load(Ordering::SeqCst) {
                    let now = Instant::now();
                    if now >= deadline {
                        timed_out.store(true, Ordering::SeqCst);
                        break;
                    }
                    if cancel.load(Ordering::SeqCst) {
                        stopping.store(true, Ordering::SeqCst);
                        let since = *cancelled_at.get_or_insert(now);
                        if now.duration_since(since) >= grace {
                            killed_for_cancel.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if let Ok(mut child) = child.lock()
                    && !finished.load(Ordering::SeqCst)
                {
                    kill_run(&mut child);
                }
                // The program is over. What a module still does for it is
                // given up.
                stopping.store(true, Ordering::SeqCst);
            })
        };

        let mut calls = (0u64, 0u64);
        let mut open_transactions = 0usize;
        let mut outcome: Option<Outcome> = None;
        let mut greeted = false;
        let mut reader = BufReader::new(from_child.expect("the program's standard output"));
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_MESSAGE as u64 + 1)
                .read_until(b'\n', &mut line);
            match read {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > MAX_MESSAGE => {
                    outcome = Some(Outcome::Crashed {
                        detail: "the program sent a message larger than the host accepts"
                            .to_string(),
                    });
                    break;
                }
                Ok(_) => {}
            }
            let Ok(message) = serde_json::from_slice::<Json>(&line) else {
                outcome = Some(Outcome::Crashed {
                    detail: "the program sent a malformed message".to_string(),
                });
                break;
            };
            let op = message.get("op").and_then(Json::as_str).unwrap_or_default();
            let mut reply: Option<Json> = None;
            match op {
                "hello" if !greeted => {
                    greeted = true;
                    let build = message.get("build").and_then(Json::as_str);
                    let interface = message.get("interface").and_then(Json::as_str);
                    let protocol = message.get("protocol").and_then(Json::as_i64);
                    let expected_build = manifest.get("build_key").and_then(Json::as_str);
                    let problem = if protocol != Some(prio_rt::rt::PROTOCOL_VERSION) {
                        Some(format!(
                            "the program speaks protocol {:?}; this host speaks {}",
                            protocol,
                            prio_rt::rt::PROTOCOL_VERSION
                        ))
                    } else if !interface.is_some_and(api::accepts_interface_version) {
                        Some(format!(
                            "the program was built for host interface {:?}; this host provides {}",
                            interface, INTERFACE_VERSION
                        ))
                    } else if build.is_none() || build != expected_build {
                        Some("the program is not the build its manifest describes".to_string())
                    } else {
                        None
                    };
                    match problem {
                        Some(reason) => {
                            reply = Some(
                                json!({ "ok": false, "error": HostError::new("host.refused", reason.clone()).to_json() }),
                            );
                            outcome = Some(Outcome::Refused { reason });
                        }
                        None => reply = Some(json!({ "ok": true, "values": [options.input] })),
                    }
                }
                "print" if greeted => {
                    if let Some(text) = message.get("text").and_then(Json::as_str) {
                        let _ = output.write_all(text.as_bytes());
                    }
                }
                "call" if greeted => {
                    calls.0 += 1;
                    let function = message
                        .get("fn")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let no_args = Vec::new();
                    let args = message
                        .get("args")
                        .and_then(Json::as_array)
                        .unwrap_or(&no_args);
                    if options.cancel.load(Ordering::SeqCst) {
                        reply = Some(json!({
                            "ok": false,
                            "cancelled": true,
                            "error": HostError::new("cancelled", "the run was cancelled").to_json(),
                        }));
                    } else {
                        let mut context = Context {
                            authority: &authority,
                            manifest,
                            run_id: &run_id,
                            out_dir: options.out_dir.as_ref(),
                            open_transactions: &mut open_transactions,
                            cancel: &stopping,
                            document: options.document.as_deref(),
                        };
                        let result = self.dispatch(&function, args, &mut context);
                        // A run whose time ran out during the call is over: the
                        // program is being killed and is not answered any more.
                        if timed_out.load(Ordering::SeqCst)
                            || killed_for_cancel.load(Ordering::SeqCst)
                        {
                            break;
                        }
                        reply = Some(match result {
                            Ok(values) => json!({ "ok": true, "values": values }),
                            Err(error) => {
                                if error.kind == "capability.denied" {
                                    calls.1 += 1;
                                }
                                // A call that the cancellation of the run
                                // interrupted is answered like one that was
                                // never started: the program unwinds.
                                let interrupted = error.kind == "cancelled"
                                    && options.cancel.load(Ordering::SeqCst);
                                let mut reply = json!({ "ok": false, "error": error.to_json() });
                                if interrupted {
                                    reply["cancelled"] = Json::Bool(true);
                                }
                                reply
                            }
                        });
                    }
                }
                "finish" if greeted => {
                    let ok = message.get("ok").and_then(Json::as_bool).unwrap_or(false);
                    outcome = Some(if ok {
                        Outcome::Completed {
                            values: message
                                .get("values")
                                .and_then(Json::as_array)
                                .cloned()
                                .unwrap_or_default(),
                        }
                    } else if message.get("kind").and_then(Json::as_str) == Some("cancelled") {
                        Outcome::Cancelled
                    } else {
                        Outcome::Failed {
                            message: message
                                .get("message")
                                .and_then(Json::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            error: message.get("error").cloned(),
                            traceback: message
                                .get("traceback")
                                .and_then(Json::as_array)
                                .cloned()
                                .unwrap_or_default(),
                        }
                    });
                    break;
                }
                _ => {
                    outcome = Some(Outcome::Crashed {
                        detail: format!("the program sent an unexpected '{op}' message"),
                    });
                    break;
                }
            }
            if let Some(reply) = reply {
                let sent = match to_child.as_mut() {
                    Some(pipe) => serde_json::to_writer(&mut *pipe, &reply)
                        .map_err(|e| e.to_string())
                        .and_then(|_| pipe.write_all(b"\n").map_err(|e| e.to_string()))
                        .and_then(|_| pipe.flush().map_err(|e| e.to_string())),
                    None => Err("the channel is closed".to_string()),
                };
                if sent.is_err() || matches!(outcome, Some(Outcome::Refused { .. })) {
                    break;
                }
            }
        }
        // Closing the program's input ends any read it is blocked in.
        drop(to_child.take());
        let _ = output.flush();

        // Let the program exit on its own, briefly; then make sure it is gone.
        let exit_deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            let waited = child.lock().ok().and_then(|mut child| {
                let status = child.try_wait().ok().flatten();
                if status.is_some() {
                    finished.store(true, Ordering::SeqCst);
                }
                status
            });
            match waited {
                Some(status) => break Some(status),
                None if Instant::now() >= exit_deadline || timed_out.load(Ordering::SeqCst) => {
                    if let Ok(mut child) = child.lock() {
                        kill_run(&mut child);
                        let status = child.wait().ok();
                        finished.store(true, Ordering::SeqCst);
                        break status;
                    }
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        finished.store(true, Ordering::SeqCst);
        let _ = watchdog.join();
        let stderr = stderr_thread.join().unwrap_or_default();
        for module in &mut self.modules {
            module.finish();
        }

        let outcome = if timed_out.load(Ordering::SeqCst)
            && !matches!(outcome, Some(Outcome::Completed { .. }))
        {
            Outcome::TimedOut
        } else if killed_for_cancel.load(Ordering::SeqCst) && outcome.is_none() {
            Outcome::Cancelled
        } else {
            match outcome {
                Some(outcome) => outcome,
                None => Outcome::Crashed {
                    detail: match status {
                        Some(status) => {
                            format!("the program ended ({status}) without reporting an outcome")
                        }
                        None => "the program ended without reporting an outcome".to_string(),
                    },
                },
            }
        };

        // The contract at the way out: the output schema, the declared errors.
        let outcome = match outcome {
            Outcome::Completed { values } => match contract.get("output").and_then(Json::as_str) {
                Some(schema) => {
                    let result = values.first().cloned().unwrap_or(Json::Null);
                    let problems = schemas.check(schema, &result);
                    if problems.is_empty() {
                        Outcome::Completed { values }
                    } else {
                        Outcome::ContractViolation {
                            problems: problems
                                .into_iter()
                                .map(|p| format!("output: {p}"))
                                .collect(),
                        }
                    }
                }
                None => Outcome::Completed { values },
            },
            other => other,
        };
        if let Outcome::Failed { error, .. } = &outcome {
            let declared = string_list(contract.get("errors"));
            let kind = error
                .as_ref()
                .and_then(|error| error.get("kind"))
                .and_then(Json::as_str)
                .unwrap_or("fault");
            if !declared.iter().any(|d| d == kind) {
                notes.push(format!(
                    "the program failed with error kind '{kind}', which its contract does not declare"
                ));
            }
        }
        report(outcome, calls, isolation, stderr, notes)
    }
}
