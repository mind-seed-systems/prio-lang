//! The commands of `prio`.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::config::Standing;
use prio_host::modules::Module;
use prio_host::modules::agent::{Agent, FixtureAdapter};
use prio_host::modules::core::Core;
use prio_host::modules::db::Db;
use prio_host::modules::git_observation::GitObservation;
use prio_host::modules::github::{GhCli, GitHub};
use prio_host::modules::index::Index;
use prio_host::policy::resolve_directory;
use prio_host::{
    Capabilities, FileLedger, Host, HostConfig, Isolation, Outcome, Report, RunOptions,
};
use prio_lang::Diagnostic;
use prio_lang::diag::printable;
use serde_json::{Value as Json, json};

use crate::driver::{self, BuildError, BuildOptions, BuildOutput, Loaded};
use crate::package;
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
    let _ = writeln!(
        out,
        "imports format {}",
        prio_lang::doc::IMPORT_LANGUAGE_VERSION
    );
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
    check_paths(files.iter().map(PathBuf::as_path), None, out, err)
}

pub fn check_cli(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &["package"], &[])?;
    check_paths(
        options.positional.iter().map(Path::new),
        package_root(&options),
        out,
        err,
    )
}

fn check_paths<'a>(
    files: impl Iterator<Item = &'a Path>,
    package: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> CommandResult {
    let mut files = files.peekable();
    if files.peek().is_none() {
        return Err("'check' needs at least one document".to_string());
    }
    let mut failed = false;
    for path in files {
        match read_program(package, path, true) {
            Ok(loaded) => {
                let Loaded {
                    file,
                    checked,
                    warnings,
                    libraries,
                    ..
                } = loaded;
                for diagnostic in &warnings {
                    let _ = writeln!(err, "{}", diagnostic.render_in(&file, &libraries));
                }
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

pub fn lock(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &["package"], &[])?;
    if !options.positional.is_empty() {
        return Err("'lock' takes --package <dir>".into());
    }
    let root = package_root(&options).ok_or("'lock' needs --package <dir>")?;
    match package::lock(root) {
        Ok(changes) => {
            let _ = writeln!(
                out,
                "{}: prio.lock.prio",
                if changes.is_empty() {
                    "current"
                } else {
                    "locked"
                }
            );
            for change in changes {
                let _ = writeln!(out, "  {change}");
            }
            Ok(0)
        }
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            Ok(1)
        }
    }
}

fn package_root(options: &Options) -> Option<&Path> {
    options.value("package").map(Path::new)
}

fn read_program(root: Option<&Path>, source: &Path, library: bool) -> Result<Loaded, BuildError> {
    match root {
        Some(root) => package::load(root, source, library),
        None => driver::read(source),
    }
}

struct ProgramInput {
    path: PathBuf,
    root: Option<PathBuf>,
    loaded: Loaded,
}

fn program_input(
    options: &Options,
    command: &str,
) -> Result<Result<ProgramInput, BuildError>, String> {
    let operand = options.one_file(command)?;
    let root = package_root(options).map(Path::to_path_buf);
    if root.is_none() && operand.is_dir() {
        Ok(
            package::load_default(&operand).map(|(path, loaded)| ProgramInput {
                path,
                root: Some(operand),
                loaded,
            }),
        )
    } else {
        Ok(
            read_program(root.as_deref(), &operand, false).map(|loaded| ProgramInput {
                path: operand,
                root,
                loaded,
            }),
        )
    }
}

fn print_build_diagnostics(output: &BuildOutput, err: &mut dyn Write) {
    for diagnostic in &output.warnings {
        let _ = writeln!(
            err,
            "{}",
            diagnostic.render_in(&output.file, &output.libraries)
        );
    }
}

fn build_from(
    options: &Options,
    command: &str,
    err: &mut dyn Write,
) -> Result<Result<BuildOutput, u8>, String> {
    let input = match program_input(options, command)? {
        Ok(input) => input,
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            return Ok(Err(1));
        }
    };
    let build_options = BuildOptions {
        source: input.path,
        agent: options.value("agent").map(str::to_string),
        out_dir: options.value("out-dir").map(PathBuf::from),
        force: options.flag("force"),
    };
    match driver::build_loaded(&build_options, input.loaded) {
        Ok(output) => {
            print_build_diagnostics(&output, err);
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
    let options = Options::parse(args, &["agent", "out-dir", "package"], &["force"])?;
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
            let _ = writeln!(err, "prio: the program failed: {}", printable(message));
            for entry in traceback {
                let function =
                    printable(entry.get("function").and_then(Json::as_str).unwrap_or("?"));
                let file = printable(entry.get("file").and_then(Json::as_str).unwrap_or(""));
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
            let _ = writeln!(
                err,
                "prio: the host refused to run the program: {}",
                printable(reason)
            );
        }
        Outcome::Crashed { detail } => {
            let _ = writeln!(err, "prio: {}", printable(detail));
            // What the program wrote to its standard error, line by line and
            // marked, so that none of it can pass for a message of the host.
            for line in report.stderr.trim_end().lines() {
                let _ = writeln!(err, "    | {}", printable(line));
            }
        }
        Outcome::ContractViolation { problems } => {
            let _ = writeln!(err, "prio: the program broke its contract:");
            for problem in problems {
                let _ = writeln!(err, "    {}", printable(problem));
            }
        }
    }
    for note in &report.notes {
        let _ = writeln!(err, "prio: note: {}", printable(note));
    }
}

/// GitHub access and the effect ledger of a run: `--github` and `--ledger`.
///
/// Without `--github gh` nothing is built here, and every `github.*` and
/// `effects.*` function fails with `host.unavailable`: a run reaches GitHub
/// only when the person starting it says so. With it, writes need somewhere
/// to be remembered, so the ledger is required.
/// The `agent` namespace of a run. Other subagents are reached only through
/// an adapter. Without `--agents` it is the disabled one: every `agent.*`
/// function fails with `agent.unavailable`. With `--agents <file>` a recorded
/// fixture answers, for tests and demonstrations. There is no adapter for a
/// live system yet.
fn agent_module(options: &Options) -> Result<Box<dyn Module>, String> {
    match options.value("agents") {
        None => Ok(Box::new(Agent::disabled())),
        Some(path) => {
            let fixture = FixtureAdapter::load(Path::new(path)).map_err(|e| printable(&e))?;
            Ok(Box::new(Agent::new(Box::new(fixture))))
        }
    }
}

fn github_module(options: &Options) -> Result<Option<Rc<RefCell<GitHub>>>, String> {
    let ledger = options.value("ledger");
    match options.value("github").unwrap_or("off") {
        "off" => match ledger {
            None => Ok(None),
            Some(_) => Err(
                "--ledger is the effect ledger of GitHub access; give it together with --github gh"
                    .to_string(),
            ),
        },
        "gh" => {
            let Some(path) = ledger else {
                return Err(
                    "--github gh needs --ledger <path>: every write is recorded there before it is sent"
                        .to_string(),
                );
            };
            let transport = GhCli::discover().ok_or(
                "--github gh needs the GitHub command-line program (gh), which was not found",
            )?;
            let ledger = FileLedger::open(path)
                .map_err(|error| format!("the ledger {}: {}", printable(path), error.message))?;
            Ok(Some(Rc::new(RefCell::new(GitHub::new(
                Box::new(transport),
                Box::new(ledger),
            )))))
        }
        other => Err(format!(
            "unknown --github '{}'; expected gh or off",
            printable(other)
        )),
    }
}

/// `prio run`: build if needed, then run under the host.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    run_cancellable(args, out, err, Arc::new(AtomicBool::new(false)))
}

/// [`run`], cancelled when `cancel` is set. The `prio` command sets it when
/// it receives an interrupt or a termination signal; the host then cancels
/// the run as `docs/spec/host-interface.md` says.
pub fn run_cancellable(
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    cancel: Arc<AtomicBool>,
) -> CommandResult {
    let options = Options::parse(
        args,
        &[
            "agent",
            "package",
            "out-dir",
            "input",
            "input-file",
            "grant",
            "isolation",
            "timeout",
            "out",
            "report",
            "github",
            "ledger",
            "config",
            "agents",
        ],
        &["force", "grant-requested", "quiet"],
    )?;
    // The host configuration is read before anything is built: a host that
    // is configured wrongly runs nothing.
    let config = match options.value("config") {
        Some(path) => HostConfig::load(Path::new(path)),
        None => HostConfig::load_default(),
    }
    .map_err(|problem| printable(&problem))?;
    // The document is read and checked once. What the configuration grants
    // is decided from this reading, the contract is this reading's, and the
    // build compiles exactly the bytes that were read.
    let ProgramInput {
        path: source,
        root,
        loaded,
    } = match program_input(&options, "run")? {
        Ok(input) => input,
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            return Ok(1);
        }
    };
    let agent = match driver::select(&loaded.checked, options.value("agent")) {
        Ok(agent) => agent,
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            return Ok(1);
        }
    };
    let (namespace, name) = (loaded.checked.namespace.clone(), agent.name.clone());
    let requested = agent.capabilities.clone();
    let inspection_dir = match options.value("out-dir") {
        Some(dir) => PathBuf::from(dir),
        None => driver::out_dir_for(&source, &loaded.checked, agent),
    };
    // The namespace and name are what the document says of itself, which
    // anybody can write: a grant of the configuration applies only to the
    // document it names, as it was read now.
    let linked_pin = loaded
        .package
        .as_ref()
        .filter(|package| !package.modules.is_empty())
        .map(|package| package.digest.clone());
    let (configured, withheld) = match config.standing_program(
        &namespace,
        &name,
        &source,
        &loaded.sha256,
        linked_pin.as_deref(),
    ) {
        Standing::Nothing => (None, None),
        Standing::Granted(grant) => (Some(grant.capabilities.clone()), None),
        Standing::Withheld(reason) => (None, Some(reason)),
    };
    // A program that a grant of the configuration reaches is built afresh,
    // where nobody else can change it, and run from there. A build found in
    // an output directory is only the word of whoever could write there that
    // it is this program.
    let private = if configured.is_some() {
        Some(driver::PrivateDir::create().map_err(|problem| printable(&problem))?)
    } else {
        None
    };
    let build_options = BuildOptions {
        source: source.clone(),
        agent: options.value("agent").map(str::to_string),
        out_dir: match &private {
            Some(private) => Some(private.path().to_path_buf()),
            None => options.value("out-dir").map(PathBuf::from),
        },
        force: private.is_some() || options.flag("force"),
    };
    let output_guard = match driver::lock_output(&build_options, &loaded) {
        Ok(guard) => guard,
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            return Ok(1);
        }
    };
    let output = match driver::build_locked(&build_options, loaded) {
        Ok(output) => {
            print_build_diagnostics(&output, err);
            output
        }
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            return Ok(1);
        }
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
    // The document as the host knows it: the file its path leads to. The
    // directories of its contract, and the roots of its index declarations,
    // are relative to the directory that holds it.
    let document = std::fs::canonicalize(&source).map_err(|e| {
        format!(
            "cannot resolve the document {}: {e}",
            printable(&source.display().to_string())
        )
    })?;
    let document_directory = document.parent().unwrap_or(Path::new("/")).to_path_buf();
    // A directory given on the command line is relative to where it was given.
    let working =
        std::env::current_dir().map_err(|e| format!("cannot tell the working directory: {e}"))?;
    let mut granted: Vec<String> = options
        .all("grant")
        .into_iter()
        .map(|capability| resolve_directory(capability, &working))
        .collect();
    // What the contract requests, as the document was read now, read as the
    // contract means it.
    if options.flag("grant-requested") {
        granted.extend(
            requested
                .iter()
                .map(|capability| resolve_directory(capability, &document_directory)),
        );
    }
    if let Some(capabilities) = &configured {
        granted.extend(capabilities.iter().cloned());
        if !capabilities.is_empty() {
            let _ = writeln!(
                err,
                "prio: granted by the host configuration: {}",
                printable(&capabilities.join(", "))
            );
        }
    }
    if let Some(reason) = &withheld {
        let _ = writeln!(
            err,
            "prio: note: the grants of the host configuration to {}/{} do not apply to this run: {}",
            printable(&namespace),
            printable(&name),
            printable(reason)
        );
    }
    let mut run_options = RunOptions {
        isolation,
        input,
        granted: Capabilities::parse(&granted),
        out_dir: options.value("out").map(PathBuf::from),
        cancel,
        document: Some(document),
        ..RunOptions::default()
    };
    if let Some(timeout) = options.value("timeout") {
        run_options.limits.wall_seconds = timeout
            .parse()
            .map_err(|_| "--timeout takes a number of seconds".to_string())?;
    }
    // The connection the index is kept in is the host's, not a program's.
    let mut modules: Vec<Box<dyn Module>> = vec![
        Box::new(Core { fixed_time: None }),
        Box::new(Db::new(config.program_connections())),
    ];
    let github = github_module(&options)?;
    if let Some(connection) = config.index_connection() {
        let mut index = Index::new(connection.clone());
        if let Some(github) = &github {
            index = index.with_github(Rc::clone(github));
        }
        modules.push(Box::new(index));
    }
    if let Some(github) = github {
        modules.push(Box::new(github));
    }
    if let Some(git) = config.git.clone() {
        modules.push(Box::new(
            GitObservation::new(git.checkouts, git.program, git.runtime_files)
                .with_content(git.content),
        ));
    }
    modules.push(agent_module(&options)?);
    let mut host = Host::new(modules);
    if configured.is_some()
        && let Some(pin) = linked_pin
    {
        let snapshot = read_program(root.as_deref(), &source, false).map_err(|why| why.render())?;
        if snapshot.package.as_ref().map(|package| &package.digest) != Some(&pin)
            || !matches!(
                config.standing_program(&namespace, &name, &source, &snapshot.sha256, Some(&pin)),
                Standing::Granted(_)
            )
        {
            return Err("the linked program changed after standing grants were evaluated".into());
        }
    }
    let report = host.run(&output.executable, &output.manifest, &run_options, out);
    drop(output_guard);
    print_outcome(&report, err);
    // A private build is copied where the person running asked for the
    // artifacts, to be looked at; it was run from where it was made, and the
    // directory it was made in goes.
    if let Some(private) = private {
        if let Err(problem) = driver::publish(&output, &inspection_dir) {
            let _ = writeln!(
                err,
                "prio: note: the artifacts of the run were not copied to {}: {}",
                printable(&inspection_dir.display().to_string()),
                printable(&problem)
            );
        }
        drop(private);
    }
    if let Some(path) = options.value("report") {
        let text = serde_json::to_string_pretty(&report_json(&report)).unwrap_or_default();
        std::fs::write(path, format!("{text}\n"))
            .map_err(|e| format!("cannot write {path}: {e}"))?;
    }
    Ok(report.exit_code())
}

