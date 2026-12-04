//! The catalogue declaration contract runs through the checked native pipeline.
//! The offline view uses no grants. The indexed view requires a scoped read.
mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::fmt::Write;
use std::path::Path;

use prio_cli::driver::{BuildOptions, BuildOutput, build};
use prio_host::modules::index::Index;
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
    let mut source = model.replace(
        "namespace: catalogue.project",
        &format!("namespace: {namespace}"),
    );
    source.push_str("## record declarations : Declarations\n");
    for (field, value) in declarations.as_object().unwrap() {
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
