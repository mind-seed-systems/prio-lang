//! Exercise the durable worker command against an unavailable and remounted
//! synthetic source. No guest program is built or executed by the worker.

mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prio_host::ConnectionConfig;
use prio_host::modules::core::sha256_hex;
use prio_host::modules::db::{self, Session};

fn await_condition(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "worker did not converge before the test deadline"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_persistent_worker_converges_when_its_volume_returns() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let home = common::scratch("index-worker-remount");
    let volume = home.join("volume");
    let definition = home.join("worker.prio");
    let config_file = home.join("host.toml");
    let source = b"# Worker fixture\nprio: 0.0.3\nnamespace: example.watched\n\n## index knowledge\nsource: fs\nroot: volume\ninclude: [**/*.md]\nextract: [text]\n";
    std::fs::write(&definition, source).unwrap();
    let definition = definition.canonicalize().unwrap();
    let digest = sha256_hex(source);
    let connection = ConnectionConfig::new(pg.database("cli_worker_remount"));
    let mut config = std::fs::File::create(&config_file).unwrap();
    writeln!(
        config,
        "[connections.store]\nurl = {:?}\n[index]\nconnection = \"store\"",
        connection.url
    )
    .unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut setup = Session::open(&connection).unwrap();
    prio_host::index::store::migrate(&mut setup, &cancel).unwrap();
    let mut sql = db::open_client(&connection).unwrap();
    let grants = vec![format!("fs.read:{}", volume.display())];
    sql.execute("insert into prio_index.worker_grant
        (principal,database_role,role_oid,namespace,binding,owner_document,document_sha256,
            acquisition_capabilities,max_items,max_bytes,max_seconds,interval_seconds)
        select 'host-fixture',session_user,oid,'example.watched','knowledge',$1,$2,$3,100,1048576,10,1
        from pg_roles where rolname=session_user",
        &[&definition.to_str().unwrap(), &digest, &grants]).unwrap();
    let args = vec![
        definition.to_str().unwrap().into(),
        "--config".into(),
        config_file.to_str().unwrap().into(),
        "--worker".into(),
        "host-fixture".into(),
        "--source".into(),
        "knowledge".into(),
        "--watch".into(),
    ];
    let flag = cancel.clone();
    let worker = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = prio_cli::index_worker::run(&args, &mut output, flag);
        (result, String::from_utf8(output).unwrap())
    });
    let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        await_condition(|| {
            sql.query_one(
                "select exists(select from prio_index.scans where status='failed')",
                &[],
            )
            .unwrap()
            .get(0)
        });
        std::fs::create_dir(&volume).unwrap();
        std::fs::write(volume.join("page.md"), "mounted again").unwrap();
        await_condition(|| {
            sql.query_one(
                "select exists(select from prio_index.documents where text='mounted again')",
                &[],
            )
            .unwrap()
            .get(0)
        });
        std::fs::write(volume.join("page.md"), "ordinary edit").unwrap();
        await_condition(|| {
            sql.query_one(
                "select exists(select from prio_index.documents where text='ordinary edit')",
                &[],
            )
            .unwrap()
            .get(0)
        });
    }));
    cancel.store(true, Ordering::Relaxed);
    let (result, output) = worker.join().unwrap();
    observed.unwrap_or_else(|_| panic!("the worker did not recover: {result:?}\n{output}"));
    assert_eq!(result, Ok(0), "{output}");
    assert!(
        output.contains("index.scan_failed") && output.contains("\"status\":\"complete\""),
        "{output}"
    );
}
