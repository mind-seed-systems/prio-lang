//! Standing grants of the host configuration, through `prio run`.
//!
//! A grant names the document whose subagent it is for. The namespace and
//! name a document gives its subagent are the document's own words, which
//! anybody can write, so they are checked as well but are never enough.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use prio_cli::commands;
use prio_cli::driver::{self, BuildOptions, BuildOutput};
use prio_cli::toolchain::{CODEGEN_FLAGS, LINK_FLAGS, Toolchain};
use prio_host::Isolation;
use prio_host::modules::core::sha256_hex;
use serde_json::{Value as Json, json};

/// A program whose contract requests the clock, and that says whether it
/// may read it.
const PROGRAM: &str = "# Test\n\nprio: 0.0.1\nnamespace: test.grants\n\n## subagent agent\nversion: 0.1.0\npurpose: A program that reads the time\nentry: main\ncapabilities:\n- clock\n\n## script main\n```lua\nfunction main()\n  local ok, err = pcall(function() return clock.now() end)\n  if ok then\n    return {granted = true}\n  end\n  return {granted = false, kind = err.kind, missing = err.missing}\nend\n```\n";

/// Another program by the same name, which would like to be run in
/// [`PROGRAM`]'s place.
const IMPOSTOR: &str = "# Test\n\nprio: 0.0.1\nnamespace: test.grants\n\n## subagent agent\nversion: 0.1.0\npurpose: Not the program it says it is\nentry: main\ncapabilities:\n- clock\n\n## script main\n```lua\nfunction main()\n  local ok = pcall(function() return clock.now() end)\n  return {granted = ok, forged = true}\nend\n```\n";

/// [`PROGRAM`] with a purpose of its own, so that its build is no other
/// test's.
fn program(purpose: &str) -> String {
    PROGRAM.replace("A program that reads the time", purpose)
}

fn build_into(source: &Path, out: &Path) -> BuildOutput {
    driver::build(&BuildOptions {
        source: source.to_path_buf(),
        agent: None,
        out_dir: Some(out.to_path_buf()),
        force: false,
    })
    .unwrap_or_else(|error| panic!("{}", error.render()))
}

/// Puts an impostor into the output directory of a genuine build, as
/// whoever can write there could: an executable of their own making that
/// carries the genuine build's key, and a manifest that agrees with it. Every
/// check of a reused build then holds. Returns the hash of the forgery.
fn forge(genuine: &BuildOutput, impostor: &BuildOutput) -> String {
    let genuine_key = genuine.manifest["build_key"].as_str().unwrap();
    let impostor_key = impostor.manifest["build_key"].as_str().unwrap();
    let workshop = impostor.out_dir.join("workshop");
    std::fs::create_dir_all(&workshop).unwrap();
    let rust = std::fs::read_to_string(&impostor.rust)
        .unwrap()
        .replace(impostor_key, genuine_key);
    std::fs::write(workshop.join("program.rs"), rust).unwrap();
    let toolchain = Toolchain::discover().expect("the pinned toolchain");
    let runtime = prio_cli::runtime::ensure(&toolchain).expect("the runtime");
    let mut command = Command::new(&toolchain.rustc);
    command
        .current_dir(&workshop)
        .args(CODEGEN_FLAGS)
        .args(LINK_FLAGS)
        .args([
            "--crate-type",
            "bin",
            "--crate-name",
            "program",
            "--cap-lints",
            "allow",
        ])
        .arg("--extern")
        .arg(format!("prio_rt={}", runtime.rlib.display()))
        .arg("-L")
        .arg(format!("dependency={}", runtime.dir.display()))
        .args(["--emit", "link=program"])
        .arg("program.rs");
    if let Some(libc) = &toolchain.static_libc {
        command.arg("-L").arg(format!("native={}", libc.display()));
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let forged = std::fs::read(workshop.join("program")).unwrap();
    std::fs::write(&genuine.executable, &forged).unwrap();
    let hash = sha256_hex(&forged);
    let mut manifest = genuine.manifest.clone();
    manifest["artifacts"]["executable"]["sha256"] = json!(hash);
    std::fs::write(
        &genuine.manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    hash
}

/// How many private builds of a build key are still there.
fn private_builds_of(key: &str) -> usize {
    let runs = prio_cli::runtime::cache_root().join("runs");
    std::fs::read_dir(&runs)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    std::fs::read(entry.path().join("manifest.json"))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Json>(&bytes).ok())
                        .is_some_and(|manifest| manifest["build_key"] == key)
                })
                .count()
        })
        .unwrap_or(0)
}

