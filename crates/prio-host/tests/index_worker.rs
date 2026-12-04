//! Durable worker and scope authorization against disposable PostgreSQL.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::index::{watch, worker};
use prio_host::modules::db;
use prio_host::modules::index::Index;
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

const NAMESPACE: &str = "fixture.library";
const SOURCE: &str = "documents";
const PIN: &str = "199338ca0bfab4507049cbd5da0ca99a4e0ea152d0cabdd4dbb02f6ca9ca8662";

struct Fixture {
    root: PathBuf,
    definition: PathBuf,
    connection: ConnectionConfig,
    cancel: Arc<AtomicBool>,
}

impl Fixture {
    fn new(db: &'static support::Server, name: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/prio-tests/worker")
            .join(name)
            .join(std::process::id().to_string());
        std::fs::create_dir_all(root.join("tree/nested")).unwrap();
        let root = root.canonicalize().unwrap();
        let definition = root.join("worker.prio");
        std::fs::write(&definition, "# Synthetic worker declaration\n").unwrap();
        let fixture = Self {
            root,
            definition,
            connection: ConnectionConfig::new(db.database(name)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let mut index = Index::new(fixture.connection.clone());
        assert_eq!(
            fixture
                .call(&mut index, "index.sources", json!([]))
                .unwrap(),
            json!([])
        );
        fixture
    }

    fn binding(&self) -> worker::Binding<'_> {
        worker::Binding {
            principal: "synthetic-worker",
            namespace: NAMESPACE,
            source: SOURCE,
            document: &self.definition,
            digest: PIN,
        }
    }

    fn declaration(&self) -> Json {
        json!({"name":SOURCE,"source":"fs","root":"tree","extract":["text","markdown"]})
    }

    fn grant_worker(&self, sql: &mut postgres::Client) {
        let path = self.definition.to_str().unwrap();
        let grants = vec![format!("fs.read:{}", self.root.join("tree").display())];
        sql.execute(
            "insert into prio_index.worker_grant
           (principal,database_role,role_oid,namespace,binding,owner_document,document_sha256,
             acquisition_capabilities,max_items,max_bytes,max_seconds,interval_seconds)
           select 'synthetic-worker',session_user,oid,$1,$2,$3,$4,$5,1000,1048576,20,3600
           from pg_roles where rolname=session_user",
            &[&NAMESPACE, &SOURCE, &path, &PIN, &grants],
        )
        .unwrap();
    }

    fn read_grant(&self, sql: &mut postgres::Client) {
        let path = self.definition.to_str().unwrap();
        sql.execute(
            "insert into prio_index.reader_grant
           (database_role,role_oid,owner_document,document_sha256,namespace,binding,read_history)
           select session_user,oid,$1,$2,$3,$4,true from pg_roles where rolname=session_user",
            &[&path, &PIN, &NAMESPACE, &SOURCE],
        )
        .unwrap();
    }

    fn call(&self, index: &mut Index, name: &str, args: Json) -> Result<Json, HostError> {
        let grants = Capabilities::parse(&[
            "index.read",
            "index.write",
            "index.query:fixture.library/*",
            "index.history:fixture.library/*",
        ]);
        let authority = Authority {
            requested: grants.clone(),
            granted: grants,
        };
        let manifest = json!({"program":{"namespace":NAMESPACE},"source":{"sha256":PIN}});
        let mut context = Context {
            authority: &authority,
            manifest: &manifest,
            run_id: "fixture-read",
            out_dir: None,
            open_transactions: &mut 0,
            cancel: &self.cancel,
            document: Some(&self.definition),
        };
        index
            .call(name, args.as_array().unwrap(), &mut context)
            .map(|values| values[0].clone())
    }

    fn tick(&self) -> Result<worker::Tick, HostError> {
        let mut index = Index::new(self.connection.clone());
        worker::tick(
            &self.connection,
            &self.binding(),
            &self.cancel,
            |ticket, key| {
                index.reconcile_worker(
                    ticket,
                    &self.binding(),
                    self.declaration(),
                    key,
                    &self.cancel,
                )
            },
        )
    }
}

fn published(result: worker::Tick) -> Json {
    let worker::Tick::Published(value) = result else {
        panic!("expected a publication")
    };
    value
}

#[test]
fn coalesced_hints_during_work_survive_and_scheduled_sweeps_recover_missed_events() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "durable_worker");
    let file = fixture.root.join("tree/nested/page.md");
    std::fs::write(&file, "first").unwrap();
    let mut sql = db::open_client(&fixture.connection).unwrap();
    fixture.grant_worker(&mut sql);
    let binding = fixture.binding();
    let filter = prio_host::index::glob::Filter::new(&["**/*.md".into()], &[]).unwrap();
    let watcher = watch::subscribe_selected(
        &fixture.connection,
        &binding,
        &fixture.root.join("tree"),
        &filter,
        &fixture.cancel,
    )
    .unwrap()
    .unwrap();
    std::fs::write(fixture.root.join("tree/nested/ignored.tmp"), "unselected").unwrap();
    assert!(!watcher.drain().dirty);
    std::fs::remove_file(fixture.root.join("tree/nested/ignored.tmp")).unwrap();
    let wake = worker::listen(&fixture.connection, &binding, &fixture.cancel).unwrap();
    let mut index = Index::new(fixture.connection.clone());
    let first = published(
        worker::tick(
            &fixture.connection,
            &binding,
            &fixture.cancel,
            |ticket, key| {
                let result = index.reconcile_worker(
                    ticket,
                    &binding,
                    fixture.declaration(),
                    key,
                    &fixture.cancel,
                )?;
                std::fs::write(&file, "later").unwrap();
                assert!(watch::wait(Some(&watcher), 2, &fixture.cancel).dirty);
                worker::invalidate(&fixture.connection, &binding, &fixture.cancel)?;
                watch::wait_authorized(None, Some(&wake), 3, &fixture.cancel, || Ok(()))?;
                assert!(wake.pending());
                worker::invalidate(&fixture.connection, &binding, &fixture.cancel)?;
                Ok(result)
            },
        )
        .unwrap(),
    );
    assert_eq!(first["added"], 1);
    assert_eq!(published(fixture.tick().unwrap())["changed"], 1);
    assert!(matches!(fixture.tick().unwrap(), worker::Tick::Idle { .. }));
    std::fs::write(&file, "missed event").unwrap();
    sql.execute(
        "update prio_index.worker_queue set due=clock_timestamp()",
        &[],
    )
    .unwrap();
    assert_eq!(published(fixture.tick().unwrap())["changed"], 1);
    assert!(matches!(fixture.tick().unwrap(), worker::Tick::Idle { .. }));
    let generations = sql
        .query_one(
            "select pending, completed from prio_index.worker_queue",
            &[],
        )
        .unwrap();
    assert_eq!(
        (generations.get::<_, i64>(0), generations.get::<_, i64>(1)),
        (3, 3)
    );
}

