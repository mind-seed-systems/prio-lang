//! Other subagents, end to end: a compiled Prio program that discovers and
//! invokes another subagent through the host's adapter. The adapter here is
//! a recorded fixture; that shows Prio's side of the contract works, not that
//! a connection to any live system does (see docs/orin.md).

mod common;

use prio_host::Outcome;
use prio_host::modules::Module;
use prio_host::modules::agent::{Agent, FixtureAdapter};
use serde_json::{Value as Json, json};

const CALLER: &str = r#"# Delegation

prio: 0.0.1
namespace: test.delegate

## subagent caller
version: 0.1.0
purpose: Ask another subagent through the host's adapter
entry: main
capabilities:
- subagent.discover
- subagent.invoke:example.worker/summarise

## script main
```lua
function main(input)
  local names = {}
  for index, contract in ipairs(agent.discover()) do
    names[index] = contract.namespace .. "/" .. contract.name .. "@" .. contract.version
  end
  local summary = agent.invoke("example.worker/summarise", {text = input.text})
  local ok, lost = pcall(function()
    return agent.invoke("example.worker/summarise", {text = "lost"})
  end)
  return {names = names, summary = summary.summary, lost = not ok and lost.kind}
end
```
"#;

const GRANTS: &[&str] = &[
    "subagent.discover",
    "subagent.invoke:example.worker/summarise",
];

fn fixture() -> FixtureAdapter {
    FixtureAdapter::from_json(
        &json!({
            "note": "Synthetic.",
            "contracts": [{
                "namespace": "example.worker", "name": "summarise", "version": "1.0.0",
                "purpose": "Summarise a text", "input": "Request", "output": "Summary",
                "capabilities": [],
                "schemas": {"Request": {"text": "string"}, "Summary": {"summary": "string"}}
            }],
            "invocations": [
                {"name": "example.worker/summarise", "input": {"text": "a long text"}, "output": {"summary": "short"}},
                {"name": "example.worker/summarise", "input": {"text": "lost"}, "no_response": true}
            ]
        })
        .to_string(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn completed(report: &prio_host::Report) -> Json {
    match &report.outcome {
        Outcome::Completed { values } => values.first().cloned().unwrap_or(Json::Null),
        other => panic!("{other:?}\n{}", report.stderr),
    }
}

#[test]
fn a_program_discovers_and_invokes_another_subagent() {
    let dir = common::scratch("subagents-fixture");
    let source = common::write_document(&dir, "caller.prio", CALLER);
    let built = common::build_file(&source, &dir.join("out")).unwrap_or_else(|e| panic!("{e}"));
    let module: Box<dyn Module> = Box::new(Agent::new(Box::new(fixture())));
    let (report, _) = common::run_built_with(
        &built,
        json!({"text": "a long text"}),
        GRANTS,
        None,
        vec![module],
    );
    assert_eq!(
        completed(&report),
        json!({
            "names": ["example.worker/summarise@1.0.0"],
            "summary": "short",
            "lost": "agent.unknown_outcome"
        })
    );
}

#[test]
fn by_default_no_other_subagent_is_reachable() {
    let dir = common::scratch("subagents-disabled");
    let source = common::write_document(&dir, "caller.prio", CALLER);
    let built = common::build_file(&source, &dir.join("out")).unwrap_or_else(|e| panic!("{e}"));
    let module: Box<dyn Module> = Box::new(Agent::disabled());
    let (report, _) =
        common::run_built_with(&built, json!({"text": "x"}), GRANTS, None, vec![module]);
    match &report.outcome {
        Outcome::Failed { error, .. } => {
            assert_eq!(
                error.as_ref().and_then(|e| e.get("kind")),
                Some(&json!("agent.unavailable"))
            );
        }
        other => panic!("{other:?}"),
    }
}
