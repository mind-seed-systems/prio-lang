//! The index, end to end: Prio programs compiled through the real pipeline
//! and run by `prio run` in the sandbox, with a host configuration that
//! names the connection the index is kept in, against a real PostgreSQL
//! server.

mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use prio_cli::commands;
use prio_host::Isolation;
use serde_json::{Value as Json, json};

/// A document of the namespace `test.knowledge` with one record, the index
/// declaration `notes` and a subagent that requests `capabilities` and runs
/// `code`.
fn document(capabilities: &[&str], code: &str) -> String {
    let requested: String = capabilities
        .iter()
        .map(|capability| format!("- {capability}\n"))
        .collect();
    format!(
        "# Knowledge\n\nprio: 0.1\nnamespace: test.knowledge\n\n\
         ## record note.lantern\ntitle: Lanterns\n\n\
         ## index notes\nsource: fs\nroot: ./notes\ninclude: [\"**/*.md\"]\nextract: [text, markdown]\n\n\
         ## subagent librarian\nversion: 0.1.0\npurpose: Reads what its notes say\nentry: main\ncapabilities:\n{requested}\n\
         ## script main\n```lua\n{code}\n```\n"
    )
}

/// `path` as a path relative to `base`; both are absolute.
fn relative(path: &Path, base: &Path) -> PathBuf {
    let path_parts: Vec<Component<'_>> = path.components().collect();
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let common = path_parts
        .iter()
        .zip(&base_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut relative = PathBuf::new();
    for _ in common..base_parts.len() {
        relative.push("..");
    }
    for part in &path_parts[common..] {
        relative.push(part.as_os_str());
    }
    relative
}

/// What one `prio run` did: its exit code, what the program printed, what
/// `prio` said, and the run report.
struct Ran {
    code: Result<u8, String>,
    err: String,
    report: Json,
}

fn run_args(
    dir: &Path,
    source: &Path,
    config: &Path,
    report: &Path,
    extra: &[&str],
) -> Vec<String> {
    let isolation = match common::isolation() {
        Isolation::None => "none",
        Isolation::Bwrap => "bwrap",
    };
    let mut args: Vec<String> = [
        source.as_os_str(),
        "--out-dir".as_ref(),
        dir.join("out").as_os_str(),
        "--config".as_ref(),
        config.as_os_str(),
        "--isolation".as_ref(),
        isolation.as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
    ]
    .iter()
    .map(|argument| argument.to_string_lossy().into_owned())
    .collect();
    args.extend(extra.iter().map(|argument| argument.to_string()));
    args
}

fn read_report(report: &Path) -> Json {
    std::fs::read(report)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Json::Null)
}

fn prio_run(dir: &Path, source: &Path, config: &Path, extra: &[&str]) -> Ran {
    let report = dir.join("report.json");
    let _ = std::fs::remove_file(&report);
    let args = run_args(dir, source, config, &report, extra);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = commands::run(&args, &mut out, &mut err);
    Ran {
        code,
        err: String::from_utf8_lossy(&err).into_owned(),
        report: read_report(&report),
    }
}

fn prio_process(dir: &Path, source: &Path, config: &Path, extra: &[&str]) -> Ran {
    let report = dir.join("report.json");
    let _ = std::fs::remove_file(&report);
    let output = Command::new(env!("CARGO_BIN_EXE_prio"))
        .arg("run")
        .args(run_args(dir, source, config, &report, extra))
        .output()
        .expect("start prio run");
    Ran {
        code: output
            .status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .ok_or_else(|| format!("prio run ended with {}", output.status)),
        err: String::from_utf8_lossy(&output.stderr).into_owned(),
        report: read_report(&report),
    }
}