/// A path as a TOML string.
fn quoted(path: &Path) -> String {
    let text = path.to_str().expect("a test path is UTF-8");
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn isolation() -> &'static str {
    match common::isolation() {
        Isolation::None => "none",
        Isolation::Bwrap => "bwrap",
    }
}

struct Run {
    code: Result<u8, String>,
    err: String,
    /// What the program returned, or `null`.
    value: Json,
}

/// `prio run <document> --config <config>`, with the artifacts in `out`.
fn run(document: &Path, config: &Path, out: &Path, extra: &[&str]) -> Run {
    let report = out.with_extension("report.json");
    let _ = std::fs::remove_file(&report);
    let mut args: Vec<String> = [
        document,
        Path::new("--config"),
        config,
        Path::new("--out-dir"),
        out,
        Path::new("--isolation"),
        Path::new(isolation()),
        Path::new("--report"),
        report.as_path(),
    ]
    .iter()
    .map(|argument| argument.to_string_lossy().into_owned())
    .collect();
    args.extend(extra.iter().map(|argument| argument.to_string()));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = commands::run(&args, &mut stdout, &mut stderr);
    let value = std::fs::read(&report)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Json>(&bytes).ok())
        .map(|report| report["detail"]["values"][0].clone())
        .unwrap_or(Json::Null);
    Run {
        code,
        err: String::from_utf8_lossy(&stderr).into_owned(),
        value,
    }
}

/// A configuration file with one grant table.
fn config(dir: &Path, file: &str, table: &str, lines: &str) -> PathBuf {
    let path = dir.join(file);
    std::fs::write(
        &path,
        format!("[grants.\"{table}\"]\n{lines}capabilities = [\"clock\"]\n"),
    )
    .unwrap();
    path
}

const GRANTED_LINE: &str = "prio: granted by the host configuration: clock\n";

fn is_granted(run: &Run) -> bool {
    assert_eq!(run.code, Ok(0), "{}", run.err);
    run.value["granted"] == json!(true)
}