#[test]
fn a_committed_worker_request_replays_after_the_scheduler_loses_its_acknowledgement() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "worker_restart");
    let file = fixture.root.join("tree/nested/page.md");
    std::fs::write(file, "retained after publication").unwrap();
    let mut sql = db::open_client(&fixture.connection).unwrap();
    fixture.grant_worker(&mut sql);
    let binding = fixture.binding();
    let mut index = Index::new(fixture.connection.clone());
    let mut committed = None;
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worker::tick(
            &fixture.connection,
            &binding,
            &fixture.cancel,
            |ticket, key| {
                committed = Some(
                    index
                        .reconcile_worker(
                            ticket,
                            &binding,
                            fixture.declaration(),
                            key,
                            &fixture.cancel,
                        )
                        .unwrap(),
                );
                panic!("simulate stopping after commit and before queue acknowledgement");
            },
        )
    }));
    assert!(stopped.is_err() && committed.is_some());
    std::fs::rename(fixture.root.join("tree"), fixture.root.join("offline")).unwrap();
    assert_eq!(published(fixture.tick().unwrap()), committed.unwrap());
    assert_eq!(
        sql.query_one("select count(*) from prio_index.scans", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}

#[test]
fn revoked_worker_policy_and_shared_reader_policy_fail_closed() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "worker_policy_revocation");
    std::fs::write(fixture.root.join("tree/a.txt"), "one").unwrap();
    std::fs::write(fixture.root.join("tree/b.txt"), "two").unwrap();
    let mut sql = db::open_client(&fixture.connection).unwrap();
    fixture.grant_worker(&mut sql);
    fixture.read_grant(&mut sql);
    sql.execute("update prio_index.policy_mode set require_scoped=true", &[])
        .unwrap();
    assert_eq!(published(fixture.tick().unwrap())["seen"], 2);
    let mut author = Index::new(fixture.connection.clone());
    assert_eq!(
        fixture
            .call(&mut author, "index.apply", json!([]))
            .unwrap_err()
            .kind,
        "index.policy_denied"
    );
    sql.execute("insert into prio_index.author_grant (database_role, role_oid, owner_document, document_sha256, namespace)
        select session_user, oid, $1, $2, $3 from pg_roles where rolname=session_user",
        &[&fixture.definition.to_str().unwrap(), &PIN, &NAMESPACE]).unwrap();
    assert_eq!(
        fixture.call(&mut author, "index.apply", json!([])).unwrap()["records"],
        0
    );
    let spec = json!({"scope":"fixture.library/documents","mode":"structured"});
    let mut reader = Index::new(fixture.connection.clone());
    let page = fixture
        .call(&mut reader, "index.query", json!([spec,{"limit":1}]))
        .unwrap();
    assert!(page["next"].is_string());
    let status = fixture
        .call(
            &mut reader,
            "index.status",
            json!([{"scope":"fixture.library/documents","status":"complete"}]),
        )
        .unwrap();
    assert_eq!(status["items"][0]["seen"], 2);
    assert!(status["items"][0]["attempt_id"].is_string());
    assert_eq!(
        fixture
            .call(&mut reader, "index.sources", json!([]))
            .unwrap_err()
            .kind,
        "index.policy_denied"
    );
    sql.execute(
        "update prio_index.reader_grant set read_history=false where binding=$1",
        &[&SOURCE],
    )
    .unwrap();
    assert_eq!(
        fixture
            .call(
                &mut reader,
                "index.query",
                json!([spec,{"cursor":page["next"]}])
            )
            .unwrap_err()
            .kind,
        "index.stale_cursor"
    );
    assert_eq!(
        fixture
            .call(
                &mut reader,
                "index.query",
                json!([{"scope":"fixture.library/elsewhere","mode":"structured"}])
            )
            .unwrap_err()
            .kind,
        "index.policy_denied"
    );

    worker::invalidate(&fixture.connection, &fixture.binding(), &fixture.cancel).unwrap();
    let mut index = Index::new(fixture.connection.clone());
    let error = worker::tick(
        &fixture.connection,
        &fixture.binding(),
        &fixture.cancel,
        |ticket, key| {
            sql.execute("update prio_index.worker_grant set enabled=false", &[])
                .unwrap();
            let error = index
                .reconcile_worker(
                    ticket,
                    &fixture.binding(),
                    fixture.declaration(),
                    key,
                    &fixture.cancel,
                )
                .unwrap_err();
            assert_eq!(error.kind, "index.policy_denied");
            Err(error)
        },
    );
    assert!(matches!(error,Err(ref error) if error.kind=="index.policy_denied"));
    assert_eq!(
        sql.query_one("select count(*) from prio_index.scans", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}

#[test]
fn a_database_login_can_run_its_worker_without_policy_or_schema_ownership() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "worker_login");
    let root = fixture.root.join("tree");
    std::fs::write(root.join("page.txt"), "worker role payload").unwrap();
    let mut operator = db::open_client(&fixture.connection).unwrap();
    operator.batch_execute("create role fixture_index_worker login;
        grant usage on schema prio_index to fixture_index_worker;
        grant execute on function prio_index.worker_policy_fence(uuid,uuid,text,text,text,text) to fixture_index_worker;
        grant select on prio_migrations, prio_index.legacy_backfill, prio_index.relationship_backfill,
            prio_index.worker_grant to fixture_index_worker;
        grant select, insert, update on prio_index.worker_queue to fixture_index_worker;
        grant usage on all sequences in schema prio_index to fixture_index_worker;
        grant select, insert, update, delete on prio_index.sources, prio_index.scans,
            prio_index.documents, prio_index.extracts, prio_index.observations,
            prio_index.reconciliation_request, prio_index.instance, prio_index.publication,
            prio_index.source, prio_index.root, prio_index.resource, prio_index.location,
            prio_index.payload, prio_index.revision, prio_index.acquisition,
            prio_index.resource_current, prio_index.extraction, prio_index.active_extraction,
            prio_index.relationship, prio_index.relationship_evidence, prio_index.extraction_selection,
            prio_index.entity, prio_index.entity_version to fixture_index_worker;
        update prio_index.policy_mode set require_scoped = true;").unwrap();
    let caps = vec![format!("fs.read:{}", root.display())];
    operator
        .execute(
            "insert into prio_index.worker_grant
        (principal,database_role,role_oid,namespace,binding,owner_document,document_sha256,
            acquisition_capabilities,max_items,max_bytes,max_seconds,interval_seconds)
        select 'synthetic-worker',rolname,oid,$1,$2,$3,$4,$5,200,1048576,10,3600
        from pg_roles where rolname='fixture_index_worker'",
            &[
                &NAMESPACE,
                &SOURCE,
                &fixture.definition.to_str().unwrap(),
                &PIN,
                &caps,
            ],
        )
        .unwrap();
    let login = ConnectionConfig::new(
        fixture
            .connection
            .url
            .replace("user=prio", "user=fixture_index_worker"),
    );
    let mut role = db::open_client(&login).unwrap();
    assert_eq!(
        role.query_one("select session_user::text", &[])
            .unwrap()
            .get::<_, &str>(0),
        "fixture_index_worker"
    );
    assert!(
        role.execute("update prio_index.worker_grant set enabled=false", &[])
            .is_err()
    );
    assert!(
        role.execute("create table prio_index.untitled (id int)", &[])
            .is_err()
    );
    let mut index = Index::new(login.clone());
    let binding = fixture.binding();
    let acquired = worker::tick(&login, &binding, &fixture.cancel, |grant, request| {
        index.reconcile_worker(
            grant,
            &binding,
            fixture.declaration(),
            request,
            &fixture.cancel,
        )
    })
    .map(published)
    .unwrap();
    assert_eq!(acquired["seen"], 1);
    assert_eq!(
        operator
            .query_one("select text from prio_index.documents", &[])
            .unwrap()
            .get::<_, &str>(0),
        "worker role payload"
    );
}
