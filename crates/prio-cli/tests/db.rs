//! Databases, end to end: Prio programs that are compiled, run in the
//! sandbox, and reach a real PostgreSQL server through the host.

mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prio_cli::commands;
use prio_host::modules::db::Db;
use prio_host::{ConnectionConfig, Isolation, Outcome, Report, RunOptions};
use serde_json::{Value as Json, json};

/// A program whose contract requests the capabilities given.
fn document(capabilities: &[&str], code: &str) -> String {
    let requested: String = capabilities
        .iter()
        .map(|capability| format!("- {capability}\n"))
        .collect();
    format!(
        "# Test\n\nprio: 0.0.1\nnamespace: test.db\n\n## subagent test\nversion: 0.1.0\npurpose: A program that uses a database\nentry: main\ncapabilities:\n{requested}\n## script main\n```lua\n{code}\n```\n"
    )
}

/// Builds a program and runs it under a host that has the connection `main`.
fn run_with(
    name: &str,
    url: &str,
    document: &str,
    granted: &[&str],
    adjust: impl FnOnce(&mut RunOptions),
) -> Report {
    let dir = common::scratch(name);
    let source = common::write_document(&dir, "program.prio", document);
    let output = common::build_file(&source, &dir.join("out")).unwrap_or_else(|e| panic!("{e}"));
    let connections = BTreeMap::from([("main".to_string(), ConnectionConfig::new(url))]);
    let (report, _) = common::run_built_adjusted(
        &output,
        Json::Null,
        granted,
        vec![Box::new(Db::new(connections))],
        adjust,
    );
    report
}

/// The value a program that uses `main` returned.
fn result_of(name: &str, url: &str, code: &str) -> Json {
    let report = run_with(
        name,
        url,
        &document(&["db:main"], code),
        &["db:main"],
        |_| {},
    );
    match report.outcome {
        Outcome::Completed { mut values } => values.remove(0),
        other => panic!("expected a completed run, got {other:?}\n{}", report.stderr),
    }
}

#[test]
fn a_program_queries_and_changes_a_database() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_query");
    let result = result_of(
        "db-query",
        &url,
        r#"
function main()
  local conn = db.connect("main")
  conn:exec("create table decision (id text primary key, title text not null, note text, weight numeric(6,2), tags text[], decided_at timestamptz)")
  local inserted = conn:exec(
    "insert into decision values ($1, $2, $3, $4, $5, $6), ($7, $8, $9, $10, $11, $12)",
    {"d.1", "Use Prio", nil, "12.50", {"a", "b"}, "2026-01-02T03:04:05+01:00",
     "d.2", "Keep it small", "a note", 3, {}, nil})
  local rows = conn:query("select * from decision where title <> $1 order by id", {"nothing"})
  local ids = {}
  for index, row in ipairs(rows) do
    ids[index] = row.id
  end
  local first = rows[1]
  local second = rows[2]
  local none = conn:query("select id from decision where id = $1", {"d.404"})
  local float = 1.0715660391465826e-75
  local exact = conn:query("select $1::double precision as value, ($1::double precision)::text as printed", {float})[1]
  conn:close()
  local usable, closed = pcall(function() return conn:query("select 1 as one") end)
  return {
    handle = type(conn),
    inserted = inserted,
    count = #rows,
    columns = rows.columns,
    ids = ids,
    first = first,
    note_is_absent = first.note == nil,
    second_note = second.note,
    second_weight = second.weight,
    second_has_no_tags = #second.tags == 0,
    second_is_undecided = second.decided_at == nil,
    none = #none,
    none_columns = none.columns,
    float_printed = exact.printed,
    float_is_the_same = exact.value == float,
    usable = usable,
    closed = closed.kind,
  }
end
"#,
    );
    assert_eq!(
        result,
        json!({
            "handle": "userdata",
            "inserted": 2,
            "count": 2,
            "columns": ["id", "title", "note", "weight", "tags", "decided_at"],
            "ids": ["d.1", "d.2"],
            "first": {
                "id": "d.1",
                "title": "Use Prio",
                "weight": "12.50",
                "tags": ["a", "b"],
                "decided_at": "2026-01-02T02:04:05Z",
            },
            "note_is_absent": true,
            "second_note": "a note",
            "second_weight": "3.00",
            "second_has_no_tags": true,
            "second_is_undecided": true,
            "none": 0,
            "none_columns": ["id"],
            // A float arrives in the database as the float the program had,
            // to the last digit, and comes back as it.
            "float_printed": "1.0715660391465826e-75",
            "float_is_the_same": true,
            "usable": false,
            "closed": "db.bad_handle",
        })
    );
    // What the program did is in the database, and its connection is gone.
    assert_eq!(pg.psql("e2e_query", "select count(*) from decision"), "2");
}