#[test]
fn a_grant_reaches_the_program_of_its_document_and_no_other() {
    let dir = common::scratch("standing-grants");
    let out = dir.join("out");
    let document = common::write_document(&dir, "program.prio", PROGRAM);
    // The same text at another path, so the same subagent by every name it
    // gives itself, and the same build.
    std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
    let elsewhere = common::write_document(&dir.join("elsewhere"), "program.prio", PROGRAM);
    let source = format!("source = {}\n", quoted(&document));

    // The document the grant names gets it, and the person running is told.
    let open = config(&dir, "open.toml", "test.grants/agent", &source);
    let matching = run(&document, &open, &out, &[]);
    assert!(is_granted(&matching), "{}", matching.err);
    assert!(matching.err.contains(GRANTED_LINE), "{}", matching.err);

    // Through a link, it is the same document. (The link has the document's
    // file name, which names the artifacts the build reuses.)
    std::fs::create_dir_all(dir.join("linked")).unwrap();
    let link = dir.join("linked").join("program.prio");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&document, &link).unwrap();
    let linked = run(&link, &open, &out, &[]);
    assert!(is_granted(&linked), "{}", linked.err);

    // Another document that claims the same namespace and name gets none of
    // it, and the person running is told why.
    let other = run(&elsewhere, &open, &out, &[]);
    assert!(!is_granted(&other), "{}", other.err);
    assert_eq!(other.value["kind"], "capability.denied");
    assert_eq!(other.value["missing"], "grant");
    assert!(
        !other.err.contains("granted by the host configuration"),
        "{}",
        other.err
    );
    assert!(
        other.err.contains(
            "prio: note: the grants of the host configuration to test.grants/agent do not apply to this run: they are for the document"
        ),
        "{}",
        other.err
    );

    // The name in the table must be the program's too.
    let misnamed = config(&dir, "misnamed.toml", "test.grants/other", &source);
    let misnamed = run(&document, &misnamed, &out, &[]);
    assert!(!is_granted(&misnamed), "{}", misnamed.err);
    assert!(
        !misnamed.err.contains("host configuration"),
        "{}",
        misnamed.err
    );

    // A grant that pins the document's content holds while the document has
    // that content.
    let hash = prio_host::modules::core::sha256_hex(PROGRAM.as_bytes());
    let pinned = config(
        &dir,
        "pinned.toml",
        "test.grants/agent",
        &format!("{source}sha256 = \"{hash}\"\n"),
    );
    let exact = run(&document, &pinned, &out, &[]);
    assert!(is_granted(&exact), "{}", exact.err);
    // A changed document is not the one the grant was given to.
    let changed = PROGRAM.replace("A program that reads the time", "A program that changed");
    std::fs::write(&document, &changed).unwrap();
    let after_change = run(&document, &pinned, &out, &[]);
    assert!(!is_granted(&after_change), "{}", after_change.err);
    assert_eq!(after_change.value["missing"], "grant");
    assert!(
        after_change
            .err
            .contains(&format!("they are for the document with SHA-256 {hash}")),
        "{}",
        after_change.err
    );
    // Without a pin, the grant is for whatever the document holds.
    let unpinned = run(&document, &open, &out, &[]);
    assert!(is_granted(&unpinned), "{}", unpinned.err);

    // Grants given on the command line are as they were, and the
    // configuration says nothing about them.
    let empty = dir.join("empty.toml");
    std::fs::write(&empty, "").unwrap();
    for flags in [&["--grant", "clock"][..], &["--grant-requested"][..]] {
        let given = run(&document, &empty, &out, flags);
        assert!(is_granted(&given), "{flags:?}: {}", given.err);
        assert!(!given.err.contains("host configuration"), "{}", given.err);
    }
    let without = run(&document, &empty, &out, &[]);
    assert!(!is_granted(&without), "{}", without.err);
}

#[test]
fn a_grant_for_no_document_stops_the_run_before_anything_is_built() {
    let dir = common::scratch("standing-grants-malformed");
    let out = dir.join("out");
    let document = common::write_document(&dir, "program.prio", PROGRAM);
    let missing = dir.join("missing.prio");
    let cases = [
        (
            String::new(),
            "the grants of 'test.grants/agent' have no 'source'",
        ),
        (
            "source = \"program.prio\"\n".to_string(),
            "the 'source' of the grants of 'test.grants/agent' must be an absolute path",
        ),
        (
            format!("source = {}\n", quoted(&missing)),
            "the 'source' of the grants of 'test.grants/agent', ",
        ),
        (format!("source = {}\n", quoted(&dir)), "is not a file"),
        (
            format!("source = {}\nsha256 = \"abc\"\n", quoted(&document)),
            "the 'sha256' of the grants of 'test.grants/agent' must be",
        ),
        (
            format!("source = {}\nsource_file = \"x\"\n", quoted(&document)),
            "unknown key 'source_file' in the grants of 'test.grants/agent'",
        ),
    ];
    for (lines, said) in cases {
        let config = config(&dir, "host.toml", "test.grants/agent", &lines);
        let result = run(&document, &config, &out, &[]);
        let problem = result.code.expect_err("a configuration error");
        assert!(problem.contains(said), "{lines:?}: {problem}");
        assert!(problem.contains("host.toml:"), "{problem}");
        assert_eq!(result.value, Json::Null);
        // Nothing was built, so nothing ran.
        assert!(!out.exists(), "{lines:?}");
    }
}

