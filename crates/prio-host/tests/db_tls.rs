//! Verified TLS and cancellation over a synthetic loopback PostgreSQL cluster.
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prio_host::ConnectionConfig;
use prio_host::modules::db::{Session, open_client};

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

#[test]
fn postgres_tls_verifies_the_server_and_cancels_with_the_same_connection_policy() {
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
    let Some((server, port)) =
        support::tls_server(&dir.join("server.crt"), &dir.join("server.key"))
    else {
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
