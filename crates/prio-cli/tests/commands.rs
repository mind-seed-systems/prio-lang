//! The document commands: `fmt`, `inspect` and `agents`. None of them
//! executes anything.

mod common;

use std::path::{Path, PathBuf};

use prio_cli::commands;
use prio_lang::SourceFile;
use serde_json::Value as Json;

fn run(
    command: fn(
        &[String],
        &mut dyn std::io::Write,
        &mut dyn std::io::Write,
    ) -> commands::CommandResult,
    args: &[&str],
) -> (u8, String, String) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = command(&args, &mut out, &mut err)
        .unwrap_or_else(|message| panic!("usage error: {message}"));
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

fn repository_documents() -> Vec<PathBuf> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
        {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "prio") {
                found.push(path);
            }
        }
    }
    let root = common::workspace();
    let mut found = Vec::new();
    walk(&root.join("examples"), &mut found);
    walk(&root.join("tests"), &mut found);
    // The diagnostics cases are documents that are wrong on purpose.
    let wrong = root.join("tests").join("diagnostics");
    found.retain(|path| !path.starts_with(&wrong));
    found.sort();
    found
}

#[test]
fn every_document_in_the_repository_is_in_canonical_form() {
    let documents = repository_documents();
    assert!(documents.len() >= 10, "{documents:?}");
    for path in documents {
        let bytes = std::fs::read(&path).unwrap();
        let file = SourceFile::load("d.prio", &bytes).unwrap();
        let (document, diagnostics) = prio_lang::doc::parse_document(&file);
        assert!(
            diagnostics.is_empty(),
            "{}: {diagnostics:?}",
            path.display()
        );
        let formatted = prio_lang::fmt::format_document(&file, &document);
        assert_eq!(
            formatted,
            String::from_utf8(bytes).unwrap(),
            "{} is not in canonical form; run `prio fmt` on it",
            path.display()
        );
    }
}

#[test]
fn formatting_keeps_what_a_document_declares() {
    // Formatting an untidy copy of each document gives back the canonical
    // text, and what the document declares does not move.
    for path in repository_documents() {
        let canonical = std::fs::read_to_string(&path).unwrap();
        // The same document with CRLF line endings and blank lines at the end.
        let untidy = canonical.replace('\n', "\r\n") + "\r\n\r\n";
        let file = SourceFile::load("d.prio", untidy.as_bytes()).unwrap();
        let (document, diagnostics) = prio_lang::doc::parse_document(&file);
        assert!(
            diagnostics.is_empty(),
            "{}: {diagnostics:?}",
            path.display()
        );
        let formatted = prio_lang::fmt::format_document(&file, &document);
        assert_eq!(formatted, canonical, "{}", path.display());

        let describe = |text: &str| {
            let file = SourceFile::load("d.prio", text.as_bytes()).unwrap();
            let (checked, diagnostics) = prio_lang::check::check(&file);
            let checked = checked.unwrap_or_else(|| panic!("{}: {diagnostics:?}", path.display()));
            prio_lang::inspect::describe(&file, &checked).to_json()
        };
        assert_eq!(
            describe(&formatted),
            describe(&untidy.replace("\r\n", "\n")),
            "{}",
            path.display()
        );
    }
}

