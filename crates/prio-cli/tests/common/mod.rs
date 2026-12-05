//! Shared helpers of the integration tests.

#![allow(dead_code)]

use prio_cli::driver::{BuildOptions, BuildOutput, build};
use prio_host::modules::Module;
use prio_host::modules::core::Core;
use prio_host::{Capabilities, Host, Isolation, Report, RunOptions};
use serde_json::Value as Json;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The workspace root.
pub fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root")
}

pub fn git(checkout: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(checkout)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub fn git_host_config(checkout: &Path) -> String {
    let program = prio_host::sandbox::find_program("git")
        .unwrap()
        .canonicalize()
        .unwrap();
    let output = Command::new("ldd").arg(&program).output().unwrap();
    let libraries = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.split_ascii_whitespace()
                .find(|word| word.starts_with('/'))
                .map(PathBuf::from)
        })
        .collect::<Vec<_>>();
    let git_dir = checkout.join(".git");
    format!(
        "[git]\nprogram = {program:?}\nruntime_files = {libraries:?}\n\
         [git.checkouts.fixture]\npath = {checkout:?}\ngit_dir = {git_dir:?}\ncommon_dir = {git_dir:?}\n"
    )
}

/// A scratch directory under `target/`, emptied on first use per process.
pub fn scratch(name: &str) -> PathBuf {
    let root = std::env::var_os("PRIO_TEST_SCRATCH")
        .map_or_else(|| workspace().join("target/prio-tests"), PathBuf::from);
    assert!(
        root.is_absolute(),
        "PRIO_TEST_SCRATCH must be an absolute path"
    );
    let dir = root.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// The isolation tests run programs under. `PRIO_TEST_ISOLATION=none` turns
/// the sandbox off for environments that cannot provide one; that is an
/// explicit choice, never a fallback.
pub fn isolation() -> Isolation {
    match std::env::var("PRIO_TEST_ISOLATION").as_deref() {
        Ok("none") => Isolation::None,
        _ => Isolation::Bwrap,
    }
}

pub fn build_file(source: &Path, out_dir: &Path) -> Result<BuildOutput, String> {
    build(&BuildOptions {
        source: source.to_path_buf(),
        agent: None,
        out_dir: Some(out_dir.to_path_buf()),
        force: false,
    })
    .map_err(|error| error.render())
}

/// Runs a built program with the core host modules. Returns the report and
/// what the program printed.
pub fn run_built(output: &BuildOutput, input: Json, granted: &[&str]) -> (Report, String) {
    run_built_in(output, input, granted, None)
}

/// [`run_built`], with a directory for the documents the program writes.
pub fn run_built_in(
    output: &BuildOutput,
    input: Json,
    granted: &[&str],
    out_dir: Option<&Path>,
) -> (Report, String) {
    run_built_with(output, input, granted, out_dir, Vec::new())
}

/// [`run_built_in`], with further host modules besides the core ones.
pub fn run_built_with(
    output: &BuildOutput,
    input: Json,
    granted: &[&str],
    out_dir: Option<&Path>,
    further: Vec<Box<dyn Module>>,
) -> (Report, String) {
    let mut modules: Vec<Box<dyn Module>> = vec![Box::new(Core {
        fixed_time: Some(1_796_004_245),
    })];
    modules.extend(further);
    let mut host = Host::new(modules);
    let options = RunOptions {
        isolation: isolation(),
        input,
        granted: Capabilities::parse(granted),
        use_cgroup: false,
        out_dir: out_dir.map(Path::to_path_buf),
        ..RunOptions::default()
    };
    let mut printed = Vec::new();
    let report = host.run(&output.executable, &output.manifest, &options, &mut printed);
    (report, String::from_utf8_lossy(&printed).into_owned())
}

/// Runs a built program with the core host modules and the ones given, after
/// `adjust` has had its say about the run.
pub fn run_built_adjusted(
    output: &BuildOutput,
    input: Json,
    granted: &[&str],
    modules: Vec<Box<dyn Module>>,
    adjust: impl FnOnce(&mut RunOptions),
) -> (Report, String) {
    let mut all: Vec<Box<dyn Module>> = vec![Box::new(Core {
        fixed_time: Some(1_796_004_245),
    })];
    all.extend(modules);
    let mut host = Host::new(all);
    let mut options = RunOptions {
        isolation: isolation(),
        input,
        granted: Capabilities::parse(granted),
        use_cgroup: false,
        ..RunOptions::default()
    };
    adjust(&mut options);
    let mut printed = Vec::new();
    let report = host.run(&output.executable, &output.manifest, &options, &mut printed);
    (report, String::from_utf8_lossy(&printed).into_owned())
}

/// Writes a document into a scratch directory and returns its path.
pub fn write_document(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).expect("a test document");
    path
}

/// A minimal program around a body of script code. The entry point is
/// `main(input)`.
pub fn program(code: &str) -> String {
    format!(
        "# Test\n\nprio: 0.0.1\nnamespace: test.program\n\n## subagent test\nversion: 0.1.0\npurpose: A test program\nentry: main\n\n## script main\n```lua\n{code}\n```\n"
    )
}
