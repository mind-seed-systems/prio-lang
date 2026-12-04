//! The `db` namespace against a real PostgreSQL server.
//!
//! Each test calls the module the way the host does, through the `Module`
//! trait with the context of a run, and has a database of its own.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prio_host::modules::core::sha256_hex;
use prio_host::modules::db::{self, Db};
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

/// A run, as much of it as a module sees.
struct Run {
    db: Db,
    authority: Authority,
    manifest: Json,
    open_transactions: usize,
    cancel: Arc<AtomicBool>,
}

impl Run {
    /// A run that may use the connection `main`.
    fn new(url: &str) -> Run {
        Run::with(
            [("main", ConnectionConfig::new(url))],
            &["db:main"],
            &["db:main"],
        )
    }

    fn with<const N: usize>(
        connections: [(&str, ConnectionConfig); N],
        requested: &[&str],
        granted: &[&str],
    ) -> Run {
        let connections: BTreeMap<String, ConnectionConfig> = connections
            .into_iter()
            .map(|(name, config)| (name.to_string(), config))
            .collect();
        Run {
            db: Db::new(connections),
            authority: Authority {
                requested: Capabilities::parse(requested),
                granted: Capabilities::parse(granted),
            },
            manifest: Json::Null,
            open_transactions: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn call(&mut self, function: &str, args: &[Json]) -> Result<Vec<Json>, HostError> {
        let mut context = Context {
            authority: &self.authority,
            manifest: &self.manifest,
            run_id: "run-test",
            out_dir: None,
            open_transactions: &mut self.open_transactions,
            cancel: &self.cancel,
            document: None,
        };
        self.db.call(function, args, &mut context)
    }

    fn connect(&mut self) -> Json {
        self.call("db.connect", &[json!("main")])
            .unwrap_or_else(|error| panic!("{error}"))
            .remove(0)
    }

    /// `{columns, rows}`.
    fn query(&mut self, conn: &Json, sql: &str, params: Json) -> Result<Json, HostError> {
        self.call("db.query", &[conn.clone(), json!(sql), params])
            .map(|mut values| values.remove(0))
    }

    fn rows(&mut self, conn: &Json, sql: &str, params: Json) -> Vec<Json> {
        let result = self
            .query(conn, sql, params)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        result["rows"].as_array().expect("rows").clone()
    }

    /// The column `v` of the only row; `null` when it is absent.
    fn value(&mut self, conn: &Json, sql: &str, params: Json) -> Json {
        let rows = self.rows(conn, sql, params);
        assert_eq!(rows.len(), 1, "{sql}");
        rows[0].get("v").cloned().unwrap_or(Json::Null)
    }

    fn exec(&mut self, conn: &Json, sql: &str, params: Json) -> Result<Json, HostError> {
        self.call("db.exec", &[conn.clone(), json!(sql), params])
            .map(|mut values| values.remove(0))
    }

    fn run(&mut self, conn: &Json, sql: &str) {
        self.exec(conn, sql, json!([]))
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    /// `db.begin`, `db.commit`, `db.rollback`, `db.close`.
    fn on(&mut self, function: &str, conn: &Json) -> Result<(), HostError> {
        self.call(function, std::slice::from_ref(conn))
            .map(|values| {
                assert!(values.is_empty(), "{function} returns nothing");
            })
    }

    fn migrate(&mut self, conn: &Json, set: &str, steps: Json) -> Result<Json, HostError> {
        self.call("db.migrate", &[conn.clone(), json!(set), steps])
            .map(|mut values| values.remove(0))
    }

    fn failure(&mut self, conn: &Json, sql: &str, params: Json) -> HostError {
        match self.query(conn, sql, params) {
            Ok(result) => panic!("{sql} was expected to fail and returned {result}"),
            Err(error) => error,
        }
    }
}

fn step(version: i64, name: &str, sql: &str) -> Json {
    json!({"version": version, "name": name, "sql": sql})
}

/// Waits until no session is connected to a database. A server ends a
/// session a moment after its connection closes, not at the same instant.
fn no_session_remains(pg: &support::Server, database: &str) {
    let sessions = format!("select count(*) from pg_stat_activity where datname = '{database}'");
    let deadline = Instant::now() + Duration::from_secs(10);
    while pg.psql("postgres", &sessions) != "0" {
        assert!(
            Instant::now() < deadline,
            "sessions are still connected to {database}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ----- connections and capabilities ---------------------------------------

#[test]
fn a_connection_needs_the_capability_requested_and_granted() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("capabilities");
    let main = || [("main", ConnectionConfig::new(&url))];

    // Granted, but the contract did not ask.
    let mut run = Run::with(main(), &[], &["db:main"]);
    let error = run.call("db.connect", &[json!("main")]).unwrap_err();
    assert_eq!(error.kind, "capability.denied");
    assert_eq!(error.detail["missing"], "request");
    assert_eq!(error.detail["capability"], "db:main");
    assert_eq!(run.db.open_connections(), 0);

    // Asked for, but the host did not grant.
    let mut run = Run::with(main(), &["db:main"], &[]);
    let error = run.call("db.connect", &[json!("main")]).unwrap_err();
    assert_eq!(error.kind, "capability.denied");
    assert_eq!(error.detail["missing"], "grant");
    assert_eq!(run.db.open_connections(), 0);

    // Both: the call happens, and the program gets a handle and nothing else.
    let mut run = Run::with(main(), &["db:main"], &["db:*"]);
    let handle = run.connect();
    assert_eq!(
        handle,
        json!({"$prio": "handle", "class": "db.conn", "id": 1})
    );
    assert_eq!(
        run.value(&handle, "select current_database() as v", json!([])),
        "capabilities"
    );

    // A name the host does not know is told apart only for a program that
    // may use it: without the capability the answer is the same as for a
    // connection that exists.
    let mut run = Run::with(main(), &["db:*"], &["db:*"]);
    let error = run.call("db.connect", &[json!("other")]).unwrap_err();
    assert_eq!(error.kind, "db.unknown_connection");
    assert_eq!(error.detail["connection"], "other");
    let mut run = Run::with(main(), &["db:main"], &["db:main"]);
    let error = run.call("db.connect", &[json!("other")]).unwrap_err();
    assert_eq!(error.kind, "capability.denied");

    // The capability is checked at every call, not only when connecting.
    let mut run = Run::new(&url);
    let handle = run.connect();
    run.authority.granted = Capabilities::parse::<&str>(&[]);
    for (function, args) in [
        ("db.query", vec![handle.clone(), json!("select 1 as v")]),
        ("db.exec", vec![handle.clone(), json!("select 1")]),
        ("db.begin", vec![handle.clone()]),
        ("db.migrate", vec![handle.clone(), json!("set"), json!([])]),
    ] {
        let error = run.call(function, &args).unwrap_err();
        assert_eq!(error.kind, "capability.denied", "{function}");
    }
    assert_eq!(
        run.call("db.connect", &[json!(7)]).unwrap_err().kind,
        "host.bad_argument"
    );
}

#[test]
fn a_server_that_cannot_be_reached_is_unavailable() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("unavailable");

    // No such database: the server refuses, and says with which SQLSTATE.
    let mut run = Run::new(&pg.url("no_such_database"));
    let error = run.call("db.connect", &[json!("main")]).unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    assert!(error.retryable);
    assert_eq!(error.detail["sqlstate"], "3D000");
    assert_eq!(error.detail["connection"], "main");

    // No server at all.
    let nowhere = url.replace("prio-pg-", "prio-pg-nowhere-");
    let mut run = Run::new(&nowhere);
    let error = run.call("db.connect", &[json!("main")]).unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    assert!(error.retryable);
    assert!(!error.detail.contains_key("sqlstate"));
    // The program is told that it failed, not where the host tried.
    assert!(!error.message.contains("prio-pg-"), "{}", error.message);
    assert_eq!(run.db.open_connections(), 0);

    // Required TLS without the host's trust bundle is refused before connecting.
    let mut run = Run::new(&format!("{url}&sslmode=require"));
    let error = run.call("db.connect", &[json!("main")]).unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    assert!(error.message.contains("tls_ca_file"), "{}", error.message);
}

#[test]
fn handles_are_good_for_open_connections_only() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("handles"));
    let first = run.connect();
    let second = run.connect();
    assert_ne!(first, second);
    assert_eq!(run.db.open_connections(), 2);

    run.on("db.close", &first).unwrap();
    assert_eq!(run.db.open_connections(), 1);
    for function in ["db.begin", "db.commit", "db.rollback", "db.close"] {
        assert_eq!(run.on(function, &first).unwrap_err().kind, "db.bad_handle");
    }
    assert_eq!(
        run.failure(&first, "select 1 as v", json!([])).kind,
        "db.bad_handle"
    );
    let never = json!({"$prio": "handle", "class": "db.conn", "id": 99});
    assert_eq!(
        run.failure(&never, "select 1 as v", json!([])).kind,
        "db.bad_handle"
    );
    assert_eq!(
        run.failure(&json!("main"), "select 1 as v", json!([])).kind,
        "host.bad_argument"
    );
    // The other connection is not affected.
    assert_eq!(run.value(&second, "select 1 as v", json!([])), 1);
    assert_eq!(
        run.call("db.transaction", std::slice::from_ref(&second))
            .unwrap_err()
            .kind,
        "host.unavailable"
    );
}

// ----- values ---------------------------------------------------------------

#[test]
fn every_type_of_the_table_crosses_in_both_directions() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("types"));
    let conn = run.connect();
    // The type, the value sent, the value expected back, and what the server
    // itself prints for what it received.
    let cases = [
        ("boolean", json!(true), json!(true), "true"),
        ("boolean", json!(false), json!(false), "false"),
        ("smallint", json!(-32768), json!(-32768), "-32768"),
        (
            "integer",
            json!(2147483647),
            json!(2147483647),
            "2147483647",
        ),
        (
            "bigint",
            json!(i64::MIN),
            json!(i64::MIN),
            "-9223372036854775808",
        ),
        (
            "bigint",
            json!(i64::MAX),
            json!(i64::MAX),
            "9223372036854775807",
        ),
        ("real", json!(1.5), json!(1.5), "1.5"),
        ("real", json!(3), json!(3.0), "3"),
        ("double precision", json!(0.1), json!(0.1), "0.1"),
        ("double precision", json!(-7), json!(-7.0), "-7"),
        ("double precision", json!(1e300), json!(1e300), "1e+300"),
        (
            "double precision",
            json!(0.30000000000000004),
            json!(0.30000000000000004),
            "0.30000000000000004",
        ),
        ("numeric", json!("12.50"), json!("12.50"), "12.50"),
        ("numeric", json!(42), json!("42"), "42"),
        (
            "numeric",
            json!(i64::MIN),
            json!("-9223372036854775808"),
            "-9223372036854775808",
        ),
        ("numeric", json!("-0.000"), json!("0.000"), "0.000"),
        (
            "numeric",
            json!("-123456789012345678901234567890.123456789012345678901234567890"),
            json!("-123456789012345678901234567890.123456789012345678901234567890"),
            "-123456789012345678901234567890.123456789012345678901234567890",
        ),
        (
            "text",
            json!("héllo ✓ 'quoted' \\ \n"),
            json!("héllo ✓ 'quoted' \\ \n"),
            "héllo ✓ 'quoted' \\ \n",
        ),
        ("text", json!(""), json!(""), ""),
        ("varchar", json!("v"), json!("v"), "v"),
        ("name", json!("n"), json!("n"), "n"),
        (
            "timestamptz",
            json!("2026-01-02T03:04:05+01:00"),
            json!("2026-01-02T02:04:05Z"),
            "2026-01-02 02:04:05+00",
        ),
        (
            "timestamptz",
            json!("2026-01-02T03:04:05.123456Z"),
            json!("2026-01-02T03:04:05.123456Z"),
            "2026-01-02 03:04:05.123456+00",
        ),
        (
            "timestamptz",
            json!("1969-12-31T23:59:59.5Z"),
            json!("1969-12-31T23:59:59.500000Z"),
            "1969-12-31 23:59:59.5+00",
        ),
        (
            "timestamp",
            json!("2026-01-02T03:04:05"),
            json!("2026-01-02T03:04:05"),
            "2026-01-02 03:04:05",
        ),
        (
            "timestamp",
            json!("1999-12-31T23:59:59.000001"),
            json!("1999-12-31T23:59:59.000001"),
            "1999-12-31 23:59:59.000001",
        ),
        (
            "date",
            json!("2024-02-29"),
            json!("2024-02-29"),
            "2024-02-29",
        ),
        (
            "date",
            json!("0001-01-01"),
            json!("0001-01-01"),
            "0001-01-01",
        ),
        (
            "date",
            json!("9999-12-31"),
            json!("9999-12-31"),
            "9999-12-31",
        ),
        (
            "uuid",
            json!("0B0E7A52-6F4C-4D5E-9A3B-1C2D3E4F5A6B"),
            json!("0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b"),
            "0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b",
        ),
    ];
    for (ty, sent, expected, printed) in cases {
        let rows = run.rows(
            &conn,
            &format!("select $1::{ty} as v, ($1::{ty})::text as t"),
            json!([sent]),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["v"], expected, "{ty} {sent}");
        assert_eq!(rows[0]["t"], printed, "{ty} {sent}");
        // An integer and a float stay what they are.
        assert_eq!(
            rows[0]["v"].is_f64(),
            expected.is_f64(),
            "{ty} {sent} came back as {}",
            rows[0]["v"]
        );
    }
}