#[test]
fn a_transaction_commits_when_its_body_returns_and_rolls_back_when_it_raises() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_transaction");
    let result = result_of(
        "db-transaction",
        &url,
        r#"
function main()
  local conn = db.connect("main")
  local other = db.connect("main")
  conn:exec("create table item (id integer primary key, label text)")
  local count = function(c) return c:query("select count(*) as n from item")[1].n end

  local inside = nil
  local first, second = conn:transaction(function(tx)
    tx:exec("insert into item values ($1, $2)", {1, "one"})
    inside = count(other)
    return "returned", 2
  end)
  local committed = count(other)

  local raised, reason = pcall(function()
    return conn:transaction(function(tx)
      tx:exec("insert into item values (2, 'two')")
      error({kind = "test.stop", message = "enough"})
    end)
  end)
  local after_raise = count(other)

  local failed, failure = pcall(function()
    return conn:transaction(function(tx)
      tx:exec("insert into item values (3, 'three')")
      tx:exec("insert into item values (3, 'again')")
    end)
  end)
  local after_failure = count(other)

  local hidden, uncommitted = pcall(function()
    return conn:transaction(function(tx)
      tx:exec("insert into item values (4, 'four')")
      pcall(function() tx:exec("insert into item values (4, 'again')") end)
      return "looks fine"
    end)
  end)
  local after_hidden = count(other)

  conn:transaction(function(tx) tx:exec("insert into item values (5, 'five')") end)
  return {
    first = first, second = second, inside = inside, committed = committed,
    raised = raised, reason = reason.kind, after_raise = after_raise,
    failed = failed, failure = failure.kind, sqlstate = failure.sqlstate,
    constraint = failure.constraint, retryable = failure.retryable, after_failure = after_failure,
    hidden = hidden, uncommitted = uncommitted.kind, uncommitted_state = uncommitted.sqlstate,
    after_hidden = after_hidden, finally = count(other),
  }
end
"#,
    );
    assert_eq!(
        result,
        json!({
            // The body's values are the transaction's, and its work is seen
            // by others once it has committed and not before.
            "first": "returned", "second": 2, "inside": 0, "committed": 1,
            // An error of the program rolls back and propagates as it is.
            "raised": false, "reason": "test.stop", "after_raise": 1,
            // So does an error of the database.
            "failed": false, "failure": "db.constraint", "sqlstate": "23505",
            "constraint": "item_pkey", "retryable": false, "after_failure": 1,
            // A body that hides a database error cannot commit: the
            // transaction had failed, and saying it committed would be false.
            "hidden": false, "uncommitted": "db.error", "uncommitted_state": "25P02",
            "after_hidden": 1,
            "finally": 2,
        })
    );
}

#[test]
fn a_transaction_that_fails_to_serialise_is_run_again() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_retries");
    let result = result_of(
        "db-retries",
        &url,
        r#"
function main()
  local conn = db.connect("main")
  local other = db.connect("main")
  conn:exec("create table counter (id integer primary key, value integer not null)")
  conn:exec("insert into counter values (1, 10)")
  local read = function(c) return c:query("select value from counter where id = 1")[1].value end

  -- Another session changes the row between this transaction's read and
  -- its write, the first time only.
  local attempts = 0
  local result = conn:transaction(function(tx)
    attempts = attempts + 1
    tx:exec("set transaction isolation level serializable")
    local value = read(tx)
    if attempts == 1 then
      other:exec("update counter set value = value + 100 where id = 1")
    end
    tx:exec("update counter set value = $1 where id = 1", {value + 1})
    return value + 1
  end, {retries = 2})
  local after_retry = read(conn)

  -- It always does: the retries run out.
  local colliding = 0
  local collide = function(tx)
    colliding = colliding + 1
    tx:exec("set transaction isolation level serializable")
    local value = read(tx)
    other:exec("update counter set value = value + 1000 where id = 1")
    tx:exec("update counter set value = $1 where id = 1", {value + 1})
  end
  local ok, err = pcall(function() return conn:transaction(collide, {retries = 2}) end)
  local with_retries = colliding

  -- Without retries the failure is the program's at once.
  colliding = 0
  local ok_once, err_once = pcall(function() return conn:transaction(collide) end)
  return {
    attempts = attempts, result = result, after_retry = after_retry,
    ok = ok, kind = err.kind, sqlstate = err.sqlstate, retryable = err.retryable,
    with_retries = with_retries,
    ok_once = ok_once, kind_once = err_once.kind, once = colliding,
    finally = read(conn),
  }
end
"#,
    );
    assert_eq!(
        result,
        json!({
            "attempts": 2, "result": 111, "after_retry": 111,
            "ok": false, "kind": "db.serialization", "sqlstate": "40001", "retryable": true,
            "with_retries": 3,
            "ok_once": false, "kind_once": "db.serialization", "once": 1,
            // 111, and the four changes of the other session that committed.
            "finally": 4111,
        })
    );
}