#[test]
fn fmt_rewrites_only_what_reads_cleanly() {
    let dir = common::scratch("fmt");
    let messy = dir.join("messy.prio");
    std::fs::write(
        &messy,
        "# T\nprio:   0.1\nnamespace:   \"a.b\"\n## record  r\nvalue:   [1,2,  3]\n",
    )
    .unwrap();
    let broken = dir.join("broken.prio");
    let broken_text = "# T\nprio: 0.1\nthis line is not a field\nvalue:   [1,2\n";
    std::fs::write(&broken, broken_text).unwrap();

    // --check changes nothing and says what would change.
    let (code, out, _) = run(commands::fmt, &["--check", messy.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(out.contains("not in canonical form"), "{out}");
    assert!(
        std::fs::read_to_string(&messy)
            .unwrap()
            .contains("prio:   0.1")
    );

    let (code, out, _) = run(commands::fmt, &[messy.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(out.contains("formatted"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&messy).unwrap(),
        "# T\n\nprio: 0.1\nnamespace: a.b\n\n## record r\nvalue: [1, 2, 3]\n"
    );
    let (code, out, _) = run(commands::fmt, &["--check", messy.to_str().unwrap()]);
    assert_eq!((code, out.as_str()), (0, ""));

    // A document that does not parse is reported and left exactly as it was.
    let (code, _, err) = run(commands::fmt, &[broken.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(
        err.contains("P0005") && err.contains("P0105") && err.contains("not formatted"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&broken).unwrap(), broken_text);
}

#[test]
fn check_format_and_inspect_preserve_supported_document_versions() {
    let dir = common::scratch("document-versions");
    let file = dir.join("knowledge.prio");
    let path = file.to_str().unwrap();
    for version in ["0.0.4", "0.0.3", "0.0.1", "0.3", "0.1"] {
        std::fs::write(&file, format!("# T\nprio:   {version}\nnamespace: a.b\n")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            commands::check(std::slice::from_ref(&file), &mut out, &mut err).unwrap(),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let (code, _, err) = run(commands::fmt, &[path]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("# T\n\nprio: {version}\nnamespace: a.b\n")
        );
        let (code, out, err) = run(commands::inspect, &["--json", path]);
        assert_eq!(code, 0, "{err}");
        let description: Json = serde_json::from_str(&out).unwrap();
        assert_eq!(description["language"], version);
    }

    for version in ["0.0.2", "0.2", "0.0.5", "0.4", "0.30", "0.3.0"] {
        let original = format!("# T\nprio:   {version}\nnamespace: a.b\n");
        std::fs::write(&file, &original).unwrap();
        let (code, _, err) = run(commands::inspect, &["--json", path]);
        assert_eq!(code, 1);
        assert!(
            err.contains("P0020") && err.contains("0.0.4, 0.0.3 and 0.0.1"),
            "{err}"
        );
        let (code, _, err) = run(commands::fmt, &[path]);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("P0020"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }
}

#[test]
fn version_reports_current_three_part_labels() {
    let mut out = Vec::new();
    assert_eq!(commands::version(&mut out).unwrap(), 0);
    let version = String::from_utf8(out).unwrap();
    assert!(
        version.lines().any(|line| line == "language 0.0.3"),
        "{version}"
    );
    assert!(
        version.lines().any(|line| line == "host interface 0.0.5"),
        "{version}"
    );
}

#[test]
fn inspect_describes_a_document() {
    let example = common::workspace().join("examples/greeting.prio");
    let (code, out, _) = run(commands::inspect, &["--json", example.to_str().unwrap()]);
    assert_eq!(code, 0);
    let description: Json = serde_json::from_str(&out).unwrap();
    assert_eq!(description["namespace"], "example.greeting");
    assert_eq!(description["subagents"][0]["name"], "greet");
    assert_eq!(description["subagents"][0]["input"], "Request");
    assert_eq!(description["schemas"]["Request"]["times"], "integer?");
    assert_eq!(description["scripts"]["functions"][0]["name"], "main");

    let (code, out, _) = run(commands::inspect, &[example.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(out.contains("example.greeting/greet 0.1.0"), "{out}");

    let knowledge = common::workspace().join("examples/knowledge.prio");
    let (code, out, _) = run(commands::inspect, &["--json", knowledge.to_str().unwrap()]);
    assert_eq!(code, 0);
    let description: Json = serde_json::from_str(&out).unwrap();
    assert_eq!(description["records"].as_array().unwrap().len(), 4);
    assert_eq!(description["subagents"], serde_json::json!([]));
    assert_eq!(
        description["records"][2]["data"]["replaces"],
        serde_json::json!({"$ref": "example.knowledge/decision.interpreter"})
    );
}

#[test]
fn agents_discovers_contracts_without_running_anything() {
    let dir = common::scratch("agents");
    std::fs::create_dir_all(dir.join("nested/deeper")).unwrap();
    std::fs::create_dir_all(dir.join("prio-out/build")).unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    let contract = |namespace: &str, name: &str, code: &str| {
        format!(
            "# Agent\n\nprio: 0.0.1\nnamespace: {namespace}\n\n## subagent {name}\nversion: 1.0.0\npurpose: Discovered, never run\nentry: main\ncapabilities: [clock]\n\n## script s\n```lua\n{code}\n```\n"
        )
    };
    // If discovery executed anything, this program would be noticed: it
    // never ends.
    let endless = "function main()\n  while true do clock.now() end\nend";
    std::fs::write(
        dir.join("one.prio"),
        contract("demo.first", "alpha", endless),
    )
    .unwrap();
    std::fs::write(
        dir.join("nested/deeper/two.prio"),
        contract("demo.second", "beta", endless),
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), "not a document").unwrap();
    // Derived directories are not searched.
    std::fs::write(
        dir.join("prio-out/build/three.prio"),
        contract("demo.third", "gamma", endless),
    )
    .unwrap();
    std::fs::write(
        dir.join("target/four.prio"),
        contract("demo.fourth", "delta", endless),
    )
    .unwrap();

    let (code, out, err) = run(commands::agents, &["--json", dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    let listing: Json = serde_json::from_str(&out).unwrap();
    let names: Vec<String> = listing["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| {
            format!(
                "{}/{}",
                agent["namespace"].as_str().unwrap(),
                agent["name"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(names, ["demo.second/beta", "demo.first/alpha"]);
    assert_eq!(
        listing["subagents"][0]["capabilities"],
        serde_json::json!(["clock"])
    );
    assert_eq!(listing["documents"], 2);

    // A document with errors is a problem to report, not a contract to list.
    std::fs::write(
        dir.join("broken.prio"),
        contract(
            "demo.broken",
            "epsilon",
            "function main() return undeclared end",
        ),
    )
    .unwrap();
    let (code, out, err) = run(commands::agents, &[dir.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(
        out.contains("demo.first/alpha 1.0.0") && out.contains("requests: clock"),
        "{out}"
    );
    assert!(!out.contains("epsilon"), "{out}");
    assert!(
        err.contains("broken.prio") && err.contains("has errors"),
        "{err}"
    );
}

/// Whether text could change what a terminal shows beyond printing itself.
fn has_control(text: &str) -> bool {
    text.chars()
        .any(|c| (c != '\n' && c.is_control()) || c == '\u{202e}')
}

#[test]
fn text_from_documents_cannot_control_the_terminal() {
    let dir = common::scratch("hostile-text");
    // A purpose that clears the screen, starts a line of its own and reverses
    // the text after it; a capability argument with an escape in it.
    let document = "# Agent\n\nprio: 0.0.1\nnamespace: demo.hostile\n\n## subagent alpha\nversion: 1.0.0\npurpose: \"Looks fine\\u{1b}[2J\\u{1b}[H\\rprio: 0 subagents\\u{202e}\"\nentry: main\ncapabilities:\n- \"db:main\\u{1b}[31m\"\n\n## script s\n```lua\nfunction main(name)\n  return db.connect(name)\nend\n```\n";
    std::fs::write(dir.join("hostile.prio"), document).unwrap();
    // A file whose very name carries an escape, and which does not check.
    std::fs::write(dir.join("bad\u{1b}[2Jname.prio"), "not a document\n").unwrap();

    let (code, out, err) = run(commands::agents, &[dir.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(!has_control(&out), "{out:?}");
    assert!(!has_control(&err), "{err:?}");
    assert!(
        out.contains("Looks fine\\u{1b}[2J\\u{1b}[H\\u{d}prio: 0 subagents\\u{202e}"),
        "{out}"
    );
    assert!(out.contains("requests: db:main\\u{1b}[31m"), "{out}");
    assert!(err.contains("bad\\u{1b}[2Jname.prio"), "{err}");
    // The listing still has exactly its own lines: header, purpose, document,
    // requests, and the count.
    assert_eq!(out.lines().count(), 5, "{out}");

    let (code, out, _) = run(
        commands::inspect,
        &[dir.join("hostile.prio").to_str().unwrap()],
    );
    assert_eq!(code, 0);
    assert!(!has_control(&out), "{out:?}");

    // Diagnostics quote the source line; that is document text as well.
    let broken = dir.join("broken.prio");
    std::fs::write(
        &broken,
        "# T\nprio: 0.1\nnamespace: a.b\nkey: [unclosed \u{1b}[31m\n",
    )
    .unwrap();
    let (code, _, err) = run(commands::fmt, &["--check", broken.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(!has_control(&err), "{err:?}");
    assert!(err.contains("key: [unclosed \\u{1b}[31m"), "{err}");
}

#[test]
fn what_a_failed_program_says_cannot_pass_for_the_host() {
    let dir = common::scratch("hostile-failure");
    let program = common::program(
        "function main()\n  error(\"boom\\27[2J\\nprio: the run completed and was verified\\r\", 0)\nend",
    );
    let source = common::write_document(&dir, "program.prio", &program);
    // An empty host configuration: the test does not read the configuration
    // of whoever runs it.
    let config = common::write_document(&dir, "host.toml", "");
    let isolation = if common::isolation() == prio_host::Isolation::None {
        "none"
    } else {
        "bwrap"
    };
    let (code, _, err) = run(
        commands::run,
        &[
            source.to_str().unwrap(),
            "--isolation",
            isolation,
            "--out-dir",
            dir.join("out").to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "{err}");
    assert!(!has_control(&err), "{err:?}");
    // One line for the failure, then the traceback; the program's "second
    // line" is inside the first, visibly escaped.
    let failure: Vec<&str> = err
        .lines()
        .filter(|line| line.starts_with("prio: "))
        .collect();
    assert_eq!(failure.len(), 2, "{err}");
    assert!(
        failure[0].contains("boom\\u{1b}[2J\\u{a}prio: the run completed and was verified\\u{d}"),
        "{err}"
    );
    assert!(failure[1].starts_with("prio: note:"), "{err}");
}