#[test]
fn json_values_keep_their_shape() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("json"));
    let conn = run.connect();
    let value = json!({
        "list": [1, 2.5, null, "x", [], {}],
        "record": {"flag": true, "nothing": null},
        "integer": 1,
        "float": 1.0,
        "large": 9223372036854775807i64,
    });
    for ty in ["json", "jsonb"] {
        let back = run.value(&conn, &format!("select $1::{ty} as v"), json!([value]));
        assert_eq!(back, value, "{ty}");
        assert!(back["integer"].is_i64(), "{ty}");
        assert!(back["float"].is_f64(), "{ty}");
        // Any value is JSON, not only a record.
        for scalar in [
            json!("text"),
            json!(3),
            json!(2.5),
            json!(true),
            json!([1, 2]),
        ] {
            let back = run.value(&conn, &format!("select $1::{ty} as v"), json!([scalar]));
            assert_eq!(back, scalar, "{ty}");
        }
    }
    // What the server holds is what the program sees.
    assert_eq!(
        run.value(
            &conn,
            "select '{\"b\": [1, 1.50], \"a\": null}'::jsonb as v",
            json!([])
        ),
        json!({"a": null, "b": [1, 1.5]})
    );
    // A value that is not data at the boundary is refused, in both directions.
    let handle = json!({"$prio": "handle", "class": "db.conn", "id": 1});
    let error = run.failure(&conn, "select $1::jsonb as v", json!([handle]));
    assert_eq!(error.kind, "db.bad_parameter");
    let error = run.failure(
        &conn,
        "select '{\"inner\": {\"$prio\": \"handle\", \"class\": \"db.conn\", \"id\": 1}}'::jsonb as v",
        json!([]),
    );
    assert_eq!(error.kind, "db.unrepresentable");
    assert_eq!(error.detail["column"], "v");
    let deep = format!("{}1{}", "[".repeat(101), "]".repeat(101));
    let error = run.failure(&conn, &format!("select '{deep}'::json as v"), json!([]));
    assert_eq!(error.kind, "db.unrepresentable");
    let shallow = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    assert!(
        run.query(&conn, &format!("select '{shallow}'::json as v"), json!([]))
            .is_ok()
    );
    // A number no float can hold.
    let error = run.failure(&conn, "select '1e400'::json as v", json!([]));
    assert_eq!(error.kind, "db.unrepresentable");
}

#[test]
fn null_is_absent_from_its_row_and_the_columns_say_what_was_selected() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("nulls"));
    let conn = run.connect();
    let result = run
        .query(
            &conn,
            "select x as a, null::text as b, x * 2 as c from generate_series(1, 2) x",
            json!([]),
        )
        .unwrap();
    assert_eq!(
        result,
        json!({"columns": ["a", "b", "c"], "rows": [{"a": 1, "c": 2}, {"a": 2, "c": 4}]})
    );
    // The fields of a row are in the order of the columns.
    let row = result["rows"][0].as_object().unwrap();
    assert_eq!(row.keys().collect::<Vec<_>>(), ["a", "c"]);
    // A row of nothing but NULL is an empty record, and no rows is no rows.
    let result = run
        .query(&conn, "select null::integer as a", json!([]))
        .unwrap();
    assert_eq!(result, json!({"columns": ["a"], "rows": [{}]}));
    let result = run
        .query(&conn, "select 1 as a where false", json!([]))
        .unwrap();
    assert_eq!(result, json!({"columns": ["a"], "rows": []}));
    // A statement that returns no columns has none.
    run.run(&conn, "create table t (id integer)");
    let result = run
        .query(&conn, "insert into t values (1)", json!([]))
        .unwrap();
    assert_eq!(result, json!({"columns": [], "rows": []}));

    // nil is NULL on the way in: given, in a hole, or not given at all.
    let sql = "select $1::integer is null as a, $2::text is null as b, $3::date is null as c";
    for params in [
        json!([null, null, null]),
        json!([]),
        json!({}),
        Json::Null,
        json!([null]),
    ] {
        let rows = run.rows(&conn, sql, params);
        assert_eq!(rows, [json!({"a": true, "b": true, "c": true})]);
    }
    assert_eq!(
        run.rows(&conn, sql, json!([1, null, "2026-01-02"])),
        [json!({"a": false, "b": true, "c": false})]
    );
    // The parameters may also be left out of the call.
    let values = run
        .call(
            "db.query",
            &[conn.clone(), json!("select $1::integer is null as v")],
        )
        .unwrap();
    assert_eq!(values[0]["rows"], json!([{"v": true}]));
    // More values than the statement has parameters is a mistake.
    let error = run.failure(&conn, "select $1::integer as v", json!([1, 2]));
    assert_eq!(error.kind, "db.bad_parameter");
    assert_eq!(error.detail["parameters"], 1);
    assert_eq!(error.detail["given"], 2);
    let error = run.failure(&conn, "select 1 as v", json!(["x"]));
    assert_eq!(error.kind, "db.bad_parameter");
    assert_eq!(
        run.failure(&conn, "select 1 as v", json!("x")).kind,
        "host.bad_argument"
    );
}