#[test]
fn a_compiled_program_scans_its_declaration_and_searches_and_reads_the_index() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_index");
    let dir = common::scratch("index-e2e");
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(
        dir.join("notes/lanterns.md"),
        "# Lanterns\n\nA lantern lights the way.\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("notes/other.md"),
        "# Other\n\nNothing to see here.\n",
    )
    .unwrap();
    std::fs::write(dir.join("notes/skipped.txt"), "a lantern, not included\n").unwrap();
    let source = common::write_document(
        &dir,
        "knowledge.prio",
        &document(
            &["index.write", "index.read", "fs.read:./notes"],
            r#"
function main()
  local previous = index.read("notes", "lanterns.md")
  local scan = index.scan("notes")
  local found = index.search("lantern")
  local paths = {}
  for i, hit in ipairs(found) do
    paths[i] = hit.path
  end
  local first = index.read("notes", found[1].path)
  local applied = index.apply()
  local headings = {}
  for i, element in ipairs(index.extracts({kind = "heading"})) do
    headings[i] = element.path .. ": " .. element.name
  end
  local records = index.records({namespace = "test.knowledge"})
  return {
    scan = scan,
    found = paths,
    text = first.text,
    state = first.state,
    stale = first.stale,
    previous = previous and previous.text,
    applied = applied,
    headings = headings,
    record = records[1].id .. " in " .. records[1].declared_in,
    again = index.scan("notes").unchanged,
  }
end
"#,
        ),
    );
    let config = dir.join("host.toml");
    std::fs::write(
        &config,
        format!("[connections.store]\nurl = \"{url}\"\n\n[index]\nconnection = \"store\"\n"),
    )
    .unwrap();

    // The contract asks for the directory beside its document, and the run
    // is granted what the contract asks for.
    let ran = prio_process(&dir, &source, &config, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    assert!(!ran.err.contains("not granted"), "{}", ran.err);
    assert_eq!(ran.report["status"], "completed");
    let document_path = dir.join("knowledge.prio").display().to_string();
    assert_eq!(
        ran.report["detail"]["values"][0],
        json!({
            "scan": {
                "scan": 1, "source": "notes", "status": "complete", "complete": true,
                "seen": 2, "added": 2, "changed": 0, "unchanged": 0, "deleted": 0,
                "unreadable": 0, "unconfirmed": 0,
            },
            "found": ["lanterns.md"],
            "text": "# Lanterns\n\nA lantern lights the way.\n",
            "state": "present",
            "stale": false,
            "applied": {"records": 1, "changed": 1, "removed": 0},
            "headings": ["lanterns.md: Lanterns", "other.md: Other"],
            "record": format!("note.lantern in {document_path}"),
            "again": 2,
        })
    );

    // A separate prio process sees the first process's content before its own scan.
    // Its command-line grant is relative to the working directory.
    let working = std::env::current_dir().unwrap().canonicalize().unwrap();
    let notes = relative(&dir.join("notes"), &working);
    let granted = format!("fs.read:{}", notes.display());
    let ran = prio_process(
        &dir,
        &source,
        &config,
        &[
            "--grant",
            "index.write",
            "--grant",
            "index.read",
            "--grant",
            &granted,
        ],
    );
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    let values = &ran.report["detail"]["values"][0];
    assert_eq!(
        values["previous"],
        "# Lanterns\n\nA lantern lights the way.\n"
    );
    assert_eq!(values["scan"]["scan"], 3);
    assert_eq!(values["scan"]["unchanged"], 2);
    assert_eq!(
        values["applied"],
        json!({"records": 1, "changed": 0, "removed": 0})
    );

    // A directory the run was not granted is not read.
    let ran = prio_run(
        &dir,
        &source,
        &config,
        &["--grant", "index.write", "--grant", "index.read"],
    );
    assert_eq!(ran.code, Ok(1), "{}", ran.err);
    assert_eq!(
        ran.report["detail"]["error"]["kind"], "capability.denied",
        "{}",
        ran.report
    );
    assert_eq!(
        ran.report["detail"]["error"]["capability"],
        format!("fs.read:{}", dir.join("notes").display())
    );
}

#[test]
fn the_index_is_the_hosts_own_and_is_there_only_when_configured() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_index_config");
    let dir = common::scratch("index-config");
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(dir.join("notes/a.md"), "# A\n").unwrap();
    let scanning = common::write_document(
        &dir,
        "scanning.prio",
        &document(
            &["index.write", "fs.read:./notes"],
            "function main()\n  return index.scan(\"notes\").seen\nend",
        ),
    );

    // Without an index in the configuration, the index is not there.
    let bare = dir.join("bare.toml");
    std::fs::write(&bare, format!("[connections.store]\nurl = \"{url}\"\n")).unwrap();
    let ran = prio_run(&dir, &scanning, &bare, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(1), "{}", ran.err);
    assert_eq!(
        ran.report["detail"]["error"]["kind"], "host.unavailable",
        "{}",
        ran.report
    );

    // With it, scanning works, and the connection the index is kept in is
    // no connection a program can open, whatever it is granted.
    let configured = dir.join("host.toml");
    std::fs::write(
        &configured,
        format!("[connections.store]\nurl = \"{url}\"\n\n[index]\nconnection = \"store\"\n"),
    )
    .unwrap();
    let ran = prio_run(&dir, &scanning, &configured, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    assert_eq!(ran.report["detail"]["values"], json!([1]));
    let connecting = common::write_document(
        &dir,
        "connecting.prio",
        &document(
            &["db:store"],
            r#"function main()
  local ok, error = pcall(function() return db.connect("store") end)
  return error.kind
end"#,
        ),
    );
    let ran = prio_run(&dir, &connecting, &configured, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    assert_eq!(
        ran.report["detail"]["values"],
        json!(["db.unknown_connection"])
    );
    pg.psql("postgres", "create role prio_index_guest login");
    let guest_url = url.replace(
        &format!("&user={}", postgres_server::ROLE),
        "&user=prio_index_guest",
    );
    std::fs::write(
        &configured,
        format!("[connections.store]\nurl = \"{url}\"\n\n[connections.guest]\nurl = \"{guest_url}\"\n\n[index]\nconnection = \"store\"\n"),
    ).unwrap();
    let guest = common::write_document(
        &dir,
        "guest.prio",
        &document(
            &["db:guest"],
            r#"function main()
  local guest = db.connect("guest")
  local user = guest:query("select current_user as name")[1].name
  local ok, error = pcall(function()
    return guest:query("select count(*) from prio_index.documents")
  end)
  return {user = user, sqlstate = error.sqlstate}
end"#,
        ),
    );
    let ran = prio_run(&dir, &guest, &configured, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    assert_eq!(
        ran.report["detail"]["values"],
        json!([{"user": "prio_index_guest", "sqlstate": "42501"}]),
    );
    // A connection the configuration does not have cannot hold the index.
    let wrong = dir.join("wrong.toml");
    std::fs::write(&wrong, "[index]\nconnection = \"missing\"\n").unwrap();
    let ran = prio_run(&dir, &scanning, &wrong, &["--grant-requested"]);
    let problem = ran.code.unwrap_err();
    assert!(
        problem.contains("the index is kept in the connection 'missing', which is not configured"),
        "{problem}"
    );
}
