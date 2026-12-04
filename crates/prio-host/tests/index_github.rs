//! GitHub indexing through the host boundary, with scripted reads and PostgreSQL.

mod support;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use prio_host::effects::MemoryLedger;
use prio_host::modules::github::{Fixture, GitHub, Response};
use prio_host::modules::index::Index;
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

const REPO: &str = "/repos/example-org/notes";
const PATH: &str = "example-org/notes/notes.md";
const COMMIT: &str = "1111111111111111111111111111111111111111";
const OTHER_COMMIT: &str = "4444444444444444444444444444444444444444";
const TREE: &str = "2222222222222222222222222222222222222222";
const OTHER_TREE: &str = "5555555555555555555555555555555555555555";
const BLOB: &str = "3333333333333333333333333333333333333333";
const ISSUES: &str =
    "/repos/example-org/notes/issues?state=all&sort=created&direction=asc&per_page=100";
const READ: &str = "github.read:example-org/notes";

fn repository(id: u64) -> Json {
    json!({"id": id, "full_name": "example-org/notes", "default_branch": "main"})
}

fn snapshot(fixture: Fixture, revision: &str, repository_id: u64, truncated: bool) -> Fixture {
    let entries = if truncated {
        json!([])
    } else {
        json!([{"path": "notes.md", "type": "blob", "mode": "100644", "sha": BLOB, "size": 6}])
    };
    let fixture = repository_tree(fixture, revision, repository_id, TREE, entries, truncated);
    if truncated {
        return fixture
            .answer("GET", ISSUES, Response::json(503, &json!({})))
            .get(REPO, repository(repository_id));
    }
    with_blob(fixture)
        .get(
            ISSUES,
            json!([{
                "number": 7, "title": "Synthetic issue", "state": "closed",
                "updated_at": "2026-02-01T00:00:00Z",
                "url": format!("https://api.github.com{REPO}/issues/7")
            }]),
        )
        .get(REPO, repository(repository_id))
}

fn repository_tree(
    fixture: Fixture,
    revision: &str,
    repository_id: u64,
    tree: &str,
    entries: Json,
    truncated: bool,
) -> Fixture {
    fixture
        .get(REPO, repository(repository_id))
        .get(
            &format!("{REPO}/git/ref/heads/main"),
            json!({
                "ref": "refs/heads/main", "url": format!("https://api.github.com{REPO}/git/refs/heads/main"),
                "object": {"type": "commit", "sha": revision}
            }),
        )
        .get(
            &format!("{REPO}/git/commits/{revision}"),
            json!({
                "sha": revision, "url": format!("https://api.github.com{REPO}/git/commits/{revision}"),
                "tree": {"sha": tree}
            }),
        )
        .get(
            &format!("{REPO}/git/trees/{tree}?recursive=1"),
            json!({
                "sha": tree, "url": format!("https://api.github.com{REPO}/git/trees/{tree}"),
                "truncated": truncated, "tree": entries
            }),
        )
}

fn with_blob(fixture: Fixture) -> Fixture {
    fixture.get(
        &format!("{REPO}/git/blobs/{BLOB}"),
        json!({
            "sha": BLOB, "url": format!("https://api.github.com{REPO}/git/blobs/{BLOB}"),
            "size": 6, "encoding": "base64", "content": "IyBOb3Rl"
        }),
    )
}

fn call(
    index: &mut Index,
    github_granted: bool,
    function: &str,
    args: Json,
) -> Result<Json, HostError> {
    let capabilities = ["index.read", "index.write", READ];
    let authority = Authority {
        requested: Capabilities::parse(&capabilities),
        granted: Capabilities::parse(if github_granted {
            &capabilities
        } else {
            &capabilities[..2]
        }),
    };
    let manifest = json!({
        "program": {"namespace": "example.index_test", "subagent": {"name": "scan"}},
        "indexes": [{
            "name": "remote", "source": "github", "owner": "example-org",
            "repos": ["notes"], "work": ["issues"], "extract": ["text", "markdown"]
        }]
    });
    let cancel = Arc::new(AtomicBool::new(false));
    let mut context = Context {
        authority: &authority,
        manifest: &manifest,
        run_id: "synthetic-github-index",
        out_dir: None,
        open_transactions: &mut 0,
        cancel: &cancel,
        document: Some(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/Cargo.toml"
        ))),
    };
    let mut result = index.call(function, args.as_array().unwrap(), &mut context)?;
    assert_eq!(result.len(), 1);
    Ok(result.remove(0))
}

