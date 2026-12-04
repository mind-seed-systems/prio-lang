//! Verified TLS and cancellation over a synthetic loopback PostgreSQL cluster.
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use prio_host::index::store;
use prio_host::modules::db::{Session, open_client};
use prio_host::modules::index::Index;
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

fn openssl(dir: &Path, args: &[&str]) {
    let output = Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("OpenSSL in the development shell");
    assert!(
        output.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn authority(dir: &Path, name: &str) {
    openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-noenc",
            "-days",
            "1",
            "-subj",
            &format!("/CN=Prio TLS fixture {name}"),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout",
            &format!("{name}.key"),
            "-out",
            &format!("{name}.crt"),
        ],
    );
}

struct TlsFixture {
    dir: PathBuf,
    server: support::Server,
    port: u16,
}

fn tls_fixture() -> Option<&'static TlsFixture> {
    static FIXTURE: OnceLock<TlsFixture> = OnceLock::new();
    if std::env::var("PRIO_TEST_POSTGRES").as_deref() == Ok("none") {
        // The shared helper prints the name of the skipped test.
        assert!(support::server().is_none());
        return None;
    }
    Some(FIXTURE.get_or_init(start_tls_fixture))
}

fn start_tls_fixture() -> TlsFixture {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/prio-tests")
        .join(format!("db-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    authority(&dir, "trusted");
    authority(&dir, "unrelated");
    openssl(
        &dir,
        &[
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-noenc",
            "-subj",
            "/CN=index.example.test",
            "-keyout",
            "server.key",
            "-out",
            "server.csr",
        ],
    );
    std::fs::write(
        dir.join("leaf.ext"),
        concat!(
            "basicConstraints=critical,CA:FALSE\n",
            "extendedKeyUsage=serverAuth\n",
            "subjectAltName=DNS:index.example.test\n",
        ),
    )
    .unwrap();
    openssl(
        &dir,
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "trusted.crt",
            "-CAkey",
            "trusted.key",
            "-set_serial",
            "2",
            "-days",
            "1",
            "-extfile",
            "leaf.ext",
            "-out",
            "server.crt",
        ],
    );
    std::fs::set_permissions(
        dir.join("server.key"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (server, port) = support::tls_server(&dir.join("server.crt"), &dir.join("server.key"))
        .expect("a disposable TLS test server");
    TlsFixture { dir, server, port }
}

#[test]
fn postgres_tls_verifies_the_server_and_cancels_with_the_same_connection_policy() {
    let Some(TlsFixture { dir, server, port }) = tls_fixture() else {
        return;
    };
    server.psql(
        "postgres",
        "create role tls_reader login password 'fixture-tls-reader'",
    );
    let config = |host, root: &str| ConnectionConfig {
        tls_ca_file: Some(dir.join(root)),
        ..ConnectionConfig::new(format!(
            "host={host} hostaddr=127.0.0.1 port={port} dbname=postgres user=tls_reader password=fixture-tls-reader"
        ))
    };
    let trusted = config("index.example.test", "trusted.crt");
    let mut first = Session::open(&trusted).expect("first verified TLS client");
    let mut second = open_client(&trusted).expect("second verified TLS client");
    let row = second
        .query_one(
            "select current_user::text, ssl from pg_stat_ssl where pid = pg_backend_pid()",
            &[],
        )
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "tls_reader");
    assert!(row.get::<_, bool>(1));

    for rejected in [
        config("wrong.example.test", "trusted.crt"),
        config("index.example.test", "unrelated.crt"),
    ] {
        let error = open_client(&rejected)
            .err()
            .expect("server verification must fail");
        assert_eq!(error.kind, "db.unavailable");
    }
    let unauthenticated = ConnectionConfig::new(trusted.url.clone());
    assert!(
        open_client(&unauthenticated).is_err(),
        "the fixture requires TLS"
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancel);
    let start = Instant::now();
    let notifier = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        signal.store(true, Ordering::SeqCst);
    });
    let error = first
        .run(&cancel, |db| Ok(db.batch_execute("SELECT pg_sleep(20)")?))
        .unwrap_err();
    notifier.join().unwrap();
    assert_eq!(error.kind, "cancelled");
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "authenticated cancellation should interrupt the statement"
    );
    assert_eq!(
        first
            .client()
            .query_one("select 1", &[])
            .unwrap()
            .get::<_, i32>(0),
        1
    );
}

struct SharedReader {
    index: Index,
    authority: Authority,
    document: PathBuf,
    manifest: Json,
}

impl SharedReader {
    fn new(connection: ConnectionConfig, document: PathBuf, digest: &str) -> Self {
        let requested = Capabilities::parse(&["index.query:test.shared/*"]);
        Self {
            index: Index::new(connection),
            authority: Authority {
                granted: requested.clone(),
                requested,
            },
            document,
            manifest: json!({"program":{"namespace":"test.shared","subagent":{"name":"reader"}},
                              "source":{"sha256":digest}}),
        }
    }

    fn query(&mut self, spec: &Json, page: Json) -> Result<Json, HostError> {
        let mut context = Context {
            authority: &self.authority,
            manifest: &self.manifest,
            run_id: "synthetic-tls-read",
            out_dir: None,
            open_transactions: &mut 0,
            cancel: &Arc::new(AtomicBool::new(false)),
            document: Some(&self.document),
        };
        let data = self
            .index
            .call("index.query", &[spec.clone(), page], &mut context)?;
        Ok(data.into_iter().next().expect("query result"))
    }
}

