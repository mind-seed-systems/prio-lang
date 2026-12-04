//! Operator acquisition and durable publication on disposable PostgreSQL.

mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prio_host::index::{catalogue_capture, catalogue_publish, store, worker};
use prio_host::modules::core::sha256_hex;
use prio_host::modules::db::{self, Session};
use prio_host::modules::index::Index;
use prio_host::modules::{Context, Module};
use prio_host::sandbox::find_program;
use prio_host::{Authority, Capabilities, ConnectionConfig};
use serde_json::{Value as Json, json};

const NAMESPACE: &str = "fixture.catalogue";
const PRINCIPAL: &str = "operator-fixture";

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    connection: ConnectionConfig,
    cancel: Arc<AtomicBool>,
}

impl Fixture {
    fn new(pg: &'static postgres_server::Server, database: &str) -> Self {
        let root = common::scratch(database);
        let config = root.join("host.toml");
        let connection = ConnectionConfig::new(pg.database(database));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut session = Session::open(&connection).unwrap();
        store::migrate(&mut session, &cancel).unwrap();
        std::fs::write(
            &config,
            format!(
                "[connections.store]\nurl = {:?}\n[index]\nconnection = \"store\"\n",
                connection.url
            ),
        )
        .unwrap();
        Self {
            root,
            config,
            connection,
            cancel,
        }
    }

    fn provision(&self, source: &str, body: Json, capability: &str) -> PathBuf {
        let path = self.root.join(format!("{source}.json"));
        let definition = json!({"namespace":NAMESPACE,"source":source,"acquire":body}).to_string();
        std::fs::write(&path, &definition).unwrap();
        let path = path.canonicalize().unwrap();
        db::open_client(&self.connection)
            .unwrap()
            .execute(
                "insert into prio_index.worker_grant
           (principal,database_role,role_oid,namespace,binding,owner_document,document_sha256,
             acquisition_capabilities,max_items,max_bytes,max_seconds,interval_seconds)
           select $1,session_user,oid,$2,$3,$4,$5,$6,64,65536,15,3600
           from pg_roles where rolname=session_user",
                &[
                    &PRINCIPAL,
                    &NAMESPACE,
                    &format!("catalogue:{source}"),
                    &path.to_str().unwrap(),
                    &sha256_hex(definition.as_bytes()),
                    &vec![capability],
                ],
            )
            .unwrap();
        path
    }

    fn args(&self, path: &Path) -> Vec<String> {
        vec![
            path.to_string_lossy().into_owned(),
            "--config".into(),
            self.config.to_string_lossy().into_owned(),
            "--worker".into(),
            PRINCIPAL.into(),
        ]
    }

    fn output(&self, path: &Path) -> Json {
        let mut out = Vec::new();
        assert_eq!(
            prio_cli::catalogue_publisher::run(&self.args(path), &mut out, self.cancel.clone()),
            Ok(0)
        );
        serde_json::from_slice(&out).unwrap()
    }

