//! Development automation: `cargo xtask <command>`.

mod agent;
mod leak;
mod licenses;
mod unicode;

use std::process::ExitCode;

const USAGE: &str = "\
cargo xtask <command>

  leak-check [--all | --range <revisions>] [--deny-file <path>]
        Scan what Git stores and would send for private material.
        By default: the commits on HEAD that origin/main does not have, and
        the staged index. $PRIO_LEAK_DENY names a deny-list file as well.

  licenses [--check]
        Write docs/dependencies.md from the lockfile; with --check, fail if
        the file is out of date.

  unicode [--check] [--ucd <directory>]
        Derive the table of characters that are not shown as themselves from
        the Unicode Character Database in $PRIO_UCD_DIR; with --check, fail
        if the table in the source tree differs.
";

/// Every command: the short ones above, then `agent` and its own.
fn usage() -> String {
    format!("{USAGE}\n{}", agent::USAGE)
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprint!("{}", usage());
        return ExitCode::from(2);
    }
    let command = args.remove(0);
    let result = match command.as_str() {
        "agent" => agent::run(&args),
        "leak-check" => leak::run(&args),
        "licenses" => licenses::run(&args),
        "unicode" => unicode::run(&args),
        "help" | "--help" | "-h" => {
            print!("{}", usage());
            Ok(0)
        }
        other => Err(format!("unknown command '{other}'\n\n{}", usage())),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::from(2)
        }
    }
}

/// The root of the repository this tool was built in.
pub fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}
