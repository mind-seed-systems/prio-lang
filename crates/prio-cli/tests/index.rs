//! The index, end to end: Prio programs compiled through the real pipeline
//! and run by `prio run` in the sandbox, with a host configuration that
//! names the connection the index is kept in, against a real PostgreSQL
//! server.

mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use prio_cli::commands;
use prio_host::modules::github::{Fixture, GitHub};
use prio_host::modules::index::Index;
use prio_host::{ConnectionConfig, Isolation, MemoryLedger, Outcome};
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
        "# Knowledge\n\nprio: 0.0.1\nnamespace: test.knowledge\n\n\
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

fn example_config(dir: &Path, url: &str) -> PathBuf {
    let config = dir.join("host.toml");
    std::fs::write(
        &config,
        format!(
            "[connections.knowledge]\nurl = \"{url}\"\n\n[index]\nconnection = \"knowledge\"\n"
        ),
    )
    .unwrap();
    config
}

fn run_example_action(
    dir: &Path,
    source: &Path,
    config: &Path,
    action: &str,
    grants: &[&str],
) -> Json {
    let input = json!({"action": action}).to_string();
    let mut args = vec!["--input", &input];
    for grant in grants {
        args.extend(["--grant", grant]);
    }
    let ran = prio_process(dir, source, config, &args);
    assert_eq!(ran.code, Ok(0), "{action}: {}\n{}", ran.err, ran.report);
    assert_eq!(ran.report["status"], "completed");
    assert_eq!(ran.report["denied_calls"], 0);
    ran.report["detail"]["values"][0].clone()
}

#[test]
fn filesystem_example_shows_persistence_freshness_and_deletion() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let dir = common::scratch("index-filesystem-example");
    let examples = common::workspace().join("examples/indexing");
    let source = dir.join("persistent.prio");
    std::fs::copy(examples.join("persistent.prio"), &source).unwrap();
    let sample = dir.join("sample");
    std::fs::create_dir(&sample).unwrap();
    let file = sample.join("lantern.md");
    std::fs::copy(examples.join("sample/lantern.md"), &file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();

    let config = example_config(&dir, &pg.database("example_index_filesystem"));
    let filesystem = format!("fs.read:{}", sample.display());
    let populate = || {
        run_example_action(
            &dir,
            &source,
            &config,
            "populate",
            &["index.write", &filesystem],
        )
    };
    let query = || run_example_action(&dir, &source, &config, "query", &["index.read"]);
    let rebuild = || run_example_action(&dir, &source, &config, "rebuild", &["index.write"]);

    let populated = populate();
    assert_eq!(populated["scan"]["status"], "complete");
    assert_eq!(populated["scan"]["added"], 1);
    assert_eq!(
        populated["applied"],
        json!({"records": 1, "changed": 1, "removed": 0})
    );

    let current = query();
    assert_eq!(current["matches"][0]["path"], "lantern.md");
    assert_eq!(current["headings"][0]["name"], "Lantern care");
    assert_eq!(current["records"][0]["id"], "guide.lantern");
    assert_eq!(current["records"][0]["schema"], "Guide");
    assert_eq!(current["document"]["text"], text);
    assert_eq!(current["document"]["stale"], false);

    let repeated = populate();
    assert_eq!(repeated["scan"]["unchanged"], 1);
    assert_eq!(
        repeated["applied"],
        json!({"records": 1, "changed": 0, "removed": 0})
    );
    assert_eq!(rebuild(), json!({"documents": 0, "rebuilt": 0}));

    // A selected oversize file is present but its retained text is stale.
    std::fs::write(&file, vec![0_u8; 1_048_577]).unwrap();
    let oversize = populate();
    assert_eq!(oversize["scan"]["status"], "complete");
    assert_eq!(oversize["scan"]["unreadable"], 1);
    assert_eq!(rebuild(), json!({"documents": 0, "rebuilt": 0}));
    let stale = query();
    assert_eq!(stale["matches"], json!([]));
    assert_eq!(stale["headings"], json!([]));
    assert_eq!(stale["document"]["state"], "present");
    assert_eq!(stale["document"]["stale"], true);
    assert_eq!(stale["document"]["extraction"]["status"], "too-large");
    assert_eq!(stale["document"]["text"], text);
    assert_eq!(
        stale["document"]["retrieved_at"],
        current["document"]["retrieved_at"]
    );

    std::fs::remove_file(file).unwrap();
    assert_eq!(populate()["scan"]["deleted"], 1);
    let deleted = query();
    assert_eq!(deleted["document"]["state"], "deleted");
    assert_eq!(deleted["document"]["stale"], false);
    assert!(deleted["document"].get("text").is_none());
    assert_eq!(deleted["last_scan"]["deleted"], 1);
    assert_eq!(deleted["records"][0]["id"], "guide.lantern");
}