#[test]
fn arrays_are_lists() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("arrays"));
    let conn = run.connect();
    let cases = [
        ("integer[]", json!([1, null, 3]), "{1,NULL,3}"),
        ("smallint[]", json!([-1]), "{-1}"),
        (
            "bigint[]",
            json!([9223372036854775807i64]),
            "{9223372036854775807}",
        ),
        ("boolean[]", json!([true, false, null]), "{t,f,NULL}"),
        ("double precision[]", json!([1.5, -0.25]), "{1.5,-0.25}"),
        ("numeric[]", json!(["1.50", "-2", null]), "{1.50,-2,NULL}"),
        (
            "text[]",
            json!(["plain", "with, comma", "with \"quote\"", "", "NULL", null]),
            "{plain,\"with, comma\",\"with \\\"quote\\\"\",\"\",\"NULL\",NULL}",
        ),
        ("varchar[]", json!(["a"]), "{a}"),
        ("date[]", json!(["2026-01-02", null]), "{2026-01-02,NULL}"),
        (
            "timestamp[]",
            json!(["2026-01-02T03:04:05"]),
            "{\"2026-01-02 03:04:05\"}",
        ),
        (
            "uuid[]",
            json!(["0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b"]),
            "{0b0e7a52-6f4c-4d5e-9a3b-1c2d3e4f5a6b}",
        ),
        ("integer[]", json!([]), "{}"),
    ];
    for (ty, list, printed) in cases {
        let rows = run.rows(
            &conn,
            &format!("select $1::{ty} as v, ($1::{ty})::text as t"),
            json!([list]),
        );
        assert_eq!(rows[0]["v"], list, "{ty}");
        assert_eq!(rows[0]["t"], printed, "{ty}");
    }
    assert_eq!(
        run.value(
            &conn,
            "select $1::timestamptz[] as v",
            json!([["2026-01-02T03:04:05+01:00", null]])
        ),
        json!(["2026-01-02T02:04:05Z", null])
    );
    assert_eq!(
        run.value(
            &conn,
            "select $1::jsonb[] as v",
            json!([[{"a": 1}, [1, 2], "x", null]])
        ),
        json!([{"a": 1}, [1, 2], "x", null])
    );
    // An empty table has no shape: it is an empty list where a list is expected.
    assert_eq!(
        run.value(&conn, "select $1::text[] as v", json!([{}])),
        json!([])
    );
    // A list position counts from one whatever the array's own bounds are.
    assert_eq!(
        run.value(&conn, "select '[0:1]={5,6}'::integer[] as v", json!([])),
        json!([5, 6])
    );

    let error = run.failure(&conn, "select $1::integer[] as v", json!([[1, "two"]]));
    assert_eq!(error.kind, "db.bad_parameter");
    assert_eq!(error.detail["position"], 1);
    assert_eq!(error.detail["type"], "integer[]");
    assert!(
        error.message.starts_with("element 2 of parameter 1"),
        "{}",
        error.message
    );
    let error = run.failure(&conn, "select $1::integer[] as v", json!([5]));
    assert_eq!(error.kind, "db.bad_parameter");
    // Only one dimension has a list form.
    let error = run.failure(
        &conn,
        "select '{{1,2},{3,4}}'::integer[] as grid",
        json!([]),
    );
    assert_eq!(error.kind, "db.unsupported_type");
    assert_eq!(error.detail["column"], "grid");
    assert_eq!(error.detail["type"], "integer[]");
    let error = run.failure(
        &conn,
        "select '{1.5,NaN}'::double precision[] as v",
        json!([]),
    );
    assert_eq!(error.kind, "db.unrepresentable");
    assert!(error.message.contains("element 2"), "{}", error.message);
}

#[test]
fn numerics_are_exactly_what_postgresql_prints() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("numerics"));
    let conn = run.connect();
    // The server computes values of many sizes and scales, and prints them
    // itself; the host must arrive at the same text from the wire form.
    let rows = run.rows(
        &conn,
        "select x as v, x::text as t from (
           select (i::numeric ^ 9) / 1000003 * (case when i % 2 = 0 then -1 else 1 end) as x
             from generate_series(1, 150) i
           union all select (10::numeric ^ i) / 7 from generate_series(-40, 60) i
           union all select round(1 / (3::numeric ^ i), i) from generate_series(0, 60) i
           union all select i::numeric / 10000 from generate_series(-12000, 12000, 250) i
           union all select (i::numeric * 10000) ^ 3 from generate_series(-5, 5) i
           union all select x from (values
             (0::numeric), (0.0), (0.00000), (1.0000), (-1.10), (10000), (9999.9999),
             (100000000), (0.0001), (0.00010000), (1e-30::numeric), (-1e30::numeric),
             (12345678901234567890.123456789012345678901234567890),
             ('NaN'::numeric), ('Infinity'::numeric), ('-Infinity'::numeric)) as special(x)
         ) as numbers",
        json!([]),
    );
    assert!(rows.len() > 400, "{}", rows.len());
    for row in &rows {
        assert_eq!(row["v"], row["t"]);
        assert!(row["v"].is_string());
    }
    // A column declared with a scale pads to it.
    run.run(&conn, "create table price (amount numeric(12, 4))");
    run.exec(
        &conn,
        "insert into price values ($1), ($2), ($3)",
        json!(["12.5", 3, "-0.00001"]),
    )
    .unwrap();
    assert_eq!(
        run.rows(
            &conn,
            "select amount as v from price order by amount",
            json!([])
        ),
        [
            json!({"v": "0.0000"}),
            json!({"v": "3.0000"}),
            json!({"v": "12.5000"})
        ]
    );
    // What is sent arrives digit for digit, and the server prints the same.
    for text in [
        "0",
        "7",
        "-7",
        "12.50",
        "0.1",
        "0.0001",
        "0.00010",
        "99999999.99999999",
        "10000.0001",
        "1000000000000000000000000000000000000000000000000",
        "-0.000000000000000000000000000000000000000000000001",
        "79228162514264337593543950336.0000000000000000000000000000001",
    ] {
        assert_eq!(
            run.value(&conn, "select ($1::numeric)::text as v", json!([text])),
            text
        );
        assert_eq!(
            run.value(&conn, "select $1::numeric as v", json!([text])),
            text
        );
    }
    assert_eq!(
        run.value(&conn, "select $1::numeric as v", json!(["007.50"])),
        "7.50"
    );
    // Neither a float nor text that is not a decimal becomes a numeric.
    for refused in [
        json!(12.5),
        json!("12,5"),
        json!("1e3"),
        json!("NaN"),
        json!(" 1"),
        json!(true),
    ] {
        let error = run.failure(&conn, "select $1::numeric as v", json!([refused]));
        assert_eq!(error.kind, "db.bad_parameter", "{refused}");
        assert_eq!(error.detail["type"], "numeric");
    }
}

#[test]
fn timestamps_are_instants_in_utc_whatever_the_session_says() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("timestamps"));
    let conn = run.connect();
    run.run(&conn, "set timezone = 'Asia/Tokyo'");
    assert_eq!(
        run.value(
            &conn,
            "select '2026-06-01 12:00:00+02'::timestamptz as v",
            json!([])
        ),
        "2026-06-01T10:00:00Z"
    );
    // The session's zone decides how a timestamp without one is read by the
    // server, never how an instant crosses the boundary.
    assert_eq!(
        run.value(
            &conn,
            "select '2026-06-01 12:00:00'::timestamptz as v",
            json!([])
        ),
        "2026-06-01T03:00:00Z"
    );
    assert_eq!(
        run.value(
            &conn,
            "select ($1::timestamptz)::text as v",
            json!(["2026-06-01T10:00:00Z"])
        ),
        "2026-06-01 19:00:00+09"
    );
    assert_eq!(
        run.value(
            &conn,
            "select '2026-06-01 12:00:00.25'::timestamp as v",
            json!([])
        ),
        "2026-06-01T12:00:00.250000"
    );
    // The server agrees with the host about every day of a long span.
    let rows = run.rows(
        &conn,
        "select d::date as v, to_char(d, 'YYYY-MM-DD') as t,
                d::timestamp as stamp, to_char(d, 'YYYY-MM-DD\"T\"HH24:MI:SS') as stamp_text
           from generate_series('0001-01-01'::timestamp, '9999-12-31'::timestamp, '977 days 5 hours 3 seconds') d",
        json!([]),
    );
    assert!(rows.len() > 3000);
    for row in &rows {
        assert_eq!(row["v"], row["t"]);
        assert_eq!(row["stamp"], row["stamp_text"]);
    }
    // What the forms cannot write does not cross.
    for sql in [
        "select 'infinity'::timestamptz as v",
        "select '-infinity'::timestamp as v",
        "select 'infinity'::date as v",
        "select '0044-03-15 BC'::date as v",
        "select '10000-01-01'::date as v",
        "select '0001-01-01 00:00:00+01'::timestamptz as v",
        "select '10000-01-01 00:00:00'::timestamp as v",
    ] {
        let error = run.failure(&conn, sql, json!([]));
        assert_eq!(error.kind, "db.unrepresentable", "{sql}");
        assert_eq!(error.detail["column"], "v");
    }
    for (ty, refused) in [
        ("timestamptz", json!("2026-01-02T03:04:05")),
        ("timestamptz", json!("2026-01-02 03:04:05Z")),
        ("timestamptz", json!("2026-01-02T03:04:05.1234567Z")),
        ("timestamptz", json!("2026-02-30T00:00:00Z")),
        ("timestamptz", json!(1767323045)),
        ("timestamp", json!("2026-01-02T03:04:05Z")),
        ("timestamp", json!("2026-01-02")),
        ("date", json!("2026-01-02T00:00:00")),
        ("date", json!("02.01.2026")),
        ("date", json!("0000-01-01")),
        ("uuid", json!("not-a-uuid")),
        ("uuid", json!("0b0e7a526f4c4d5e9a3b1c2d3e4f5a6b")),
        ("text", json!(5)),
        ("boolean", json!("true")),
        ("boolean", json!(1)),
    ] {
        let error = run.failure(&conn, &format!("select $1::{ty} as v"), json!([refused]));
        assert_eq!(error.kind, "db.bad_parameter", "{ty} {refused}");
        assert_eq!(error.detail["type"], ty);
        assert_eq!(error.detail["position"], 1);
    }
}