/// `prio fmt`: rewrite documents in canonical form. Nothing is executed.
pub fn fmt(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &[], &["check"])?;
    if options.positional.is_empty() {
        return Err("'fmt' needs at least one document".to_string());
    }
    let check_only = options.flag("check");
    let mut differs = false;
    let mut failed = false;
    for name in &options.positional {
        let path = Path::new(name);
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read {name}: {e}"))?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let file = match prio_lang::SourceFile::load(&file_name, &bytes) {
            Ok(file) => file,
            Err(error) => {
                let _ = writeln!(err, "{name}: {error}");
                failed = true;
                continue;
            }
        };
        // Formatting needs syntax and a version the reader understands.
        // Other semantic checks belong to `prio check`.
        let (document, mut diagnostics) = prio_lang::doc::parse_document(&file);
        if diagnostics.is_empty()
            && let Err(diagnostic) = document.language_version()
        {
            diagnostics.push(diagnostic);
        }
        if !diagnostics.is_empty() {
            print_diagnostics(&diagnostics, &file, err);
            let _ = writeln!(err, "{name}: not formatted");
            failed = true;
            continue;
        }
        let formatted = prio_lang::fmt::format_document(&file, &document);
        if formatted.as_bytes() == bytes.as_slice() {
            continue;
        }
        differs = true;
        if check_only {
            let _ = writeln!(out, "{name}: not in canonical form");
        } else {
            std::fs::write(path, &formatted).map_err(|e| format!("cannot write {name}: {e}"))?;
            let _ = writeln!(out, "{name}: formatted");
        }
    }
    Ok(if failed || (check_only && differs) {
        1
    } else {
        0
    })
}

