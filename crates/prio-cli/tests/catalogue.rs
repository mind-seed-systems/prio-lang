//! The catalogue declaration contract runs through the checked native pipeline.
//! The offline view uses no grants. The indexed view requires a scoped read.
mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use prio_cli::driver::{BuildOptions, BuildOutput, build};
use prio_host::effects::MemoryLedger;
use prio_host::modules::git_observation::{GitCheckout, GitObservation};
use prio_host::modules::github::{Fixture, GitHub};
use prio_host::modules::index::Index;
use prio_host::sandbox::find_program;
use prio_host::{ConnectionConfig, Outcome};
use serde_json::{Value as Json, json};

fn build_catalogue(path: &Path, agent: &str, out: &Path) -> BuildOutput {
    build(&BuildOptions {
        source: path.to_path_buf(),
        agent: Some(agent.to_string()),
        out_dir: Some(out.to_path_buf()),
        force: false,
    })
    .unwrap_or_else(|error| panic!("{}", error.render()))
}

fn run(built: &BuildOutput, input: Json) -> Json {
    let (report, printed) = common::run_built(built, input, &[]);
    assert!(printed.is_empty());
    assert_eq!(report.denied_calls, 0);
    match report.outcome {
        Outcome::Completed { values } => values.into_iter().next().expect("catalogue result"),
        outcome => panic!(
            "expected a catalogue result, got {outcome:?}: {}",
            report.stderr
        ),
    }
}

