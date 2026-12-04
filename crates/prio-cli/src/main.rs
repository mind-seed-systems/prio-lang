//! The `prio` command.

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_cli::commands;

const USAGE: &str = "\
prio — the Prio language toolchain

Usage: prio <command> [options]

Documents (nothing is executed):
  check <file>...            Parse and check documents
  lock --package <dir>       Verify and pin a local package graph
  fmt [--check] <file>...    Rewrite documents in canonical form
  inspect <file> [--json]    Show what a document declares
  agents [--json] <path>...  List the subagent contracts found in documents

Programs:
  build <file>               Compile a subagent to Rust, assembly and a native executable
  run <file>                 Build if needed, then run under the host

Common options:
  --package <dir>            Use the exact local package root for check, build or run
  --agent <name>             The subagent to build or run, when a document has several
  --out-dir <dir>            Where build artifacts go (default: prio-out/<name> beside the source)
  --force                    Rebuild even if the artifacts are current

Options of run:
  --input <json>             The input value (default: null)
  --input-file <path>        Read the input value from a JSON file
  --grant <capability>       Grant a capability to the run (repeatable)
  --grant-requested          Grant every capability the contract requests
  --config <path>            The host configuration: databases, index and standing grants
                             (default: prio/host.toml under XDG_CONFIG_HOME or ~/.config)
  --isolation <bwrap|none>   How the program is confined (default: bwrap)
  --timeout <seconds>        Wall-clock limit
  --out <dir>                Directory for documents the program writes
  --report <path>            Write the run report as JSON
  --github <gh|off>          How the run reaches GitHub (default: off, it does not)
  --ledger <path>            The effect ledger; required with --github gh
  --agents <path>            A recorded fixture that answers agent.* (default: none is reachable)

  catalogue-publish <definition>  Publish one operator-bound catalogue source
  index-worker <document>    Reconcile a configured durable source
  index-admin <operation>    Maintain an Index under an operator role

  version                    Print version information
  help                       Print this text
";

fn main() -> ExitCode {
    // Documents may be written by anyone; give the frontend room to reject
    // deep nesting instead of overflowing the stack.
    prio_lang::with_deep_stack(real_main)
}

fn real_main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    let command = args.remove(0);
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let result = match command.as_str() {
        "help" | "--help" | "-h" => {
            let _ = out.write_all(USAGE.as_bytes());
            Ok(0)
        }
        "version" | "--version" | "-V" => commands::version(&mut out),
        "check" => commands::check_cli(&args, &mut out, &mut err),
        "lock" => commands::lock(&args, &mut out, &mut err),
        "fmt" => commands::fmt(&args, &mut out, &mut err),
        "inspect" => commands::inspect(&args, &mut out, &mut err),
        "agents" => commands::agents(&args, &mut out, &mut err),
        "build" => commands::build(&args, &mut out, &mut err),
        "catalogue-publish" => match cancel_on_signals() {
            Ok(cancel) => prio_cli::catalogue_publisher::run(&args, &mut out, cancel),
            Err(message) => Err(message),
        },
        "index-worker" => match cancel_on_signals() {
            Ok(cancel) => prio_cli::index_worker::run(&args, &mut out, cancel),
            Err(message) => Err(message),
        },
        "index-admin" => match cancel_on_signals() {
            Ok(cancel) => prio_cli::index_admin::run(&args, &mut out, cancel),
            Err(message) => Err(message),
        },
        "run" => match cancel_on_signals() {
            Ok(cancel) => commands::run_cancellable(&args, &mut out, &mut err, cancel),
            Err(message) => Err(message),
        },
        other => {
            let _ = writeln!(err, "prio: unknown command '{other}'\n");
            let _ = err.write_all(USAGE.as_bytes());
            Ok(2)
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            let _ = writeln!(err, "prio: {message}");
            ExitCode::from(2)
        }
    }
}

/// The cancellation of a run. An interrupt (SIGINT) or a termination signal
/// (SIGTERM) sets it, and the host cancels the run as its specification says:
/// the program's next call is answered with the cancellation, and a program
/// that makes none is stopped after a grace period. Without this the signal
/// would end `prio` where it stood.
fn cancel_on_signals() -> Result<Arc<AtomicBool>, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&cancel))
            .map_err(|e| format!("cannot take over the signals that cancel a run: {e}"))?;
    }
    Ok(cancel)
}