#[test]
fn github_scans_persist_commit_evidence_and_keep_unseen_data_on_partial_retry() {
    let Some(pg) = support::server() else {
        return;
    };
    let fixture = snapshot(Fixture::new(), COMMIT, 41, false);
    let fixture = snapshot(fixture, COMMIT, 41, false);
    let fixture = snapshot(fixture, COMMIT, 41, true);
    let log = fixture.log();
    let github = Rc::new(RefCell::new(GitHub::new(
        Box::new(fixture),
        Box::new(MemoryLedger::default()),
    )));
    let database = pg.database("index_github_script");
    let mut index = Index::new(ConnectionConfig::new(&database)).with_github(github);

    let denied = call(&mut index, false, "index.scan", json!(["remote"])).unwrap_err();
    assert_eq!(denied.kind, "capability.denied");
    assert!(log.requests().is_empty());

    let first = call(&mut index, true, "index.scan", json!(["remote"])).unwrap();
    assert_eq!(first["status"], "complete");
    assert_eq!(first["added"], 1);
    let doc = call(&mut index, true, "index.read", json!(["remote", PATH])).unwrap();
    assert_eq!(doc["revision"], COMMIT);
    assert_eq!(doc["text"], "# Note");
    let observations = call(
        &mut index,
        true,
        "index.observations",
        json!([{"source": "remote", "kind": "issue"}]),
    )
    .unwrap();
    assert_eq!(observations.as_array().unwrap().len(), 1);
    assert_eq!(observations[0]["key"], "example-org/notes/7");
    assert_eq!(observations[0]["state"], "closed");
    assert_eq!(observations[0]["remote_version"], "2026-02-01T00:00:00Z");
    assert_eq!(observations[0]["data"]["repository"], "example-org/notes");
    assert_eq!(observations[0]["data"]["repository_id"], 41);

    let retry = call(&mut index, true, "index.scan", json!(["remote"])).unwrap();
    assert_eq!(retry["status"], "complete");
    assert_eq!(retry["added"], 0);
    assert_eq!(retry["unchanged"], 1);
    let partial = call(&mut index, true, "index.scan", json!(["remote"])).unwrap();
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["deleted"], 0);
    let retained = call(&mut index, true, "index.read", json!(["remote", PATH])).unwrap();
    assert_eq!(retained["state"], "present");
    assert_eq!(retained["stale"], true);
    assert_eq!(retained["revision"], COMMIT);
    assert_eq!(retained["text"], "# Note");
    let retained_observations = call(
        &mut index,
        true,
        "index.observations",
        json!([{"source": "remote", "kind": "issue"}]),
    )
    .unwrap();
    assert_eq!(retained_observations.as_array().unwrap().len(), 1);
    assert_eq!(retained_observations[0]["key"], observations[0]["key"]);
    assert_eq!(
        retained_observations[0]["remote_version"],
        observations[0]["remote_version"]
    );
    assert!(log.requests().iter().all(|request| request.method == "GET"));
    assert!(log.unscripted().is_empty(), "{:?}", log.unscripted());
    assert!(log.unused().is_empty(), "{:?}", log.unused());
}

#[test]
fn github_scans_roll_back_if_the_repository_name_resolves_to_a_different_id() {
    let Some(pg) = support::server() else {
        return;
    };
    let fixture = snapshot(Fixture::new(), COMMIT, 41, false);
    let fixture = repository_tree(
        fixture,
        OTHER_COMMIT,
        41,
        OTHER_TREE,
        json!([{"path": "incoming.md", "type": "blob", "mode": "100644", "sha": BLOB, "size": 6}]),
        false,
    );
    let fixture = with_blob(fixture)
        .get(
            ISSUES,
            json!([{"number": 10, "title": "Replacement issue", "state": "open"}]),
        )
        .get(REPO, repository(42));
    let log = fixture.log();
    let github = Rc::new(RefCell::new(GitHub::new(
        Box::new(fixture),
        Box::new(MemoryLedger::default()),
    )));
    let database = pg.database("index_github_repository_identity");
    let mut index = Index::new(ConnectionConfig::new(&database)).with_github(github);

    let first = call(&mut index, true, "index.scan", json!(["remote"])).unwrap();
    assert_eq!(first["status"], "complete");
    let error = call(&mut index, true, "index.scan", json!(["remote"])).unwrap_err();
    assert_eq!(error.kind, "index.repository_changed");
    assert_eq!(error.detail["repository"], "example-org/notes");
    assert!(error.message.contains("different repository ID"));

    let docs = call(
        &mut index,
        true,
        "index.documents",
        json!([{"source": "remote"}]),
    )
    .unwrap();
    assert_eq!(docs.as_array().unwrap().len(), 1);
    assert_eq!(docs[0]["path"], PATH);
    assert_eq!(docs[0]["state"], "present");
    assert_eq!(docs[0]["revision"], COMMIT);
    let kept = call(&mut index, true, "index.read", json!(["remote", PATH])).unwrap();
    assert_eq!(kept["text"], "# Note");
    let work = call(
        &mut index,
        true,
        "index.observations",
        json!([{"source": "remote"}]),
    )
    .unwrap();
    assert_eq!(work.as_array().unwrap().len(), 1);
    assert_eq!(work[0]["key"], "example-org/notes/7");
    assert!(log.unscripted().is_empty(), "{:?}", log.unscripted());
    assert!(log.unused().is_empty(), "{:?}", log.unused());
}

