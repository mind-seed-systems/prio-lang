//! The commands of `prio`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::modules::core::Core;
use prio_host::{Capabilities, Host, Isolation, Outcome, Report, RunOptions};
use prio_lang::Diagnostic;
use serde_json::{Value as Json, json};

use crate::driver::{self, BuildError, BuildOptions, BuildOutput};
use crate::toolchain::{COMPILER_VERSION, PINNED_RUSTC};

/// The result of a command: the process exit code, or a usage problem.
pub type CommandResult = Result<u8, String>;

/// Command-line options, as `--name value` pairs, flags and positionals.
pub struct Options {
    values: Vec<(String, String)>,
    flags: Vec<String>,
    pub positional: Vec<String>,
}

impl Options {
    /// Splits arguments. `with_value` names the options that take a value;
    /// `flags` names the ones that do not.
    pub fn parse(args: &[String], with_value: &[&str], flags: &[&str]) -> Result<Options, String> {
        let mut options = Options {
            values: Vec::new(),
            flags: Vec::new(),
            positional: Vec::new(),
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                options.positional.extend(iter.cloned());
                break;
            }
            let Some(name) = arg.strip_prefix("--") else {
                options.positional.push(arg.clone());
                continue;
            };
            let (name, inline) = match name.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (name, None),
            };
            if with_value.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("option --{name} needs a value"))?,
                };
                options.values.push((name.to_string(), value));
            } else if flags.contains(&name) {
                if inline.is_some() {
                    return Err(format!("option --{name} takes no value"));
                }
                options.flags.push(name.to_string());
            } else {
                return Err(format!("unknown option --{name}"));
            }
        }
        Ok(options)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self, name: &str) -> Vec<&str> {
        self.values
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    pub fn one_file(&self, command: &str) -> Result<PathBuf, String> {
        match self.positional.as_slice() {
            [file] => Ok(PathBuf::from(file)),
            [] => Err(format!("'{command}' needs a document")),
            _ => Err(format!("'{command}' takes one document")),
        }
    }
}

pub fn version(out: &mut dyn Write) -> CommandResult {
    let _ = writeln!(out, "prio {COMPILER_VERSION}");
    let _ = writeln!(out, "language {}", prio_lang::doc::LANGUAGE_VERSION);
    let _ = writeln!(out, "host interface {}", prio_rt::api::INTERFACE_VERSION);
    let _ = writeln!(out, "compiles programs with rustc {PINNED_RUSTC}");
    Ok(0)
}

fn print_diagnostics(
    diagnostics: &[Diagnostic],
    file: &prio_lang::SourceFile,
    err: &mut dyn Write,
) {
    for diagnostic in diagnostics {
        let _ = writeln!(err, "{}", diagnostic.render(file));
    }
}

/// `prio check`: parse and check documents. Nothing is executed.
pub fn check(files: &[PathBuf], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    if files.is_empty() {
        return Err("'check' needs at least one document".to_string());
    }
    let mut failed = false;
    for path in files {
        match driver::load(path) {
            Ok((file, checked, warnings)) => {
                print_diagnostics(&warnings, &file, err);
                let _ = writeln!(
                    out,
                    "{}: ok ({} records, {} schemas, {} index declarations, {} subagents, {} warnings)",
                    path.display(),
                    checked.records.len(),
                    checked.schemas.len(),
                    checked.indexes.len(),
                    checked.subagents.len(),
                    warnings.len()
                );
            }
            Err(error) => {
                failed = true;
                let _ = write!(err, "{}", error.render());
                if !matches!(error, BuildError::Source { .. }) {
                    continue;
                }
                let _ = writeln!(err, "{}: failed", path.display());
            }
        }
    }
    Ok(if failed { 1 } else { 0 })
}

fn build_from(
    options: &Options,
    command: &str,
    err: &mut dyn Write,
) -> Result<Result<BuildOutput, u8>, String> {
    let source = options.one_file(command)?;
    let build_options = BuildOptions {
        source,
        agent: options.value("agent").map(str::to_string),
        out_dir: options.value("out-dir").map(PathBuf::from),
        force: options.flag("force"),
    };
    match driver::build(&build_options) {
        Ok(output) => {
            print_diagnostics(&output.warnings, &output.file, err);
            Ok(Ok(output))
        }
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            Ok(Err(1))
        }
    }
}

/// `prio build`: the full pipeline to a native executable.
pub fn build(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &["agent", "out-dir"], &["force"])?;
    let output = match build_from(&options, "build", err)? {
        Ok(output) => output,
        Err(code) => return Ok(code),
    };
    let relative = |path: &Path| path.display().to_string();
    let _ = writeln!(
        out,
        "{} {}",
        if output.reused { "current:" } else { "built:" },
        relative(&output.executable)
    );
    let _ = writeln!(out, "  rust      {}", relative(&output.rust));
    let _ = writeln!(out, "  assembly  {}", relative(&output.assembly));
    let _ = writeln!(out, "  manifest  {}", relative(&output.manifest_path));
    Ok(0)
}