#[test]
fn a_program_migrates_its_schema() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_migrate");
    let result = result_of(
        "db-migrate",
        &url,
        r#"
function main()
  local conn = db.connect("main")
  local steps = {
    {version = 1, name = "decisions", sql = "create table decision (id text primary key, title text not null)"},
    {version = 2, name = "seed", sql = "insert into decision values ('d.1', 'Use Prio'); insert into decision values ('d.2', 'Keep it small')"},
  }
  local first = conn:migrate("app", steps)
  local again = conn:migrate("app", steps)
  steps[3] = {version = 3, name = "status", sql = "alter table decision add column status text not null default 'proposed'"}
  local later = conn:migrate("app", steps)
  steps[2].sql = "insert into decision values ('d.9', 'Rewritten')"
  local ok, err = pcall(function() return conn:migrate("app", steps) end)
  local rows = conn:query("select id, status from decision order by id")
  return {
    first = first, again = again, later = later,
    ok = ok, kind = err.kind, version = err.version,
    count = #rows, status = rows[1].status,
  }
end
"#,
    );
    assert_eq!(
        result,
        json!({
            "first": {"applied": [1, 2], "current": 2},
            "again": {"applied": [], "current": 2},
            "later": {"applied": [3], "current": 3},
            "ok": false, "kind": "db.migration_changed", "version": 2,
            "count": 2, "status": "proposed",
        })
    );
    assert_eq!(
        pg.psql(
            "e2e_migrate",
            "select version, name from prio_migrations order by version"
        ),
        "1|decisions\n2|seed\n3|status"
    );
}

#[test]
fn an_external_effect_is_refused_while_a_transaction_is_open() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_effects");
    let code = r#"
function main()
  local conn = db.connect("main")
  local other = db.connect("main")
  local issue = function()
    return github.issue_create("example/repo", {key = "test-1", title = "A title", body = "A body", labels = {}})
  end
  local inside_ok, inside = nil, nil
  local elsewhere_ok, elsewhere = nil, nil
  conn:transaction(function(tx)
    inside_ok, inside = pcall(issue)
    -- A transaction is open, whichever connection the program looks at.
    elsewhere_ok, elsewhere = pcall(function() return other:query("select 1 as one")[1].one end)
  end)
  local outside_ok, outside = pcall(issue)
  return {
    inside_ok = inside_ok, inside = inside.kind,
    elsewhere_ok = elsewhere_ok, elsewhere = elsewhere,
    outside_ok = outside_ok, outside = outside.kind,
  }
end
"#;
    let capabilities = ["db:main", "github.issues:example/repo"];
    let report = run_with(
        "db-effects",
        &url,
        &document(&capabilities, code),
        &capabilities,
        |_| {},
    );
    let Outcome::Completed { values } = &report.outcome else {
        panic!("{:?}\n{}", report.outcome, report.stderr);
    };
    assert_eq!(
        values[0],
        json!({
            // Inside the transaction the effect is refused, before anything
            // that could perform it is asked.
            "inside_ok": false, "inside": "effect.in_transaction",
            // Reading the database is not an external effect.
            "elsewhere_ok": true, "elsewhere": 1,
            // Outside, the call gets as far as this host goes: it has no
            // GitHub module.
            "outside_ok": false, "outside": "host.unavailable",
        })
    );
    assert_eq!(report.denied_calls, 0);
}

#[test]
fn a_connection_needs_a_grant_and_a_name_the_host_knows() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_capabilities");
    let code = r#"
function main()
  local main_ok, main_err = pcall(function() return db.connect("main") end)
  local other_ok, other_err = pcall(function() return db.connect("other") end)
  return {
    main_ok = main_ok, main = main_err.kind, missing = main_err.missing, capability = main_err.capability,
    other_ok = other_ok, other = other_err.kind,
  }