#[test]
fn catalogue_projects_checked_declarations_without_acquiring_or_writing() {
    let root = common::workspace().join("examples/catalogue");
    let built = build_catalogue(
        &root.join("project.prio"),
        "view",
        &common::scratch("catalogue"),
    );
    let mut request: Json = serde_json::from_slice(
        &std::fs::read(root.join("request.json")).expect("read synthetic declarations"),
    )
    .expect("parse synthetic declarations");

    let projection = run(&built, request.clone());
    assert_eq!(projection["status"], "resolved");
    assert_eq!(projection["origin"], "declaration");
    assert_eq!(
        projection["candidates"],
        json!(["forge:forge.example:repo-7"])
    );
    assert_eq!(projection["project"]["id"], "forge:forge.example:repo-7");
    assert_eq!(projection["project"]["organization"], "new-labs");
    assert_eq!(
        projection["project"]["categories"],
        json!(["operations", "research"])
    );
    assert_eq!(
        projection["project"]["fields"],
        json!([
            {"name":"language", "status":"inherited", "value":"rust", "claims":[
                {"kind":"organization", "source":"new-labs", "value":"rust"},
                {"kind":"category", "source":"operations", "value":"rust"},
                {"kind":"category", "source":"research", "value":"rust"}
            ]},
            {"name":"period", "status":"conflict", "claims":[
                {"kind":"category", "source":"operations", "value":"annual"},
                {"kind":"category", "source":"research", "value":"quarterly"}
            ]},
            {"name":"support", "status":"explicit", "value":false, "claims":[
                {"kind":"override", "source":"forge:forge.example:repo-7", "value":false}
            ]},
            {"name":"visibility", "status":"cleared", "claims":[
                {"kind":"override", "source":"forge:forge.example:repo-7"}
            ]}
        ])
    );
    assert_eq!(
        projection["diagnostics"],
        json!([
            {"code":"catalogue.inheritance_conflict", "subject":"period"}
        ])
    );
    assert!(projection["proposals"].as_array().is_some_and(|p| {
        p.iter()
            .all(|proposal| proposal["host"] == "alpha" && proposal["status"] == "candidate")
    }));
    assert_eq!(
        projection["relationships"],
        json!([
            {"id":"lantern-needs-glass", "from":"forge:forge.example:repo-7", "predicate":"depends-on", "to":"local:glass-manual", "direction":"outgoing", "depth":1},
            {"id":"glass-needs-lantern", "from":"local:glass-manual", "predicate":"depends-on", "to":"forge:forge.example:repo-7", "direction":"outgoing", "depth":2}
        ])
    );

    // Different declaration order and both locators of the transferred repository
    // resolve to the same catalogue identity and effective fields.
    for key in [
        "projects",
        "categories",
        "aliases",
        "relations",
        "placements",
    ] {
        request["declarations"][key]
            .as_array_mut()
            .unwrap()
            .reverse();
    }
    request["selector"] = json!("locator:FORGE.EXAMPLE:NEW-LABS/LANTERNS");
    assert_eq!(run(&built, request.clone()), projection);

    request["host"] = json!("beta");
    let second_host = run(&built, request.clone());
    assert_eq!(second_host["project"], projection["project"]);
    assert_eq!(
        second_host["proposals"],
        json!([
            {"rule":"lanterns-beta", "host":"beta", "volume":"slow", "relative_path":"research/lanterns", "status":"candidate"}
        ])
    );

    request["selector"] = json!("local:glass-manual");
    request["host"] = json!("alpha");
    request["traversal"]["direction"] = json!("incoming");
    let archived = run(&built, request.clone());
    assert_eq!(archived["project"]["lifecycle"], "archived");
    assert_eq!(archived["proposals"], json!([]));
    assert_eq!(archived["relationships"][0]["direction"], "incoming");

    request["selector"] = json!("local:unselected");
    let missing = run(&built, request.clone());
    assert_eq!(missing["status"], "missing");
    assert_eq!(missing["candidates"], json!([]));
    assert_eq!(missing["relationships"], json!([]));

    // Aliases preserve ambiguity without counting the same identity twice.
    let aliases = request["declarations"]["aliases"].as_array_mut().unwrap();
    for project in [
        "forge:forge.example:repo-7",
        "forge:forge.example:repo-7",
        "local:glass-manual",
    ] {
        aliases.push(json!({"key":"alias:collection", "project":project, "status":"current"}));
    }
    aliases
        .push(json!({"key":"alias:collection", "project":"local:unselected", "status":"current"}));
    request["selector"] = json!("alias:collection");
    let ambiguous = run(&built, request.clone());
    assert_eq!(ambiguous["status"], "ambiguous");
    assert_eq!(
        ambiguous["candidates"],
        json!(["forge:forge.example:repo-7", "local:glass-manual"])
    );

    // Duplicated declarations never pick one by order.
    let projects = request["declarations"]["projects"].as_array_mut().unwrap();
    projects.push(projects[0].clone());
    let invalid = run(&built, request);
    assert_eq!(invalid["status"], "invalid");
    assert_eq!(
        invalid["diagnostics"][0]["code"],
        "catalogue.duplicate_project"
    );
}

fn publish_declarations(
    work: &Path,
    catalogue_source: &str,
    namespace: &str,
    declarations: &Json,
    url: &str,
) {
    // Use the canonical checked declaration schema preamble to produce the
    // publisher document. The test only varies its synthetic data and scope.
    let (model, _) = catalogue_source.split_once("## schema Traversal").unwrap();
    publish_record(work, model, namespace, "Declarations", declarations, url);
}

fn publish_observations(
    work: &Path,
    catalogue_source: &str,
    namespace: &str,
    batch: &Json,
    url: &str,
) {
    let (model, _) = catalogue_source
        .split_once("## schema ObservationReference")
        .unwrap();
    publish_record(work, model, namespace, "ObservationBatch", batch, url);
}