/// `prio inspect`: show what a document declares. Nothing is executed.
pub fn inspect(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &[], &["json"])?;
    let source = options.one_file("inspect")?;
    match driver::inspect(&source) {
        Ok((file, checked, warnings)) => {
            print_diagnostics(&warnings, &file, err);
            let description = prio_lang::inspect::describe(&file, &checked);
            if options.flag("json") {
                let _ = out.write_all(description.to_json_pretty().as_bytes());
            } else {
                let _ = out.write_all(prio_lang::inspect::render(&description).as_bytes());
            }
            Ok(0)
        }
        Err(error) => {
            let _ = write!(err, "{}", error.render());
            Ok(1)
        }
    }
}

/// Directories that hold derived or foreign files, not documents to list.
const SKIPPED_DIRECTORIES: [&str; 4] = [".git", "target", "prio-out", "node_modules"];

fn collect_documents(path: &Path, found: &mut Vec<PathBuf>, problems: &mut Vec<String>) {
    if path.is_dir() {
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) => {
                problems.push(format!("{}: cannot be listed: {e}", path.display()));
                return;
            }
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        children.sort();
        for child in children {
            let name = child
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if child.is_dir() {
                // Symbolic links to directories are not followed: a listing
                // must not wander out of the tree it was given.
                let is_link = std::fs::symlink_metadata(&child)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(true);
                if !is_link && !SKIPPED_DIRECTORIES.contains(&name.as_str()) {
                    collect_documents(&child, found, problems);
                }
            } else if name.ends_with(".prio") {
                found.push(child);
            }
        }
    } else if path.is_file() {
        found.push(path.to_path_buf());
    } else {
        problems.push(format!("{}: no such file or directory", path.display()));
    }
}

