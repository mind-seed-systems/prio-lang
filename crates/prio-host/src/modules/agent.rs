//! The `agent` namespace: other subagents, reached through an adapter.
//!
//! The host does not talk to other subagents itself. An adapter does, and the
//! host applies the same rules around every adapter (`docs/orin.md`):
//!
//! - `agent.discover()` needs `subagent.discover`; `agent.invoke(name, input)`
//!   needs `subagent.invoke:<namespace>/<name>`, checked before anything is
//!   sent. An invocation is an external effect, which the dispatcher refuses
//!   while a database transaction is open.
//! - The input is checked against the callee's input schema before it is
//!   sent, and the output against its output schema when it comes back,
//!   whenever the adapter knows those schemas. What another system produced is
//!   data, checked at the boundary, never an instruction.
//! - An invocation that gets no answer has an unknown outcome. It fails with
//!   `agent.unknown_outcome` and is not repeated by the host.
//!
//! Two adapters exist. [`Disabled`] is the default: no other subagent can be
//! reached, and both functions fail with `agent.unavailable`. [`FixtureAdapter`]
//! answers from a recorded file, for tests. There is no adapter for Orin:
//! there was no Orin interface to adapt to.

use std::path::Path;

use serde_json::{Map, Value as Json};

use super::{Context, Module};
use crate::error::{HostError, arg_str, bad_argument};
use crate::schema::Schemas;

/// A contract another subagent offers, as an adapter knows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Contract {
    /// `{namespace, name, version, purpose, input, output, capabilities}`.
    pub summary: Json,
    /// The schemas of the callee's document, by name, in the form a build
    /// manifest carries them, when the adapter knows them.
    pub schemas: Map<String, Json>,
}

impl Contract {
    /// `namespace/name`.
    pub fn identity(&self) -> String {
        let text = |key: &str| self.summary.get(key).and_then(Json::as_str).unwrap_or("");
        format!("{}/{}", text("namespace"), text("name"))
    }

    fn schema_of(&self, key: &str) -> Option<&str> {
        self.summary.get(key).and_then(Json::as_str)
    }
}

/// What an adapter answers to an invocation.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Output(Json),
    /// The callee failed, with an error record (`kind`, `message`, …).
    Failed(Json),
    /// Nothing came back: whether the invocation happened is unknown.
    NoResponse,
}

/// The way to other subagents.
pub trait Adapter {
    /// What this adapter is, for messages.
    fn name(&self) -> &'static str;
    fn discover(&mut self) -> Result<Vec<Contract>, HostError>;
    fn invoke(&mut self, identity: &str, input: &Json) -> Result<Answer, HostError>;
}

fn unavailable() -> HostError {
    HostError::new(
        "agent.unavailable",
        "this host reaches no other subagent: no adapter is configured, and there is no adapter for Orin",
    )
}

/// The default: no other subagent is reachable.
#[derive(Debug, Default)]
pub struct Disabled;

impl Adapter for Disabled {
    fn name(&self) -> &'static str {
        "disabled"
    }

    fn discover(&mut self) -> Result<Vec<Contract>, HostError> {
        Err(unavailable())
    }

    fn invoke(&mut self, _identity: &str, _input: &Json) -> Result<Answer, HostError> {
        Err(unavailable())
    }
}

/// One recorded invocation of a fixture.
#[derive(Debug, Clone, PartialEq)]
struct Recorded {
    identity: String,
    input: Json,
    answer: Answer,
}

/// Answers from a recorded file, for tests:
///
/// ```json
/// {"contracts": [{"namespace": "…", "name": "…", "version": "…", "purpose": "…",
///                 "input": "Schema", "output": "Schema", "capabilities": [],
///                 "schemas": {"Schema": {…}}}],
///  "invocations": [{"name": "namespace/name", "input": …, "output": …},
///                  {"name": "…", "input": …, "error": {"kind": "…", "message": "…"}},
///                  {"name": "…", "input": …, "no_response": true}]}
/// ```
///
/// `schemas` is what `prio inspect --json` prints for the callee's document.
/// An invocation is answered by the first recorded one with the same name and
/// an equal input; one that matches nothing fails with `agent.not_recorded`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FixtureAdapter {
    contracts: Vec<Contract>,
    recorded: Vec<Recorded>,
    /// Every invocation received, in order, as `(identity, input)`.
    pub received: Vec<(String, Json)>,
}

fn unknown_keys(record: &Map<String, Json>, allowed: &[&str], what: &str) -> Result<(), String> {
    match record.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(format!("{what} has an unknown field '{key}'")),
        None => Ok(()),
    }
}