fn publish_record(
    work: &Path,
    model: &str,
    namespace: &str,
    schema: &str,
    record: &Json,
    url: &str,
) {
    let mut source = model.replace(
        "namespace: catalogue.project",
        &format!("namespace: {namespace}"),
    );
    writeln!(source, "## record payload : {schema}").unwrap();
    for (field, value) in record.as_object().unwrap() {
        writeln!(source, "{field}: {value}").unwrap();
    }
    source.push_str(
        r#"
## subagent publish
version: 0.1.0
purpose: Apply the checked declaration fixture
entry: publish
capabilities: [index.write]

## script publish
```lua
function publish()
  return index.apply()
end
```
"#,
    );
    let path = common::write_document(work, &format!("{namespace}.prio"), &source);
    let build = common::build_file(&path, &work.join(namespace)).unwrap();
    let (report, _) = common::run_built_adjusted(
        &build,
        Json::Null,
        &["index.write"],
        vec![Box::new(Index::new(ConnectionConfig::new(url)))],
        |options| options.document = Some(path.clone()),
    );
    assert!(
        matches!(report.outcome, Outcome::Completed { .. }),
        "{report:?}"
    );
}

#[test]
fn indexed_catalogue_authorizes_before_projecting_retained_declarations() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let database = "native_catalogue";
    let url = pg.database(database);
    let work = common::scratch("catalogue-indexed");
    let root = common::workspace().join("examples/catalogue");
    let path = root.join("project.prio");
    let source = std::fs::read_to_string(&path).unwrap();
    let fixture: Json =
        serde_json::from_slice(&std::fs::read(root.join("request.json")).unwrap()).unwrap();
    let namespaces = ["catalogue.visible", "catalogue.hidden"];
    let restricted = json!({"projects": []});
    for (namespace, declarations) in namespaces
        .into_iter()
        .zip([&restricted, &fixture["declarations"]])
    {
        publish_declarations(&work, &source, namespace, declarations, &url);
    }

    let rows = pg.psql(
        database,
        "select json_build_object('scope', s.namespace || '/' || s.binding,
                                 'reference', json_build_object('index_id', i.id, 'resource_id', r.id))
         from prio_index.resource r
         join prio_index.source s on r.source_id = s.id
         cross join prio_index.instance i
         where r.kind = 'record' and s.namespace in ('catalogue.visible', 'catalogue.hidden')
         order by s.namespace",
    );
    let mut rows = rows
        .lines()
        .map(|line| serde_json::from_str::<Json>(line).unwrap());
    let hidden = rows.next().unwrap();
    let visible = rows.next().unwrap();
    assert!(rows.next().is_none());
    let mut input = json!({
        "scope": hidden["scope"], "reference": hidden["reference"],
        "selector": fixture["selector"], "host": fixture["host"], "traversal": fixture["traversal"]
    });
    let built = build_catalogue(&path, "indexed", &work.join("indexed"));
    let visible_grant = format!("index.query:{}", visible["scope"].as_str().unwrap());
    let hidden_grant = format!("index.query:{}", hidden["scope"].as_str().unwrap());
    let execute = |request: Json, grant: &str| {
        common::run_built_adjusted(
            &built,
            request,
            &[grant],
            vec![Box::new(Index::new(ConnectionConfig::new(&url)))],
            |options| options.document = Some(path.clone()),
        )
        .0
    };
    let denied = execute(input.clone(), &visible_grant);
    assert!(
        matches!(denied.outcome, Outcome::Failed { error: Some(error), .. } if error["kind"] == "capability.denied")
    );

    let authorized = execute(input.clone(), &hidden_grant);
    let Outcome::Completed { values } = authorized.outcome else {
        panic!("scoped catalogue run failed: {authorized:?}");
    };
    assert_eq!(values[0]["status"], "resolved");
    assert_eq!(values[0]["project"]["id"], "forge:forge.example:repo-7");
    assert_eq!(values[0]["evidence"]["reference"], hidden["reference"]);
    assert_eq!(values[0]["evidence"]["revision"], 1);
    assert_eq!(values[0]["relationships"].as_array().unwrap().len(), 2);

    // Replaying the same authored declaration leaves its resource and revision
    // intact. A later checked edit advances that same resource's revision.
    let mut amendments = fixture["declarations"].clone();
    publish_declarations(&work, &source, namespaces[1], &amendments, &url);
    let replayed = execute(input.clone(), &hidden_grant);
    assert!(
        matches!(replayed.outcome, Outcome::Completed { values } if values[0]["evidence"]["revision"] == 1)
    );
    amendments["categories"][0]["metadata"]["support"] = json!("retired");
    publish_declarations(&work, &source, namespaces[1], &amendments, &url);
    let revised = execute(input.clone(), &hidden_grant);
    let Outcome::Completed { values } = revised.outcome else {
        panic!("updated scoped catalogue run failed: {revised:?}");
    };
    assert_eq!(values[0]["evidence"]["reference"], hidden["reference"]);
    assert_eq!(values[0]["evidence"]["revision"], 2);
    let support = values[0]["project"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["name"] == "support")
        .unwrap();
    assert_eq!(support["value"], false);

    // A real opaque object ID supplied with the wrong authorized scope is
    // indistinguishable from an absent object, including derived metadata.
    input["scope"] = visible["scope"].clone();
    let swapped = execute(input, &visible_grant);
    let Outcome::Completed { values } = swapped.outcome else {
        panic!("authorized scope lookup failed: {swapped:?}");
    };
    assert_eq!(
        values,
        vec![
            json!({"status":"missing", "origin":"declaration", "candidates":[],
        "proposals":[], "relationships":[], "diagnostics":[]})
        ]
    );
}

