//! The threads of the `db` namespace.
//!
//! Each open connection has one thread that watches the run's cancellation
//! flag. This test counts those threads in the test process, which is why it
//! is alone in its file: any other test with a connection would be counted.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prio_host::modules::db::Db;
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

/// The watcher threads of this process, by their name.
fn count_watchers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("the threads of this process")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|name| name.trim() == "prio-db-cancel")
        })
        .count()
}

/// Checks the number of watcher threads. A thread takes its name a moment
/// after it is started and leaves the process table a moment after it is
/// joined, so the count is given that moment to arrive.
fn watchers(expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while count_watchers() != expected {
        assert!(
            Instant::now() < deadline,
            "{} watcher threads, expected {expected}",
            count_watchers()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Run {
    db: Db,
    authority: Authority,
    open_transactions: usize,
    cancel: Arc<AtomicBool>,
}

impl Run {
    fn new(url: &str) -> Run {
        let connections = BTreeMap::from([("main".to_string(), ConnectionConfig::new(url))]);
        Run {
            db: Db::new(connections),
            authority: Authority {
                requested: Capabilities::parse(&["db:main"]),
                granted: Capabilities::parse(&["db:main"]),
            },
            open_transactions: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn call(&mut self, function: &str, args: &[Json]) -> Result<Vec<Json>, HostError> {
        let mut context = Context {
            authority: &self.authority,
            manifest: &Json::Null,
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
}

#[test]
fn a_watcher_lives_exactly_as_long_as_its_connection() {
    let Some(pg) = support::server() else { return };
    let url = pg.database("threads");
    watchers(0);

    let mut run = Run::new(&url);
    let first = run.connect();
    let second = run.connect();
    let third = run.connect();
    watchers(3);
    // Statements come and go; the watchers stay.
    for conn in [&first, &second, &third] {
        run.call("db.exec", &[conn.clone(), json!("select 1")])
            .unwrap();
    }
    watchers(3);
    run.call("db.close", std::slice::from_ref(&second)).unwrap();
    watchers(2);

    // A watcher that cancelled a statement is still there, and ends with
    // the run like the others.
    run.call("db.begin", std::slice::from_ref(&first)).unwrap();
    let cancel = run.cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        cancel.store(true, Ordering::SeqCst);
    });
    let error = run
        .call("db.exec", &[first.clone(), json!("select pg_sleep(30)")])
        .unwrap_err();
    canceller.join().unwrap();
    assert_eq!(error.kind, "cancelled");
    watchers(2);
    run.db.finish();
    watchers(0);
    assert_eq!(run.db.open_connections(), 0);

    // A connection that is lost gives its watcher up at once.
    let mut run = Run::new(&url);
    let victim = run.connect();
    let other = run.connect();
    let pid = run
        .call(
            "db.query",
            &[victim.clone(), json!("select pg_backend_pid() as pid")],
        )
        .unwrap()[0]["rows"][0]["pid"]
        .clone();
    run.call(
        "db.exec",
        &[
            other.clone(),
            json!("select pg_terminate_backend($1)"),
            json!([pid]),
        ],
    )
    .unwrap();
    let error = run
        .call("db.exec", &[victim.clone(), json!("select 1")])
        .unwrap_err();
    assert_eq!(error.kind, "db.unavailable");
    watchers(1);

    // A module that is dropped without its run having ended leaves nothing
    // behind either.
    drop(run);
    watchers(0);
}