#[test]
fn integers_out_of_range_are_refused_before_the_statement_runs() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("ranges"));
    let conn = run.connect();
    run.run(
        &conn,
        "create table n (small smallint, medium integer, big bigint)",
    );
    for (column, value) in [
        ("small", json!(32768)),
        ("small", json!(-32769)),
        ("medium", json!(2147483648i64)),
        ("medium", json!(-2147483649i64)),
        ("big", json!(9223372036854775808u64)),
        ("small", json!(1.0)),
        ("medium", json!("1")),
        ("big", json!(1.5)),
    ] {
        let error = run
            .exec(
                &conn,
                &format!("insert into n ({column}) values ($1)"),
                json!([value]),
            )
            .unwrap_err();
        assert_eq!(error.kind, "db.bad_parameter", "{column} {value}");
        assert_eq!(error.detail["position"], 1);
        assert!(!error.retryable);
    }
    // The second of two parameters is the one named.
    let error = run
        .exec(
            &conn,
            "insert into n (medium, small) values ($1, $2)",
            json!([1, 70000]),
        )
        .unwrap_err();
    assert_eq!(error.detail["position"], 2);
    assert_eq!(error.detail["type"], "smallint");
    assert_eq!(
        run.value(&conn, "select count(*) as v from n", json!([])),
        0
    );
    // The limits themselves fit.
    run.exec(
        &conn,
        "insert into n values ($1, $2, $3)",
        json!([32767, -2147483648i64, i64::MAX]),
    )
    .unwrap();
    // A real that would become an infinity or a zero is refused too.
    for value in [json!(1e39), json!(-1e39), json!(1e-46)] {
        let error = run.failure(&conn, "select $1::real as v", json!([value]));
        assert_eq!(error.kind, "db.bad_parameter", "{value}");
    }
    assert_eq!(
        run.value(&conn, "select $1::real as v", json!([3.4e38])),
        f64::from(3.4e38_f32)
    );
}

#[test]
fn floats_that_are_not_finite_cannot_cross() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("floats"));
    let conn = run.connect();
    for sql in [
        "select 'NaN'::double precision as v",
        "select 'Infinity'::double precision as v",
        "select '-Infinity'::real as v",
        "select 'NaN'::real as v",
    ] {
        let error = run.failure(&conn, sql, json!([]));
        assert_eq!(error.kind, "db.unrepresentable", "{sql}");
        assert_eq!(error.detail["column"], "v");
        assert!(!error.retryable);
    }
    // The connection is as good as before.
    assert_eq!(
        run.value(&conn, "select 2.5::double precision as v", json!([])),
        2.5
    );
    // A real is the double precision with the same value.
    let tenth = run.value(&conn, "select 0.1::real as v", json!([]));
    assert_eq!(tenth, f64::from(0.1_f32));
    assert_ne!(tenth, 0.1);
}

#[test]
fn a_type_without_a_prio_form_is_named_before_the_statement_runs() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("unsupported"));
    let conn = run.connect();
    run.run(&conn, "create type mood as enum ('calm', 'busy')");
    run.run(
        &conn,
        "create table event (id integer, span interval, state mood)",
    );
    for (sql, column, ty) in [
        ("select '1 day'::interval as span", "span", "interval"),
        ("select 'x'::bytea as bytes", "bytes", "bytea"),
        ("select 'x'::character(3) as padded", "padded", "character"),
        ("select 1::oid as o", "o", "oid"),
        ("select now()::time as t", "t", "time"),
        ("select 'calm'::mood as state", "state", "mood"),
        ("select array['calm'::mood] as states", "states", "mood[]"),
        ("select pg_sleep(0)", "pg_sleep", "void"),
        ("select 1 as a, '1 day'::interval as b", "b", "interval"),
    ] {
        let error = run.failure(&conn, sql, json!([]));
        assert_eq!(error.kind, "db.unsupported_type", "{sql}");
        assert_eq!(error.detail["column"], column, "{sql}");
        assert_eq!(error.detail["type"], ty, "{sql}");
    }
    // The statement did not run: nothing was inserted.
    let error = run.failure(
        &conn,
        "insert into event values (1, '1 hour', 'calm') returning id, span",
        json!([]),
    );
    assert_eq!(error.kind, "db.unsupported_type");
    assert_eq!(
        run.value(&conn, "select count(*) as v from event", json!([])),
        0
    );
    // Cast in SQL, as the message says.
    assert_eq!(
        run.value(&conn, "select '1 day'::interval::text as v", json!([])),
        "1 day"
    );
    // A parameter of such a type cannot be sent, except as NULL.
    let error = run.failure(&conn, "select ($1::interval)::text as v", json!(["1 day"]));
    assert_eq!(error.kind, "db.bad_parameter");
    assert_eq!(error.detail["type"], "interval");
    assert_eq!(
        run.value(&conn, "select ($1::interval) is null as v", json!([null])),
        true
    );
    assert_eq!(
        run.value(
            &conn,
            "select ($1::text::interval)::text as v",
            json!(["1 day"])
        ),
        "1 day"
    );
    // `db.exec` returns no values, so the types of a result do not matter.
    assert_eq!(
        run.exec(&conn, "select '1 day'::interval", json!([]))
            .unwrap(),
        1
    );
}

#[test]
fn a_record_cannot_hold_two_columns_of_one_name() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("columns"));
    let conn = run.connect();
    run.run(&conn, "create table t (id integer primary key)");
    let error = run.failure(&conn, "select 1 as a, 2 as b, 3 as a", json!([]));
    assert_eq!(error.kind, "db.duplicate_column");
    assert_eq!(error.detail["column"], "a");
    // Two expressions without a name have the same one.
    let error = run.failure(&conn, "select 1, 2", json!([]));
    assert_eq!(error.kind, "db.duplicate_column");
    assert_eq!(error.detail["column"], "?column?");
    let error = run.failure(&conn, "select 1 as \"$prio\"", json!([]));
    assert_eq!(error.kind, "db.unrepresentable");
    // Nothing ran.
    let error = run.failure(
        &conn,
        "insert into t values (1) returning id, id",
        json!([]),
    );
    assert_eq!(error.kind, "db.duplicate_column");
    assert_eq!(
        run.value(&conn, "select count(*) as v from t", json!([])),
        0
    );
    assert_eq!(
        run.rows(&conn, "select 1 as a, 2 as \"A\"", json!([])),
        [json!({"a": 1, "A": 2})]
    );
}

#[test]
fn exec_returns_the_number_of_rows_affected() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("exec"));
    let conn = run.connect();
    assert_eq!(
        run.exec(&conn, "create table t (id integer, label text)", json!([]))
            .unwrap(),
        0
    );
    let inserted = run
        .exec(
            &conn,
            "insert into t values ($1, $2), ($3, $4), ($5, $6)",
            json!([1, "a", 2, "b", 3, null]),
        )
        .unwrap();
    assert_eq!(inserted, 3);
    assert!(inserted.is_i64());
    assert_eq!(
        run.exec(&conn, "update t set label = 'x' where id > $1", json!([1]))
            .unwrap(),
        2
    );
    assert_eq!(
        run.exec(&conn, "delete from t where id = $1", json!([99]))
            .unwrap(),
        0
    );
    assert_eq!(run.exec(&conn, "select * from t", json!([])).unwrap(), 3);
    // One statement at a time: the text of a second one is not run.
    let error = run
        .exec(&conn, "delete from t; delete from t", json!([]))
        .unwrap_err();
    assert_eq!(error.kind, "db.syntax");
    assert_eq!(
        run.value(&conn, "select count(*) as v from t", json!([])),
        3
    );
    // A value is never part of the statement's text.
    let hostile = "x'); drop table t; --";
    run.exec(&conn, "insert into t values ($1, $2)", json!([4, hostile]))
        .unwrap();
    assert_eq!(
        run.value(&conn, "select label as v from t where id = 4", json!([])),
        hostile
    );
}

// ----- errors ---------------------------------------------------------------

#[test]
fn server_errors_have_kinds_and_sqlstates() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("errors"));
    let conn = run.connect();
    run.run(&conn, "create table owner (id integer primary key)");
    run.run(
        &conn,
        "create table item (
            id integer primary key,
            title text not null,
            amount integer constraint amount_is_positive check (amount > 0),
            owner integer constraint item_owner references owner (id))",
    );
    run.run(&conn, "insert into item (id, title) values (1, 'one')");
    for (sql, sqlstate, constraint) in [
        (
            "insert into item (id, title) values (1, 'again')",
            "23505",
            Some("item_pkey"),
        ),
        ("insert into item (id) values (2)", "23502", None),
        (
            "insert into item (id, title, amount) values (3, 'x', 0)",
            "23514",
            Some("amount_is_positive"),
        ),
        (
            "insert into item (id, title, owner) values (4, 'x', 9)",
            "23503",
            Some("item_owner"),
        ),
    ] {
        let error = run.exec(&conn, sql, json!([])).unwrap_err();
        assert_eq!(error.kind, "db.constraint", "{sql}");
        assert_eq!(error.detail["sqlstate"], sqlstate, "{sql}");
        assert_eq!(
            error.detail.get("constraint"),
            constraint.map(Json::from).as_ref(),
            "{sql}"
        );
        assert!(!error.retryable);
        assert!(!error.message.is_empty());
    }
    for (sql, kind, sqlstate) in [
        ("selec 1", "db.syntax", "42601"),
        ("select * from no_such_table", "db.syntax", "42P01"),
        ("select no_such_column from item", "db.syntax", "42703"),
        ("select 1 / 0 as v", "db.error", "22012"),
        ("select 'x'::integer as v", "db.error", "22P02"),
        ("savepoint a", "db.error", "25P01"),
    ] {
        let error = run.failure(&conn, sql, json!([]));
        assert_eq!(error.kind, kind, "{sql}");
        assert_eq!(error.detail["sqlstate"], sqlstate, "{sql}");
        assert!(!error.retryable);
    }
    let error = run.failure(&conn, "select 1\0", json!([]));
    assert_eq!(error.kind, "db.syntax");
    assert!(!error.detail.contains_key("sqlstate"));
    // None of this harmed the connection.
    assert_eq!(
        run.value(&conn, "select count(*) as v from item", json!([])),
        1
    );
}