const FIXED_CLOCK: i64 = 1_796_004_245;

fn observation_batch(kind: &str, state: &str, checked_at: i64, observations: Vec<Json>) -> Json {
    json!({
        "version": "catalogue-observation/1", "kind": kind, "state": state,
        "checked_at": checked_at, "observations": observations,
    })
}

fn index_reference(
    pg: &postgres_server::Server,
    database: &str,
    namespace: &str,
    kind: &str,
) -> Json {
    serde_json::from_str(&pg.psql(
        database,
        &format!(
            "select json_build_object('scope', s.namespace || '/' || s.binding,
                                 'reference', json_build_object('index_id', i.id, 'resource_id', r.id))
             from prio_index.resource r
             join prio_index.source s on r.source_id = s.id
             cross join prio_index.instance i
             where r.kind = '{kind}' and s.namespace = '{namespace}'"
        ),
    ))
    .expect("one retained resource in the synthetic source")
}

fn observed_result(built: &BuildOutput, input: Json, scopes: &[&Json], url: &str) -> Json {
    let mut grants = vec!["clock".to_owned()];
    grants.extend(
        scopes
            .iter()
            .map(|reference| format!("index.query:{}", reference["scope"].as_str().unwrap())),
    );
    let grants: Vec<_> = grants.iter().map(String::as_str).collect();
    let (report, printed) = common::run_built_adjusted(
        built,
        input,
        &grants,
        vec![Box::new(Index::new(ConnectionConfig::new(url)))],
        |_| {},
    );
    assert!(printed.is_empty());
    let Outcome::Completed { values } = report.outcome else {
        panic!("the observation view failed: {report:?}");
    };
    assert_eq!(values.len(), 1);
    values.into_iter().next().unwrap()
}

