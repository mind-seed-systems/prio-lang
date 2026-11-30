//! The `prio` command.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use prio_cli::commands;

const USAGE: &str = "\
prio — the Prio language toolchain

Usage: prio <command> [options]

Documents (nothing is executed):
  check <file>...            Parse and check documents
  fmt [--check] <file>...    Rewrite documents in canonical form
  inspect <file> [--json]    Show what a document declares
  agents <path>...           List the subagent contracts found in documents

Programs:
  build <file>               Compile a subagent to Rust, assembly and a native executable
  run <file>                 Build if needed, then run under the host

Common options:
  --agent <name>             The subagent to build or run, when a document has several
  --out-dir <dir>            Where build artifacts go (default: prio-out/<name> beside the source)

Options of run:
  --input <json>             The input value (default: null)
  --input-file <path>        Read the input value from a JSON file
  --grant <capability>       Grant a capability to the run (repeatable)
  --grant-requested          Grant every capability the contract requests
  --config <path>            The host configuration: database connections and standing grants
                             (default: $XDG_CONFIG_HOME/prio/host.toml, if it exists)
  --isolation <bwrap|none>   How the program is confined (default: bwrap)
  --timeout <seconds>        Wall-clock limit
  --out <dir>                Directory for documents the program writes
  --report <path>            Write the run report as JSON
  --github <gh|off>          How the run reaches GitHub (default: off, it does not)
  --ledger <path>            The effect ledger; required with --github gh
  --agents <path>            A recorded fixture that answers agent.* (default: none is reachable)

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
        "check" => commands::check(&paths(&args), &mut out, &mut err),
        "fmt" => commands::fmt(&args, &mut out, &mut err),
        "inspect" => commands::inspect(&args, &mut out, &mut err),
        "agents" => commands::agents(&args, &mut out, &mut err),
        "build" => commands::build(&args, &mut out, &mut err),
        "run" => commands::run(&args, &mut out, &mut err),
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

fn paths(args: &[String]) -> Vec<PathBuf> {
    args.iter().map(PathBuf::from).collect()
}