impl FixtureAdapter {
    /// Reads a fixture from its JSON text. Anything it does not understand
    /// is an error, not a default.
    pub fn from_json(text: &str) -> Result<FixtureAdapter, String> {
        let root: Json = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let root = root.as_object().ok_or("a fixture is a JSON object")?;
        unknown_keys(root, &["contracts", "invocations", "note"], "the fixture")?;
        let mut fixture = FixtureAdapter::default();
        for (index, raw) in root
            .get("contracts")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let what = format!("contract {}", index + 1);
            let record = raw.as_object().ok_or(format!("{what} is not an object"))?;
            unknown_keys(
                record,
                &[
                    "namespace",
                    "name",
                    "version",
                    "purpose",
                    "input",
                    "output",
                    "capabilities",
                    "schemas",
                ],
                &what,
            )?;
            for key in ["namespace", "name", "version", "purpose"] {
                if record.get(key).and_then(Json::as_str).is_none() {
                    return Err(format!("{what} has no '{key}'"));
                }
            }
            let mut summary = record.clone();
            let schemas = match summary.remove("schemas") {
                Some(Json::Object(schemas)) => schemas,
                None => Map::new(),
                Some(_) => return Err(format!("{what}: 'schemas' is not an object")),
            };
            fixture.contracts.push(Contract {
                summary: Json::Object(summary),
                schemas,
            });
        }
        for (index, raw) in root
            .get("invocations")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let what = format!("invocation {}", index + 1);
            let record = raw.as_object().ok_or(format!("{what} is not an object"))?;
            unknown_keys(
                record,
                &["name", "input", "output", "error", "no_response", "note"],
                &what,
            )?;
            let identity = record
                .get("name")
                .and_then(Json::as_str)
                .ok_or(format!("{what} has no 'name'"))?
                .to_string();
            let answers = [
                record
                    .get("output")
                    .map(|output| Answer::Output(output.clone())),
                record
                    .get("error")
                    .map(|error| Answer::Failed(error.clone())),
                (record.get("no_response") == Some(&Json::Bool(true)))
                    .then_some(Answer::NoResponse),
            ];
            let mut given = answers.into_iter().flatten();
            let answer = given.next().ok_or(format!("{what} gives no answer"))?;
            if given.next().is_some() {
                return Err(format!("{what} gives more than one answer"));
            }
            fixture.recorded.push(Recorded {
                identity,
                input: record.get("input").cloned().unwrap_or(Json::Null),
                answer,
            });
        }
        Ok(fixture)
    }

    pub fn load(path: &Path) -> Result<FixtureAdapter, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read the agent fixture: {e}"))?;
        FixtureAdapter::from_json(&text).map_err(|e| format!("the agent fixture: {e}"))
    }
}

impl Adapter for FixtureAdapter {
    fn name(&self) -> &'static str {
        "fixture"
    }

    fn discover(&mut self) -> Result<Vec<Contract>, HostError> {
        Ok(self.contracts.clone())
    }

    fn invoke(&mut self, identity: &str, input: &Json) -> Result<Answer, HostError> {
        self.received.push((identity.to_string(), input.clone()));
        self.recorded
            .iter()
            .find(|recorded| recorded.identity == identity && &recorded.input == input)
            .map(|recorded| recorded.answer.clone())
            .ok_or_else(|| {
                HostError::new(
                    "agent.not_recorded",
                    format!("the fixture has no recorded invocation of {identity} with this input"),
                )
            })
    }
}