fn git_capture(work: &Path, path: &Path, declarations: &Json, project: &str, url: &str) -> Json {
    let checkout = work.join("synthetic-git");
    std::fs::create_dir(&checkout).unwrap();
    let program = find_program("git").unwrap().canonicalize().unwrap();
    let initialized = Command::new(&program)
        .current_dir(&checkout)
        .env_clear()
        .args(["init", "--initial-branch=main", "--template="])
        .output()
        .unwrap();
    assert!(initialized.status.success(), "{initialized:?}");
    std::fs::write(checkout.join("untracked"), "synthetic work\n").unwrap();
    let library_list = Command::new("ldd").arg(&program).output().unwrap();
    let libraries = String::from_utf8(library_list.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.split_ascii_whitespace()
                .find(|word| word.starts_with('/'))
                .map(PathBuf::from)
        })
        .collect::<Vec<_>>();
    let binding = GitCheckout {
        path: checkout.clone(),
        git_dir: checkout.join(".git"),
        common_dir: checkout.join(".git"),
    };
    let capture = build_catalogue(path, "capture-git", &work.join("capture"));
    let request = json!({
        "scope":declarations["scope"], "reference":declarations["reference"],
        "selector":project, "checkout":"birch-main", "max_age_seconds":150,
    });
    let read = format!("index.query:{}", declarations["scope"].as_str().unwrap());
    let execute = |grants: &[&str]| {
        common::run_built_adjusted(
            &capture,
            request.clone(),
            grants,
            vec![
                Box::new(GitObservation::new(
                    BTreeMap::from([("birch-main".into(), binding.clone())]),
                    program.clone(),
                    libraries.clone(),
                )),
                Box::new(Index::new(ConnectionConfig::new(url))),
            ],
            |_| {},
        )
        .0
    };
    let denied = execute(&["clock", &read]);
    assert!(matches!(
        denied.outcome,
        Outcome::Failed { error: Some(error), .. } if error["kind"] == "capability.denied"
    ));
    let authorized = execute(&["clock", &read, "git.read:birch-main"]);
    let Outcome::Completed { values } = authorized.outcome else {
        panic!("the Git capture failed: {authorized:?}");
    };
    assert_eq!(values.len(), 1);
    values.into_iter().next().unwrap()
}

