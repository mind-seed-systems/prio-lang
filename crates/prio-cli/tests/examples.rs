//! Public examples are not merely snippets: offline cases run through the
//! native pipeline, compare the first return value, and need no grants.
//! Host cases use a fixed clock, scratch output, a throwaway PostgreSQL
//! server and recorded adapters. No live system or credentials are needed.
mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use prio_host::modules::{
    Module,
    agent::{Agent, FixtureAdapter},
    core::markdown_outline,
    db::Db,
    github::{Fixture, GitHub},
};
use prio_host::{ConnectionConfig, MemoryLedger, Outcome, Report};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

const CLOCK: &str = "host/clock.prio";
const DENIAL: &str = "host/capability-denial.prio";
const OUTPUT: &str = "host/output-report.prio";
const DISCOVERY: &str = "integrations/agent-discovery.prio";
const INVOCATION: &str = "integrations/agent-invocation.prio";
const GITHUB: &str = "integrations/github-read.prio";
const QUERY: &str = "integrations/postgres-query.prio";
const TRANSACTION: &str = "integrations/postgres-transaction.prio";
const MIGRATIONS: &str = "integrations/postgres-migrations.prio";

fn offline_cases(root: &Path) -> Vec<Json> {
    serde_json::from_slice(&std::fs::read(root.join("cases.json")).unwrap())
        .expect("the example case catalog is a JSON array")
}

#[test]
fn every_example_is_documented_and_every_runnable_example_has_a_test() {
    fn collect(dir: &Path, paths: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                collect(&path, paths);
            } else if path.extension().is_some_and(|ext| ext == "prio") {
                paths.push(path);
            }
        }
    }

    let root = common::workspace().join("examples");
    let mut paths = Vec::new();
    collect(&root, &mut paths);
    let mut all = BTreeSet::new();
    let mut runnable = BTreeSet::new();
    for path in &paths {
        let name = path.strip_prefix(&root).unwrap().to_str().unwrap();
        all.insert(name);
        let (_, checked, _) = prio_cli::driver::load(path)
            .unwrap_or_else(|error| panic!("{name}: {}", error.render()));
        if !checked.subagents.is_empty() {
            runnable.insert(name);
        }
    }

    let page = std::fs::read_to_string(root.join("README.md")).unwrap();
    let outline = markdown_outline(&page);
    let documented: BTreeSet<_> = outline["links"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|link| link["target"].as_str())
        .filter(|target| target.ends_with(".prio"))
        .collect();
    assert_eq!(all, documented, "examples linked in examples/README.md");

    let cases = offline_cases(&root);
    let mut tested = BTreeSet::new();
    for name in cases
        .iter()
        .map(|case| case["path"].as_str().expect("example path"))
        .chain([
            CLOCK,
            DENIAL,
            OUTPUT,
            DISCOVERY,
            INVOCATION,
            GITHUB,
            QUERY,
            TRANSACTION,
            MIGRATIONS,
            // Dedicated integration tests in catalogue.rs, index.rs and reconcile.rs.
            "catalogue/project.prio",
            "indexing/persistent.prio",
            "indexing/persistent-github.prio",
            "reconcile/reconcile.prio",
        ])
    {
        assert!(tested.insert(name), "example registered twice: {name}");
    }
    assert_eq!(runnable, tested, "examples registered for execution");
}