/// Whether a text is `namespace/name` in the form documents give them.
fn is_identity(text: &str) -> bool {
    let Some((namespace, name)) = text.split_once('/') else {
        return false;
    };
    let part = |text: &str| {
        !text.is_empty()
            && text.len() <= 200
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    part(namespace) && part(name)
}

/// The `agent` namespace over an adapter.
pub struct Agent {
    adapter: Box<dyn Adapter>,
}

impl Agent {
    pub fn new(adapter: Box<dyn Adapter>) -> Agent {
        Agent { adapter }
    }

    /// The default: other subagents cannot be reached.
    pub fn disabled() -> Agent {
        Agent::new(Box::new(Disabled))
    }

    fn invoke(&mut self, args: &[Json], context: &Context<'_>) -> Result<Json, HostError> {
        let function = "agent.invoke";
        let identity = arg_str(args, 0, function)?;
        if !is_identity(identity) {
            return Err(bad_argument(function, 0, "a subagent as namespace/name"));
        }
        context
            .authority
            .require("subagent.invoke", Some(identity))?;
        let input = args.get(1).cloned().unwrap_or(Json::Null);
        let contract = self
            .adapter
            .discover()?
            .into_iter()
            .find(|contract| contract.identity() == identity)
            .ok_or_else(|| {
                HostError::new(
                    "agent.not_found",
                    format!(
                        "the {} adapter knows no subagent {identity}",
                        self.adapter.name()
                    ),
                )
            })?;
        let check = |key: &str, value: &Json| -> Option<Vec<String>> {
            let schema = contract.schema_of(key)?;
            contract.schemas.get(schema)?;
            let problems = Schemas {
                schemas: &contract.schemas,
            }
            .check(schema, value);
            (!problems.is_empty()).then_some(problems)
        };
        // Refused before anything is sent: the callee would not accept it.
        if let Some(problems) = check("input", &input) {
            return Err(HostError::new(
                "schema.mismatch",
                format!(
                    "the input is not what {identity} takes: {}",
                    problems.join("; ")
                ),
            )
            .with("problems", problems));
        }
        match self.adapter.invoke(identity, &input)? {
            Answer::Output(output) => {
                if let Some(problems) = check("output", &output) {
                    return Err(HostError::new(
                        "agent.bad_output",
                        format!(
                            "{identity} answered with something that is not its output: {}",
                            problems.join("; ")
                        ),
                    )
                    .with("problems", problems));
                }
                Ok(output)
            }
            Answer::Failed(error) => {
                let kind = error
                    .get("kind")
                    .and_then(Json::as_str)
                    .filter(|kind| !kind.is_empty())
                    .unwrap_or("agent.failed")
                    .to_string();
                let message = error
                    .get("message")
                    .and_then(Json::as_str)
                    .unwrap_or("the subagent failed")
                    .to_string();
                Err(HostError::new(&kind, format!("{identity}: {message}")).with("subagent", identity))
            }
            Answer::NoResponse => Err(HostError::new(
                "agent.unknown_outcome",
                format!(
                    "no answer came back from {identity}: whether it did what was asked is unknown, and the host does not ask again"
                ),
            )
            .with("subagent", identity)),
        }
    }
}

impl Module for Agent {
    fn namespaces(&self) -> &'static [&'static str] {
        &["agent"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        match function {
            "agent.discover" => {
                context.authority.require("subagent.discover", None)?;
                let contracts = self.adapter.discover()?;
                Ok(vec![Json::Array(
                    contracts
                        .into_iter()
                        .map(|contract| contract.summary)
                        .collect(),
                )])
            }
            "agent.invoke" => self.invoke(args, context).map(|value| vec![value]),
            other => Err(HostError::new(
                "host.unavailable",
                format!("this host does not provide '{other}'"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use serde_json::json;

    use super::*;
    use crate::policy::{Authority, Capabilities};

    const WORKER: &str = "example.worker/summarise";

    /// A callee whose schemas are what `prio inspect --json` prints.
    fn fixture() -> FixtureAdapter {
        FixtureAdapter::from_json(
            &json!({
                "contracts": [{
                    "namespace": "example.worker", "name": "summarise", "version": "1.0.0",
                    "purpose": "Summarise a text", "input": "Request", "output": "Summary",
                    "capabilities": [],
                    "schemas": {
                        "Request": {"text": "string"},
                        "Summary": {"summary": "string"}
                    }
                }],
                "invocations": [
                    {"name": WORKER, "input": {"text": "a long text"}, "output": {"summary": "short"}},
                    {"name": WORKER, "input": {"text": "bad output"}, "output": {"summary": 5}},
                    {"name": WORKER, "input": {"text": "refused"}, "error": {"kind": "summary.too_long", "message": "the text is too long"}},
                    {"name": WORKER, "input": {"text": "lost"}, "no_response": true}
                ]
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    fn call(
        agent: &mut Agent,
        capabilities: &[&str],
        function: &str,
        args: Json,
    ) -> Result<Json, HostError> {
        let authority = Authority {
            requested: Capabilities::parse(capabilities),
            granted: Capabilities::parse(capabilities),
        };
        let manifest = json!({});
        let cancel = Arc::new(AtomicBool::new(false));
        let mut open = 0;
        let mut context = Context {
            authority: &authority,
            manifest: &manifest,
            run_id: "run-test",
            out_dir: None,
            open_transactions: &mut open,
            cancel: &cancel,
            document: None,
        };
        let args = args.as_array().cloned().unwrap_or_default();
        agent
            .call(function, &args, &mut context)
            .map(|mut values| values.remove(0))
    }

    const ALL: &[&str] = &[
        "subagent.discover",
        "subagent.invoke:example.worker/summarise",
    ];

    #[test]
    fn by_default_no_other_subagent_is_reachable() {
        let mut agent = Agent::disabled();
        for (function, args) in [
            ("agent.discover", json!([])),
            ("agent.invoke", json!([WORKER, {"text": "x"}])),
        ] {
            let error = call(&mut agent, ALL, function, args).unwrap_err();
            assert_eq!(error.kind, "agent.unavailable", "{function}");
        }
    }

    #[test]
    fn discovery_gives_the_contracts_without_their_schemas() {
        let mut agent = Agent::new(Box::new(fixture()));
        let found = call(&mut agent, ALL, "agent.discover", json!([])).unwrap();
        assert_eq!(
            found,
            json!([{
                "namespace": "example.worker", "name": "summarise", "version": "1.0.0",
                "purpose": "Summarise a text", "input": "Request", "output": "Summary",
                "capabilities": []
            }])
        );
        let error = call(&mut agent, &[], "agent.discover", json!([])).unwrap_err();
        assert_eq!(error.kind, "capability.denied");
    }

    #[test]
    fn an_invocation_is_checked_on_both_sides_of_the_boundary() {
        let fixture = fixture();
        let mut agent = Agent::new(Box::new(fixture));
        let ok = call(
            &mut agent,
            ALL,
            "agent.invoke",
            json!([WORKER, {"text": "a long text"}]),
        );
        assert_eq!(ok.unwrap(), json!({"summary": "short"}));
        // Input that is not what the callee takes is refused before it is sent.
        let error = call(
            &mut agent,
            ALL,
            "agent.invoke",
            json!([WORKER, {"words": 3}]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "schema.mismatch");
        // Output that is not what the callee promises is refused when it comes.
        let error = call(
            &mut agent,
            ALL,
            "agent.invoke",
            json!([WORKER, {"text": "bad output"}]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "agent.bad_output");
        // The callee's own failure reaches the program with its kind.
        let error = call(
            &mut agent,
            ALL,
            "agent.invoke",
            json!([WORKER, {"text": "refused"}]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "summary.too_long");
        assert!(error.message.contains("the text is too long"));
        // No answer: the outcome is unknown, and the host does not ask again.
        let error = call(
            &mut agent,
            ALL,
            "agent.invoke",
            json!([WORKER, {"text": "lost"}]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "agent.unknown_outcome");
        assert!(!error.retryable);
    }

    #[test]
    fn nothing_is_sent_without_the_capability_for_that_subagent() {
        let mut fixture = fixture();
        fixture.recorded.clear();
        let mut agent = Agent::new(Box::new(fixture));
        let error = call(
            &mut agent,
            &["subagent.invoke:example.worker/other"],
            "agent.invoke",
            json!([WORKER, {"text": "a long text"}]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "capability.denied");
        for bad in ["no-slash", "a/b/c", "/name", "ns/", "ns/na me"] {
            let error = call(&mut agent, ALL, "agent.invoke", json!([bad, null])).unwrap_err();
            assert_eq!(error.kind, "host.bad_argument", "{bad}");
        }
        let error = call(
            &mut agent,
            &["subagent.invoke:example.worker/unknown"],
            "agent.invoke",
            json!(["example.worker/unknown", null]),
        )
        .unwrap_err();
        assert_eq!(error.kind, "agent.not_found");
    }

    #[test]
    fn a_fixture_says_exactly_what_it_records() {
        for (text, message) in [
            ("[]", "a JSON object"),
            (r#"{"contracts": [], "extra": 1}"#, "unknown field 'extra'"),
            (r#"{"contracts": [{"namespace": "a"}]}"#, "has no 'name'"),
            (
                r#"{"invocations": [{"name": "a/b", "input": 1}]}"#,
                "gives no answer",
            ),
            (
                r#"{"invocations": [{"name": "a/b", "output": 1, "error": {}}]}"#,
                "more than one answer",
            ),
            (
                r#"{"invocations": [{"name": "a/b", "output": 1, "maybe": true}]}"#,
                "unknown field 'maybe'",
            ),
        ] {
            let error = FixtureAdapter::from_json(text).unwrap_err();
            assert!(error.contains(message), "{text}: {error}");
        }
    }
}