#[test]
fn catalogue_composes_scoped_checkout_and_source_evidence_and_retains_outages() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let database = "native_catalogue_observations";
    let url = pg.database(database);
    let work = common::scratch("catalogue-observations");
    let path = common::workspace().join("examples/catalogue/project.prio");
    let source = std::fs::read_to_string(&path).unwrap();
    let project = "local:survey";
    let checked = json!({
        "projects": [{"id": project, "name": "Survey", "categories": [], "lifecycle": "active", "metadata": {}}],
        "checkouts": [
            {"id":"birch-main", "project":project, "host":"birch", "volume":"fast", "kind":"primary"},
            {"id":"birch-review", "project":project, "host":"birch", "volume":"slow", "kind":"linked", "parent":"birch-main"},
            {"id":"cedar-main", "project":project, "host":"cedar", "volume":"fast", "kind":"primary"}
        ]
    });
    let declarations_namespace = "catalogue.declarations";
    publish_declarations(&work, &source, declarations_namespace, &checked, &url);
    let declarations = index_reference(pg, database, declarations_namespace, "record");
    let now = FIXED_CLOCK;
    let hosts = observation_batch(
        "availability",
        "available",
        now - 11,
        vec![
            json!({"kind":"availability", "project":project, "subject":"host", "host":"cedar",
                   "availability":"available", "observed_at":now-11, "expires_at":now+100}),
            json!({"kind":"availability", "project":project, "subject":"host", "host":"birch",
                   "availability":"available", "observed_at":now-11, "expires_at":now+100}),
            json!({"kind":"availability", "project":project, "subject":"volume", "host":"cedar", "volume":"fast",
                   "availability":"unavailable", "observed_at":now-11, "expires_at":now+100}),
        ],
    );
    let conflicting = observation_batch(
        "availability",
        "available",
        now - 11,
        vec![
            json!({"kind":"availability", "project":project, "subject":"host", "host":"birch",
                   "availability":"unavailable", "observed_at":now-11, "expires_at":now+100}),
        ],
    );
    let git = observation_batch(
        "git",
        "available",
        now - 15,
        vec![
            json!({"kind":"git", "project":project, "checkout":"birch-review", "branch":"review",
                   "revision":"1111111111111111111111111111111111111111", "dirty":true, "shallow":false,
                   "observed_at":now-15, "expires_at":now+5}),
        ],
    );
    let sessions = observation_batch(
        "session",
        "available",
        now - 25,
        vec![
            json!({"kind":"session", "project":project, "checkout":"birch-review", "session":"investigate",
                   "task":"survey-17", "state":"active", "observed_at":now-25, "expires_at":now-1}),
        ],
    );
    let hidden = observation_batch(
        "git",
        "available",
        now - 15,
        vec![
            json!({"kind":"git", "project":project, "checkout":"cedar-main", "branch":"private-ref",
                   "dirty":false, "shallow":false, "observed_at":now-15, "expires_at":now+5}),
        ],
    );
    let namespaces = [
        "catalogue.physical",
        "catalogue.probe",
        "catalogue.git",
        "catalogue.session",
        "catalogue.hidden",
    ];
    for (namespace, value) in
        namespaces
            .into_iter()
            .zip([&hosts, &conflicting, &git, &sessions, &hidden])
    {
        publish_observations(&work, &source, namespace, value, &url);
    }
    let [physical, probe, git_ref, session, hidden] =
        namespaces.map(|namespace| index_reference(pg, database, namespace, "record"));
    let scopes = [&declarations, &physical, &probe, &git_ref, &session];
    let built = build_catalogue(&path, "observed", &work.join("observed"));
    let mut request = json!({
        "scope": declarations["scope"], "reference": declarations["reference"], "selector": project,
        "sources": [&session, &git_ref, &probe, &physical, &hidden],
    });
    let first = observed_result(&built, request.clone(), &scopes, &url);
    assert_eq!(first["catalogue"]["project"]["lifecycle"], "active");
    assert_eq!(first["checkouts"], checked["checkouts"]);
    let rows = first["observations"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0]["freshness"], "conflicting");
    assert_eq!(rows[1]["freshness"], "conflicting");
    assert_eq!(rows[2]["value"]["availability"], "available");
    assert_eq!(rows[3]["value"]["availability"], "unavailable");
    assert_eq!(rows[3]["freshness"], "fresh");
    assert_eq!(rows[4]["value"]["dirty"], true);
    assert_eq!(rows[4]["freshness"], "fresh");
    assert_eq!(rows[5]["value"]["task"], "survey-17");
    assert_eq!(rows[5]["freshness"], "stale");

    let mut absent = hidden.clone();
    absent["reference"]["resource_id"] = json!("00000000-0000-0000-0000-000000000001");
    request["sources"][4] = absent;
    request["sources"].as_array_mut().unwrap().reverse();
    assert_eq!(
        observed_result(&built, request.clone(), &scopes, &url),
        first
    );
    // The hidden reference cannot project into an authorized source either.
    request["sources"][0] = json!({"scope": git_ref["scope"], "reference": hidden["reference"]});
    assert_eq!(
        observed_result(&built, request.clone(), &scopes, &url),
        first
    );

    let mut failed_git = git.clone();
    failed_git["checked_at"] = json!(now - 3);
    failed_git["state"] = json!("unavailable");
    publish_observations(&work, &source, namespaces[2], &failed_git, &url);
    let offline = observed_result(&built, request.clone(), &scopes, &url);
    let git_row = &offline["observations"][4];
    assert_eq!(
        offline["catalogue"]["project"],
        first["catalogue"]["project"]
    );
    assert_eq!(git_row["value"], rows[4]["value"]);
    assert_eq!(git_row["checked_at"], now - 3);
    assert_eq!(git_row["freshness"], "unavailable");
    assert_eq!(git_row["evidence"]["reference"], git_ref["reference"]);
    assert_eq!(git_row["evidence"]["revision"], 2);

    request["host"] = json!("cedar");
    let cedar = observed_result(&built, request, &scopes, &url);
    assert_eq!(cedar["checkouts"], json!([checked["checkouts"][2]]));
    assert_eq!(cedar["observations"].as_array().unwrap().len(), 2);
    assert_eq!(cedar["catalogue"]["project"]["lifecycle"], "active");

    let captured = git_capture(&work, &path, &declarations, project, &url);
    let git = &captured["observations"][0];
    assert_eq!(git["project"], project);
    assert_eq!(git["checkout"], "birch-main");
    assert_eq!(git["branch"], "main");
    assert_eq!(git["dirty"], true);
    assert!(git["revision"].is_null());
    assert_eq!(git["expires_at"], now + 150);
    let publisher = "catalogue.captured";
    publish_observations(&work, &source, publisher, &captured, &url);
    let persisted = index_reference(pg, database, publisher, "record");
    let replayed = observed_result(
        &built,
        json!({"scope":declarations["scope"], "reference":declarations["reference"],
               "selector":project, "sources":[&persisted]}),
        &[&declarations, &persisted],
        &url,
    );
    assert_eq!(replayed["observations"][0]["value"], *git);
    assert_eq!(replayed["observations"][0]["freshness"], "fresh");
}