#[test]
fn a_statement_that_runs_too_long_times_out() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("timeout");
    let quick = ConnectionConfig {
        url: url.clone(),
        statement_timeout_ms: 3000,
        tls_ca_file: None,
    };
    let mut run = Run::with([("main", quick)], &["db:main"], &["db:main"]);
    let conn = run.connect();
    assert_eq!(
        run.rows(&conn, "show statement_timeout", json!([])),
        [json!({"statement_timeout": "3s"})]
    );
    let started = Instant::now();
    let error = run
        .exec(&conn, "select pg_sleep(20)", json!([]))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(error.kind, "db.timeout");
    assert_eq!(error.detail["sqlstate"], "57014");
    assert!(!error.retryable);
    // The statement was cancelled, the connection was not.
    assert_eq!(run.value(&conn, "select 1 as v", json!([])), 1);
    // The default is thirty seconds, and zero is no limit.
    let mut run = Run::new(&url);
    let conn = run.connect();
    assert_eq!(
        run.rows(&conn, "show statement_timeout", json!([])),
        [json!({"statement_timeout": "30s"})]
    );
    let unlimited = ConnectionConfig {
        url,
        statement_timeout_ms: 0,
        tls_ca_file: None,
    };
    let mut run = Run::with([("main", unlimited)], &["db:main"], &["db:main"]);
    let conn = run.connect();
    assert_eq!(
        run.rows(&conn, "show statement_timeout", json!([])),
        [json!({"statement_timeout": "0"})]
    );
}

// ----- transactions ---------------------------------------------------------

#[test]
fn a_commit_is_visible_to_another_connection_and_a_rollback_is_not() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("transactions"));
    let writer = run.connect();
    let reader = run.connect();
    run.run(&writer, "create table note (body text)");
    let count = "select count(*) as v from note";

    run.on("db.begin", &writer).unwrap();
    assert_eq!(run.open_transactions, 1);
    run.exec(&writer, "insert into note values ($1)", json!(["kept"]))
        .unwrap();
    assert_eq!(run.value(&writer, count, json!([])), 1);
    assert_eq!(run.value(&reader, count, json!([])), 0);
    run.on("db.commit", &writer).unwrap();
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.value(&reader, count, json!([])), 1);

    run.on("db.begin", &writer).unwrap();
    run.exec(&writer, "insert into note values ($1)", json!(["dropped"]))
        .unwrap();
    assert_eq!(run.value(&writer, count, json!([])), 2);
    run.on("db.rollback", &writer).unwrap();
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.value(&reader, count, json!([])), 1);
    assert_eq!(
        run.value(&writer, "select body as v from note", json!([])),
        "kept"
    );

    // Each connection has a transaction of its own, and the run counts them.
    run.on("db.begin", &writer).unwrap();
    run.on("db.begin", &reader).unwrap();
    assert_eq!(run.open_transactions, 2);
    run.on("db.commit", &reader).unwrap();
    assert_eq!(run.open_transactions, 1);
    run.on("db.rollback", &writer).unwrap();
    assert_eq!(run.open_transactions, 0);
}

#[test]
fn a_connection_has_one_transaction_at_a_time() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("nesting"));
    let conn = run.connect();
    assert_eq!(
        run.on("db.commit", &conn).unwrap_err().kind,
        "db.no_transaction"
    );
    assert_eq!(
        run.on("db.rollback", &conn).unwrap_err().kind,
        "db.no_transaction"
    );
    assert_eq!(run.open_transactions, 0);

    run.on("db.begin", &conn).unwrap();
    let error = run.on("db.begin", &conn).unwrap_err();
    assert_eq!(error.kind, "db.transaction_open");
    assert!(!error.retryable);
    // The transaction that was open still is, and there is still one.
    assert_eq!(run.open_transactions, 1);
    run.run(&conn, "create table kept (id integer)");
    run.on("db.commit", &conn).unwrap();
    assert_eq!(run.open_transactions, 0);
    assert_eq!(
        run.value(&conn, "select count(*) as v from kept", json!([])),
        0
    );
    assert_eq!(
        run.on("db.commit", &conn).unwrap_err().kind,
        "db.no_transaction"
    );
}

#[test]
fn an_error_fails_the_transaction_until_the_program_rolls_back() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("failed"));
    let conn = run.connect();
    let other = run.connect();
    run.run(&conn, "create table item (id integer primary key)");
    let count = "select count(*) as v from item";

    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    assert_eq!(
        run.exec(&conn, "insert into item values (1)", json!([]))
            .unwrap_err()
            .kind,
        "db.constraint"
    );
    // PostgreSQL ignores the rest of a failed transaction, and the host does
    // not hide that.
    let error = run.failure(&conn, count, json!([]));
    assert_eq!(error.kind, "db.error");
    assert_eq!(error.detail["sqlstate"], "25P02");
    assert_eq!(run.open_transactions, 1);
    run.on("db.rollback", &conn).unwrap();
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.value(&conn, count, json!([])), 0);

    // Committing a failed transaction is not a commit, so it is an error;
    // the transaction is over all the same.
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    assert!(
        run.exec(&conn, "insert into item values (1)", json!([]))
            .is_err()
    );
    let error = run.on("db.commit", &conn).unwrap_err();
    assert_eq!(error.kind, "db.error");
    assert_eq!(error.detail["sqlstate"], "25P02");
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.value(&other, count, json!([])), 0);
    assert_eq!(
        run.on("db.rollback", &conn).unwrap_err().kind,
        "db.no_transaction"
    );

    // A savepoint brings a transaction back, and then it commits.
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    run.run(&conn, "savepoint before_mistake");
    assert!(
        run.exec(&conn, "insert into item values (1)", json!([]))
            .is_err()
    );
    run.run(&conn, "rollback to savepoint before_mistake");
    run.run(&conn, "insert into item values (2)");
    run.run(&conn, "release savepoint before_mistake");
    run.on("db.commit", &conn).unwrap();
    assert_eq!(run.value(&other, count, json!([])), 2);

    // A constraint checked at commit fails the commit.
    run.run(
        &conn,
        "create table child (parent integer references item (id) deferrable initially deferred)",
    );
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into child values (77)");
    let error = run.on("db.commit", &conn).unwrap_err();
    assert_eq!(error.kind, "db.constraint");
    assert_eq!(error.detail["sqlstate"], "23503");
    assert_eq!(run.open_transactions, 0);
    assert_eq!(
        run.value(&other, "select count(*) as v from child", json!([])),
        0
    );
    // The connection is ready for the next transaction.
    run.on("db.begin", &conn).unwrap();
    run.on("db.commit", &conn).unwrap();
}

#[test]
fn transaction_control_written_in_sql_is_refused() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("control"));
    let conn = run.connect();
    run.run(&conn, "create table item (id integer)");
    for sql in [
        "begin",
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        "start transaction",
        "commit",
        "end",
        "rollback",
        "abort",
        "prepare transaction 'handed_over'",
        "/* quietly */ begin",
        "; begin",
    ] {
        for function in ["db.exec", "db.query"] {
            let error = run.call(function, &[conn.clone(), json!(sql)]).unwrap_err();
            assert_eq!(error.kind, "db.transaction_control", "{function} {sql}");
            assert!(!error.detail.contains_key("sqlstate"));
        }
    }
    // Nothing was sent: no transaction is open on the server.
    assert_eq!(run.open_transactions, 0);
    let error = run.exec(&conn, "savepoint a", json!([])).unwrap_err();
    assert_eq!(error.detail["sqlstate"], "25P01");

    // Inside a transaction of the host, the same holds: the program cannot
    // end it behind the host's back.
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    for sql in ["commit", "prepare transaction 'handed_over'"] {
        let error = run.exec(&conn, sql, json!([])).unwrap_err();
        assert_eq!(error.kind, "db.transaction_control", "{sql}");
    }
    assert_eq!(run.open_transactions, 1);
    // A prepared statement is an ordinary statement, whatever its name.
    run.run(&conn, "prepare transaction as select 1");
    run.run(&conn, "deallocate transaction");
    run.on("db.rollback", &conn).unwrap();
    assert_eq!(
        run.value(&conn, "select count(*) as v from item", json!([])),
        0
    );
    // The isolation level of a transaction is set inside it.
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "set transaction isolation level serializable");
    assert_eq!(
        run.rows(&conn, "show transaction_isolation", json!([])),
        [json!({"transaction_isolation": "serializable"})]
    );
    run.on("db.commit", &conn).unwrap();
}