#[test]
fn offline_examples_return_the_documented_results() {
    let root = common::workspace().join("examples");
    let scratch = common::scratch("example-corpus");
    let programs = offline_cases(&root);
    assert!(!programs.is_empty(), "the corpus has no runnable examples");
    let mut failures = Vec::new();
    for program in programs {
        let name = program["path"].as_str().expect("example path");
        let relative = Path::new(name);
        assert!(
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        );
        assert_eq!(
            relative.extension().and_then(|ext| ext.to_str()),
            Some("prio")
        );
        let path = root.join(relative);
        let (_, checked, _) = prio_cli::driver::load(&path)
            .unwrap_or_else(|error| panic!("{name}: {}", error.render()));
        assert_eq!(checked.subagents.len(), 1, "{name}: expected one subagent");
        assert!(
            checked.subagents[0].capabilities.is_empty(),
            "{name}: offline cases must request no capabilities"
        );
        let cases = program["cases"].as_array().expect("an array of cases");
        assert!(!cases.is_empty(), "{name}: no cases");
        let built = match common::build_file(&path, &scratch.join(relative)) {
            Ok(built) => built,
            Err(error) => {
                failures.push(format!("{name}: {error}"));
                continue;
            }
        };
        for (index, case) in cases.iter().enumerate() {
            let input = case.get("input").expect("case input");
            let expected = case.get("expected").expect("expected result");
            let stdout = case
                .get("stdout")
                .map_or("", |value| value.as_str().expect("expected stdout"));
            let (report, printed) = common::run_built(&built, input.clone(), &[]);
            let label = format!("{name} case {}", index + 1);
            match &report.outcome {
                Outcome::Completed { values } if values.first() == Some(expected) => {}
                other => failures.push(format!(
                    "{label}: expected {expected}, got {other:?}; stderr: {}",
                    report.stderr
                )),
            }
            if printed != stdout || report.denied_calls != 0 {
                failures.push(format!(
                    "{label}: expected stdout {stdout:?}, got {printed:?}; denied calls {}",
                    report.denied_calls
                ));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn build_example(name: &str, scratch: &Path) -> prio_cli::driver::BuildOutput {
    common::build_file(
        &common::workspace().join("examples").join(name),
        &scratch.join(name),
    )
    .unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn completed(report: &Report) -> &Json {
    match &report.outcome {
        Outcome::Completed { values } => values.first().expect("a returned value"),
        other => panic!(
            "expected completion, got {other:?}; stderr: {}",
            report.stderr
        ),
    }
}

#[test]
fn host_examples_use_only_explicit_capabilities() {
    let scratch = common::scratch("example-host");
    let clock = build_example(CLOCK, &scratch);
    let (report, _) = common::run_built(&clock, Json::Null, &["clock"]);
    assert_eq!(
        completed(&report),
        &json!({"unix": 1796004245, "iso": "2026-11-30T02:04:05Z"})
    );
    let denial = build_example(DENIAL, &scratch);
    let (report, _) = common::run_built(&denial, Json::Null, &[]);
    assert_eq!(
        completed(&report),
        &json!({"available": false, "kind": "capability.denied"})
    );
    assert_eq!(report.denied_calls, 1);
    let (report, _) = common::run_built(&denial, Json::Null, &["clock"]);
    assert_eq!(
        completed(&report),
        &json!({"available": true, "time": "2026-11-30T02:04:05Z"})
    );
    let output = build_example(OUTPUT, &scratch);
    let written = scratch.join("written");
    let input = json!({"title": "Sample", "count": 3});
    let (report, _) = common::run_built_in(&output, input.clone(), &["out.write"], Some(&written));
    let result = completed(&report);
    let bytes = std::fs::read(written.join("summary.json")).unwrap();
    assert_eq!(serde_json::from_slice::<Json>(&bytes).unwrap(), input);
    assert_eq!(result["name"], "summary.json");
    assert_eq!(result["bytes"], bytes.len());
}

#[test]
fn agent_examples_run_with_the_recorded_adapter() {
    let scratch = common::scratch("example-agents");
    let adapter = || -> Box<dyn Module> {
        let fixture = FixtureAdapter::load(
            &common::workspace().join("examples/integrations/agent-fixture.json"),
        )
        .unwrap();
        Box::new(Agent::new(Box::new(fixture)))
    };
    let discovery = build_example(DISCOVERY, &scratch);
    let (report, _) = common::run_built_with(
        &discovery,
        Json::Null,
        &["subagent.discover"],
        None,
        vec![adapter()],
    );
    assert_eq!(
        completed(&report),
        &json!({"names": ["example.worker/summarise"]})
    );
    let invocation = build_example(INVOCATION, &scratch);
    let (report, _) = common::run_built_with(
        &invocation,
        json!({"text": "sample"}),
        &["subagent.invoke:example.worker/summarise"],
        None,
        vec![adapter()],
    );
    assert_eq!(
        completed(&report),
        &json!({"summary": "recorded sample summary"})
    );
}

#[test]
fn github_example_reads_only_scripted_evidence() {
    let scratch = common::scratch("example-github");
    let built = build_example(GITHUB, &scratch);
    let fixture =
        Fixture::load(&common::workspace().join("examples/integrations/github-fixture.json"))
            .unwrap();
    let log = fixture.log();
    let module: Box<dyn Module> = Box::new(GitHub::new(
        Box::new(fixture),
        Box::new(MemoryLedger::new()),
    ));
    let (report, _) = common::run_built_with(
        &built,
        Json::Null,
        &["github.read:example-org/sample-repo"],
        None,
        vec![module],
    );
    assert_eq!(completed(&report), &json!({"issues": 2, "pulls": 1}));
    assert!(log.unscripted().is_empty());
    assert!(log.unused().is_empty());
    assert!(log.sent().iter().all(|request| request.starts_with("GET ")));
}

#[test]
fn postgres_examples_use_the_throwaway_server() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let scratch = common::scratch("example-postgres");
    let url = pg.database("example_corpus");
    let module = || -> Box<dyn Module> {
        Box::new(Db::new(BTreeMap::from([(
            "example".to_string(),
            ConnectionConfig::new(&url),
        )])))
    };
    let query = build_example(QUERY, &scratch);
    let (report, _) = common::run_built_with(
        &query,
        json!({"quantity": 3, "unit-price": "12.50"}),
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(completed(&report), &json!({"total": "37.50"}));
    let transaction = build_example(TRANSACTION, &scratch);
    let (report, _) = common::run_built_with(
        &transaction,
        json!({"name": "sample"}),
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(completed(&report), &json!({"name": "sample"}));

    let migrations = build_example(MIGRATIONS, &scratch);
    let (report, _) = common::run_built_with(
        &migrations,
        Json::Null,
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(
        completed(&report),
        &json!({"applied": [1, 2], "current": 2})
    );
    let (report, _) = common::run_built_with(
        &migrations,
        Json::Null,
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(completed(&report), &json!({"applied": [], "current": 2}));
    assert_eq!(
        pg.psql("example_corpus", "select id, title from sample_notes"),
        "1|Lantern maintenance"
    );
}