#[test]
fn catalogue_reads_a_real_connector_observation_by_verified_forge_identity() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let database = "native_catalogue_forge";
    let url = pg.database(database);
    let work = common::scratch("catalogue-forge-observation");
    let examples = common::workspace().join("examples");
    let path = examples.join("catalogue/project.prio");
    let source = std::fs::read_to_string(&path).unwrap();
    let namespaces = [
        "catalogue.forge-declarations",
        "example.indexing.persistent_github",
    ];
    publish_declarations(
        &work,
        &source,
        namespaces[0],
        &json!({"projects": [
            {"id":"forge:github.com:1001", "name":"Lantern", "categories":[], "lifecycle":"active", "metadata":{}},
            {"id":"forge:github.com:1002", "name":"Another lantern", "categories":[], "lifecycle":"active", "metadata":{}}
        ]}),
        &url,
    );
    let scan = examples.join("indexing/persistent-github.prio");
    let scanner = common::build_file(&scan, &work.join("forge-indexer")).unwrap();
    let fixture = Fixture::load(&examples.join("indexing/github-index-fixture.json")).unwrap();
    let log = fixture.log();
    let github = Rc::new(RefCell::new(GitHub::new(
        Box::new(fixture),
        Box::new(MemoryLedger::new()),
    )));
    let (report, _) = common::run_built_adjusted(
        &scanner,
        json!({"action":"scan"}),
        &["index.write", "github.read:example-org/sample-repo"],
        vec![Box::new(
            Index::new(ConnectionConfig::new(&url)).with_github(github),
        )],
        |options| options.document = Some(scan.clone()),
    );
    assert!(
        matches!(report.outcome, Outcome::Completed { values } if values[0]["status"] == "complete")
    );
    assert!(log.unscripted().is_empty());
    let declarations = index_reference(pg, database, namespaces[0], "record");
    let mut forge = index_reference(pg, database, namespaces[1], "observation");
    forge["max_age_seconds"] = json!(100);
    let scopes = [&declarations, &forge];
    let built = build_catalogue(&path, "observed", &work.join("forge-observed"));
    let mut request = json!({
        "scope": declarations["scope"], "reference": declarations["reference"],
        "selector": "forge:github.com:1001", "sources": [&forge],
    });
    let result = observed_result(&built, request.clone(), &scopes, &url);
    assert_eq!(result["observations"].as_array().unwrap().len(), 1);
    let row = &result["observations"][0];
    assert_eq!(row["value"]["project"], "forge:github.com:1001");
    assert_eq!(row["value"]["item"], "issue");
    assert_eq!(row["value"]["key"], "7");
    assert_eq!(row["value"]["state"], "closed");
    let acquired_at = row["value"]["observed_at"].as_i64().unwrap();
    assert!(acquired_at > 0);
    assert_eq!(row["value"]["expires_at"], acquired_at + 100);
    assert_eq!(row["evidence"]["reference"], forge["reference"]);
    request["selector"] = json!("forge:github.com:1002");
    assert_eq!(
        observed_result(&built, request, &scopes, &url)["observations"],
        json!([])
    );
}