#[test]
fn github_example_persists_the_fixture_snapshot_for_a_query_without_github() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let dir = common::scratch("index-github-example");
    let examples = common::workspace().join("examples/indexing");
    let source = examples.join("persistent-github.prio");
    let url = pg.database("example_index_github");
    let built = common::build_file(&source, &dir.join("out")).unwrap();
    let fixture = Fixture::load(&examples.join("github-index-fixture.json")).unwrap();
    let log = fixture.log();
    let github = Rc::new(RefCell::new(GitHub::new(
        Box::new(fixture),
        Box::new(MemoryLedger::new()),
    )));
    let (report, printed) = common::run_built_adjusted(
        &built,
        json!({"action": "scan"}),
        &["index.write", "github.read:example-org/sample-repo"],
        vec![Box::new(
            Index::new(ConnectionConfig::new(&url)).with_github(github),
        )],
        |options| options.document = Some(source.clone()),
    );
    let Outcome::Completed { values } = &report.outcome else {
        panic!(
            "expected a completed scan, got {:?}: {}",
            report.outcome, report.stderr
        );
    };
    assert_eq!(values[0]["status"], "complete");
    assert_eq!(values[0]["added"], 1);
    assert_eq!(report.denied_calls, 0);
    assert!(printed.is_empty());
    assert_eq!(log.requests().len(), 7);
    assert!(log.sent().iter().all(|request| request.starts_with("GET ")));
    assert!(log.unscripted().is_empty(), "{:?}", log.unscripted());
    assert!(log.unused().is_empty(), "{:?}", log.unused());

    // A new CLI process opens the same store with GitHub disabled by default.
    let config = example_config(&dir, &url);
    let query = run_example_action(&dir, &source, &config, "query", &["index.read"]);
    assert_eq!(
        query["matches"][0]["path"],
        "example-org/sample-repo/README.md"
    );
    assert_eq!(
        query["document"]["revision"],
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(
        query["document"]["text"],
        "# Lantern handbook\n\nUse a cool lantern.\n"
    );
    assert_eq!(query["document"]["stale"], false);
    let issue = &query["issues"][0];
    assert_eq!(issue["key"], "example-org/sample-repo/7");
    assert_eq!(issue["state"], "closed");
    assert_eq!(issue["remote_version"], "2026-02-01T00:00:00Z");
    assert_eq!(issue["data"]["repository_id"], 1001);
    let coverage = &query["last_scan"]["coverage"]["repositories"][0];
    assert_eq!(coverage["repository_id"], 1001);
    assert_eq!(coverage["revision"], query["document"]["revision"]);
    assert_eq!(coverage["files_complete"], true);
    assert_eq!(coverage["work"]["issue"], true);
}

#[test]
fn a_native_program_reads_large_retained_payload_parts_at_utf8_boundaries() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("index_native_payload");
    let dir = common::scratch("index-native-payload");
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    let mut body = "a".repeat(65_535);
    body.push_str("🙂é水");
    std::fs::write(dir.join("notes/large.md"), body).unwrap();
    let source = common::write_document(
        &dir,
        "payload.prio",
        &document(
            &[
                "index.write",
                "fs.read:./notes",
                "index.query:test.knowledge/notes",
                "index.history:test.knowledge/notes",
            ],
            r#"
function main()
  local scope = "test.knowledge/notes"
  index.scan("notes")
  local item = index.query({scope = scope, mode = "exact", locator = "large.md"}).items[1]
  local old = index.get(item.ref, {scope = scope, payload = true})
  local first = index.payload(item.ref, {scope = scope, revision = item.revision})
  local next = index.payload(item.ref, {scope = scope, revision = item.revision, cursor = first.next})
  return {limited = old.payload_limited, first_bytes = #first.text,
          next_offset = next.offset, rest = next.text, finished = next.next == nil,
          total = next.bytes}
end
"#,
        ),
    );
    let config = example_config(&dir, &url);
    let ran = prio_process(&dir, &source, &config, &["--grant-requested"]);
    assert_eq!(ran.code, Ok(0), "{}\n{}", ran.err, ran.report);
    assert_eq!(ran.report["status"], "completed");
    assert_eq!(
        ran.report["detail"]["values"][0],
        json!({"limited":true,"first_bytes":65535,"next_offset":65535,"rest":"🙂é水","finished":true,"total":65544})
    );
}