#[test]
fn the_count_of_open_transactions_follows_every_way_one_ends() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("counting"));
    let conn = run.connect();
    run.run(&conn, "create table item (id integer)");
    let count = "select count(*) from item";

    // Closing a connection rolls its transaction back.
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    assert_eq!(run.open_transactions, 1);
    run.on("db.close", &conn).unwrap();
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.db.open_connections(), 0);
    assert_eq!(pg.psql("counting", count), "0");
    // A handle that is closed changes nothing any more.
    assert_eq!(
        run.on("db.rollback", &conn).unwrap_err().kind,
        "db.bad_handle"
    );
    assert_eq!(run.on("db.close", &conn).unwrap_err().kind, "db.bad_handle");
    assert_eq!(run.open_transactions, 0);

    // The end of the run rolls back and closes everything.
    let first = run.connect();
    let second = run.connect();
    run.on("db.begin", &first).unwrap();
    run.on("db.begin", &second).unwrap();
    run.run(&first, "insert into item values (2)");
    run.run(&second, "insert into item values (3)");
    assert_eq!(run.open_transactions, 2);
    run.db.finish();
    assert_eq!(run.db.open_connections(), 0);
    assert_eq!(pg.psql("counting", count), "0");
    no_session_remains(pg, "counting");
    // The handles of the run that ended are gone. Using one touches neither
    // a connection nor the count, which belongs to a run and ends with it.
    let before = run.open_transactions;
    for function in ["db.commit", "db.rollback", "db.begin", "db.close"] {
        assert_eq!(run.on(function, &first).unwrap_err().kind, "db.bad_handle");
    }
    assert_eq!(run.open_transactions, before);
    // A new run on the same module starts from nothing.
    run.open_transactions = 0;
    let conn = run.connect();
    assert_ne!(conn, first);
    run.on("db.begin", &conn).unwrap();
    assert_eq!(run.open_transactions, 1);
    run.on("db.commit", &conn).unwrap();
    assert_eq!(run.open_transactions, 0);
    run.db.finish();
    run.db.finish();
}

#[test]
fn a_lost_connection_ends_its_transaction_and_its_handle() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("lost"));
    let conn = run.connect();
    let other = run.connect();
    run.run(&conn, "create table item (id integer)");
    let terminate = |run: &mut Run, victim: &Json, by: &Json| {
        let pid = run.value(victim, "select pg_backend_pid() as v", json!([]));
        assert_eq!(
            run.value(by, "select pg_terminate_backend($1) as v", json!([pid])),
            true
        );
    };

    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    assert_eq!(run.open_transactions, 1);
    terminate(&mut run, &conn, &other);
    let error = run
        .exec(&conn, "insert into item values (2)", json!([]))
        .unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    assert!(error.retryable);
    assert!(
        error.message.contains("the connection is closed"),
        "{}",
        error.message
    );
    // The transaction went with the connection.
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.db.open_connections(), 1);
    assert_eq!(
        run.value(&other, "select count(*) as v from item", json!([])),
        0
    );
    // The handle is closed and says why; making the same call again cannot
    // succeed, so it is not offered as something to retry.
    let error = run.exec(&conn, "select 1", json!([])).unwrap_err();
    assert_eq!(error.kind, "db.bad_handle");
    assert!(!error.retryable);
    assert!(error.message.contains("lost"), "{}", error.message);
    assert_eq!(
        run.on("db.rollback", &conn).unwrap_err().kind,
        "db.bad_handle"
    );
    assert_eq!(run.open_transactions, 0);
    // Closing what the host closed already is not a mistake, once.
    run.on("db.close", &conn).unwrap();
    assert_eq!(run.on("db.close", &conn).unwrap_err().kind, "db.bad_handle");

    // Losing the connection while committing leaves the outcome unknown,
    // and that is said instead of inviting a retry.
    let conn = run.connect();
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (3)");
    terminate(&mut run, &conn, &other);
    let error = run.on("db.commit", &conn).unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    assert!(!error.retryable);
    assert_eq!(error.detail["outcome"], "unknown");
    assert_eq!(run.open_transactions, 0);
    assert_eq!(run.on("db.begin", &conn).unwrap_err().kind, "db.bad_handle");
    // Connecting again works: the server is there.
    let conn = run.connect();
    assert_eq!(
        run.value(&conn, "select count(*) as v from item", json!([])),
        0
    );
}

#[test]
fn a_serialization_failure_is_retryable() {
    let Some(pg) = support::server() else { return };
    pg.database("serialization");
    let url = pg.url_with(
        "serialization",
        &["default_transaction_isolation=serializable"],
    );
    let mut run = Run::new(&url);
    let first = run.connect();
    let second = run.connect();
    run.run(
        &first,
        "create table dot (id integer primary key, colour text)",
    );
    run.run(&first, "insert into dot values (1, 'black'), (2, 'white')");

    // Each transaction changes the rows the other one read. Whichever order
    // they are put in, one of the two results could not have come about.
    run.on("db.begin", &first).unwrap();
    run.on("db.begin", &second).unwrap();
    run.run(
        &first,
        "update dot set colour = 'black' where colour = 'white'",
    );
    run.run(
        &second,
        "update dot set colour = 'white' where colour = 'black'",
    );
    run.on("db.commit", &first).unwrap();
    let error = run.on("db.commit", &second).unwrap_err();
    assert_eq!(error.kind, "db.serialization");
    assert_eq!(error.detail["sqlstate"], "40001");
    assert!(error.retryable);
    // The failed commit ended the transaction, so it can be run again.
    assert_eq!(run.open_transactions, 0);
    run.on("db.begin", &second).unwrap();
    run.run(
        &second,
        "update dot set colour = 'white' where colour = 'black'",
    );
    run.on("db.commit", &second).unwrap();
    assert_eq!(
        run.rows(&first, "select colour from dot order by id", json!([])),
        [json!({"colour": "white"}), json!({"colour": "white"})]
    );

    // A statement can fail the same way: the row it wants to change was
    // changed by a transaction that committed after this one began.
    run.on("db.begin", &first).unwrap();
    assert_eq!(
        run.value(&first, "select count(*) as v from dot", json!([])),
        2
    );
    run.run(&second, "update dot set colour = 'grey' where id = 1");
    let error = run
        .exec(
            &first,
            "update dot set colour = 'blue' where id = 1",
            json!([]),
        )
        .unwrap_err();
    assert_eq!(error.kind, "db.serialization");
    assert_eq!(error.detail["sqlstate"], "40001");
    assert!(error.retryable);
    // That transaction is failed, not over.
    assert_eq!(run.open_transactions, 1);
    run.on("db.rollback", &first).unwrap();
    assert_eq!(
        run.value(
            &first,
            "select colour as v from dot where id = 1",
            json!([])
        ),
        "grey"
    );
}

// ----- migrations -----------------------------------------------------------

#[test]
fn migrations_are_applied_once_and_in_order() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("migrations"));
    let conn = run.connect();
    let one = "create table decision (id text primary key, title text not null)";
    let two = "alter table decision add column status text not null default 'proposed';
               insert into decision (id, title) values ('d.1', 'Use Prio'), ('d.2', 'Keep it small');
               create index decision_status on decision (status)";
    let steps = json!([step(1, "decisions", one), step(2, "status", two)]);

    let report = run.migrate(&conn, "app", steps.clone()).unwrap();
    assert_eq!(report, json!({"applied": [1, 2], "current": 2}));
    assert_eq!(
        run.value(
            &conn,
            "select count(*) as v from decision where status = 'proposed'",
            json!([])
        ),
        2
    );
    assert_eq!(run.open_transactions, 0);
    // Each step is on record with the checksum of its SQL.
    assert_eq!(
        run.rows(
            &conn,
            "select set_name, version, name, checksum, applied_at <= now() as dated
               from prio_migrations order by version",
            json!([])
        ),
        [
            json!({"set_name": "app", "version": 1, "name": "decisions", "checksum": sha256_hex(one.as_bytes()), "dated": true}),
            json!({"set_name": "app", "version": 2, "name": "status", "checksum": sha256_hex(two.as_bytes()), "dated": true}),
        ]
    );

    // Running the same steps again changes nothing.
    let report = run.migrate(&conn, "app", steps.clone()).unwrap();
    assert_eq!(report, json!({"applied": [], "current": 2}));
    assert_eq!(
        run.value(&conn, "select count(*) as v from decision", json!([])),
        2
    );

    // A new step is applied alone.
    let three = "alter table decision add column decided_on date";
    let longer = json!([
        step(1, "decisions", one),
        step(2, "status", two),
        step(3, "dates", three)
    ]);
    let report = run.migrate(&conn, "app", longer.clone()).unwrap();
    assert_eq!(report, json!({"applied": [3], "current": 3}));
    // A program that knows fewer steps than were applied learns where the
    // database is.
    let report = run.migrate(&conn, "app", steps).unwrap();
    assert_eq!(report, json!({"applied": [], "current": 3}));
    // Another set counts for itself, and no steps is no change.
    let report = run
        .migrate(
            &conn,
            "other",
            json!([step(1, "note", "create table note (body text)")]),
        )
        .unwrap();
    assert_eq!(report, json!({"applied": [1], "current": 1}));
    assert_eq!(
        run.migrate(&conn, "empty", json!([])).unwrap(),
        json!({"applied": [], "current": 0})
    );

    // A step that was applied and has since changed is refused: history is
    // not rewritten, and nothing after it is applied either.
    let changed = json!([
        step(1, "decisions", one),
        step(2, "status", "alter table decision add column status text"),
        step(3, "dates", three),
        step(4, "more", "create table more (id integer)"),
    ]);
    let error = run.migrate(&conn, "app", changed).unwrap_err();
    assert_eq!(error.kind, "db.migration_changed");
    assert_eq!(error.detail["set"], "app");
    assert_eq!(error.detail["version"], 2);
    assert_eq!(error.detail["applied"], json!([]));
    assert_eq!(
        run.value(&conn, "select to_regclass('more') is null as v", json!([])),
        true
    );
    // Only the SQL counts, not the name it goes by.
    let renamed = json!([
        step(1, "first", one),
        step(2, "second", two),
        step(3, "third", three)
    ]);
    assert_eq!(
        run.migrate(&conn, "app", renamed).unwrap(),
        json!({"applied": [], "current": 3})
    );
}

