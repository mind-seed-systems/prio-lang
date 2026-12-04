//! A throwaway PostgreSQL server for tests.
//!
//! One server is started per test process, the first time a test asks for
//! it. Its data directory is created under the workspace's `target/`, and it
//! listens on a Unix socket only, in a private directory under the system's
//! temporary directory. The dedicated TLS fixture also listens on loopback.
//! Each caller uses the server that its own process started.
//!
//! The server does not outlive the test process. It runs under a small
//! shell script that holds a pipe from the test process; when the process
//! goes away, for whatever reason, the pipe closes and the script stops the
//! server and removes its files.
//!
//! This file needs the standard library only, so that the tests of other
//! crates can include it by path.

#![allow(dead_code)]

mod scratch;
pub(crate) use scratch::scratch_root;

use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The role the server is initialised with. It is not the name of anybody's
/// account, so nothing is taken from the environment.
pub const ROLE: &str = "prio";

/// The socket is named after a port. No port is opened; the number only has
/// to be one that no other server on the machine uses for its socket name.
const PORT: u16 = 54329;

/// A Unix socket path fits in 107 bytes. This leaves room for the file name.
const LONGEST_SOCKET_DIRECTORY: usize = 80;

/// Waits for the test process to go away, then stops the server and removes
/// what it left. `read` is a shell builtin, so nothing but the server and
/// `rm` is started.
const KEEPER: &str = r#"
trap '' INT TERM HUP
postgres="$1" data="$2" socket="$3" port="$4"
shift 4
"$postgres" -D "$data" -k "$socket" -p "$port" \
    -c listen_addresses= \
    -c unix_socket_permissions=0700 \
    -c fsync=off -c synchronous_commit=off -c full_page_writes=off \
    -c shared_buffers=32MB -c max_connections=300 \
    -c timezone=UTC -c log_min_messages=warning \
    "$@" >"$data/server.log" 2>&1 &
server=$!
while read -r _line; do :; done
kill -QUIT "$server" 2>/dev/null
wait "$server" 2>/dev/null
rm -rf "$data" "$socket"
"#;

/// A running server.
pub struct Server {
    socket_directory: PathBuf,
    port: u16,
    psql: PathBuf,
    /// The script's end of the pipe. It stays open for as long as the test
    /// process lives, which is what keeps the server running.
    _pipe: ChildStdin,
    _keeper: Child,
}

static SERVER: OnceLock<Result<Server, String>> = OnceLock::new();

/// The server, started on first use.
///
/// Returns `None`, after saying `NOT RUN` and the name of the test on
/// standard error, only when `PRIO_TEST_POSTGRES=none` asks for the database
/// tests to be left out. In every other case a server that cannot be started
/// fails the test: missing tools are never a silent pass.
fn postgres_enabled() -> bool {
    if std::env::var("PRIO_TEST_POSTGRES").as_deref() == Ok("none") {
        // Written to the stream itself, not with `eprintln!`: the test
        // harness holds back what a passing test prints, and a test that did
        // not run must not look like one that passed.
        let test = std::thread::current();
        let _ = writeln!(
            std::io::stderr(),
            "NOT RUN: {}: PRIO_TEST_POSTGRES=none, so there is no PostgreSQL server to test against",
            test.name().unwrap_or("a database test")
        );
        return false;
    }
    true
}

pub fn server() -> Option<&'static Server> {
    if !postgres_enabled() {
        return None;
    }
    match SERVER.get_or_init(|| start(None)) {
        Ok(server) => Some(server),
        Err(problem) => panic!("{problem}"),
    }
}

/// Starts the TLS fixture with loopback TCP and SCRAM authentication.
pub fn tls_server(certificate: &Path, key: &Path) -> Option<(Server, u16)> {
    if !postgres_enabled() {
        return None;
    }
    let server = start(Some((certificate, key))).unwrap_or_else(|problem| panic!("{problem}"));
    let port = server.port;
    Some((server, port))
}

fn on_path(name: &str) -> Result<PathBuf, String> {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join(name))
                .find(|candidate| candidate.is_file())
        })
        .ok_or_else(|| {
            format!(
                "the database tests need the PostgreSQL programs initdb, postgres and psql, and '{name}' is not on PATH; \
                 run the tests inside `nix develop`, or set PRIO_TEST_POSTGRES=none to leave them out explicitly"
            )
        })
}

/// A command that takes nothing about PostgreSQL from the environment.
fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("PG") {
            command.env_remove(name);
        }
    }
    command
}