#[test]
fn a_lost_staging_session_releases_its_claim_without_publishing() {
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use std::time::Duration;

    use prio_host::modules::github::{Request, Transport, TransportError};

    struct StagingGate {
        fixture: Fixture,
        ready: SyncSender<()>,
        resume: Receiver<()>,
    }

    impl Transport for StagingGate {
        fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
            if request.path == ISSUES {
                self.ready.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(15)).unwrap();
            }
            self.fixture.send(request)
        }
    }

    let Some(pg) = support::server() else { return };
    let name = "index_github_staging_interrupted";
    let url = pg.database(name);
    let connector = |transport: Box<dyn Transport>| {
        Index::new(ConnectionConfig::new(&url)).with_github(Rc::new(RefCell::new(GitHub::new(
            transport,
            Box::new(MemoryLedger::default()),
        ))))
    };
    let mut baseline = connector(Box::new(snapshot(Fixture::new(), COMMIT, 41, false)));
    call(&mut baseline, true, "index.scan", json!(["remote"])).unwrap();
    drop(baseline);
    let entries: Vec<_> = (0..129)
        .map(|id| json!({"path": format!("link-{id:03}"), "type": "blob", "mode": "120000"}))
        .collect();
    let fixture = repository_tree(
        Fixture::new(),
        OTHER_COMMIT,
        41,
        OTHER_TREE,
        json!(entries),
        false,
    )
    .get(ISSUES, json!([]))
    .get(REPO, repository(41));
    let request = json!(["remote", "interrupted"]);
    let (ready, staged) = mpsc::sync_channel(0);
    let (resume, proceed) = mpsc::sync_channel(0);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut index = connector(Box::new(StagingGate {
                fixture,
                ready,
                resume: proceed,
            }));
            call(&mut index, true, "index.reconcile", request.clone())
        });
        staged.recv_timeout(Duration::from_secs(15)).unwrap();
        let old_data = pg.psql(name, "select count(*), max(text) from prio_index.documents");
        let session = pg.psql(name,
            "select pid, state, xact_start is null from pg_stat_activity where datname = current_database() \
             and query like 'insert into pg_temp.prio_scan_documents%' and pid <> pg_backend_pid()");
        let pid = session.split('|').next().unwrap();
        let terminated = pg.psql(name, &format!("select pg_terminate_backend({pid}, 5000)"));
        resume.send(()).unwrap();
        assert_eq!(old_data, "1|# Note");
        assert!(session.ends_with("|idle|t"), "{session}");
        assert_eq!(terminated, "t");
        assert!(worker.join().unwrap().is_err());
    });
    assert_eq!(
        pg.psql(name, "select count(*), max(text) from prio_index.documents"),
        "1|# Note"
    );
    assert_eq!(
        pg.psql(
            name,
            "select count(*) from pg_class where relname = 'prio_scan_documents'"
        ),
        "0"
    );

    let mut retry = connector(Box::new(snapshot(Fixture::new(), OTHER_COMMIT, 41, false)));
    let complete = call(&mut retry, true, "index.reconcile", request.clone()).unwrap();
    let replayed = call(&mut retry, true, "index.reconcile", request).unwrap();
    assert_eq!(complete, replayed);
    assert_eq!(complete["status"], "complete");
    assert_eq!(
        pg.psql(name, "select state, attempts from prio_index.reconciliation_request where request_key = 'interrupted'"),
        "complete|2"
    );
    assert_eq!(
        pg.psql(name, "select string_agg(o, ',' order by id) from (select id, status as o from prio_index.scans) s"),
        "complete,failed,complete"
    );
}