fn report_json(report: &Report) -> Json {
    let (status, detail) = match &report.outcome {
        Outcome::Completed { values } => ("completed", json!({ "values": values })),
        Outcome::Failed {
            message,
            error,
            traceback,
        } => (
            "failed",
            json!({ "message": message, "error": error, "traceback": traceback }),
        ),
        Outcome::Cancelled => ("cancelled", json!({})),
        Outcome::TimedOut => ("timed-out", json!({})),
        Outcome::Refused { reason } => ("refused", json!({ "reason": reason })),
        Outcome::Crashed { detail } => ("crashed", json!({ "detail": detail })),
        Outcome::ContractViolation { problems } => {
            ("contract-violation", json!({ "problems": problems }))
        }
    };
    json!({
        "run_id": report.run_id,
        "status": status,
        "detail": detail,
        "host_calls": report.host_calls,
        "denied_calls": report.denied_calls,
        "duration_ms": report.duration.as_millis() as u64,
        "isolation": report.isolation,
        "stderr": report.stderr,
        "notes": report.notes,
    })
}

fn print_outcome(report: &Report, err: &mut dyn Write) {
    match &report.outcome {
        Outcome::Completed { .. } => {}
        Outcome::Failed {
            message, traceback, ..
        } => {
            let _ = writeln!(err, "prio: the program failed: {message}");
            for entry in traceback {
                let function = entry.get("function").and_then(Json::as_str).unwrap_or("?");
                let file = entry.get("file").and_then(Json::as_str).unwrap_or("");
                let line = entry.get("line").and_then(Json::as_u64).unwrap_or(0);
                if line > 0 {
                    let _ = writeln!(err, "    in {function} at {file}:{line}");
                } else {
                    let _ = writeln!(err, "    in {function}");
                }
            }
        }
        Outcome::Cancelled => {
            let _ = writeln!(err, "prio: the run was cancelled");
        }
        Outcome::TimedOut => {
            let _ = writeln!(
                err,
                "prio: the program exceeded its time limit and was stopped"
            );
        }
        Outcome::Refused { reason } => {
            let _ = writeln!(err, "prio: the host refused to run the program: {reason}");
        }
        Outcome::Crashed { detail } => {
            let _ = writeln!(err, "prio: {detail}");
            if !report.stderr.trim().is_empty() {
                let _ = writeln!(err, "{}", report.stderr.trim_end());
            }
        }
        Outcome::ContractViolation { problems } => {
            let _ = writeln!(err, "prio: the program broke its contract:");
            for problem in problems {
                let _ = writeln!(err, "    {problem}");
            }
        }
    }
    for note in &report.notes {
        let _ = writeln!(err, "prio: note: {note}");
    }
}

/// `prio run`: build if needed, then run under the host.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(
        args,
        &[
            "agent",
            "out-dir",
            "input",
            "input-file",
            "grant",
            "isolation",
            "timeout",
            "out",
            "report",
        ],
        &["force", "grant-requested", "quiet"],
    )?;
    let output = match build_from(&options, "run", err)? {
        Ok(output) => output,
        Err(code) => return Ok(code),
    };
    let input = match (options.value("input"), options.value("input-file")) {
        (Some(_), Some(_)) => return Err("give --input or --input-file, not both".to_string()),
        (Some(text), None) => {
            serde_json::from_str(text).map_err(|e| format!("--input is not valid JSON: {e}"))?
        }
        (None, Some(path)) => {
            let bytes = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
            serde_json::from_slice(&bytes).map_err(|e| format!("{path} is not valid JSON: {e}"))?
        }
        (None, None) => Json::Null,
    };
    let isolation = match options.value("isolation").unwrap_or("bwrap") {
        "bwrap" => Isolation::Bwrap,
        "none" => Isolation::None,
        other => {
            return Err(format!(
                "unknown isolation '{other}'; expected bwrap or none"
            ));
        }
    };
    let mut granted: Vec<String> = options
        .all("grant")
        .into_iter()
        .map(str::to_string)
        .collect();
    if options.flag("grant-requested") {
        let requested = output
            .manifest
            .get("program")
            .and_then(|p| p.get("subagent"))
            .and_then(|s| s.get("capabilities"))
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        granted.extend(
            requested
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_string),
        );
    }
    let mut run_options = RunOptions {
        isolation,
        input,
        granted: Capabilities::parse(&granted),
        out_dir: options.value("out").map(PathBuf::from),
        cancel: Arc::new(AtomicBool::new(false)),
        ..RunOptions::default()
    };
    if let Some(timeout) = options.value("timeout") {
        run_options.limits.wall_seconds = timeout
            .parse()
            .map_err(|_| "--timeout takes a number of seconds".to_string())?;
    }
    let mut host = Host::new(vec![Box::new(Core { fixed_time: None })]);
    let report = host.run(&output.executable, &output.manifest, &run_options, out);
    print_outcome(&report, err);
    if let Some(path) = options.value("report") {
        let text = serde_json::to_string_pretty(&report_json(&report)).unwrap_or_default();
        std::fs::write(path, format!("{text}\n"))
            .map_err(|e| format!("cannot write {path}: {e}"))?;
    }
    Ok(report.exit_code())
}
