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
    db::Db,
    github::{Fixture, GitHub},
};
use prio_host::{ConnectionConfig, MemoryLedger, Outcome, Report};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

#[test]
fn offline_examples_return_the_documented_results() {
    let root = common::workspace().join("examples");
    let scratch = common::scratch("example-corpus");
    let corpus: Json = serde_json::from_slice(&std::fs::read(root.join("cases.json")).unwrap())
        .expect("the example case catalog is JSON");
    let programs = corpus.as_array().expect("an array of programs");
    assert!(!programs.is_empty(), "the corpus has no runnable examples");
    let mut seen = BTreeSet::new();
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
        assert!(seen.insert(name), "duplicate case catalog entry: {name}");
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
            let (report, printed) = common::run_built(&built, input.clone(), &[]);
            let label = format!("{name} case {}", index + 1);
            match &report.outcome {
                Outcome::Completed { values } if values.first() == Some(expected) => {}
                other => failures.push(format!(
                    "{label}: expected {expected}, got {other:?}; stderr: {}",
                    report.stderr
                )),
            }
            if !printed.is_empty() || report.denied_calls != 0 {
                failures.push(format!(
                    "{label}: unexpected stdout {printed:?} or denied calls {}",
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
    let clock = build_example("host/clock.prio", &scratch);
    let (report, _) = common::run_built(&clock, Json::Null, &["clock"]);
    assert_eq!(
        completed(&report),
        &json!({"unix": 1796004245, "iso": "2026-11-30T02:04:05Z"})
    );
    let denial = build_example("host/capability-denial.prio", &scratch);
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
    let output = build_example("host/output-report.prio", &scratch);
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
    let discovery = build_example("integrations/agent-discovery.prio", &scratch);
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
    let invocation = build_example("integrations/agent-invocation.prio", &scratch);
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
    let built = build_example("integrations/github-read.prio", &scratch);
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
    let query = build_example("integrations/postgres-query.prio", &scratch);
    let (report, _) = common::run_built_with(
        &query,
        json!({"quantity": 3, "unit-price": "12.50"}),
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(completed(&report), &json!({"total": "37.50"}));
    let transaction = build_example("integrations/postgres-transaction.prio", &scratch);
    let (report, _) = common::run_built_with(
        &transaction,
        json!({"name": "sample"}),
        &["db:example"],
        None,
        vec![module()],
    );
    assert_eq!(completed(&report), &json!({"name": "sample"}));
}