    fn batch(&self, receipt: &Json, permitted_scope: &str) -> Option<Json> {
        let mut index = Index::new(self.connection.clone());
        let held = Capabilities::parse(&[format!("index.query:{permitted_scope}")]);
        let authority = Authority {
            requested: held.clone(),
            granted: held,
        };
        let document = self.root.join("consumer.prio");
        let mut context = Context {
            authority: &authority,
            manifest: &Json::Null,
            run_id: "fixture-catalogue",
            out_dir: None,
            open_transactions: &mut 0,
            cancel: &self.cancel,
            document: Some(&document),
        };
        let result = index.call(
            "index.get",
            &[
                receipt["reference"].clone(),
                json!({"scope":receipt["scope"],"payload":true}),
            ],
            &mut context,
        );
        match result {
            Ok(values) => values[0]["payload"]
                .as_str()
                .map(|text| serde_json::from_str::<Json>(text).unwrap()["data"].clone()),
            Err(error) if error.kind == "capability.denied" => None,
            Err(error) => panic!("{}: {}", error.kind, error.message),
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[test]
fn host_volume_and_session_publishers_retain_exact_independent_evidence() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let fixture = Fixture::new(pg, "cli_catalogue_local_publishers");
    let uid = rustix::process::geteuid().as_raw();
    let heartbeat = fixture.root.join("beech-id");
    std::fs::write(&heartbeat, "fixture-beech\n").unwrap();
    let host=fixture.provision("host",json!({"kind":"host","project":"local:survey","host":"beech",
        "identity_file":heartbeat,"identity":"fixture-beech","owner_uid":uid,"max_age_seconds":300}),"catalogue.host:beech");
    let volume = fixture.root.join("volume");
    std::fs::create_dir(&volume).unwrap();
    std::fs::write(volume.join(".prio-volume-id"), "fixture-volume\n").unwrap();
    let storage = fixture.provision(
        "storage",
        json!({"kind":"storage","project":"local:survey","host":"beech","volume":"research",
        "path":volume,"identity":"fixture-volume","owner_uid":uid,"max_age_seconds":300}),
        "catalogue.storage:research",
    );
    let path = fixture.root.join("session-report.json");
    let observed = now() - 7;
    std::fs::write(
        &path,
        json!({"version":"catalogue-session-report/1","project":"local:survey","checkout":"review",
        "session":"survey-17","observed_at":observed,"state":"active","task":"review-1"})
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let session = fixture.provision(
        "session",
        json!({"kind":"session","project":"local:survey","checkout":"review",
        "session":"survey-17","path":path,"owner_uid":uid,"max_age_seconds":300}),
        "catalogue.session:survey-17",
    );
    let host_receipt = fixture.output(&host);
    let storage_receipt = fixture.output(&storage);
    let session_receipt = fixture.output(&session);
    let host_batch = fixture
        .batch(&host_receipt, "fixture.catalogue/catalogue:host")
        .unwrap();
    assert_eq!(host_batch["observations"][0]["availability"], "available");
    assert!(
        fixture
            .batch(&session_receipt, "fixture.catalogue/catalogue:host")
            .is_none()
    );
    let original = fixture
        .batch(&session_receipt, "fixture.catalogue/catalogue:session")
        .unwrap();
    assert_eq!(original["observations"][0]["observed_at"], observed);
    let mut op = db::open_client(&fixture.connection).unwrap();
    op.execute(
        "update prio_index.worker_queue set due=clock_timestamp()",
        &[],
    )
    .unwrap();
    std::fs::write(
        &path,
        json!({"version":"catalogue-session-report/1","project":"local:survey","checkout":"review",
        "session":"survey-17","observed_at":observed-1,"state":"paused"})
        .to_string(),
    )
    .unwrap();
    let reordered = fixture.output(&session);
    let retained = fixture
        .batch(&reordered, "fixture.catalogue/catalogue:session")
        .unwrap();
    assert_eq!(retained["state"], "unavailable");
    assert_eq!(retained["observations"], original["observations"]);
    op.execute(
        "update prio_index.worker_queue set due=clock_timestamp()",
        &[],
    )
    .unwrap();
    std::fs::rename(&volume, fixture.root.join("offline-volume")).unwrap();
    std::fs::remove_file(path).unwrap();
    let missing_volume = fixture.output(&storage);
    let missing_session = fixture.output(&session);
    assert_eq!(missing_volume["reference"], storage_receipt["reference"]);
    assert_eq!(missing_session["reference"], session_receipt["reference"]);
    let storage = fixture
        .batch(&missing_volume, "fixture.catalogue/catalogue:storage")
        .unwrap();
    assert_eq!(storage["state"], "available");
    assert_eq!(storage["observations"][0]["availability"], "unavailable");
    let session = fixture
        .batch(&missing_session, "fixture.catalogue/catalogue:session")
        .unwrap();
    assert_eq!(session["state"], "unavailable");
    assert_eq!(session["observations"], original["observations"]);
    for batch in [host_batch, storage, session] {
        assert!(!batch.to_string().contains(fixture.root.to_str().unwrap()));
    }
}

#[test]
fn a_committed_publisher_replays_its_receipt_without_recapturing() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let fixture = Fixture::new(pg, "cli_catalogue_publisher_restart");
    let heartbeat = fixture.root.join("beech-id");
    std::fs::write(&heartbeat, "fixture-beech\n").unwrap();
    let acquire = json!({"kind":"host","project":"local:survey","host":"beech",
        "identity_file":heartbeat,"identity":"fixture-beech","owner_uid":rustix::process::geteuid().as_raw(),"max_age_seconds":300});
    let capability = "catalogue.host:beech";
    let path = fixture.provision("host", acquire.clone(), capability);
    let digest = sha256_hex(&std::fs::read(&path).unwrap());
    let binding = worker::Binding {
        principal: PRINCIPAL,
        namespace: NAMESPACE,
        source: "catalogue:host",
        document: &path,
        digest: &digest,
    };
    let capture = catalogue_capture::Binding::parse(&acquire).unwrap();
    let identity = sha256_hex(br#"["host","local:survey",["beech","fixture-beech"]]"#);
    let grant = catalogue_publish::Acquisition {
        capability,
        identity: &identity,
    };
    let mut committed = None;
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worker::tick(
            &fixture.connection,
            &binding,
            &fixture.cancel,
            |ticket, key| {
                committed = Some(
                    catalogue_publish::publish(
                        &fixture.connection,
                        &binding,
                        ticket,
                        key,
                        &grant,
                        &fixture.cancel,
                        |time| catalogue_capture::capture(&capture, time, &fixture.cancel),
                    )
                    .unwrap(),
                );
                panic!(
                    "simulate a stopped supervisor after publication and before acknowledgement"
                );
            },
        )
    }));
    assert!(stopped.is_err() && committed.is_some());
    std::fs::remove_file(heartbeat).unwrap();
    let replay = fixture.output(&path);
    assert_eq!(replay, committed.unwrap());
    let mut db = db::open_client(&fixture.connection).unwrap();
    assert_eq!(
        db.query_one("select count(*) from prio_index.acquisition", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}

fn git(git: &Path, repo: &Path, args: &[&str]) -> String {
    let output = Command::new(git)
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn wait_until(
    stage: &str,
    mut observe: impl FnMut() -> Option<(String, Json)>,
    satisfied: impl Fn(&(String, Json)) -> bool,
) -> (String, Json) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match observe() {
            Some(value) if satisfied(&value) => return value,
            last => assert!(
                Instant::now() < deadline,
                "catalogue publisher timed out during {stage}; last retained observation: {last:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn git_publisher_refreshes_nested_edits_and_rebinds_after_checkout_unavailability() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let fixture = Fixture::new(pg, "cli_catalogue_git_watch");
    let repo = fixture.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git_executable = find_program("git")
        .expect("git fixture tool")
        .canonicalize()
        .unwrap();
    git(
        &git_executable,
        &repo,
        &["init", "-q", "--initial-branch=main"],
    );
    let nested = repo.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let file = nested.join("page.txt");
    std::fs::write(&file, "first\n").unwrap();
    git(&git_executable, &repo, &["add", "nested/page.txt"]);
    git(
        &git_executable,
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-qm",
            "Seed fixture",
        ],
    );
    let head = std::fs::read(repo.join(".git/HEAD")).unwrap();
    let index = std::fs::read(repo.join(".git/index")).unwrap();
    let libraries = Command::new("ldd").arg(&git_executable).output().unwrap();
    assert!(libraries.status.success());
    let paths: Vec<&str> = std::str::from_utf8(&libraries.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_whitespace().find(|word| word.starts_with('/')))
        .collect();
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.config)
        .unwrap();
    writeln!(config,"[git]\nprogram = {:?}\nruntime_files = {:?}\n[git.checkouts.review]\npath = {:?}\ngit_dir = {:?}\ncommon_dir = {:?}",
        git_executable,paths,repo,repo.join(".git"),repo.join(".git")).unwrap();
    drop(config);
    let config = prio_host::HostConfig::load(&fixture.config).unwrap();
    let pin =
        prio_host::index::catalogue_git::binding_sha256(config.git.as_ref().unwrap(), "review")
            .unwrap();
    let definition = fixture.provision(
        "git",
        json!({"kind":"git","project":"local:survey","checkout":"review","checkout_kind":"primary",
               "binding_sha256":pin,"max_age_seconds":300}),
        "git.read:review",
    );
    let mut args = fixture.args(&definition);
    args.push("--watch".to_string());
    let cancel = fixture.cancel.clone();
    let running = std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = prio_cli::catalogue_publisher::run(&args, &mut out, cancel);
        (result, String::from_utf8(out).unwrap())
    });
    let mut sql = db::open_client(&fixture.connection).unwrap();
    let published = |db: &mut Session| {
        db.client()
            .query_opt(
                "select c.resource_id::text, p.body::jsonb -> 'data'
                 from prio_index.resource_current c join prio_index.revision r
                   on r.resource_id = c.resource_id and r.sequence = c.revision_sequence
                 join prio_index.payload p on p.id = r.payload_id",
                &[],
            )
            .unwrap()
            .map(|row| (row.get::<_, String>(0), row.get::<_, Json>(1)))
    };
    let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut connection = Session::open(&fixture.connection).unwrap();
        let matches_dirty = |batch: &Json, dirty: bool| {
            batch["state"] == "available" && batch["observations"][0]["dirty"] == dirty
        };
        wait_until(
            "initial clean acquisition",
            || published(&mut connection),
            |(_, batch)| matches_dirty(batch, false),
        );
        std::fs::write(&file, "other\n").unwrap();
        let (original, known) = wait_until(
            "first nested edit with unchanged Git metadata",
            || published(&mut connection),
            |(_, batch)| matches_dirty(batch, true),
        );