/// Removes the data directories that earlier test processes left behind when
/// they were killed together with their keeper: entries named after a process
/// that is gone. Only the directory this file creates clusters in is swept;
/// nothing in a place shared with others is touched on a guess.
fn sweep(directory: &Path, prefix: &str) {
    // Without the process table nothing can be told to be gone.
    if !Path::new("/proc/self").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(process) = name.strip_prefix(prefix) else {
            continue;
        };
        if process.is_empty() || !process.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if !Path::new("/proc").join(process).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

fn start(tls: Option<(&Path, &Path)>) -> Result<Server, String> {
    let initdb = on_path("initdb")?;
    let postgres = on_path("postgres")?;
    let psql = on_path("psql")?;
    let process = std::process::id();

    let clusters = scratch_root().join("postgres");
    std::fs::create_dir_all(&clusters)
        .map_err(|e| format!("cannot create {}: {e}", clusters.display()))?;
    let clusters = clusters
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", clusters.display()))?;
    sweep(&clusters, "cluster-");
    let data = clusters.join(format!("cluster-{process}"));
    let _ = std::fs::remove_dir_all(&data);

    let temporary = std::env::temp_dir();
    let socket_directory = temporary.join(format!("prio-pg-{process}"));
    // A directory of this name is of a process that had this number before
    // and is gone.
    let _ = std::fs::remove_dir_all(&socket_directory);
    if socket_directory.as_os_str().len() > LONGEST_SOCKET_DIRECTORY {
        return Err(format!(
            "the temporary directory {} is too long to hold a Unix socket; set TMPDIR to a shorter path",
            temporary.display()
        ));
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&socket_directory)
        .map_err(|e| format!("cannot create {}: {e}", socket_directory.display()))?;

    let initialised = command(&initdb)
        .arg("-D")
        .arg(&data)
        .args([
            "-U",
            ROLE,
            "--auth=trust",
            "--encoding=UTF8",
            "--locale=C",
            "--no-sync",
            "--no-instructions",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run initdb: {e}"))?;
    if !initialised.status.success() {
        return Err(format!(
            "initdb failed:\n{}{}",
            String::from_utf8_lossy(&initialised.stdout),
            String::from_utf8_lossy(&initialised.stderr)
        ));
    }

    let mut keeper = command(Path::new("sh"));
    let listener = if tls.is_some() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| format!("cannot reserve a TLS fixture port: {e}"))?;
        Some(listener)
    } else {
        None
    };
    let port = match &listener {
        Some(listener) => listener
            .local_addr()
            .map_err(|e| format!("cannot identify the TLS fixture port: {e}"))?
            .port(),
        None => PORT,
    };
    keeper
        .args(["-c", KEEPER, "prio-test-postgres"])
        .arg(&postgres)
        .arg(&data)
        .arg(&socket_directory)
        .arg(port.to_string());
    if let Some((certificate, key)) = tls {
        std::fs::write(
            data.join("pg_hba.conf"),
            concat!(
                "local all all trust\n",
                "hostssl all all 127.0.0.1/32 scram-sha-256\n",
                "hostnossl all all 127.0.0.1/32 reject\n",
            ),
        )
        .map_err(|e| format!("cannot configure the TLS fixture's authentication: {e}"))?;
        keeper
            .args(["-c", "listen_addresses=127.0.0.1", "-c", "ssl=on"])
            .arg("-c")
            .arg(format!("ssl_cert_file={}", certificate.display()))
            .arg("-c")
            .arg(format!("ssl_key_file={}", key.display()));
    }
    drop(listener);
    let mut keeper = keeper
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start the PostgreSQL server: {e}"))?;
    let pipe = keeper.stdin.take().ok_or("the keeper has no input")?;
    let server = Server {
        socket_directory,
        port,
        psql,
        _pipe: pipe,
        _keeper: keeper,
    };

    // The server is ready when it answers.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if server.try_psql("postgres", "select 1").is_ok() {
            return Ok(server);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the PostgreSQL server did not start within a minute; its log ends with:\n{}",
                tail(&data.join("server.log"))
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A value inside a connection URL.
fn percent_encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-' | b'/') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

impl Server {
    /// The URL of a database of this server. `settings` are session settings
    /// in the form `name=value`, passed to the server when a connection
    /// starts.
    pub fn url_with(&self, database: &str, settings: &[&str]) -> String {
        let mut url = format!(
            "postgresql:///{database}?host={}&port={}&user={ROLE}",
            percent_encoded(&self.socket_directory.to_string_lossy()),
            self.port
        );
        if !settings.is_empty() {
            let options: Vec<String> = settings
                .iter()
                .map(|setting| format!("-c {setting}"))
                .collect();
            url.push_str("&options=");
            url.push_str(&percent_encoded(&options.join(" ")));
        }
        url
    }

    pub fn url(&self, database: &str) -> String {
        self.url_with(database, &[])
    }

    fn try_psql(&self, database: &str, sql: &str) -> Result<String, String> {
        let output = command(&self.psql)
            .args(["-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-h"])
            .arg(&self.socket_directory)
            .arg("-p")
            .arg(self.port.to_string())
            .args(["-U", ROLE, "-d", database, "-c", sql])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run psql: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_string())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    /// Runs SQL as the server's superuser and returns what `psql` prints:
    /// one line per row, columns separated by `|`.
    pub fn psql(&self, database: &str, sql: &str) -> String {
        self.try_psql(database, sql)
            .unwrap_or_else(|problem| panic!("psql failed on {sql:?}: {problem}"))
    }

    /// Creates a database for one test and returns its URL. A name is used
    /// once per test process.
    pub fn database(&self, name: &str) -> String {
        assert!(
            !name.is_empty()
                && name.len() <= 63
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "a test database is named with lower-case letters, digits and '_': {name:?}"
        );
        self.psql("postgres", &format!("create database {name}"));
        self.url(name)
    }
}