end
"#;
    // The contract asks for both connections; the host grants one, and it is
    // the one it does not have.
    let report = run_with(
        "db-capabilities",
        &url,
        &document(&["db:main", "db:other"], code),
        &["db:other"],
        |_| {},
    );
    let Outcome::Completed { values } = &report.outcome else {
        panic!("{:?}\n{}", report.outcome, report.stderr);
    };
    assert_eq!(
        values[0],
        json!({
            "main_ok": false, "main": "capability.denied", "missing": "grant", "capability": "db:main",
            "other_ok": false, "other": "db.unknown_connection",
        })
    );
    assert_eq!(report.denied_calls, 1);
    assert_eq!(pg.psql("e2e_capabilities", "select 1"), "1");
}

/// Runs a program and cancels the run once the server is seen to be in the
/// program's long statement, so that it is the statement that is
/// interrupted. Returns the report and how long after the cancellation the
/// run ended.
fn cancelled_in_its_long_statement(
    pg: &'static postgres_server::Server,
    database: &'static str,
    code: &str,
) -> (Report, Duration) {
    let url = pg.database(database);
    let cancel = Arc::new(AtomicBool::new(false));
    let trigger = cancel.clone();
    let canceller = std::thread::spawn(move || {
        let sleeping = format!(
            "select count(*) from pg_stat_activity \
             where datname = '{database}' and state = 'active' and query like '%pg_sleep%'"
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while pg.psql("postgres", &sleeping) == "0" {
            assert!(
                Instant::now() < deadline,
                "the program never reached its long statement"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        trigger.store(true, Ordering::SeqCst);
        Instant::now()
    });
    let report = run_with(
        database,
        &url,
        &document(&["db:main"], code),
        &["db:main"],
        |options| {
            options.cancel = cancel;
            // Long enough that only unwinding can end the run in time.
            options.cancel_grace = Duration::from_secs(60);
        },
    );
    let ended = Instant::now();
    let cancelled_at = canceller.join().unwrap();
    (report, ended.duration_since(cancelled_at))
}

#[test]
fn cancelling_a_run_stops_its_statement_and_pcall_does_not_catch_it() {
    let Some(pg) = postgres_server::server() else {
        return;
    };

    // The statement is the program's last word to the host: if `pcall`
    // caught its cancellation, the program would return normally.
    let (report, took) = cancelled_in_its_long_statement(
        pg,
        "e2e_cancel_caught",
        r#"
function main()
  local conn = db.connect("main")
  pcall(function() return conn:exec("select pg_sleep(30)") end)
  return "survived"
end
"#,
    );
    assert_eq!(report.outcome, Outcome::Cancelled, "{}", report.stderr);
    assert!(
        took < Duration::from_secs(10),
        "the run ended {took:?} after it was cancelled"
    );

    // Inside a transaction, the run unwinds through it and the database is
    // left as the last committed transaction left it.
    let (report, took) = cancelled_in_its_long_statement(
        pg,
        "e2e_cancel_transaction",
        r#"
function main()
  local conn = db.connect("main")
  conn:exec("create table mark (id integer)")
  conn:transaction(function(tx) tx:exec("insert into mark values (1)") end)
  pcall(function()
    return conn:transaction(function(tx)
      tx:exec("insert into mark values (2)")
      pcall(function() return tx:exec("select pg_sleep(30)") end)
      tx:exec("insert into mark values (3)")
    end)
  end)
  return "survived"
end
"#,
    );
    assert_eq!(report.outcome, Outcome::Cancelled, "{}", report.stderr);
    assert!(
        took < Duration::from_secs(10),
        "the run ended {took:?} after it was cancelled"
    );
    assert_eq!(
        pg.psql("e2e_cancel_transaction", "select id from mark"),
        "1"
    );
}

#[test]
fn the_time_limit_of_a_run_ends_a_statement_that_would_outlast_it() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_time_limit");
    // The program takes the statement timeout of its session away and then
    // sleeps for far longer than the run may take.
    let code = r#"
function main()
  local conn = db.connect("main")
  conn:exec("create table mark (id integer)")
  conn:transaction(function(tx)
    tx:exec("insert into mark values (1)")
    tx:exec("set statement_timeout = 0")
    tx:exec("select pg_sleep(600)")
  end)
  return "survived"
end
"#;
    let dir = common::scratch("db-time-limit");
    let source = common::write_document(&dir, "program.prio", &document(&["db:main"], code));
    let output = common::build_file(&source, &dir.join("out")).unwrap_or_else(|e| panic!("{e}"));
    let connections = BTreeMap::from([("main".to_string(), ConnectionConfig::new(&url))]);
    // Somebody watches the server, to know that the limit met the statement
    // and not a program that had not got that far.
    let over = Arc::new(AtomicBool::new(false));
    let run_is_over = over.clone();
    let watcher = std::thread::spawn(move || {
        let sleeping = "select count(*) from pg_stat_activity \
                        where datname = 'e2e_time_limit' and state = 'active' and query like '%pg_sleep%'";
        while !run_is_over.load(Ordering::SeqCst) {
            if pg.psql("postgres", sleeping) != "0" {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    });
    let started = Instant::now();
    let (report, _) = common::run_built_adjusted(
        &output,
        Json::Null,
        &["db:main"],
        vec![Box::new(Db::new(connections))],
        |options| options.limits.wall_seconds = 6,
    );
    let took = started.elapsed();
    over.store(true, Ordering::SeqCst);
    assert!(
        watcher.join().unwrap(),
        "the program did not reach its long statement within the time limit"
    );
    assert_eq!(report.outcome, Outcome::TimedOut, "{}", report.stderr);
    // The run ended when its time was up, not when the statement would have.
    assert!(took < Duration::from_secs(60), "the run took {took:?}");
    // The statement was cancelled, not left running, and its transaction was
    // rolled back.
    let deadline = Instant::now() + Duration::from_secs(10);
    let sessions = "select count(*) from pg_stat_activity where datname = 'e2e_time_limit'";
    while pg.psql("postgres", sessions) != "0" {
        assert!(
            Instant::now() < deadline,
            "a session of the run is still there"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(pg.psql("e2e_time_limit", "select count(*) from mark"), "0");
}

#[test]
fn prio_run_takes_connections_and_grants_from_the_host_configuration() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let url = pg.database("e2e_config");
    let dir = common::scratch("db-config");
    let source = common::write_document(
        &dir,
        "program.prio",
        &document(
            &["db:main"],
            "function main()\n  local conn = db.connect(\"main\")\n  print(conn:query(\"show statement_timeout\")[1].statement_timeout)\n  return conn:query(\"select current_database() as name\")[1].name\nend",
        ),
    );
    let isolation = match common::isolation() {
        Isolation::None => "none",
        Isolation::Bwrap => "bwrap",
    };
    let run = |config: &std::path::Path| {
        let report = dir.join("report.json");
        let _ = std::fs::remove_file(&report);
        let args: Vec<String> = [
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
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = commands::run(&args, &mut out, &mut err);
        let report: Json = std::fs::read(&report)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Json::Null);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
            report,
        )
    };

    // The configuration names the connection and grants it to the subagent
    // of this document.
    let document = source
        .to_str()
        .expect("a test path is UTF-8")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let configured = dir.join("host.toml");
    std::fs::write(
        &configured,
        format!(
            "[connections.main]\nurl = \"{url}\"\nstatement_timeout_ms = 5000\n\n[grants.\"test.db/test\"]\nsource = \"{document}\"\ncapabilities = [\"db:main\"]\n"
        ),
    )
    .unwrap();
    let (code, out, err, report) = run(&configured);
    assert_eq!(code, Ok(0), "{err}");
    assert_eq!(out, "5s\n");
    assert!(
        err.contains("prio: granted by the host configuration: db:main\n"),
        "{err}"
    );
    assert_eq!(report["status"], "completed");
    assert_eq!(report["detail"]["values"], json!(["e2e_config"]));

    // The grant is for one subagent. Another gets nothing from it, and the
    // connection alone opens nothing.
    let ungranted = dir.join("ungranted.toml");
    std::fs::write(
        &ungranted,
        format!(
            "[connections.main]\nurl = \"{url}\"\n\n[grants.\"test.db/another\"]\nsource = \"{document}\"\ncapabilities = [\"db:main\"]\n"
        ),
    )
    .unwrap();
    let (code, out, _, report) = run(&ungranted);
    assert_eq!(code, Ok(1));
    assert_eq!(out, "");
    assert_eq!(report["status"], "failed");
    assert_eq!(report["detail"]["error"]["kind"], "capability.denied");
    assert_eq!(report["detail"]["error"]["missing"], "grant");
    assert_eq!(report["denied_calls"], 1);

    // A configuration that is wrong stops the run before it starts, and a
    // path that was asked for must exist.
    let misspelt = dir.join("misspelt.toml");
    std::fs::write(&misspelt, format!("[conections.main]\nurl = \"{url}\"\n")).unwrap();
    let (code, out, _, report) = run(&misspelt);
    let problem = code.unwrap_err();
    assert!(problem.contains("unknown key 'conections'"), "{problem}");
    assert!(problem.contains("misspelt.toml:1:2:"), "{problem}");
    assert_eq!((out.as_str(), &report), ("", &Json::Null));
    let (code, _, _, _) = run(&dir.join("absent.toml"));
    assert!(
        code.unwrap_err()
            .starts_with("cannot read the host configuration"),
        "a configuration that does not exist"
    );
}