#[test]
fn a_migration_that_cannot_be_applied_leaves_the_earlier_ones_applied() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("migration_failures"));
    let conn = run.connect();

    // Steps that are not steps are refused before anything is looked at.
    for (steps, said) in [
        (
            json!([step(2, "a", "select 1")]),
            "step 1 has the version 2",
        ),
        (
            json!([step(1, "a", "select 1"), step(3, "b", "select 1")]),
            "step 2 has the version 3",
        ),
        (json!([{"version": 1, "name": "a"}]), "needs 'sql'"),
        (
            json!([{"version": 1, "name": "a", "sql": "select 1", "undo": "x"}]),
            "has the field 'undo'",
        ),
        (json!(["select 1"]), "must be a record"),
    ] {
        let error = run.migrate(&conn, "app", steps).unwrap_err();
        assert_eq!(error.kind, "db.bad_migration");
        assert!(error.message.contains(said), "{}", error.message);
    }
    assert_eq!(
        run.migrate(&conn, "app", json!("select 1"))
            .unwrap_err()
            .kind,
        "host.bad_argument"
    );
    assert_eq!(
        run.value(
            &conn,
            "select to_regclass('prio_migrations') is null as v",
            json!([])
        ),
        true
    );

    let steps = json!([
        step(1, "one", "create table one (id integer)"),
        step(
            2,
            "two",
            "create table two (id integer); insert into two values (1)"
        ),
        step(
            3,
            "three",
            "create table three (id integer); insert into three values (1); insert into no_such_table values (1)"
        ),
        step(4, "four", "create table four (id integer)"),
    ]);
    let error = run.migrate(&conn, "app", steps.clone()).unwrap_err();
    assert_eq!(error.kind, "db.syntax");
    assert_eq!(error.detail["sqlstate"], "42P01");
    assert_eq!(error.detail["set"], "app");
    assert_eq!(error.detail["version"], 3);
    assert_eq!(error.detail["applied"], json!([1, 2]));
    assert!(
        error.message.contains("step 3 ('three')"),
        "{}",
        error.message
    );
    // Steps one and two are applied; nothing of step three is, and step four
    // was not tried.
    assert_eq!(
        run.rows(
            &conn,
            "select version from prio_migrations order by version",
            json!([])
        ),
        [json!({"version": 1}), json!({"version": 2})]
    );
    assert_eq!(
        run.value(&conn, "select count(*) as v from two", json!([])),
        1
    );
    for table in ["three", "four"] {
        assert_eq!(
            run.value(&conn, "select to_regclass($1) is null as v", json!([table])),
            true,
            "{table}"
        );
    }
    // No transaction was left open by the failure.
    assert_eq!(run.open_transactions, 0);
    assert_eq!(
        run.exec(&conn, "savepoint a", json!([]))
            .unwrap_err()
            .detail["sqlstate"],
        "25P01"
    );
    // With the step corrected, the rest is applied.
    let corrected = json!([
        step(1, "one", "create table one (id integer)"),
        step(
            2,
            "two",
            "create table two (id integer); insert into two values (1)"
        ),
        step(3, "three", "create table three (id integer)"),
        step(4, "four", "create table four (id integer)"),
    ]);
    assert_eq!(
        run.migrate(&conn, "app", corrected).unwrap(),
        json!({"applied": [3, 4], "current": 4})
    );

    // A migration does not run inside the program's transaction.
    run.on("db.begin", &conn).unwrap();
    let error = run
        .migrate(
            &conn,
            "late",
            json!([step(1, "late", "create table late (id integer)")]),
        )
        .unwrap_err();
    assert_eq!(error.kind, "db.transaction_open");
    assert_eq!(run.open_transactions, 1);
    run.on("db.rollback", &conn).unwrap();
    assert_eq!(
        run.value(&conn, "select to_regclass('late') is null as v", json!([])),
        true
    );
}

#[test]
fn two_runs_migrating_at_once_apply_each_step_once() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("migration_race");
    pg.psql(
        "migration_race",
        "create table tick (at timestamptz default now())",
    );
    let steps = || {
        json!([step(
            1,
            "slow",
            "select pg_sleep(0.4); insert into tick default values"
        )])
    };
    let migrate = |delay: u64| {
        let url = url.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            let mut run = Run::new(&url);
            let conn = run.connect();
            let report = run.migrate(&conn, "shared", steps());
            run.db.finish();
            report
        })
    };
    let (early, late) = (migrate(0), migrate(100));
    let mut reports = [
        early.join().unwrap().unwrap(),
        late.join().unwrap().unwrap(),
    ];
    reports.sort_by_key(|report| report["applied"].as_array().map(Vec::len));
    assert_eq!(reports[0], json!({"applied": [], "current": 1}));
    assert_eq!(reports[1], json!({"applied": [1], "current": 1}));
    assert_eq!(pg.psql("migration_race", "select count(*) from tick"), "1");
    assert_eq!(
        pg.psql("migration_race", "select count(*) from prio_migrations"),
        "1"
    );
}

#[test]
fn a_migration_step_may_not_end_its_own_transaction() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("migration_control"));
    let conn = run.connect();
    // A statement that opens or ends a transaction is found in any statement
    // of a step, whatever is around it, and the set is refused before
    // anything is applied.
    for (sql, keyword) in [
        ("commit", "COMMIT"),
        (
            "create table a (id integer); commit; create table b (id integer)",
            "COMMIT",
        ),
        (
            "create table a (id integer);\n-- the end of the step\ncommit",
            "COMMIT",
        ),
        ("create table a (id integer); /* done */ end", "END"),
        (
            "create table a (id integer); commit and chain; create table b (id integer)",
            "COMMIT",
        ),
        ("create table a (id integer); rollback", "ROLLBACK"),
        ("begin; create table a (id integer)", "BEGIN"),
        ("start transaction; create table a (id integer)", "START"),
        (
            "create table a (id integer); prepare transaction 'step'",
            "PREPARE TRANSACTION",
        ),
        ("abort", "ABORT"),
    ] {
        let steps = json!([
            step(1, "first", "create table first (id integer)"),
            step(2, "sneaky", sql)
        ]);
        let error = run.migrate(&conn, "app", steps).unwrap_err();
        assert_eq!(error.kind, "db.bad_migration", "{sql}");
        assert!(
            error.message.contains("step 2 ('sneaky') contains"),
            "{}",
            error.message
        );
        assert_eq!(error.detail["statement"], keyword, "{sql}");
    }
    // Nothing was applied and nothing recorded, not even the first step.
    assert_eq!(
        run.value(
            &conn,
            "select to_regclass('prio_migrations') is null and to_regclass('first') is null and to_regclass('a') is null as v",
            json!([])
        ),
        true
    );
    assert_eq!(run.open_transactions, 0);

    // The same words in strings, comments, names and bodies are no
    // statements of the step, and savepoints stay inside its transaction.
    let ordinary = json!([
        step(
            1,
            "words",
            "create table note (body text); insert into note values ('commit; rollback'); comment on table note is 'begin; end'"
        ),
        step(
            2,
            "bodies",
            "create function one() returns integer language plpgsql as $$ begin return 1; end $$; \
             create procedure tidy() language plpgsql as $body$ begin delete from note; commit; end $body$"
        ),
        step(
            3,
            "standard",
            "create function two() returns integer language sql begin atomic select case when true then 2 end; end"
        ),
        step(
            4,
            "names",
            "-- commit\ncreate table \"commit\" (\"end\" integer); /* rollback; */ insert into \"commit\" values (1)"
        ),
        step(
            5,
            "savepoints",
            "savepoint inner_step; insert into note values ('kept'); release savepoint inner_step"
        ),
    ]);
    assert_eq!(
        run.migrate(&conn, "app", ordinary).unwrap(),
        json!({"applied": [1, 2, 3, 4, 5], "current": 5})
    );
    assert_eq!(run.value(&conn, "select one() + two() as v", json!([])), 3);
    assert_eq!(
        run.value(&conn, "select count(*) as v from note", json!([])),
        2
    );
}