/// `prio agents`: the subagent contracts declared in documents. Discovery
/// reads and checks documents; it executes nothing and grants nothing.
pub fn agents(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> CommandResult {
    let options = Options::parse(args, &[], &["json"])?;
    if options.positional.is_empty() {
        return Err("'agents' needs at least one file or directory".to_string());
    }
    let mut documents = Vec::new();
    let mut problems = Vec::new();
    for name in &options.positional {
        collect_documents(Path::new(name), &mut documents, &mut problems);
    }
    let mut contracts = Vec::new();
    for path in &documents {
        match driver::load(path) {
            Ok((_, checked, _)) => {
                for agent in &checked.subagents {
                    let mut contract: Json =
                        serde_json::from_str(&agent.to_data(&checked.namespace).to_json())
                            .unwrap_or(Json::Null);
                    if let Some(object) = contract.as_object_mut() {
                        object.insert(
                            "document".to_string(),
                            Json::String(path.display().to_string()),
                        );
                    }
                    contracts.push(contract);
                }
            }
            // A document that does not check declares nothing usable. It is
            // reported, never listed with whatever could be salvaged.
            Err(_) => problems.push(format!(
                "{}: has errors; run 'prio check' on it",
                path.display()
            )),
        }
    }
    if options.flag("json") {
        let listing =
            json!({ "subagents": contracts, "documents": documents.len(), "problems": problems });
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&listing).unwrap_or_default()
        );
    } else {
        for contract in &contracts {
            // What a contract says is the document's text, not the tool's: it
            // is shown with control characters made visible, one line each.
            let raw = |key: &str| contract.get(key).and_then(Json::as_str).unwrap_or("");
            let text = |key: &str| printable(raw(key));
            let requests: Vec<String> = contract
                .get("capabilities")
                .and_then(Json::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Json::as_str)
                        .map(printable)
                        .collect()
                })
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "{}/{} {}\n    {}\n    document: {}\n    requests: {}",
                text("namespace"),
                text("name"),
                text("version"),
                printable(raw("purpose").lines().next().unwrap_or("")),
                text("document"),
                if requests.is_empty() {
                    "nothing".to_string()
                } else {
                    requests.join(", ")
                }
            );
        }
        let _ = writeln!(
            out,
            "{} subagents in {} documents",
            contracts.len(),
            documents.len()
        );
        for problem in &problems {
            // A problem names a file found on disk; its name is data too.
            let _ = writeln!(err, "prio: {}", printable(problem));
        }
    }
    Ok(if problems.is_empty() { 0 } else { 1 })
}