        let offline = fixture.root.join("checkout-offline");
        std::fs::rename(&repo, &offline).unwrap();
        let (unavailable, retained) = wait_until(
            "checkout became unavailable",
            || published(&mut connection),
            |(_, batch)| batch["state"] == "unavailable",
        );
        assert_eq!(unavailable, original);
        assert_eq!(retained["observations"], known["observations"]);

        // The lost subscription cannot report the checkout's return. A
        // scoped hint drives the same reconciliation as a scheduled revisit.
        std::fs::rename(&offline, &repo).unwrap();
        std::fs::write(&file, "first\n").unwrap();
        let mut hint = fixture.args(&definition);
        hint.push("--hint".to_string());
        assert_eq!(
            prio_cli::catalogue_publisher::run(&hint, &mut Vec::new(), fixture.cancel.clone()),
            Ok(0)
        );
        let (returned, _) = wait_until(
            "scoped hint after checkout return",
            || published(&mut connection),
            |(_, batch)| matches_dirty(batch, false),
        );
        assert_eq!(returned, original);

        // Edit immediately after observing the returned publication. The
        // rebound watcher must catch this edit without another scoped hint.
        std::fs::write(&file, "another ordinary edit\n").unwrap();
        let (refreshed, _) = wait_until(
            "nested edit immediately after reattachment",
            || published(&mut connection),
            |(_, batch)| matches_dirty(batch, true),
        );
        assert_eq!(refreshed, original);
    }));
    fixture.cancel.store(true, Ordering::Relaxed);
    let (result, output) = running.join().unwrap();
    seen.unwrap_or_else(|_| panic!("Git publisher did not recover: {result:?}\n{output}"));
    assert_eq!(result, Ok(0), "{output}");
    assert_eq!(std::fs::read(repo.join(".git/HEAD")).unwrap(), head);
    assert_eq!(std::fs::read(repo.join(".git/index")).unwrap(), index);
    assert!(
        sql.query_one(
            "select count(*) >= 5 from prio_index.catalogue_receipt",
            &[]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
}

#[test]
fn a_revoked_catalogue_claim_cannot_create_a_source_or_a_receipt() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let fixture = Fixture::new(pg, "cli_catalogue_publisher_revoked");
    let heartbeat = fixture.root.join("beech-id");
    std::fs::write(&heartbeat, "fixture-beech\n").unwrap();
    let acquire = json!({"kind":"host","project":"local:survey","host":"beech",
        "identity_file":heartbeat,"identity":"fixture-beech","owner_uid":rustix::process::geteuid().as_raw(),"max_age_seconds":300});
    let capability = "catalogue.host:beech";
    let path = fixture.provision("host", acquire.clone(), capability);
    let digest = sha256_hex(&std::fs::read(&path).unwrap());
    let binding = worker::Binding {
        principal: PRINCIPAL,
        namespace: NAMESPACE,
        source: "catalogue:host",
        document: &path,
        digest: &digest,
    };
    let capture = catalogue_capture::Binding::parse(&acquire).unwrap();
    let identity = sha256_hex(br#"["host","local:survey",["beech","fixture-beech"]]"#);
    let grant = catalogue_publish::Acquisition {
        capability,
        identity: &identity,
    };
    let mut operator = db::open_client(&fixture.connection).unwrap();
    let result = worker::tick(
        &fixture.connection,
        &binding,
        &fixture.cancel,
        |ticket, key| {
            catalogue_publish::publish(
                &fixture.connection,
                &binding,
                ticket,
                key,
                &grant,
                &fixture.cancel,
                |time| {
                    let captured = catalogue_capture::capture(&capture, time, &fixture.cancel)?;
                    operator
                        .execute("update prio_index.worker_grant set enabled=false", &[])
                        .unwrap();
                    Ok(captured)
                },
            )
        },
    );
    assert!(matches!(result, Err(error) if error.kind == "index.policy_denied"));
    let state = operator.query_one("select (select count(*) from prio_index.source), (select count(*) from prio_index.catalogue_receipt)", &[]).unwrap();
    assert_eq!((state.get::<_, i64>(0), state.get::<_, i64>(1)), (0, 0));
}