fn publish_record(db: &mut postgres::Client, owner: &str, name: &str, title: &str) {
    db.query_one(
        "select prio_index.record_declaration('test.shared', $1, 'record', $2, $3::json, null,
                null, clock_timestamp(), prio_index.publish_evidence('synthetic-provisioning'), false, false)",
        &[&owner, &name, &json!({"title":title})],
    ).unwrap();
}

#[test]
fn authenticating_shared_index_roles_preserves_scope_and_cursor_isolation() {
    let Some(TlsFixture { dir, server, port }) = tls_fixture() else {
        return;
    };
    let database = "index_shared_tls";
    let url = server.database(database);
    let mut provisioner = Session::open(&ConnectionConfig::new(url)).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    store::migrate(&mut provisioner, &cancel).unwrap();
    let db = provisioner.client();
    db.batch_execute(
        "create role fixture_tls_host_a login password 'fixture-host-a';
         create role fixture_tls_host_b login password 'fixture-host-b';
         create role fixture_tls_guest login password 'fixture-guest';
         grant usage on schema prio_index to fixture_tls_host_a, fixture_tls_host_b, fixture_tls_guest;
         grant execute on function prio_index.read_policy(text,text,text,text,boolean,boolean)
             to fixture_tls_host_a, fixture_tls_host_b;
         grant select on prio_migrations, prio_index.instance, prio_index.source,
             prio_index.legacy_backfill, prio_index.relationship_backfill, prio_index.resource, prio_index.resource_current,
             prio_index.acquisition to fixture_tls_host_a, fixture_tls_host_b;"
    ).unwrap();
    publish_record(db, "visible.prio", "a", "visible first");
    publish_record(db, "visible.prio", "b", "visible second");
    publish_record(db, "hidden.prio", "c", "hidden first version");
    let binding = |db: &mut postgres::Client, owner: &str| -> String {
        db.query_one(
            "select binding from prio_index.source where owner_document = $1",
            &[&owner],
        )
        .unwrap()
        .get(0)
    };
    let visible_binding = binding(db, "visible.prio");
    let hidden_binding = binding(db, "hidden.prio");
    let host_a_doc = dir.join("host-a.prio");
    let host_b_doc = dir.join("host-b.prio");
    let pin = "b".repeat(64);
    let hosts = [
        ("fixture_tls_host_a", host_a_doc.as_path(), &visible_binding),
        ("fixture_tls_host_b", host_b_doc.as_path(), &hidden_binding),
    ];
    for (role, document, binding) in hosts {
        db.execute(
            "insert into prio_index.reader_grant (database_role, role_oid, owner_document,
                document_sha256, namespace, binding)
             select rolname, oid, $2, $3, 'test.shared', $4 from pg_catalog.pg_roles where rolname::text = $1",
            &[&role, &document.to_str().unwrap(), &pin, binding],
        ).unwrap();
    }
    db.execute(
        "update prio_index.policy_mode set require_scoped = true where singleton",
        &[],
    )
    .unwrap();

    let tls_config = |role: &str, credential: &str| ConnectionConfig {
        tls_ca_file: Some(dir.join("trusted.crt")),
        ..ConnectionConfig::new(format!(
            "host=index.example.test hostaddr=127.0.0.1 port={port} dbname={database} user={role} password={credential}"
        ))
    };
    let mut first_host = SharedReader::new(
        tls_config("fixture_tls_host_a", "fixture-host-a"),
        host_a_doc,
        &pin,
    );
    let mut second_host = SharedReader::new(
        tls_config("fixture_tls_host_b", "fixture-host-b"),
        host_b_doc,
        &pin,
    );
    let visible = json!({"scope":format!("test.shared/{visible_binding}"),"mode":"structured"});
    let hidden = json!({"scope":format!("test.shared/{hidden_binding}"),"mode":"structured"});
    let first = first_host.query(&visible, json!({"limit":1})).unwrap();
    assert_eq!(first["items"][0]["locator"], "record:a");
    assert_eq!(
        first_host.query(&hidden, json!({})).unwrap_err().kind,
        "index.policy_denied"
    );
    let hidden_first = second_host.query(&hidden, json!({})).unwrap();
    assert_eq!(hidden_first["items"][0]["revision"], 1);
    assert_eq!(
        second_host.query(&visible, json!({})).unwrap_err().kind,
        "index.policy_denied"
    );

    let mut guest = open_client(&tls_config("fixture_tls_guest", "fixture-guest")).unwrap();
    assert_eq!(
        guest.query_one("select 1", &[]).unwrap().get::<_, i32>(0),
        1
    );
    let denied = guest
        .query_one("select count(*) from prio_index.payload", &[])
        .unwrap_err();
    assert_eq!(denied.code().unwrap().code(), "42501");

    publish_record(db, "hidden.prio", "c", "hidden second version");
    let hidden_second = second_host.query(&hidden, json!({})).unwrap();
    assert_eq!(hidden_second["items"][0]["revision"], 2);
    assert_eq!(
        hidden_second["items"][0]["ref"],
        hidden_first["items"][0]["ref"]
    );
    let continued = first_host
        .query(&visible, json!({"limit":1,"cursor":first["next"]}))
        .unwrap();
    assert_eq!(continued["items"][0]["locator"], "record:b");
    assert!(continued["next"].is_null());
}