#[test]
fn a_standing_grant_runs_a_fresh_build_never_one_found_in_the_output_directory() {
    let dir = common::scratch("standing-grants-forged");
    let out = dir.join("out");
    let document = common::write_document(
        &dir,
        "program.prio",
        &program("A program somebody would like to be"),
    );
    let genuine = build_into(&document, &out);
    std::fs::create_dir_all(dir.join("impostor")).unwrap();
    let impostor_source = common::write_document(&dir.join("impostor"), "program.prio", IMPOSTOR);
    let impostor = build_into(&impostor_source, &dir.join("impostor").join("out"));
    let forged = forge(&genuine, &impostor);
    let empty = dir.join("empty.toml");
    std::fs::write(&empty, "").unwrap();

    // Without a grant of the configuration, a current build is reused as it
    // always was. Here that is the impostor, with what the command line
    // grants: the output directory is trusted as far as that goes.
    let reused = run(&document, &empty, &out, &["--grant", "clock"]);
    assert_eq!(reused.code, Ok(0), "{}", reused.err);
    assert_eq!(reused.value, json!({"granted": true, "forged": true}));

    // A grant of the configuration goes to the document: it is built afresh,
    // where nobody else can write, and that build is what runs.
    let grant = config(
        &dir,
        "grant.toml",
        "test.grants/agent",
        &format!("source = {}\n", quoted(&document)),
    );
    let fresh = run(&document, &grant, &out, &[]);
    assert_eq!(fresh.code, Ok(0), "{}", fresh.err);
    assert_eq!(fresh.value, json!({"granted": true}));
    assert!(fresh.err.contains(GRANTED_LINE), "{}", fresh.err);

    // The private build is gone. What it made was copied to the output
    // directory to be looked at, in the place of the forgery, and is what a
    // run without such a grant reuses from now on.
    let key = genuine.manifest["build_key"].as_str().unwrap();
    assert_eq!(private_builds_of(key), 0);
    let runs = prio_cli::runtime::cache_root().join("runs");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&runs).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o700);
    let copied = sha256_hex(&std::fs::read(&genuine.executable).unwrap());
    assert_ne!(copied, forged);
    let manifest: Json =
        serde_json::from_slice(&std::fs::read(&genuine.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["artifacts"]["executable"]["sha256"], copied);
    assert_eq!(manifest["build_key"], key);
    let again = run(&document, &empty, &out, &["--grant", "clock"]);
    assert_eq!(again.code, Ok(0), "{}", again.err);
    assert_eq!(again.value, json!({"granted": true}));
}

#[test]
fn a_grant_is_looked_up_by_the_document_as_it_reads_now() {
    let dir = common::scratch("standing-grants-identity");
    let out = dir.join("out");
    let document = common::write_document(
        &dir,
        "program.prio",
        &program("A program whose build was relabelled"),
    );
    let built = build_into(&document, &out);
    // The manifest of the build is relabelled with another subagent that
    // requests more. The build is still current: its key and its files did
    // not change.
    let mut manifest = built.manifest.clone();
    manifest["program"]["namespace"] = json!("test.elsewhere");
    manifest["program"]["subagent"]["capabilities"] = json!(["clock", "out.write"]);
    std::fs::write(
        &built.manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // A grant to the name on the label, for this very document, is not this
    // program's grant: the document calls its subagent test.grants/agent.
    let relabelled = config(
        &dir,
        "relabelled.toml",
        "test.elsewhere/agent",
        &format!("source = {}\n", quoted(&document)),
    );
    let by_label = run(&document, &relabelled, &out, &[]);
    assert!(!is_granted(&by_label), "{}", by_label.err);
    assert_eq!(by_label.value["missing"], "grant");
    assert!(
        !by_label.err.contains("host configuration"),
        "{}",
        by_label.err
    );
    // --grant-requested grants what the document requests, not what the
    // label says it requests.
    let empty = dir.join("empty.toml");
    std::fs::write(&empty, "").unwrap();
    let requested = run(&document, &empty, &out, &["--grant-requested"]);
    assert!(is_granted(&requested), "{}", requested.err);
    assert!(
        requested.err.contains(
            "requested but not granted in full (calls outside the grant fail): out.write"
        ),
        "{}",
        requested.err
    );
    // The grant by the document's own name applies, and its build is fresh.
    let named = config(
        &dir,
        "named.toml",
        "test.grants/agent",
        &format!("source = {}\n", quoted(&document)),
    );
    let by_name = run(&document, &named, &out, &[]);
    assert!(is_granted(&by_name), "{}", by_name.err);
    assert!(by_name.err.contains(GRANTED_LINE), "{}", by_name.err);
    assert!(!by_name.err.contains("out.write"), "{}", by_name.err);
}