#[test]
fn a_step_that_ends_its_transaction_unseen_is_caught_and_not_recorded() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("migration_check"));
    let conn = run.connect();
    let first = step(1, "first", "create table first (id integer)");
    run.migrate(&conn, "app", json!([first.clone()])).unwrap();
    // With standard_conforming_strings off, the server reads a backslash in a
    // string as an escape. The host reads a step as PostgreSQL reads it by
    // default, so where the server sees a string and then COMMIT, the host
    // sees a string that runs to the end. The check after the step finds
    // what the reading could not.
    run.run(&conn, "set standard_conforming_strings = off");
    let recorded = || {
        pg.psql(
            "migration_check",
            "select string_agg(version::text, ',' order by version) from prio_migrations",
        )
    };
    for (name, sql) in [
        (
            "sneaky",
            "create table sneaky (id integer); select '\\''; commit; create table after_commit (id integer)",
        ),
        (
            "chained",
            "create table chained (id integer); select '\\''; commit and chain; create table after_chain (id integer)",
        ),
    ] {
        let error = run
            .migrate(&conn, "app", json!([first.clone(), step(2, name, sql)]))
            .unwrap_err();
        assert_eq!(error.kind, "db.bad_migration", "{name}");
        assert_eq!(error.detail["set"], "app");
        assert_eq!(error.detail["version"], 2);
        assert_eq!(error.detail["applied"], json!([]));
        assert!(
            error
                .message
                .contains("ended the transaction the step runs in"),
            "{}",
            error.message
        );
        // The step is not on record, and no transaction is left open.
        assert_eq!(recorded(), "1", "{name}");
        assert_eq!(run.open_transactions, 0);
        assert_eq!(
            run.exec(&conn, "savepoint a", json!([]))
                .unwrap_err()
                .detail["sqlstate"],
            "25P01"
        );
    }
    // What the step committed by itself stays: that is why such a step is an
    // error. What it did in the transaction it chained was rolled back.
    assert_eq!(
        pg.psql(
            "migration_check",
            "select to_regclass('sneaky') is not null, to_regclass('after_commit') is not null, \
                    to_regclass('chained') is not null, to_regclass('after_chain') is null"
        ),
        "t|t|t|t"
    );
    // The connection is as good as before.
    run.run(&conn, "set standard_conforming_strings = on");
    assert_eq!(
        run.migrate(
            &conn,
            "app",
            json!([first, step(2, "plain", "create table plain (id integer)")])
        )
        .unwrap(),
        json!({"applied": [2], "current": 2})
    );
}

// ----- cancellation ---------------------------------------------------------

/// Cancels a run once the server is seen in a statement of the database that
/// sleeps, so that it is a statement in progress that the cancellation
/// meets. Gives the time of the cancellation.
fn cancel_when_sleeping(
    pg: &'static support::Server,
    database: &'static str,
    run: &Run,
) -> std::thread::JoinHandle<Instant> {
    let cancel = run.cancel.clone();
    std::thread::spawn(move || {
        let sleeping = format!(
            "select count(*) from pg_stat_activity \
             where datname = '{database}' and state = 'active' and query like '%pg_sleep%'"
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while pg.psql("postgres", &sleeping) == "0" {
            assert!(
                Instant::now() < deadline,
                "no statement of {database} reached its sleep"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.store(true, Ordering::SeqCst);
        Instant::now()
    })
}

#[test]
fn cancelling_the_run_stops_the_statement_in_progress() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("cancellation");
    for sql in ["select pg_sleep(30)", "select 1 as v from pg_sleep(30)"] {
        let mut run = Run::new(&url);
        let conn = run.connect();
        let canceller = cancel_when_sleeping(pg, "cancellation", &run);
        let error = if sql.contains(" as v") {
            run.failure(&conn, sql, json!([]))
        } else {
            run.exec(&conn, sql, json!([])).unwrap_err()
        };
        let ended = Instant::now();
        let cancelled_at = canceller.join().unwrap();
        assert_eq!(error.kind, "cancelled", "{sql}: {error}");
        assert!(!error.retryable);
        // The statement was running when the run was cancelled, and had
        // half a minute to go. It ended soon after.
        let took = ended.saturating_duration_since(cancelled_at);
        eprintln!("observation: {sql:?} ended {took:?} after the run was cancelled");
        assert!(
            took < Duration::from_secs(3),
            "{sql}: the statement ended {took:?} after the run was cancelled"
        );
        // Nothing more is done for a cancelled run.
        let started = Instant::now();
        assert_eq!(
            run.exec(&conn, "select pg_sleep(30)", json!([]))
                .unwrap_err()
                .kind,
            "cancelled"
        );
        assert_eq!(run.on("db.begin", &conn).unwrap_err().kind, "cancelled");
        assert_eq!(
            run.call("db.connect", &[json!("main")]).unwrap_err().kind,
            "cancelled"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(run.open_transactions, 0);
        run.db.finish();
    }
    // No statement of the cancelled runs is still running on the server.
    no_session_remains(pg, "cancellation");
}

#[test]
fn a_cancelled_run_leaves_the_database_as_its_last_commit_left_it() {
    let Some(pg) = support::server() else { return };
    let mut run = Run::new(&pg.database("cancelled_work"));
    let conn = run.connect();
    run.run(&conn, "create table item (id integer)");
    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (1)");
    run.on("db.commit", &conn).unwrap();

    run.on("db.begin", &conn).unwrap();
    run.run(&conn, "insert into item values (2)");
    let canceller = cancel_when_sleeping(pg, "cancelled_work", &run);
    let error = run
        .exec(
            &conn,
            "insert into item select 3 from pg_sleep(30)",
            json!([]),
        )
        .unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.kind, "cancelled");
    // The transaction is still open, and it is not committed any more.
    assert_eq!(run.open_transactions, 1);
    assert_eq!(run.on("db.commit", &conn).unwrap_err().kind, "cancelled");
    assert_eq!(run.open_transactions, 1);
    run.db.finish();
    assert_eq!(pg.psql("cancelled_work", "select id from item"), "1");

    // A migration that is cancelled keeps the steps that were applied, and
    // nothing of the step it was in.
    let mut run = Run::new(&pg.url("cancelled_work"));
    let conn = run.connect();
    let canceller = cancel_when_sleeping(pg, "cancelled_work", &run);
    let error = run
        .migrate(
            &conn,
            "app",
            json!([
                step(1, "quick", "create table quick (id integer)"),
                step(
                    2,
                    "slow",
                    "create table slow (id integer); select pg_sleep(30)"
                ),
                step(3, "never", "create table never (id integer)"),
            ]),
        )
        .unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.kind, "cancelled");
    assert_eq!(run.open_transactions, 0);
    run.db.finish();
    assert_eq!(
        pg.psql(
            "cancelled_work",
            "select to_regclass('quick') is not null, to_regclass('slow') is null, to_regclass('never') is null"
        ),
        "t|t|t"
    );
    assert_eq!(
        pg.psql("cancelled_work", "select version from prio_migrations"),
        "1"
    );
}

// ----- what the rest of the host builds on ----------------------------------

#[test]
fn a_client_can_be_opened_and_used_without_the_module() {
    let Some(pg) = support::server() else { return };
    let config = ConnectionConfig {
        url: pg.database("helpers"),
        statement_timeout_ms: 45_000,
        tls_ca_file: None,
    };
    let mut client = db::open_client(&config).unwrap();
    assert_eq!(
        db::execute(
            &mut client,
            "create table item (id integer primary key, tags text[])",
            &[]
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db::execute(
            &mut client,
            "insert into item values ($1, $2), ($3, $4)",
            &[json!(1), json!(["a", "b"]), json!(2), Json::Null]
        )
        .unwrap(),
        2
    );
    assert_eq!(
        db::query(
            &mut client,
            "select id, tags from item where id >= $1 order by id",
            &[json!(1)]
        )
        .unwrap(),
        json!({"columns": ["id", "tags"], "rows": [{"id": 1, "tags": ["a", "b"]}, {"id": 2}]})
    );
    let error = db::execute(&mut client, "insert into item values ($1)", &[json!(1)]).unwrap_err();
    assert_eq!(error.kind, "db.constraint");
    assert_eq!(error.detail["sqlstate"], "23505");
    assert_eq!(
        db::query(&mut client, "show statement_timeout", &[]).unwrap()["rows"][0]["statement_timeout"],
        "45s"
    );
    // The pieces are usable one by one as well.
    let statement = client
        .prepare("select $1::integer as n, $2::numeric as amount")
        .unwrap();
    let params = db::to_params(&[json!(5), json!("2.50")], statement.params()).unwrap();
    let borrowed: Vec<&(dyn postgres::types::ToSql + Sync)> =
        params.iter().map(|param| param as _).collect();
    let rows = client.query(&statement, &borrowed).unwrap();
    db::check_columns(statement.columns()).unwrap();
    assert_eq!(
        db::column_names(statement.columns()),
        json!(["n", "amount"])
    );
    assert_eq!(
        db::row_to_json(&rows[0]).unwrap(),
        json!({"n": 5, "amount": "2.50"})
    );
    assert_eq!(db::type_name(&statement.params()[1]), "numeric");
    // An error of the client is told apart by what it says about the
    // server: that it refused, that a value did not fit, or that it could
    // not be reached. Only the last is worth trying again as it is.
    let refused = client.batch_execute("select 1 / 0").unwrap_err();
    let error = db::error_from(&refused);
    assert_eq!((error.kind.as_str(), error.retryable), ("db.error", false));
    assert_eq!(error.detail["sqlstate"], "22012");
    let unfit = rows[0].try_get::<_, String>(0).unwrap_err();
    let error = db::error_from(&unfit);
    assert_eq!((error.kind.as_str(), error.retryable), ("db.error", false));
    assert!(!error.detail.contains_key("sqlstate"));
    assert_eq!(db::execute(&mut client, "select 1", &[]).unwrap(), 1);
    let _ = client.batch_execute("select pg_terminate_backend(pg_backend_pid())");
    let unreachable = client.batch_execute("select 1").unwrap_err();
    let error = db::error_from(&unreachable);
    assert_eq!(
        (error.kind.as_str(), error.retryable),
        ("db.unavailable", true)
    );
    // An unusable configuration is an error, not a panic.
    let error = db::open_client(&ConnectionConfig::new("postgresql:///nowhere"))
        .err()
        .unwrap();
    assert_eq!(error.kind, "db.unavailable");
    assert!(!error.retryable);
}
