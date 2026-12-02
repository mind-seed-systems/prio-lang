//! Tests of the `github` and `effects` namespaces against scripted
//! responses. Nothing here reaches GitHub: every answer is prepared by the
//! test, and every test says exactly which requests were sent.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Value as Json, json};

use super::*;
use crate::effects::{EffectRecord, EffectState, MemoryLedger};
use crate::policy::{Authority, Capabilities};

const ALPHA: &str = "example-org/alpha";
const BETA: &str = "example-org/beta";
const ISSUES: &str = "/repos/example-org/alpha/issues";
const PULLS: &str = "/repos/example-org/alpha/pulls";

/// Reading everything of the organisation.
const READ: &[&str] = &["github.read:example-org/*"];
/// Reading and writing everything of the organisation.
const ALL: &[&str] = &[
    "github.read:example-org/*",
    "github.issues:example-org/*",
    "github.pulls:example-org/*",
];
/// Everything everywhere: for tests of what stops a call other than a
/// capability.
const ANYTHING: &[&str] = &["github.read:*", "github.issues:*", "github.pulls:*"];

/// The program the tests run, and so the scope its keys have in the ledger.
const NAMESPACE: &str = "test.github";
const SUBAGENT: &str = "writer";
const SCOPE: &str = "test.github/writer";

/// What a verified build manifest says about the program it is of, as far as
/// the module reads it.
fn manifest(namespace: &str, subagent: &str) -> Json {
    json!({
        "program": {
            "namespace": namespace,
            "subagent": {"namespace": namespace, "name": subagent, "version": "0.1.0"},
        },
    })
}

struct Harness {
    github: GitHub,
    log: FixtureLog,
    authority: Authority,
    /// The manifest of the program the calls come from.
    manifest: Json,
    cancel: Arc<AtomicBool>,
}

impl Harness {
    /// A host in a run that has already made sure of the two repositories
    /// the tests use, as the first request about each of them does. What that
    /// first request is, and what it refuses, has tests of its own, which
    /// start from [`Harness::fresh`].
    fn new(fixture: Fixture, capabilities: &[&str]) -> Harness {
        Harness::with_ledger(fixture, capabilities, Box::new(MemoryLedger::new()))
    }

    fn with_ledger(fixture: Fixture, capabilities: &[&str], ledger: Box<dyn Ledger>) -> Harness {
        let mut harness = Harness::fresh_with_ledger(fixture, capabilities, ledger);
        for repository in [ALPHA, BETA] {
            harness.github.known.insert(repository.to_string());
        }
        harness
    }

    /// A host at the start of a run: it has not seen any repository yet.
    fn fresh(fixture: Fixture, capabilities: &[&str]) -> Harness {
        Harness::fresh_with_ledger(fixture, capabilities, Box::new(MemoryLedger::new()))
    }

    fn fresh_with_ledger(
        fixture: Fixture,
        capabilities: &[&str],
        ledger: Box<dyn Ledger>,
    ) -> Harness {
        let log = fixture.log();
        Harness {
            github: GitHub::new(Box::new(fixture), ledger),
            log,
            authority: Authority {
                requested: Capabilities::parse(capabilities),
                granted: Capabilities::parse(capabilities),
            },
            manifest: manifest(NAMESPACE, SUBAGENT),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The calls that follow come from another program, run by the same
    /// host with the same ledger.
    fn run_as(&mut self, namespace: &str, subagent: &str) {
        self.manifest = manifest(namespace, subagent);
    }

    /// The calls that follow are made with these capabilities, requested and
    /// granted.
    fn holding(&mut self, capabilities: &[&str]) {
        self.authority = Authority {
            requested: Capabilities::parse(capabilities),
            granted: Capabilities::parse(capabilities),
        };
    }

    /// The same, with another budget of writes per repository.
    fn limit(self, limit: u32) -> Harness {
        Harness {
            github: self.github.with_max_writes_per_repository(limit),
            ..self
        }
    }

    /// Calls a function the way the dispatcher does: with a number of
    /// arguments the interface allows, so that no test calls a function in a
    /// way no program can.
    fn call(&mut self, function: &str, args: Json) -> Result<Json, HostError> {
        let args = args.as_array().cloned().expect("the arguments as a list");
        let definition =
            prio_rt::api::host_function(function).expect("a function of the interface");
        assert!(
            (definition.min_args as usize..=definition.max_args as usize).contains(&args.len()),
            "'{function}' does not take {} arguments",
            args.len()
        );
        let mut open_transactions = 0;
        let mut context = Context {
            authority: &self.authority,
            manifest: &self.manifest,
            run_id: "run-test",
            out_dir: None,
            open_transactions: &mut open_transactions,
            cancel: &self.cancel,
            document: None,
        };
        let mut values = self.github.call(function, &args, &mut context)?;
        assert_eq!(values.len(), 1, "'{function}' returns one value");
        Ok(values.remove(0))
    }

    fn error(&mut self, function: &str, args: Json) -> HostError {
        match self.call(function, args) {
            Ok(value) => panic!("'{function}' returned {value}"),
            Err(error) => error,
        }
    }

    /// Every request that was sent, as `METHOD path`. A request the test did
    /// not script an answer for is a mistake in the test.
    fn sent(&self) -> Vec<String> {
        assert_eq!(
            self.log.unscripted(),
            Vec::<String>::new(),
            "requests no answer was scripted for"
        );
        self.log.sent()
    }

    /// The requests that changed something.
    fn writes(&self) -> Vec<String> {
        self.sent()
            .into_iter()
            .filter(|line| !line.starts_with("GET "))
            .collect()
    }
}

/// When a failing ledger fails.
#[derive(Clone, Copy)]
enum Failure {
    /// It records nothing, and says so.
    Before(EffectState),
    /// It records, and then says that it could not make the record last.
    After(EffectState),
}

/// A ledger that fails when it is told to.
struct FailingLedger {
    inner: MemoryLedger,
    failure: Rc<Cell<Option<Failure>>>,
}

impl FailingLedger {
    fn new(failure: Failure) -> (Box<FailingLedger>, Rc<Cell<Option<Failure>>>) {
        let failure = Rc::new(Cell::new(Some(failure)));
        (
            Box::new(FailingLedger {
                inner: MemoryLedger::new(),
                failure: failure.clone(),
            }),
            failure,
        )
    }
}

impl Ledger for FailingLedger {
    fn get(&mut self, scope: &str, key: &str) -> Result<Option<EffectRecord>, HostError> {
        self.inner.get(scope, key)
    }

    fn put(&mut self, record: &EffectRecord) -> Result<(), HostError> {
        let failed = || {
            Err(HostError::new(
                "effect.ledger_unavailable",
                "the effect ledger cannot be used: no space is left",
            ))
        };
        match self.failure.get() {
            Some(Failure::Before(state)) if state == record.state => failed(),
            Some(Failure::After(state)) if state == record.state => {
                self.inner.put(record)?;
                failed()
            }
            _ => self.inner.put(record),
        }
    }
}

// ----- what GitHub sends --------------------------------------------------

fn raw_issue(number: i64, title: &str) -> Json {
    json!({
        "id": 9000 + number,
        "node_id": format!("I_{number}"),
        "url": format!("https://api.github.com/repos/{ALPHA}/issues/{number}"),
        "html_url": format!("https://github.com/{ALPHA}/issues/{number}"),
        "number": number,
        "title": title,
        "state": "open",
        "state_reason": null,
        "locked": false,
        "labels": [
            {"id": 1, "name": "bug", "color": "d73a4a", "default": true},
            {"id": 2, "name": "help wanted", "color": "008672", "default": true},
        ],
        "user": {"login": "example-author", "id": 42, "type": "User"},
        "assignees": [],
        "milestone": null,
        "comments": 2,
        "created_at": "2026-11-01T10:00:00Z",
        "updated_at": "2026-11-02T11:00:00Z",
        "closed_at": null,
        "author_association": "MEMBER",
        "body": "The body.",
        "reactions": {"total_count": 0},
    })
}

fn issue_record(number: i64, title: &str) -> Json {
    json!({
        "number": number,
        "title": title,
        "state": "open",
        "state_reason": null,
        "labels": ["bug", "help wanted"],
        "user": "example-author",
        "created_at": "2026-11-01T10:00:00Z",
        "updated_at": "2026-11-02T11:00:00Z",
        "closed_at": null,
        "body": "The body.",
        "comments": 2,
        "url": format!("https://github.com/{ALPHA}/issues/{number}"),
    })
}

fn raw_pull(number: i64) -> Json {
    json!({
        "id": 7000 + number,
        "number": number,
        "title": "Add the parser",
        "state": "open",
        "draft": true,
        "locked": false,
        "user": {"login": "example-author", "id": 42},
        "labels": [{"id": 3, "name": "enhancement"}],
        "head": {
            "label": "example-fork:feature",
            "ref": "feature",
            "sha": "1111111111111111111111111111111111111111",
            "repo": {"id": 1002, "name": "alpha", "full_name": "example-fork/alpha"},
        },
        "base": {
            "label": "example-org:main",
            "ref": "main",
            "sha": "2222222222222222222222222222222222222222",
            "repo": {"id": 1001, "name": "alpha", "full_name": ALPHA},
        },
        "merged_at": null,
        "merge_commit_sha": "3333333333333333333333333333333333333333",
        "created_at": "2026-11-03T10:00:00Z",
        "updated_at": "2026-11-04T11:00:00Z",
        "closed_at": null,
        "body": "Adds it.",
        "url": format!("https://api.github.com/repos/{ALPHA}/pulls/{number}"),
        "html_url": format!("https://github.com/{ALPHA}/pull/{number}"),
        "diff_url": format!("https://github.com/{ALPHA}/pull/{number}.diff"),
    })
}

fn pull_record(number: i64) -> Json {
    json!({
        "number": number,
        "title": "Add the parser",
        "state": "open",
        "draft": true,
        "merged": false,
        "merged_at": null,
        "merge_commit_sha": "3333333333333333333333333333333333333333",
        "head": {
            "ref": "feature",
            "sha": "1111111111111111111111111111111111111111",
            "repo": "example-fork/alpha",
        },
        "base": {
            "ref": "main",
            "sha": "2222222222222222222222222222222222222222",
        },
        "labels": ["enhancement"],
        "user": "example-author",
        "created_at": "2026-11-03T10:00:00Z",
        "updated_at": "2026-11-04T11:00:00Z",
        "closed_at": null,
        "body": "Adds it.",
        "url": format!("https://github.com/{ALPHA}/pull/{number}"),
    })
}

fn raw_repository(owner: &str, name: &str, visibility: &str) -> Json {
    json!({
        "id": 1001,
        "node_id": "R_1001",
        "name": name,
        "full_name": format!("{owner}/{name}"),
        "private": visibility != "public",
        "owner": {"login": owner, "id": 77},
        "html_url": format!("https://github.com/{owner}/{name}"),
        "description": "A synthetic repository",
        "fork": false,
        "archived": false,
        "disabled": false,
        "visibility": visibility,
        "default_branch": "main",
        "created_at": "2026-01-01T00:00:00Z",
        "pushed_at": "2026-11-20T08:00:00Z",
        "updated_at": "2026-11-21T09:00:00Z",
        "open_issues_count": 3,
        "has_issues": true,
        "has_wiki": false,
        "license": {"key": "mit", "name": "MIT License", "spdx_id": "MIT"},
        "stargazers_count": 0,
    })
}

fn repository_record(owner: &str, name: &str, visibility: &str) -> Json {
    json!({
        "name": name,
        "full_name": format!("{owner}/{name}"),
        "visibility": visibility,
        "archived": false,
        "fork": false,
        "default_branch": "main",
        "description": "A synthetic repository",
        "pushed_at": "2026-11-20T08:00:00Z",
        "updated_at": "2026-11-21T09:00:00Z",
        "open_issues_count": 3,
        "has_issues": true,
        "license": "MIT",
    })
}

/// A page of a listing. The `Link` header is written the way GitHub writes
/// it: complete addresses that name the repository by its number, not by the
/// path that was asked for.
fn page(items: Json, next: Option<&str>) -> Response {
    let response = Response::json(200, &items);
    match next {
        Some(query) => response.with_header(
            "Link",
            &format!(
                "<https://api.github.com/repositories/1001/listing?{query}>; rel=\"next\", <https://api.github.com/repositories/1001/listing?{query}&end=1>; rel=\"last\""
            ),
        ),
        None => response,
    }
}

fn issues_query(state: &str) -> String {
    format!("state={state}&sort=created&direction=asc&per_page=100")
}

fn numbers(list: &Json) -> Vec<i64> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|item| item["number"].as_i64().expect("a number"))
        .collect()
}

fn refusal(status: u16, message: &str) -> Response {
    Response::json(
        status,
        &json!({"message": message, "documentation_url": "https://docs.github.com/rest"}),
    )
}

// ----- listings -----------------------------------------------------------

#[test]
fn a_listing_is_read_to_its_last_page_and_arrives_in_order() {
    let first = issues_query("all");
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            page(
                json!([raw_issue(1, "one"), raw_issue(2, "two")]),
                Some(&format!("{first}&page=2")),
            ),
        )
        .answer(
            "GET",
            &format!("{ISSUES}?{first}&page=2"),
            page(
                json!([raw_issue(3, "three")]),
                Some(&format!("{first}&page=3")),
            ),
        )
        .answer(
            "GET",
            &format!("{ISSUES}?{first}&page=3"),
            page(json!([raw_issue(4, "four"), raw_issue(5, "five")]), None),
        );
    let mut harness = Harness::new(fixture, READ);
    let issues = harness
        .call("github.issues", json!([ALPHA, {"state": "all"}]))
        .unwrap();
    assert_eq!(numbers(&issues), [1, 2, 3, 4, 5]);
    assert_eq!(issues[2], issue_record(3, "three"));
    // The path stays the one the host built; only the query of GitHub's link
    // is followed.
    assert_eq!(
        harness.sent(),
        [
            format!("GET {ISSUES}?{first}"),
            format!("GET {ISSUES}?{first}&page=2"),
            format!("GET {ISSUES}?{first}&page=3"),
        ]
    );
    assert!(harness.log.unused().is_empty());
}

/// Scripts the answer to the request for a second page.
type SecondPage = Box<dyn Fn(Fixture, &str) -> Fixture>;

#[test]
fn a_listing_that_cannot_be_completed_fails_as_a_whole() {
    let first = issues_query("open");
    let second = format!("{first}&page=2");
    // What becomes of the second page, the kind of error that makes, and
    // whether a retry may help.
    let lost: Vec<(&str, SecondPage, &str, bool)> = vec![
        (
            "a server error",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.answer("GET", path, refusal(502, "Bad Gateway"))
            }),
            "github.unavailable",
            true,
        ),
        (
            "no answer",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.fail("GET", path, TransportError::NoResponse("lost".to_string()))
            }),
            "github.unavailable",
            true,
        ),
        (
            "a refusal",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.answer("GET", path, refusal(403, "Forbidden"))
            }),
            "github.forbidden",
            false,
        ),
        (
            "an answer that is not JSON",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.answer(
                    "GET",
                    path,
                    Response {
                        status: 200,
                        headers: Vec::new(),
                        body: b"[{\"number\": 3".to_vec(),
                    },
                )
            }),
            "github.error",
            false,
        ),
        (
            "an answer that is not a list",
            Box::new(|fixture: Fixture, path: &str| fixture.get(path, json!({"number": 3}))),
            "github.error",
            false,
        ),
        (
            "an item that is not an Issue",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.get(path, json!([{"title": "no number"}]))
            }),
            "github.error",
            false,
        ),
        (
            "a link that cannot be read",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.answer(
                    "GET",
                    path,
                    Response::json(200, &json!([raw_issue(3, "three")]))
                        .with_header("Link", "<https://api.github.com/x?page=3; rel=\"next\""),
                )
            }),
            "github.error",
            false,
        ),
        (
            "a link without a query",
            Box::new(|fixture: Fixture, path: &str| {
                fixture.answer(
                    "GET",
                    path,
                    Response::json(200, &json!([raw_issue(3, "three")]))
                        .with_header("Link", "<https://api.github.com/x>; rel=\"next\""),
                )
            }),
            "github.error",
            false,
        ),
    ];
    for (what, second_page, kind, retryable) in lost {
        let fixture = Fixture::new().answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            page(
                json!([raw_issue(1, "one"), raw_issue(2, "two")]),
                Some(&second),
            ),
        );
        let fixture = second_page(fixture, &format!("{ISSUES}?{second}"));
        let mut harness = Harness::new(fixture, READ);
        // The two Issues of the first page are not returned: the result is
        // an error and nothing else.
        let error = harness.error("github.issues", json!([ALPHA]));
        assert_eq!(error.kind, kind, "{what}: {error}");
        assert_eq!(error.retryable, retryable, "{what}");
        assert_eq!(
            harness.sent(),
            [
                format!("GET {ISSUES}?{first}"),
                format!("GET {ISSUES}?{second}"),
            ],
            "{what}"
        );
    }
}

#[test]
fn a_listing_whose_first_page_fails_fails() {
    let path = format!("{ISSUES}?{}", issues_query("open"));
    let fixture = Fixture::new().answer("GET", &path, refusal(500, "Server Error"));
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.issues", json!([ALPHA]));
    assert_eq!(error.kind, "github.unavailable");
    assert_eq!(error.detail["status"], 500);
    assert_eq!(harness.sent(), [format!("GET {path}")]);
}

#[test]
fn a_listing_that_leads_back_to_a_page_already_read_fails() {
    let first = issues_query("open");
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            page(
                json!([raw_issue(1, "one")]),
                Some(&format!("{first}&page=2")),
            ),
        )
        .answer(
            "GET",
            &format!("{ISSUES}?{first}&page=2"),
            // The second page names the first one as the next.
            page(json!([raw_issue(2, "two")]), Some(&first)),
        );
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.issues", json!([ALPHA]));
    assert_eq!(error.kind, "github.error");
    assert!(error.message.contains("already read"), "{error}");
    assert_eq!(harness.sent().len(), 2);
}

#[test]
fn a_listing_that_does_not_end_fails() {
    let first = issues_query("open");
    let mut fixture = Fixture::new();
    for number in 1..=1_001 {
        let query = match number {
            1 => first.clone(),
            number => format!("{first}&page={number}"),
        };
        fixture = fixture.answer(
            "GET",
            &format!("{ISSUES}?{query}"),
            page(
                json!([raw_issue(number, "another")]),
                Some(&format!("{first}&page={}", number + 1)),
            ),
        );
    }
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.issues", json!([ALPHA]));
    assert_eq!(error.kind, "github.error");
    assert!(error.message.contains("did not end"), "{error}");
    // It stops at the limit; it does not return a thousand pages as the list.
    assert_eq!(harness.sent().len(), 1_000);
}

#[test]
fn a_link_cannot_lead_the_host_to_another_path_or_another_place() {
    for next in [
        // A query that is not one: it would end the path early or leave it.
        "page=2#fragment",
        "page=2&redirect=https://example.org/",
        "page=2 &x=1",
        "page=2&owner={owner}",
        "page=2&owner=:owner",
    ] {
        let first = issues_query("open");
        let fixture = Fixture::new().answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            Response::json(200, &json!([raw_issue(1, "one")])).with_header(
                "Link",
                &format!(
                    "<https://example.org/repos/other-org/secret/issues?{next}>; rel=\"next\""
                ),
            ),
        );
        let mut harness = Harness::new(fixture, READ);
        let error = harness.error("github.issues", json!([ALPHA]));
        assert_eq!(error.kind, "github.error", "{next}: {error}");
        // Nothing was sent for the link.
        assert_eq!(harness.sent(), [format!("GET {ISSUES}?{first}")], "{next}");
    }
    // A link to another repository is followed as a page of the repository
    // that was asked for, which is the one the capability was decided for.
    let first = issues_query("open");
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            Response::json(200, &json!([raw_issue(1, "one")])).with_header(
                "Link",
                "<https://api.github.com/repos/other-org/secret/issues?page=2>; rel=\"next\"",
            ),
        )
        .get(&format!("{ISSUES}?page=2"), json!([raw_issue(2, "two")]));
    let mut harness = Harness::new(fixture, READ);
    let issues = harness.call("github.issues", json!([ALPHA])).unwrap();
    assert_eq!(numbers(&issues), [1, 2]);
    assert_eq!(
        harness.sent(),
        [
            format!("GET {ISSUES}?{first}"),
            format!("GET {ISSUES}?page=2"),
        ]
    );
}

#[test]
fn issues_do_not_include_pull_requests() {
    let mut as_pull = raw_issue(2, "a pull request");
    as_pull["pull_request"] = json!({
        "url": format!("https://api.github.com/repos/{ALPHA}/pulls/2"),
        "html_url": format!("https://github.com/{ALPHA}/pull/2"),
    });
    let path = format!("{ISSUES}?{}", issues_query("open"));
    let fixture = Fixture::new().get(
        &path,
        json!([raw_issue(1, "one"), as_pull, raw_issue(3, "three")]),
    );
    let mut harness = Harness::new(fixture, READ);
    // The state defaults to open.
    let issues = harness.call("github.issues", json!([ALPHA])).unwrap();
    assert_eq!(
        issues,
        json!([issue_record(1, "one"), issue_record(3, "three")])
    );
    assert_eq!(harness.sent(), [format!("GET {path}")]);
}

#[test]
fn an_item_that_two_pages_hold_is_returned_once() {
    let first = issues_query("closed");
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{ISSUES}?{first}"),
            page(
                json!([raw_issue(1, "one"), raw_issue(2, "two")]),
                Some(&format!("{first}&page=2")),
            ),
        )
        .get(
            &format!("{ISSUES}?{first}&page=2"),
            json!([raw_issue(2, "two"), raw_issue(3, "three")]),
        );
    let mut harness = Harness::new(fixture, READ);
    let issues = harness
        .call("github.issues", json!([ALPHA, {"state": "closed"}]))
        .unwrap();
    assert_eq!(numbers(&issues), [1, 2, 3]);
}

#[test]
fn options_that_are_not_understood_are_refused() {
    let mut harness = Harness::new(Fixture::new(), ANYTHING);
    for (function, args) in [
        ("github.issues", json!([ALPHA, {"state": "merged"}])),
        ("github.issues", json!([ALPHA, {"state": 1}])),
        ("github.issues", json!([ALPHA, {"sate": "open"}])),
        ("github.issues", json!([ALPHA, "open"])),
        ("github.pulls", json!([ALPHA, {"state": "draft"}])),
        ("github.pulls", json!([ALPHA, {"limit": 3}])),
        ("github.runs", json!([ALPHA, {"limit": 0}])),
        ("github.runs", json!([ALPHA, {"limit": -1}])),
        ("github.runs", json!([ALPHA, {"limit": 2.5}])),
        ("github.runs", json!([ALPHA, {"limit": "3"}])),
        ("github.runs", json!([ALPHA, {"branch": ""}])),
        ("github.runs", json!([ALPHA, {"branch": 7}])),
        ("github.runs", json!([ALPHA, {"state": "open"}])),
        ("github.issue", json!([ALPHA, 0])),
        ("github.issue", json!([ALPHA, -3])),
        ("github.issue", json!([ALPHA, 1.5])),
        ("github.issue", json!([ALPHA, "1"])),
        ("github.issue", json!([ALPHA, null])),
        ("github.pull", json!([ALPHA, 0])),
    ] {
        let error = harness.error(function, args.clone());
        assert_eq!(
            error.kind, "host.bad_argument",
            "{function} {args}: {error}"
        );
    }
    assert!(harness.log.sent().is_empty());
}

// ----- records ------------------------------------------------------------

#[test]
fn a_repository_is_a_compact_record() {
    let fixture = Fixture::new()
        .get(
            "/repos/example-org/alpha",
            raw_repository("example-org", "alpha", "public"),
        )
        .get(
            "/repos/example-org/.github",
            json!({"name": ".github", "full_name": "example-org/.github", "license": null}),
        );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness.call("github.repo", json!([ALPHA])).unwrap(),
        repository_record("example-org", "alpha", "public")
    );
    // What GitHub leaves out is absent; nothing is made up for it.
    assert_eq!(
        harness
            .call("github.repo", json!(["example-org/.github"]))
            .unwrap(),
        json!({
            "name": ".github",
            "full_name": "example-org/.github",
            "visibility": null,
            "archived": null,
            "fork": null,
            "default_branch": null,
            "description": null,
            "pushed_at": null,
            "updated_at": null,
            "open_issues_count": null,
            "has_issues": null,
            "license": null,
        })
    );
    assert_eq!(
        harness.sent(),
        [
            "GET /repos/example-org/alpha",
            "GET /repos/example-org/.github"
        ]
    );
}

#[test]
fn the_repositories_of_an_organisation_are_listed_completely() {
    let listing = "/orgs/example-org/repos";
    let first = "type=all&sort=full_name&direction=asc&per_page=100";
    let fixture = Fixture::new()
        .get(
            "/users/example-org",
            json!({"login": "example-org", "type": "Organization"}),
        )
        .answer(
            "GET",
            &format!("{listing}?{first}"),
            page(
                json!([
                    raw_repository("example-org", "alpha", "public"),
                    raw_repository("example-org", "beta", "private"),
                ]),
                Some(&format!("{first}&page=2")),
            ),
        )
        .get(
            &format!("{listing}?{first}&page=2"),
            json!([raw_repository("example-org", "gamma", "internal")]),
        );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness
            .call("github.repos", json!(["example-org"]))
            .unwrap(),
        json!([
            repository_record("example-org", "alpha", "public"),
            repository_record("example-org", "beta", "private"),
            repository_record("example-org", "gamma", "internal"),
        ])
    );
    assert_eq!(
        harness.sent(),
        [
            "GET /users/example-org".to_string(),
            format!("GET {listing}?{first}"),
            format!("GET {listing}?{first}&page=2"),
        ]
    );
}

#[test]
fn the_repositories_of_a_user_account_are_the_public_ones_and_the_private_ones_the_host_may_see() {
    let fixture = Fixture::new()
        .get(
            "/users/example-user",
            json!({"login": "example-user", "type": "User"}),
        )
        .get(
            "/users/example-user/repos?type=owner&sort=full_name&direction=asc&per_page=100",
            json!([
                raw_repository("example-user", "notes", "public"),
                raw_repository("example-user", "tools", "public"),
            ]),
        )
        .get(
            "/user/repos?affiliation=owner%2Ccollaborator&visibility=private&sort=full_name&direction=asc&per_page=100",
            json!([
                // Of someone else: not part of the answer.
                raw_repository("example-org", "beta", "private"),
                raw_repository("Example-User", "journal", "private"),
                raw_repository("example-user", "tools", "public"),
            ]),
        );
    let mut harness = Harness::new(fixture, &["github.read:example-user/*"]);
    assert_eq!(
        harness
            .call("github.repos", json!(["example-user"]))
            .unwrap(),
        json!([
            repository_record("Example-User", "journal", "private"),
            repository_record("example-user", "notes", "public"),
            repository_record("example-user", "tools", "public"),
        ])
    );
    assert_eq!(harness.sent().len(), 3);
    assert!(harness.log.unused().is_empty());

    // If either listing fails, there is no answer: half of it is not it.
    let fixture = Fixture::new()
        .get(
            "/users/example-user",
            json!({"login": "example-user", "type": "User"}),
        )
        .get(
            "/users/example-user/repos?type=owner&sort=full_name&direction=asc&per_page=100",
            json!([raw_repository("example-user", "notes", "public")]),
        )
        .answer(
            "GET",
            "/user/repos?affiliation=owner%2Ccollaborator&visibility=private&sort=full_name&direction=asc&per_page=100",
            refusal(403, "Resource not accessible by integration"),
        );
    let mut harness = Harness::new(fixture, &["github.read:example-user/*"]);
    let error = harness.error("github.repos", json!(["example-user"]));
    assert_eq!(error.kind, "github.forbidden");
}

#[test]
fn an_account_github_does_not_know_has_no_repositories_to_list() {
    let fixture = Fixture::new().answer("GET", "/users/example-org", refusal(404, "Not Found"));
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.repos", json!(["example-org"]));
    assert_eq!(error.kind, "github.not_found");
    assert_eq!(harness.sent(), ["GET /users/example-org"]);
}

#[test]
fn an_issue_comes_with_its_comments() {
    let comment = |id: i64, body: &str| {
        json!({
            "id": id,
            "node_id": format!("IC_{id}"),
            "html_url": format!("https://github.com/{ALPHA}/issues/4#issuecomment-{id}"),
            "user": {"login": "example-reviewer", "id": 43},
            "created_at": "2026-11-05T10:00:00Z",
            "updated_at": "2026-11-05T10:30:00Z",
            "author_association": "MEMBER",
            "body": body,
        })
    };
    let comments = format!("{ISSUES}/4/comments");
    let fixture = Fixture::new()
        .get(&format!("{ISSUES}/4"), raw_issue(4, "four"))
        .answer(
            "GET",
            &format!("{comments}?per_page=100"),
            page(
                json!([comment(801, "First."), comment(802, "Second.")]),
                Some("per_page=100&page=2"),
            ),
        )
        .get(
            &format!("{comments}?per_page=100&page=2"),
            json!([comment(803, "Third.")]),
        );
    let mut harness = Harness::new(fixture, READ);
    let mut expected = issue_record(4, "four");
    expected["comment_list"] = json!([
        {"id": 801, "user": "example-reviewer", "created_at": "2026-11-05T10:00:00Z", "updated_at": "2026-11-05T10:30:00Z", "body": "First."},
        {"id": 802, "user": "example-reviewer", "created_at": "2026-11-05T10:00:00Z", "updated_at": "2026-11-05T10:30:00Z", "body": "Second."},
        {"id": 803, "user": "example-reviewer", "created_at": "2026-11-05T10:00:00Z", "updated_at": "2026-11-05T10:30:00Z", "body": "Third."},
    ]);
    assert_eq!(
        harness.call("github.issue", json!([ALPHA, 4])).unwrap(),
        expected
    );
    assert_eq!(
        harness.sent(),
        [
            format!("GET {ISSUES}/4"),
            format!("GET {comments}?per_page=100"),
            format!("GET {comments}?per_page=100&page=2"),
        ]
    );
}

#[test]
fn an_issue_whose_comments_cannot_be_read_is_not_returned_without_them() {
    let fixture = Fixture::new()
        .get(&format!("{ISSUES}/4"), raw_issue(4, "four"))
        .answer(
            "GET",
            &format!("{ISSUES}/4/comments?per_page=100"),
            refusal(503, "Service Unavailable"),
        );
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.issue", json!([ALPHA, 4]));
    assert_eq!(error.kind, "github.unavailable");
    assert!(error.retryable);
}

#[test]
fn a_pull_request_is_not_an_issue() {
    let mut as_pull = raw_issue(6, "a pull request");
    as_pull["pull_request"] =
        json!({"url": format!("https://api.github.com/repos/{ALPHA}/pulls/6")});
    let fixture = Fixture::new().get(&format!("{ISSUES}/6"), as_pull);
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.issue", json!([ALPHA, 6]));
    assert_eq!(error.kind, "github.not_found");
    assert_eq!(error.detail["pull_request"], true);
    // Its comments are not asked for.
    assert_eq!(harness.sent(), [format!("GET {ISSUES}/6")]);
}

#[test]
fn pull_requests_are_compact_records() {
    let mut merged = raw_pull(8);
    merged["state"] = json!("closed");
    merged["draft"] = json!(false);
    merged["merged_at"] = json!("2026-11-06T12:00:00Z");
    merged["closed_at"] = json!("2026-11-06T12:00:00Z");
    // The fork the branch came from is gone.
    merged["head"]["repo"] = Json::Null;
    let mut single = raw_pull(9);
    single["merged"] = json!(false);
    single["mergeable"] = json!(true);
    single["commits"] = json!(3);
    let listing = format!("{PULLS}?state=all&sort=created&direction=asc&per_page=100");
    let fixture = Fixture::new()
        .get(&listing, json!([raw_pull(7), merged]))
        .get(&format!("{PULLS}/9"), single);
    let mut harness = Harness::new(fixture, READ);

    let pulls = harness
        .call("github.pulls", json!([ALPHA, {"state": "all"}]))
        .unwrap();
    assert_eq!(pulls[0], pull_record(7));
    // A listing does not say `merged`; the time of the merge does.
    let mut expected = pull_record(8);
    expected["state"] = json!("closed");
    expected["draft"] = json!(false);
    expected["merged"] = json!(true);
    expected["merged_at"] = json!("2026-11-06T12:00:00Z");
    expected["closed_at"] = json!("2026-11-06T12:00:00Z");
    expected["head"]["repo"] = Json::Null;
    assert_eq!(pulls[1], expected);
    assert_eq!(pulls.as_array().unwrap().len(), 2);

    assert_eq!(
        harness.call("github.pull", json!([ALPHA, 9])).unwrap(),
        pull_record(9)
    );
    assert_eq!(
        harness.sent(),
        [format!("GET {listing}"), format!("GET {PULLS}/9")]
    );
}

#[test]
fn branches_releases_and_milestones_are_compact_records() {
    let fixture = Fixture::new()
        .get(
            "/repos/example-org/alpha/branches?per_page=100",
            json!([
                {"name": "main", "commit": {"sha": "4444444444444444444444444444444444444444", "url": "https://api.github.com/x"}, "protected": true, "protection": {"enabled": true}},
                {"name": "task/parser", "commit": {"sha": "5555555555555555555555555555555555555555"}, "protected": false},
            ]),
        )
        .get(
            "/repos/example-org/alpha/releases?per_page=100",
            json!([
                {"id": 301, "tag_name": "v0.2.0", "name": "Second", "draft": false, "prerelease": true, "published_at": "2026-11-10T09:00:00Z", "author": {"login": "example-author"}, "assets": []},
                {"id": 302, "tag_name": "v0.3.0", "name": null, "draft": true, "prerelease": false, "published_at": null},
                // Another draft for the same tag is another release.
                {"id": 303, "tag_name": "v0.3.0", "name": null, "draft": true, "prerelease": false, "published_at": null},
            ]),
        )
        .get(
            "/repos/example-org/alpha/milestones?state=all&per_page=100",
            json!([
                {"id": 401, "number": 1, "title": "First release", "state": "closed", "open_issues": 0, "closed_issues": 9, "due_on": "2026-10-01T00:00:00Z", "creator": {"login": "example-author"}},
                {"id": 402, "number": 2, "title": "Second release", "state": "open", "open_issues": 4, "closed_issues": 1, "due_on": null},
            ]),
        );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness.call("github.branches", json!([ALPHA])).unwrap(),
        json!([
            {"name": "main", "sha": "4444444444444444444444444444444444444444", "protected": true},
            {"name": "task/parser", "sha": "5555555555555555555555555555555555555555", "protected": false},
        ])
    );
    assert_eq!(
        harness.call("github.releases", json!([ALPHA])).unwrap(),
        json!([
            {"tag": "v0.2.0", "name": "Second", "draft": false, "prerelease": true, "published_at": "2026-11-10T09:00:00Z"},
            {"tag": "v0.3.0", "name": null, "draft": true, "prerelease": false, "published_at": null},
            {"tag": "v0.3.0", "name": null, "draft": true, "prerelease": false, "published_at": null},
        ])
    );
    // Milestones of every state: the record says which.
    assert_eq!(
        harness.call("github.milestones", json!([ALPHA])).unwrap(),
        json!([
            {"number": 1, "title": "First release", "state": "closed", "open_issues": 0, "closed_issues": 9, "due_on": "2026-10-01T00:00:00Z"},
            {"number": 2, "title": "Second release", "state": "open", "open_issues": 4, "closed_issues": 1, "due_on": null},
        ])
    );
    assert_eq!(harness.sent().len(), 3);
}

fn raw_run(id: i64) -> Json {
    json!({
        "id": id,
        "name": "CI",
        "node_id": format!("WFR_{id}"),
        "head_branch": "main",
        "head_sha": "6666666666666666666666666666666666666666",
        "run_number": id - 500,
        "event": "push",
        "status": "completed",
        "conclusion": "success",
        "workflow_id": 11,
        "created_at": "2026-11-12T10:00:00Z",
        "updated_at": "2026-11-12T10:05:00Z",
        "html_url": format!("https://github.com/{ALPHA}/actions/runs/{id}"),
        "actor": {"login": "example-author"},
    })
}

fn run_ids(list: &Json) -> Vec<i64> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|run| run["id"].as_i64().expect("an id"))
        .collect()
}

#[test]
fn workflow_runs_are_listed_whole_or_up_to_a_limit() {
    let runs = "/repos/example-org/alpha/actions/runs";
    let runs_page = |total: i64, ids: &[i64], next: Option<&str>| {
        page(
            json!({
                "total_count": total,
                "workflow_runs": ids.iter().map(|id| raw_run(*id)).collect::<Vec<_>>(),
            }),
            next,
        )
    };

    // Without a limit: every page.
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{runs}?per_page=100"),
            runs_page(3, &[503, 502], Some("per_page=100&page=2")),
        )
        .answer(
            "GET",
            &format!("{runs}?per_page=100&page=2"),
            runs_page(3, &[501], None),
        );
    let mut harness = Harness::new(fixture, READ);
    let all = harness.call("github.runs", json!([ALPHA])).unwrap();
    assert_eq!(run_ids(&all), [503, 502, 501]);
    assert_eq!(
        all[0],
        json!({
            "id": 503,
            "name": "CI",
            "event": "push",
            "status": "completed",
            "conclusion": "success",
            "head_branch": "main",
            "head_sha": "6666666666666666666666666666666666666666",
            "created_at": "2026-11-12T10:00:00Z",
            "updated_at": "2026-11-12T10:05:00Z",
            "url": format!("https://github.com/{ALPHA}/actions/runs/503"),
        })
    );
    assert_eq!(harness.sent().len(), 2);

    // With a limit: the newest ones, and no page beyond what the limit needs.
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{runs}?branch=task%2Fparser&per_page=2"),
            runs_page(
                9,
                &[509, 508],
                Some("branch=task%2Fparser&per_page=2&page=2"),
            ),
        )
        .answer(
            "GET",
            &format!("{runs}?branch=task%2Fparser&per_page=2&page=2"),
            runs_page(
                9,
                &[507, 506],
                Some("branch=task%2Fparser&per_page=2&page=3"),
            ),
        );
    let mut harness = Harness::new(fixture, READ);
    let newest = harness
        .call(
            "github.runs",
            json!([ALPHA, {"branch": "task/parser", "limit": 2}]),
        )
        .unwrap();
    assert_eq!(run_ids(&newest), [509, 508]);
    assert_eq!(
        harness.sent(),
        [format!("GET {runs}?branch=task%2Fparser&per_page=2")]
    );

    // A limit above what there is: everything, when that is all GitHub
    // counts.
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{runs}?per_page=100"),
            runs_page(5, &[509, 508, 507], Some("per_page=100&page=2")),
        )
        .answer(
            "GET",
            &format!("{runs}?per_page=100&page=2"),
            // One run moved to this page while the listing was read.
            runs_page(5, &[507, 506, 505], None),
        );
    let mut harness = Harness::new(fixture, READ);
    let some = harness
        .call("github.runs", json!([ALPHA, {"limit": 120}]))
        .unwrap();
    assert_eq!(run_ids(&some), [509, 508, 507, 506, 505]);
    let fixture = Fixture::new()
        .answer(
            "GET",
            &format!("{runs}?per_page=4"),
            runs_page(9, &[509, 508, 507], Some("per_page=4&page=2")),
        )
        .answer(
            "GET",
            &format!("{runs}?per_page=4&page=2"),
            runs_page(9, &[507, 506, 505], Some("per_page=4&page=3")),
        );
    let mut harness = Harness::new(fixture, READ);
    let four = harness
        .call("github.runs", json!([ALPHA, {"limit": 4}]))
        .unwrap();
    assert_eq!(run_ids(&four), [509, 508, 507, 506]);
    assert_eq!(harness.sent().len(), 2);
}

#[test]
fn fewer_runs_than_github_counts_is_not_the_whole_listing() {
    let runs = "/repos/example-org/alpha/actions/runs";
    let fixture = Fixture::new().get(
        &format!("{runs}?branch=main&per_page=100"),
        json!({"total_count": 2500, "workflow_runs": [raw_run(503), raw_run(502)]}),
    );
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.runs", json!([ALPHA, {"branch": "main"}]));
    assert_eq!(error.kind, "github.incomplete");
    assert_eq!(error.detail["total"], 2500);
    assert_eq!(error.detail["listed"], 2);

    // The same with a limit GitHub does not reach: fewer runs than were asked
    // for, and fewer than there are, is not "the newest that many".
    let fixture = Fixture::new().get(
        &format!("{runs}?branch=main&per_page=100"),
        json!({"total_count": 2500, "workflow_runs": [raw_run(503), raw_run(502)]}),
    );
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error(
        "github.runs",
        json!([ALPHA, {"branch": "main", "limit": 2000}]),
    );
    assert_eq!(error.kind, "github.incomplete");
    assert_eq!(error.detail["listed"], 2);
    // A limit that is reached is kept, however many more there are.
    let fixture = Fixture::new().get(
        &format!("{runs}?branch=main&per_page=2"),
        json!({"total_count": 2500, "workflow_runs": [raw_run(503), raw_run(502)]}),
    );
    let mut harness = Harness::new(fixture, READ);
    let newest = harness
        .call(
            "github.runs",
            json!([ALPHA, {"branch": "main", "limit": 2}]),
        )
        .unwrap();
    assert_eq!(run_ids(&newest), [503, 502]);

    // A page that is not a page of runs is not an empty listing.
    let fixture = Fixture::new().get(&format!("{runs}?per_page=100"), json!([raw_run(503)]));
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness.error("github.runs", json!([ALPHA])).kind,
        "github.error"
    );
}

fn projects_page(nodes: Json, next: Option<&str>) -> Response {
    Response::json(
        200,
        &json!({
            "data": {
                "repositoryOwner": {
                    "projectsV2": {
                        "nodes": nodes,
                        "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
                    }
                }
            }
        }),
    )
}

#[test]
fn projects_are_read_through_graphql_page_by_page() {
    let fixture = Fixture::new()
        .answer(
            "POST",
            "/graphql",
            projects_page(
                json!([
                    {"number": 1, "title": "Roadmap", "closed": false, "public": true, "items": {"totalCount": 12}},
                    // A project the host may not see.
                    null,
                ]),
                Some("cursor-after-first"),
            ),
        )
        .answer(
            "POST",
            "/graphql",
            projects_page(
                json!([{"number": 3, "title": "Archive", "closed": true, "public": false, "items": {"totalCount": 0}}]),
                None,
            ),
        );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness
            .call("github.projects", json!(["example-org"]))
            .unwrap(),
        json!([
            {"number": 1, "title": "Roadmap", "closed": false, "public": true, "items": 12},
            {"number": 3, "title": "Archive", "closed": true, "public": false, "items": 0},
        ])
    );
    assert_eq!(harness.sent(), ["POST /graphql", "POST /graphql"]);
    let requests = harness.log.requests();
    let body = |index: usize| requests[index].body.clone().expect("a body");
    // The owner travels as a variable, never as part of the query text.
    assert_eq!(
        body(0)["variables"],
        json!({"owner": "example-org", "cursor": null})
    );
    assert_eq!(
        body(1)["variables"],
        json!({"owner": "example-org", "cursor": "cursor-after-first"})
    );
    let query = body(0)["query"].as_str().expect("a query").to_string();
    assert!(
        query.contains("projectsV2") && !query.contains("example-org"),
        "{query}"
    );
    assert_eq!(body(0)["query"], body(1)["query"]);
}

#[test]
fn a_projects_listing_that_cannot_be_completed_fails_as_a_whole() {
    let first = || {
        projects_page(
            json!([{"number": 1, "title": "Roadmap", "closed": false, "public": true, "items": {"totalCount": 12}}]),
            Some("cursor-after-first"),
        )
    };
    let cases: Vec<(&str, Response, &str)> = vec![
        (
            "a server error",
            refusal(502, "Bad Gateway"),
            "github.unavailable",
        ),
        (
            "an error in the answer",
            Response::json(
                200,
                &json!({
                    "data": {"repositoryOwner": null},
                    "errors": [{"type": "INSUFFICIENT_SCOPES", "message": "The token lacks the scope to read projects."}],
                }),
            ),
            "github.forbidden",
        ),
        (
            "a limit",
            Response::json(
                200,
                &json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
            ),
            "github.rate_limited",
        ),
        (
            "the same page again",
            projects_page(json!([]), Some("cursor-after-first")),
            "github.error",
        ),
        (
            "an answer without the list",
            Response::json(200, &json!({"data": {"repositoryOwner": {}}})),
            "github.error",
        ),
        (
            "an answer that does not say whether more follows",
            Response::json(
                200,
                &json!({"data": {"repositoryOwner": {"projectsV2": {"nodes": [], "pageInfo": {}}}}}),
            ),
            "github.error",
        ),
    ];
    for (what, second, kind) in cases {
        let fixture = Fixture::new()
            .answer("POST", "/graphql", first())
            .answer("POST", "/graphql", second);
        let mut harness = Harness::new(fixture, READ);
        let error = harness.error("github.projects", json!(["example-org"]));
        assert_eq!(error.kind, kind, "{what}: {error}");
    }

    // An account GitHub does not know.
    let fixture = Fixture::new().answer(
        "POST",
        "/graphql",
        Response::json(200, &json!({"data": {"repositoryOwner": null}})),
    );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness
            .error("github.projects", json!(["example-org"]))
            .kind,
        "github.not_found"
    );
}

// ----- files --------------------------------------------------------------

fn file_content(path: &str, bytes: &[u8]) -> Json {
    json!({
        "type": "file",
        "encoding": "base64",
        "size": bytes.len(),
        "name": path.rsplit('/').next(),
        "path": path,
        "content": base64::encode(bytes),
        "sha": "7777777777777777777777777777777777777777",
        "url": format!("https://api.github.com/repos/{ALPHA}/contents/{path}?ref=main"),
        "html_url": format!("https://github.com/{ALPHA}/blob/main/{path}"),
        "download_url": format!("https://raw.githubusercontent.com/{ALPHA}/main/{path}"),
    })
}

#[test]
fn a_file_is_its_text_and_where_it_was_read_from() {
    // Long enough for GitHub to break the base64 into lines.
    let text = "# Alpha\n\nA synthetic repository, d\u{e9}j\u{e0} vu.\n".repeat(4);
    let contents = "/repos/example-org/alpha/contents";
    let fixture = Fixture::new()
        .get(
            &format!("{contents}/README.md"),
            file_content("README.md", text.as_bytes()),
        )
        .get(
            &format!("{contents}/docs/user%20guide.md?ref=release%2F1.0"),
            file_content("docs/user guide.md", b"Guide\n"),
        )
        .get(
            &format!("{contents}/empty.txt"),
            file_content("empty.txt", b""),
        )
        .answer(
            "GET",
            &format!("{contents}/a%3Fb%23c%25d/%7Bowner%7D.md"),
            refusal(404, "Not Found"),
        );
    let mut harness = Harness::new(fixture, READ);
    assert_eq!(
        harness
            .call("github.file", json!([ALPHA, "README.md"]))
            .unwrap(),
        json!({
            "path": "README.md",
            "text": text,
            "sha": "7777777777777777777777777777777777777777",
            // Not asked for: GitHub read the default branch and says which.
            "ref": "main",
        })
    );
    // A path with a space and a reference with a slash, each escaped.
    assert_eq!(
        harness
            .call(
                "github.file",
                json!([ALPHA, "docs/user guide.md", "release/1.0"])
            )
            .unwrap(),
        json!({
            "path": "docs/user guide.md",
            "text": "Guide\n",
            "sha": "7777777777777777777777777777777777777777",
            "ref": "release/1.0",
        })
    );
    assert_eq!(
        harness
            .call("github.file", json!([ALPHA, "empty.txt", null]))
            .unwrap()["text"],
        ""
    );
    // Characters that mean something in an address are part of the name. A
    // file that is not there is no value, not an error.
    assert_eq!(
        harness
            .call("github.file", json!([ALPHA, "a?b#c%d/{owner}.md"]))
            .unwrap(),
        Json::Null
    );
    assert_eq!(
        harness.sent(),
        [
            format!("GET {contents}/README.md"),
            format!("GET {contents}/docs/user%20guide.md?ref=release%2F1.0"),
            format!("GET {contents}/empty.txt"),
            format!("GET {contents}/a%3Fb%23c%25d/%7Bowner%7D.md"),
        ]
    );
}

#[test]
fn what_is_not_a_text_file_is_not_returned_as_one() {
    let contents = "/repos/example-org/alpha/contents";
    let mut too_large = file_content("big.bin", b"");
    too_large["encoding"] = json!("none");
    too_large["size"] = json!(2_500_000);
    let mut cut_short = file_content("cut.txt", b"complete text");
    cut_short["size"] = json!(4_000);
    let mut not_base64 = file_content("odd.txt", b"text");
    not_base64["content"] = json!("dGV4dA=");
    let mut no_reference = file_content("plain.txt", b"text");
    no_reference.as_object_mut().unwrap().remove("url");
    let fixture = Fixture::new()
        .get(
            &format!("{contents}/docs"),
            json!([{"type": "file", "name": "guide.md", "path": "docs/guide.md"}]),
        )
        .get(
            &format!("{contents}/src"),
            json!({"type": "dir", "name": "src", "path": "src"}),
        )
        .get(
            &format!("{contents}/link"),
            json!({"type": "symlink", "target": "README.md", "path": "link"}),
        )
        .get(
            &format!("{contents}/vendor/lib"),
            json!({"type": "submodule", "path": "vendor/lib", "submodule_git_url": "https://github.com/example-org/lib.git"}),
        )
        .get(
            &format!("{contents}/logo.png"),
            file_content("logo.png", &[0x89, b'P', b'N', b'G', 0xff, 0xfe, 0x00]),
        )
        .get(&format!("{contents}/big.bin"), too_large)
        .get(&format!("{contents}/cut.txt"), cut_short)
        .get(&format!("{contents}/odd.txt"), not_base64)
        .get(&format!("{contents}/plain.txt"), no_reference)
        .get(&format!("{contents}/strange"), json!({"type": "file"}))
        .answer("GET", &format!("{contents}/secret.md"), refusal(403, "Forbidden"))
        .answer("GET", &format!("{contents}/slow.md"), refusal(500, "Server Error"));
    let mut harness = Harness::new(fixture, READ);
    let mut kind_of = |path: &str| harness.error("github.file", json!([ALPHA, path]));

    let directory = kind_of("docs");
    assert_eq!(directory.kind, "github.not_a_file");
    assert_eq!(directory.detail["type"], "directory");
    assert_eq!(kind_of("src").kind, "github.not_a_file");
    let link = kind_of("link");
    assert_eq!(
        (link.kind.as_str(), &link.detail["type"]),
        ("github.not_a_file", &json!("symlink"))
    );
    assert_eq!(kind_of("vendor/lib").kind, "github.not_a_file");
    // Bytes that are not UTF-8 are not text.
    assert_eq!(kind_of("logo.png").kind, "github.not_text");
    // A file GitHub does not send as content is not an empty file.
    let large = kind_of("big.bin");
    assert_eq!(large.kind, "github.too_large");
    assert_eq!(large.detail["size"], 2_500_000);
    // Neither is content that is shorter than the file, or not base64.
    assert_eq!(kind_of("cut.txt").kind, "github.error");
    assert_eq!(kind_of("odd.txt").kind, "github.error");
    assert_eq!(kind_of("strange").kind, "github.error");
    // Only "not there" is no value; a refusal and a failure are errors.
    assert_eq!(kind_of("secret.md").kind, "github.forbidden");
    let slow = kind_of("slow.md");
    assert_eq!(
        (slow.kind.as_str(), slow.retryable),
        ("github.unavailable", true)
    );

    // Where GitHub does not say what it read, the record does not either.
    assert_eq!(
        harness
            .call("github.file", json!([ALPHA, "plain.txt"]))
            .unwrap(),
        json!({
            "path": "plain.txt",
            "text": "text",
            "sha": "7777777777777777777777777777777777777777",
            "ref": null,
        })
    );
    assert!(harness.log.unused().is_empty());
    assert!(harness.log.unscripted().is_empty());
}

#[test]
fn a_path_or_reference_that_is_not_one_is_refused_without_a_request() {
    let mut harness = Harness::new(Fixture::new(), ANYTHING);
    for path in [
        json!(""),
        json!("/README.md"),
        json!("../README.md"),
        json!("docs/../../other-repository/README.md"),
        json!("docs/./guide.md"),
        json!("docs//guide.md"),
        json!("docs/"),
        json!("."),
        json!(".."),
        json!(7),
        json!(null),
        json!(["README.md"]),
        // Short enough as text, too long once every character is escaped.
        json!("\u{e9}".repeat(2_000)),
        json!("a".repeat(5_000)),
    ] {
        let error = harness.error("github.file", json!([ALPHA, path]));
        assert_eq!(error.kind, "host.bad_argument", "{error}");
    }
    for reference in [
        json!(""),
        json!("main\nx"),
        json!(7),
        json!({"ref": "main"}),
    ] {
        let error = harness.error("github.file", json!([ALPHA, "README.md", reference]));
        assert_eq!(error.kind, "host.bad_argument", "{reference}: {error}");
    }
    assert!(harness.log.sent().is_empty());
}

// ----- statuses -----------------------------------------------------------

#[test]
fn a_status_becomes_the_error_it_means() {
    let path = "/repos/example-org/alpha";
    let limited = |status: u16, headers: &[(&str, &str)], message: &str| {
        headers
            .iter()
            .fold(refusal(status, message), |response, (name, value)| {
                response.with_header(name, value)
            })
    };
    // (the answer, the kind, whether a retry may help)
    let cases: Vec<(Response, &str, bool)> = vec![
        (refusal(404, "Not Found"), "github.not_found", false),
        (refusal(401, "Bad credentials"), "github.forbidden", false),
        (
            // A refusal carries the limit headers too; they do not make it a limit.
            limited(
                403,
                &[
                    ("X-RateLimit-Remaining", "4321"),
                    ("X-RateLimit-Reset", "1796004300"),
                ],
                "Resource not accessible by personal access token",
            ),
            "github.forbidden",
            false,
        ),
        (
            limited(
                403,
                &[
                    ("X-RateLimit-Remaining", "0"),
                    ("X-RateLimit-Reset", "1796004300"),
                ],
                "API rate limit exceeded",
            ),
            "github.rate_limited",
            true,
        ),
        (
            limited(
                403,
                &[("Retry-After", "60")],
                "You have exceeded a secondary rate limit",
            ),
            "github.rate_limited",
            true,
        ),
        (
            limited(429, &[("retry-after", "7")], "Too Many Requests"),
            "github.rate_limited",
            true,
        ),
        (
            refusal(429, "Too Many Requests"),
            "github.rate_limited",
            true,
        ),
        (
            // A secondary limit that says so only in words.
            refusal(
                403,
                "You have exceeded a secondary rate limit. Please wait.",
            ),
            "github.rate_limited",
            true,
        ),
        (refusal(500, "Server Error"), "github.unavailable", true),
        (refusal(502, "Bad Gateway"), "github.unavailable", true),
        (
            refusal(503, "Service Unavailable"),
            "github.unavailable",
            true,
        ),
        (
            refusal(409, "Git Repository is empty."),
            "github.error",
            false,
        ),
        (refusal(410, "Gone"), "github.error", false),
        (refusal(422, "Unprocessable"), "github.error", false),
        (refusal(301, "Moved Permanently"), "github.error", false),
        (
            // Success of another kind is not the document that was asked for.
            Response::json(202, &json!({})),
            "github.error",
            false,
        ),
        (
            Response {
                status: 200,
                headers: Vec::new(),
                body: b"<html>".to_vec(),
            },
            "github.error",
            false,
        ),
    ];
    for (response, kind, retryable) in cases {
        let status = response.status;
        let mut harness = Harness::new(Fixture::new().answer("GET", path, response), READ);
        let error = harness.error("github.repo", json!([ALPHA]));
        assert_eq!(error.kind, kind, "{status}: {error}");
        assert_eq!(error.retryable, retryable, "{status}");
        assert_eq!(error.detail["status"], status, "{error}");
        assert_eq!(harness.sent(), [format!("GET {path}")]);
    }

    // What a limit says about when to come back is passed on.
    let primary = limited(
        403,
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1796004300"),
        ],
        "API rate limit exceeded",
    );
    let mut harness = Harness::new(Fixture::new().answer("GET", path, primary), READ);
    let error = harness.error("github.repo", json!([ALPHA]));
    assert_eq!(error.detail["rate_limit_reset"], 1_796_004_300u64);
    assert!(error.detail.get("retry_after_seconds").is_none());
    // What GitHub says about a limit can name who asks; it is not passed on.
    assert!(
        !error.message.contains("API rate limit exceeded"),
        "{error}"
    );
    let secondary = limited(403, &[("Retry-After", "60")], "Slow down");
    let mut harness = Harness::new(Fixture::new().answer("GET", path, secondary), READ);
    let error = harness.error("github.repo", json!([ALPHA]));
    assert_eq!(error.detail["retry_after_seconds"], 60);

    // No answer at all.
    for failure in [
        TransportError::Unavailable("gh is not installed".to_string()),
        TransportError::NoResponse("the line dropped".to_string()),
    ] {
        let mut harness = Harness::new(Fixture::new().fail("GET", path, failure), READ);
        let error = harness.error("github.repo", json!([ALPHA]));
        assert_eq!(error.kind, "github.unavailable");
        assert!(error.retryable);
    }
}

// ----- capabilities -------------------------------------------------------

fn every_read(repository: &str, owner: &str) -> Vec<(&'static str, Json)> {
    vec![
        ("github.repos", json!([owner])),
        ("github.repo", json!([repository])),
        ("github.issues", json!([repository])),
        ("github.issue", json!([repository, 1])),
        ("github.pulls", json!([repository])),
        ("github.pull", json!([repository, 1])),
        ("github.branches", json!([repository])),
        ("github.runs", json!([repository])),
        ("github.releases", json!([repository])),
        ("github.milestones", json!([repository])),
        ("github.projects", json!([owner])),
        ("github.file", json!([repository, "README.md"])),
    ]
}

fn every_write(repository: &str) -> Vec<(&'static str, Json)> {
    vec![
        (
            "github.issue_create",
            json!([repository, {"key": "k-create", "title": "t"}]),
        ),
        (
            "github.issue_update",
            json!([repository, 1, {"key": "k-update", "title": "t"}]),
        ),
        (
            "github.issue_comment",
            json!([repository, 1, {"key": "k-comment", "body": "b"}]),
        ),
        (
            "github.pull_create",
            json!([repository, {"key": "k-pull", "title": "t", "head": "feature", "base": "main"}]),
        ),
        (
            "github.pull_update",
            json!([repository, 1, {"key": "k-pull-update", "title": "t"}]),
        ),
    ]
}

#[test]
fn nothing_is_sent_without_the_capability() {
    // No capability at all.
    let mut harness = Harness::new(Fixture::new(), &[]);
    for (function, args) in every_read(ALPHA, "example-org")
        .into_iter()
        .chain(every_write(ALPHA))
    {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
        assert_eq!(error.detail["missing"], "request", "{function}");
    }
    assert!(harness.log.sent().is_empty());

    // A capability for one repository covers that repository only, and not a
    // listing of its owner's repositories or projects.
    let mut harness = Harness::new(Fixture::new(), &["github.read:example-org/alpha"]);
    for (function, args) in every_read(BETA, "example-org")
        .into_iter()
        .chain(every_read("other-org/alpha", "other-org"))
        .chain(every_read("example-org/alpha-private", "example-org"))
    {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
    }
    let error = harness.error("github.repos", json!(["example-org"]));
    assert_eq!(error.detail["capability"], "github.read:example-org/*");
    // Reading is not writing.
    for (function, args) in every_write(ALPHA) {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
    }
    assert!(harness.log.sent().is_empty());

    // A capability for an owner covers the owner's repositories, not
    // another owner's.
    let mut harness = Harness::new(Fixture::new(), READ);
    for (function, args) in every_read("other-org/alpha", "other-org") {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
    }
    assert!(harness.log.sent().is_empty());

    // Requested and not granted: denied, and the error says which side.
    let fixture = Fixture::new();
    let log = fixture.log();
    let mut harness = Harness::new(fixture, ALL);
    harness.authority.granted = Capabilities::parse(&["github.read:example-org/alpha"]);
    let error = harness.error("github.repo", json!([BETA]));
    assert_eq!(
        (error.kind.as_str(), &error.detail["missing"]),
        ("capability.denied", &json!("grant"))
    );
    let error = harness.error(
        "github.issue_create",
        json!([ALPHA, {"key": "k", "title": "t"}]),
    );
    assert_eq!(error.detail["missing"], "grant");
    assert!(log.sent().is_empty());
}

#[test]
fn with_the_capability_the_request_is_sent() {
    let fixture = Fixture::new()
        .get(
            "/users/example-org",
            json!({"login": "example-org", "type": "Organization"}),
        )
        .get(
            "/orgs/example-org/repos?type=all&sort=full_name&direction=asc&per_page=100",
            json!([]),
        )
        .get(
            "/repos/example-org/alpha",
            raw_repository("example-org", "alpha", "public"),
        );
    let mut harness = Harness::new(fixture, READ);
    // A listing with nothing in it is an empty list, not a failure.
    assert_eq!(
        harness
            .call("github.repos", json!(["example-org"]))
            .unwrap(),
        json!([])
    );
    harness.call("github.repo", json!([ALPHA])).unwrap();
    assert_eq!(harness.sent().len(), 3);
}

#[test]
fn the_capability_for_issues_does_not_write_pull_requests_and_the_other_way_round() {
    let mut harness = Harness::new(Fixture::new(), &["github.issues:example-org/alpha"]);
    for (function, args) in every_write(ALPHA)
        .into_iter()
        .filter(|(function, _)| function.starts_with("github.pull"))
    {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
        assert_eq!(error.detail["capability"], "github.pulls:example-org/alpha");
    }
    // Nor does it write Issues elsewhere.
    for (function, args) in every_write(BETA) {
        assert_eq!(harness.error(function, args).kind, "capability.denied");
    }
    assert!(harness.log.sent().is_empty());

    let mut harness = Harness::new(Fixture::new(), &["github.pulls:example-org/alpha"]);
    for (function, args) in every_write(ALPHA)
        .into_iter()
        .filter(|(function, _)| function.starts_with("github.issue"))
    {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}: {error}");
        assert_eq!(
            error.detail["capability"],
            "github.issues:example-org/alpha"
        );
    }
    assert!(harness.log.sent().is_empty());
    // A denied write leaves nothing in the ledger.
    assert_eq!(
        harness.call("effects.get", json!(["k-create"])).unwrap(),
        Json::Null
    );
}

#[test]
fn the_issues_api_is_not_a_way_to_write_a_pull_request() {
    // GitHub changes and comments on a pull request through the Issues API
    // as readily as on an Issue. The capability for Issues is not one for
    // pull requests, so the host looks first.
    let mut as_pull = raw_issue(6, "a pull request");
    as_pull["pull_request"] =
        json!({"url": format!("https://api.github.com/repos/{ALPHA}/pulls/6")});
    let fixture = Fixture::new()
        .get(&format!("{ISSUES}/6"), as_pull.clone())
        .get(&format!("{ISSUES}/6"), as_pull);
    let mut harness = Harness::new(fixture, &["github.issues:example-org/alpha"]);
    for (function, options) in [
        (
            "github.issue_update",
            json!({"key": "k-update", "state": "closed"}),
        ),
        (
            "github.issue_comment",
            json!({"key": "k-comment", "body": "A comment."}),
        ),
    ] {
        let error = harness.error(function, json!([ALPHA, 6, options]));
        assert_eq!(error.kind, "github.not_found", "{function}: {error}");
        assert_eq!(error.detail["pull_request"], true);
    }
    // Two looks, no write, nothing recorded.
    assert_eq!(
        harness.sent(),
        [format!("GET {ISSUES}/6"), format!("GET {ISSUES}/6")]
    );
    for key in ["k-update", "k-comment"] {
        assert_eq!(
            harness.call("effects.get", json!([key])).unwrap(),
            Json::Null
        );
    }
}

#[test]
fn a_repository_that_is_not_named_as_one_is_refused_without_a_request() {
    let mut harness = Harness::new(Fixture::new(), ANYTHING);
    for repository in [
        json!("../x"),
        json!("a/b/c"),
        json!("a b/c"),
        json!("a/b c"),
        json!("a/b?x=1"),
        json!("a/b#fragment"),
        json!("a/.."),
        json!("a/."),
        json!("../.."),
        json!("a"),
        json!(""),
        json!("/"),
        json!("a/"),
        json!("/b"),
        json!("/a/b"),
        json!("a/b/"),
        json!("a//b"),
        json!("-a/b"),
        json!("a.b/c"),
        json!("a/b%2Fc"),
        json!("a\\b/c"),
        json!("a/b\n"),
        json!("{owner}/{repo}"),
        // No repository is named so, and GitHub would take it for another.
        json!("example-org/alpha.git"),
        json!("example-org/alpha.GIT"),
        json!("a/\u{e9}"),
        json!(format!("{}/b", "a".repeat(40))),
        json!(format!("a/{}", "b".repeat(101))),
        json!(12),
        json!(null),
        json!(["a", "b"]),
        json!({"owner": "a", "name": "b"}),
    ] {
        for (function, args) in every_read("placeholder/name", "placeholder")
            .into_iter()
            .chain(every_write("placeholder/name"))
            .filter(|(function, _)| !matches!(*function, "github.repos" | "github.projects"))
        {
            let mut args = args;
            args[0] = repository.clone();
            let error = harness.error(function, args);
            assert_eq!(
                error.kind, "host.bad_argument",
                "{function}({repository}): {error}"
            );
        }
    }
    for owner in [
        json!("example-org/alpha"),
        json!("../x"),
        json!("a b"),
        json!("a?b"),
        json!("a#b"),
        json!("a.b"),
        json!("*"),
        json!(""),
        json!(7),
        json!(null),
    ] {
        for function in ["github.repos", "github.projects"] {
            let error = harness.error(function, json!([owner]));
            assert_eq!(
                error.kind, "host.bad_argument",
                "{function}({owner}): {error}"
            );
        }
    }
    assert!(harness.log.sent().is_empty());
}

// ----- writes -------------------------------------------------------------

fn created(number: i64) -> Response {
    Response::json(
        201,
        &json!({
            "id": 9000 + number,
            "number": number,
            "title": "A title",
            "state": "open",
            "url": format!("https://api.github.com/repos/{ALPHA}/issues/{number}"),
            "html_url": format!("https://github.com/{ALPHA}/issues/{number}"),
            "created_at": "2026-11-30T02:04:05Z",
            "updated_at": "2026-11-30T02:04:05Z",
            "user": {"login": "example-host"},
        }),
    )
}

fn created_result(key: &str, number: i64, replayed: bool) -> Json {
    json!({
        "key": key,
        "number": number,
        "url": format!("https://github.com/{ALPHA}/issues/{number}"),
        "updated_at": "2026-11-30T02:04:05Z",
        "replayed": replayed,
    })
}

fn create(key: &str) -> Json {
    json!([ALPHA, {"key": key, "title": "A title", "body": "Text.", "labels": ["triage", "bug"]}])
}

#[test]
fn a_write_is_confirmed_and_returns_what_it_made() {
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::new(fixture, ALL);
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, false)
    );
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);
    // The body is what was asked for; the key is the host's own business.
    assert_eq!(
        harness.log.requests()[0].body,
        Some(json!({"title": "A title", "body": "Text.", "labels": ["bug", "triage"]}))
    );
    assert_eq!(
        harness.call("effects.get", json!(["k1"])).unwrap(),
        json!({
            "key": "k1",
            "kind": "github.issue_create",
            "target": ALPHA,
            "state": "confirmed",
            "result": {
                "key": "k1",
                "number": 7,
                "url": format!("https://github.com/{ALPHA}/issues/7"),
                "updated_at": "2026-11-30T02:04:05Z",
            },
            "attempts": 1,
            "detail": null,
        })
    );
    assert_eq!(
        harness.call("effects.get", json!(["another"])).unwrap(),
        Json::Null
    );
}

#[test]
fn the_same_key_and_content_again_is_a_replay_and_sends_nothing() {
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::new(fixture, ALL);
    harness.call("github.issue_create", create("k1")).unwrap();
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, true)
    );
    // The order of fields and of labels, and a label said twice, say nothing.
    assert_eq!(
        harness
            .call(
                "github.issue_create",
                json!([ALPHA, {"labels": ["bug", "triage", "bug"], "body": "Text.", "title": "A title", "key": "k1"}])
            )
            .unwrap(),
        created_result("k1", 7, true)
    );
    // Exactly one write reached GitHub.
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);
    assert_eq!(
        harness.call("effects.get", json!(["k1"])).unwrap()["attempts"],
        1
    );
}

#[test]
fn a_key_used_for_another_write_is_refused_and_sends_nothing() {
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::new(fixture, ALL);
    harness.call("github.issue_create", create("k1")).unwrap();
    let others = [
        // Other content.
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k1", "title": "Another title", "body": "Text.", "labels": ["triage", "bug"]}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k1", "title": "A title", "body": "Text."}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k1", "title": "A title", "body": "", "labels": ["triage", "bug"]}]),
        ),
        // Another repository, another kind of write.
        (
            "github.issue_create",
            json!([BETA, {"key": "k1", "title": "A title", "body": "Text.", "labels": ["triage", "bug"]}]),
        ),
        (
            "github.issue_comment",
            json!([ALPHA, 7, {"key": "k1", "body": "Text."}]),
        ),
        (
            "github.pull_create",
            json!([ALPHA, {"key": "k1", "title": "A title", "head": "feature", "base": "main"}]),
        ),
    ];
    for (function, args) in others {
        let error = harness.error(function, args);
        assert_eq!(error.kind, "effect.key_reused", "{function}: {error}");
        assert_eq!(error.detail["key"], "k1");
        assert_eq!(error.detail["kind"], "github.issue_create");
        assert_eq!(error.detail["target"], ALPHA);
    }
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);
    // The record of the first write is untouched.
    assert_eq!(
        harness.call("effects.get", json!(["k1"])).unwrap()["state"],
        "confirmed"
    );
}

#[test]
fn a_write_without_an_answer_is_unknown_and_is_not_sent_again() {
    let fixture = Fixture::new().fail(
        "POST",
        ISSUES,
        TransportError::NoResponse("the line dropped".to_string()),
    );
    let mut harness = Harness::new(fixture, ALL);
    let error = harness.error("github.issue_create", create("k1"));
    assert_eq!(error.kind, "effect.unknown_outcome");
    assert!(!error.retryable);
    assert_eq!(error.detail["key"], "k1");
    assert_eq!(error.detail["kind"], "github.issue_create");
    assert_eq!(error.detail["target"], ALPHA);
    let record = harness.call("effects.get", json!(["k1"])).unwrap();
    assert_eq!(record["state"], "unknown");
    assert_eq!(record["result"], Json::Null);
    assert!(
        record["detail"]
            .as_str()
            .unwrap()
            .contains("the line dropped"),
        "{record}"
    );

    // The same call again is refused, and the refusal sends nothing: the
    // first request may have made the Issue.
    for _ in 0..3 {
        let again = harness.error("github.issue_create", create("k1"));
        assert_eq!(again.kind, "effect.unknown_outcome");
        assert_eq!(again.detail["state"], "unknown");
    }
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);
}

#[test]
fn settling_an_unknown_write_as_confirmed_makes_the_call_a_replay() {
    let fixture = Fixture::new().fail(
        "POST",
        ISSUES,
        TransportError::NoResponse("the line dropped".to_string()),
    );
    let mut harness = Harness::new(fixture, ALL);
    harness.error("github.issue_create", create("k1"));
    // The program looked and found the Issue; it says so.
    let settled = harness
        .call(
            "effects.settle",
            json!(["k1", {"state": "confirmed", "result": {
                "number": 9,
                "url": format!("https://github.com/{ALPHA}/issues/9"),
                "updated_at": "2026-11-30T03:00:00Z",
                // The rest of what a readback returns is not kept.
                "title": "A title",
                "state": "open",
            }}]),
        )
        .unwrap();
    assert_eq!(
        settled,
        json!({
            "key": "k1",
            "kind": "github.issue_create",
            "target": ALPHA,
            "state": "confirmed",
            "result": {
                "key": "k1",
                "number": 9,
                "url": format!("https://github.com/{ALPHA}/issues/9"),
                "updated_at": "2026-11-30T03:00:00Z",
            },
            "attempts": 1,
            "detail": "settled as confirmed by the program",
        })
    );
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        json!({
            "key": "k1",
            "number": 9,
            "url": format!("https://github.com/{ALPHA}/issues/9"),
            "updated_at": "2026-11-30T03:00:00Z",
            "replayed": true,
        })
    );
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);
    // What is settled stays settled.
    let error = harness.error("effects.settle", json!(["k1", {"state": "failed"}]));
    assert_eq!(error.kind, "effect.not_unsettled");
    assert_eq!(error.detail["state"], "confirmed");
}

#[test]
fn settling_an_unknown_write_as_failed_lets_it_be_sent_again() {
    let fixture = Fixture::new()
        .fail(
            "POST",
            ISSUES,
            TransportError::NoResponse("the line dropped".to_string()),
        )
        .answer("POST", ISSUES, created(8));
    let mut harness = Harness::new(fixture, ALL);
    harness.error("github.issue_create", create("k1"));
    // The program looked and found nothing.
    let settled = harness
        .call("effects.settle", json!(["k1", {"state": "failed"}]))
        .unwrap();
    assert_eq!(settled["state"], "failed");
    assert_eq!(settled["result"], Json::Null);
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 8, false)
    );
    assert_eq!(
        harness.sent(),
        [format!("POST {ISSUES}"), format!("POST {ISSUES}")]
    );
    let record = harness.call("effects.get", json!(["k1"])).unwrap();
    assert_eq!(
        (&record["state"], &record["attempts"]),
        (&json!("confirmed"), &json!(2))
    );
}

#[test]
fn an_answer_that_does_not_settle_a_write_leaves_it_unknown() {
    let unsettling: Vec<(&str, Response)> = vec![
        ("a server error", refusal(500, "Server Error")),
        ("a gateway error", refusal(502, "Bad Gateway")),
        ("a timeout at the gateway", refusal(504, "Gateway Timeout")),
        ("a redirect", refusal(307, "Temporary Redirect")),
        (
            "a status the host does not know as a refusal",
            refusal(418, "Teapot"),
        ),
        ("a request timeout", refusal(408, "Request Timeout")),
        (
            "success with an answer that is not JSON",
            Response {
                status: 201,
                headers: Vec::new(),
                body: b"<html>".to_vec(),
            },
        ),
        (
            "success with an answer that is cut short",
            Response {
                status: 201,
                headers: Vec::new(),
                body: b"{\"number\": 7, \"html_ur".to_vec(),
            },
        ),
        (
            "success with an answer that names no Issue",
            Response::json(201, &json!({"message": "ok"})),
        ),
        (
            "success with an answer without an address",
            Response::json(201, &json!({"number": 7})),
        ),
        (
            "success with nothing in it",
            Response {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            },
        ),
    ];
    for (what, response) in unsettling {
        let status = response.status;
        let fixture = Fixture::new().answer("POST", ISSUES, response);
        let mut harness = Harness::new(fixture, ALL);
        let error = harness.error("github.issue_create", create("k1"));
        assert_eq!(error.kind, "effect.unknown_outcome", "{what}: {error}");
        let record = harness.call("effects.get", json!(["k1"])).unwrap();
        assert_eq!(record["state"], "unknown", "{what}");
        assert!(
            record["detail"]
                .as_str()
                .unwrap()
                .contains(&status.to_string()),
            "{what}: {record}"
        );
        // And it is not sent again.
        let again = harness.error("github.issue_create", create("k1"));
        assert_eq!(again.kind, "effect.unknown_outcome", "{what}");
        assert_eq!(harness.sent(), [format!("POST {ISSUES}")], "{what}");
    }
}

#[test]
fn a_write_github_refuses_has_failed_and_may_be_sent_again() {
    let refusals: Vec<(Response, &str, bool)> = vec![
        (
            Response::json(
                422,
                &json!({
                    "message": "Validation Failed",
                    "errors": [{"resource": "Issue", "field": "title", "code": "missing_field"}],
                }),
            ),
            "github.error",
            false,
        ),
        (refusal(400, "Problems parsing JSON"), "github.error", false),
        (refusal(401, "Bad credentials"), "github.forbidden", false),
        (
            refusal(403, "Resource not accessible"),
            "github.forbidden",
            false,
        ),
        (refusal(404, "Not Found"), "github.not_found", false),
        (refusal(409, "Conflict"), "github.error", false),
        (
            refusal(410, "Issues are disabled for this repo"),
            "github.error",
            false,
        ),
        (
            refusal(403, "You have exceeded a secondary rate limit")
                .with_header("Retry-After", "30"),
            "github.rate_limited",
            true,
        ),
        (
            refusal(429, "Too Many Requests"),
            "github.rate_limited",
            true,
        ),
    ];
    for (response, kind, retryable) in refusals {
        let status = response.status;
        let fixture =
            Fixture::new()
                .answer("POST", ISSUES, response)
                .answer("POST", ISSUES, created(8));
        let mut harness = Harness::new(fixture, ALL);
        let error = harness.error("github.issue_create", create("k1"));
        assert_eq!(error.kind, kind, "{status}: {error}");
        assert_eq!(error.retryable, retryable, "{status}");
        assert_eq!(error.detail["status"], status);
        if status == 422 {
            assert_eq!(error.detail["errors"][0]["code"], "missing_field");
        }
        let record = harness.call("effects.get", json!(["k1"])).unwrap();
        assert_eq!(record["state"], "failed", "{status}");
        assert_eq!(record["attempts"], 1);
        // GitHub said no: the write did not happen and may be tried again.
        assert_eq!(
            harness.call("github.issue_create", create("k1")).unwrap(),
            created_result("k1", 8, false),
            "{status}"
        );
        let record = harness.call("effects.get", json!(["k1"])).unwrap();
        assert_eq!(
            (&record["state"], &record["attempts"]),
            (&json!("confirmed"), &json!(2))
        );
        assert_eq!(harness.sent().len(), 2);
        // A failed write cannot be settled: there is nothing open about it.
        let fixture = Fixture::new().answer("POST", ISSUES, refusal(404, "Not Found"));
        let mut harness = Harness::new(fixture, ALL);
        harness.error("github.issue_create", create("k2"));
        let error = harness.error("effects.settle", json!(["k2", {"state": "failed"}]));
        assert_eq!(error.kind, "effect.not_unsettled");
    }
}

#[test]
fn a_write_that_was_provably_not_sent_has_failed() {
    let fixture = Fixture::new()
        .fail(
            "POST",
            ISSUES,
            TransportError::Unavailable("gh could not be started".to_string()),
        )
        .answer("POST", ISSUES, created(8));
    let mut harness = Harness::new(fixture, ALL);
    let error = harness.error("github.issue_create", create("k1"));
    assert_eq!(error.kind, "github.unavailable");
    assert!(error.retryable);
    let record = harness.call("effects.get", json!(["k1"])).unwrap();
    assert_eq!(record["state"], "failed");
    assert!(
        record["detail"].as_str().unwrap().starts_with("not sent"),
        "{record}"
    );
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 8, false)
    );
}

#[test]
fn a_write_a_crashed_run_left_as_intended_is_unknown() {
    // What a run leaves when it ends between recording its intention and
    // learning the outcome.
    let content = json!({"title": "A title", "body": "Text.", "labels": ["bug", "triage"]});
    let left = EffectRecord {
        scope: SCOPE.to_string(),
        key: "k1".to_string(),
        kind: "github.issue_create".to_string(),
        target: ALPHA.to_string(),
        request_hash: write::request_hash(
            "github.issue_create",
            ALPHA,
            content.as_object().unwrap(),
        ),
        state: EffectState::Intended,
        result: None,
        attempts: 1,
        detail: None,
    };
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::with_ledger(
        fixture,
        ALL,
        Box::new(MemoryLedger::with_records(vec![left])),
    );
    let error = harness.error("github.issue_create", create("k1"));
    assert_eq!(error.kind, "effect.unknown_outcome");
    assert_eq!(error.detail["state"], "intended");
    assert_eq!(error.detail["target"], ALPHA);
    assert_eq!(error.detail["kind"], "github.issue_create");
    // Another write under the key is refused as another write.
    let other = harness.error(
        "github.issue_create",
        json!([ALPHA, {"key": "k1", "title": "Another title"}]),
    );
    assert_eq!(other.kind, "effect.key_reused");
    assert!(harness.log.sent().is_empty());

    // It is settled like any write whose outcome is not known.
    harness
        .call(
            "effects.settle",
            json!(["k1", {"state": "confirmed", "result": {"number": 7, "url": format!("https://github.com/{ALPHA}/issues/7")}}]),
        )
        .unwrap();
    let replay = harness.call("github.issue_create", create("k1")).unwrap();
    assert_eq!(replay["number"], 7);
    assert_eq!(replay["replayed"], true);
    // A readback need not know when the object was last changed.
    assert_eq!(replay["updated_at"], Json::Null);
    assert!(harness.log.sent().is_empty());
}

#[test]
fn a_run_sends_a_limited_number_of_writes_to_one_repository() {
    let beta_issues = "/repos/example-org/beta/issues";
    let mut fixture = Fixture::new();
    for number in 1..=7 {
        fixture = fixture.answer("POST", ISSUES, created(number));
    }
    fixture = fixture.answer(
        "POST",
        beta_issues,
        Response::json(
            201,
            &json!({"number": 1, "url": "https://api.github.com/repos/example-org/beta/issues/1", "html_url": "https://github.com/example-org/beta/issues/1", "updated_at": "2026-11-30T02:04:05Z"}),
        ),
    );
    // For the run after this one, which makes sure of the repository anew.
    fixture = fixture.get(
        "/repos/example-org/alpha",
        raw_repository("example-org", "alpha", "public"),
    );
    let mut harness = Harness::new(fixture, ANYTHING);
    for number in 1..=5 {
        harness
            .call("github.issue_create", create(&format!("k{number}")))
            .unwrap();
        // Replays in between send nothing and cost nothing: the fifth write
        // is still allowed after ten of them.
        for replayed in 1..=number.min(4) {
            assert_eq!(
                harness
                    .call("github.issue_create", create(&format!("k{replayed}")))
                    .unwrap(),
                created_result(&format!("k{replayed}"), replayed, true)
            );
        }
    }
    assert_eq!(harness.sent().len(), 5);
    // The sixth is refused before anything is recorded or sent.
    let error = harness.error("github.issue_create", create("k6"));
    assert_eq!(error.kind, "effect.budget_exceeded");
    assert_eq!(error.detail["repository"], ALPHA);
    assert_eq!(error.detail["limit"], 5);
    assert_eq!(
        harness.call("effects.get", json!(["k6"])).unwrap(),
        Json::Null
    );
    // Spelling the repository otherwise does not make it another one.
    let error = harness.error(
        "github.issue_create",
        json!(["Example-Org/ALPHA", {"key": "k7", "title": "A title"}]),
    );
    assert_eq!(error.kind, "effect.budget_exceeded");
    assert_eq!(harness.sent().len(), 5);

    // A replay sends nothing and so costs nothing.
    assert_eq!(
        harness.call("github.issue_create", create("k3")).unwrap(),
        created_result("k3", 3, true)
    );
    // Another repository has a budget of its own.
    harness
        .call(
            "github.issue_create",
            json!([BETA, {"key": "beta-1", "title": "A title"}]),
        )
        .unwrap();
    assert_eq!(harness.sent().len(), 6);
    assert_eq!(harness.sent()[5], format!("POST {beta_issues}"));

    // The budget is of a run: the next run starts again, and like every run
    // it first makes sure of the repository it writes to.
    harness.github.finish();
    harness.call("github.issue_create", create("k6")).unwrap();
    assert_eq!(
        harness.sent()[6..],
        [
            "GET /repos/example-org/alpha".to_string(),
            format!("POST {ISSUES}")
        ]
    );
}

#[test]
fn every_write_that_was_sent_counts_and_one_that_was_not_does_not() {
    let fixture = Fixture::new()
        .fail(
            "POST",
            ISSUES,
            TransportError::Unavailable("not started".to_string()),
        )
        .answer("POST", ISSUES, refusal(422, "Validation Failed"))
        .fail(
            "POST",
            ISSUES,
            TransportError::NoResponse("lost".to_string()),
        )
        .answer("POST", ISSUES, created(4));
    // The limit is the host's to set.
    let mut harness = Harness::new(fixture, ALL).limit(2);
    // Not sent: does not count.
    assert_eq!(
        harness.error("github.issue_create", create("k1")).kind,
        "github.unavailable"
    );
    // Sent and refused: counts.
    assert_eq!(
        harness.error("github.issue_create", create("k2")).kind,
        "github.error"
    );
    // Sent and lost: counts.
    assert_eq!(
        harness.error("github.issue_create", create("k3")).kind,
        "effect.unknown_outcome"
    );
    // Two were sent; that is all this run may send here.
    assert_eq!(
        harness.error("github.issue_create", create("k4")).kind,
        "effect.budget_exceeded"
    );
    assert_eq!(harness.sent().len(), 3);
    assert_eq!(harness.log.unused(), [format!("POST {ISSUES}")]);
}

#[test]
fn an_update_is_conditional_on_the_object_not_having_changed() {
    let issue = format!("{ISSUES}/4");
    let updated = |number: i64, page: &str, api: &str| {
        Response::json(
            200,
            &json!({
                "number": number,
                "url": format!("https://api.github.com/repos/{ALPHA}/{api}/{number}"),
                "html_url": format!("https://github.com/{ALPHA}/{page}/{number}"),
                "updated_at": "2026-11-30T02:04:05Z",
                "state": "closed",
            }),
        )
    };
    let fixture = Fixture::new()
        .get(&issue, raw_issue(4, "four"))
        .get(&issue, raw_issue(4, "four"))
        .answer("PATCH", &issue, updated(4, "issues", "issues"));
    let mut harness = Harness::new(fixture, ALL);

    // The Issue was changed since the program read it: nothing is written.
    let stale = json!([ALPHA, 4, {"key": "close-4", "state": "closed", "expect_updated_at": "2026-11-01T00:00:00Z"}]);
    let error = harness.error("github.issue_update", stale);
    assert_eq!(error.kind, "github.conflict");
    assert_eq!(error.detail["expected"], "2026-11-01T00:00:00Z");
    assert_eq!(error.detail["actual"], "2026-11-02T11:00:00Z");
    // The read was sent; no write was, and none is recorded.
    assert_eq!(harness.sent(), [format!("GET {issue}")]);
    assert_eq!(
        harness.call("effects.get", json!(["close-4"])).unwrap(),
        Json::Null
    );

    // With the time the Issue has, the write happens.
    let current = json!([ALPHA, 4, {"key": "close-4", "state": "closed", "expect_updated_at": "2026-11-02T11:00:00Z"}]);
    assert_eq!(
        harness.call("github.issue_update", current).unwrap(),
        json!({
            "key": "close-4",
            "number": 4,
            "url": format!("https://github.com/{ALPHA}/issues/4"),
            "updated_at": "2026-11-30T02:04:05Z",
            "replayed": false,
        })
    );
    assert_eq!(
        harness.sent(),
        [
            format!("GET {issue}"),
            format!("GET {issue}"),
            format!("PATCH {issue}"),
        ]
    );
    // The expectation is a condition, not content: it is not sent.
    assert_eq!(
        harness.log.requests()[2].body,
        Some(json!({"state": "closed"}))
    );
    // Run again from the start, the program reads the Issue as its own write
    // left it and expects that time. It is the same write: a replay, with no
    // read and no write.
    let rerun = json!([ALPHA, 4, {"key": "close-4", "state": "closed", "expect_updated_at": "2026-11-30T02:04:05Z"}]);
    assert_eq!(
        harness.call("github.issue_update", rerun).unwrap()["replayed"],
        true
    );
    assert_eq!(harness.sent().len(), 3);

    // The same for a pull request, which is read as a pull request.
    let pull = format!("{PULLS}/7");
    let fixture = Fixture::new()
        .get(&pull, raw_pull(7))
        .get(&pull, raw_pull(7))
        .answer("PATCH", &pull, updated(7, "pull", "pulls"));
    let mut harness = Harness::new(fixture, ALL);
    let error = harness.error(
        "github.pull_update",
        json!([ALPHA, 7, {"key": "retitle-7", "title": "Add the parser and its tests", "expect_updated_at": "2026-11-03T10:00:00Z"}]),
    );
    assert_eq!(error.kind, "github.conflict");
    assert_eq!(error.detail["actual"], "2026-11-04T11:00:00Z");
    assert_eq!(harness.writes(), Vec::<String>::new());
    let result = harness
        .call(
            "github.pull_update",
            json!([ALPHA, 7, {"key": "retitle-7", "title": "Add the parser and its tests", "body": "", "expect_updated_at": "2026-11-04T11:00:00Z"}]),
        )
        .unwrap();
    assert_eq!(result["url"], format!("https://github.com/{ALPHA}/pull/7"));
    assert_eq!(
        harness.sent(),
        [
            format!("GET {pull}"),
            format!("GET {pull}"),
            format!("PATCH {pull}"),
        ]
    );
    assert_eq!(
        harness.log.requests()[2].body,
        Some(json!({"title": "Add the parser and its tests", "body": ""}))
    );
}

#[test]
fn a_condition_that_cannot_be_checked_writes_nothing() {
    let issue = format!("{ISSUES}/4");
    let cases: Vec<(Response, &str)> = vec![
        (refusal(404, "Not Found"), "github.not_found"),
        (refusal(503, "Service Unavailable"), "github.unavailable"),
        (Response::json(200, &json!({"number": 4})), "github.error"),
    ];
    for (response, kind) in cases {
        let fixture = Fixture::new().answer("GET", &issue, response);
        let mut harness = Harness::new(fixture, ALL);
        let error = harness.error(
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "title": "t", "expect_updated_at": "2026-11-02T11:00:00Z"}]),
        );
        assert_eq!(error.kind, kind, "{error}");
        assert_eq!(harness.sent(), [format!("GET {issue}")]);
        assert_eq!(
            harness.call("effects.get", json!(["k"])).unwrap(),
            Json::Null
        );
    }
}

#[test]
fn updates_comments_and_pull_requests_go_to_their_own_paths() {
    let issue = format!("{ISSUES}/4");
    let fixture = Fixture::new()
        // An Issue is looked at before it is written to.
        .get(&issue, raw_issue(4, "four"))
        .answer(
            "PATCH",
            &issue,
            Response::json(
                200,
                &json!({"number": 4, "url": format!("https://api.github.com/repos/{ALPHA}/issues/4"), "html_url": format!("https://github.com/{ALPHA}/issues/4"), "updated_at": "2026-11-30T02:04:05Z"}),
            ),
        )
        .get(&issue, raw_issue(4, "four"))
        .answer(
            "POST",
            &format!("{issue}/comments"),
            Response::json(
                201,
                &json!({"id": 811, "url": format!("https://api.github.com/repos/{ALPHA}/issues/comments/811"), "html_url": format!("https://github.com/{ALPHA}/issues/4#issuecomment-811"), "updated_at": "2026-11-30T02:04:06Z", "body": "Done."}),
            ),
        )
        .answer(
            "POST",
            PULLS,
            Response::json(
                201,
                &json!({"number": 12, "url": format!("https://api.github.com/repos/{ALPHA}/pulls/12"), "html_url": format!("https://github.com/{ALPHA}/pull/12"), "updated_at": "2026-11-30T02:04:07Z"}),
            ),
        )
        .answer(
            "PATCH",
            &format!("{PULLS}/12"),
            Response::json(
                200,
                &json!({"number": 12, "url": format!("https://api.github.com/repos/{ALPHA}/pulls/12"), "html_url": format!("https://github.com/{ALPHA}/pull/12"), "updated_at": "2026-11-30T02:04:08Z"}),
            ),
        );
    let mut harness = Harness::new(fixture, ALL);

    let updated = harness
        .call(
            "github.issue_update",
            json!([ALPHA, 4, {"key": "u", "title": "Four, renamed", "body": "New text.", "state": "open"}]),
        )
        .unwrap();
    assert_eq!(
        (&updated["number"], &updated["replayed"]),
        (&json!(4), &json!(false))
    );

    // A comment answers with the Issue's number and the comment's address.
    assert_eq!(
        harness
            .call(
                "github.issue_comment",
                json!([ALPHA, 4, {"key": "c", "body": "Done."}])
            )
            .unwrap(),
        json!({
            "key": "c",
            "number": 4,
            "url": format!("https://github.com/{ALPHA}/issues/4#issuecomment-811"),
            "updated_at": "2026-11-30T02:04:06Z",
            "replayed": false,
        })
    );
    assert_eq!(
        harness.call("effects.get", json!(["c"])).unwrap()["target"],
        format!("{ALPHA}#4")
    );

    let opened = harness
        .call(
            "github.pull_create",
            json!([ALPHA, {"key": "p", "head": "task/parser", "base": "main", "title": "Add the parser"}]),
        )
        .unwrap();
    assert_eq!(opened["number"], 12);
    // Saying that it is not a draft is the same write as not saying it.
    assert_eq!(
        harness
            .call(
                "github.pull_create",
                json!([ALPHA, {"key": "p", "head": "task/parser", "base": "main", "title": "Add the parser", "draft": false}]),
            )
            .unwrap()["replayed"],
        true
    );
    assert_eq!(
        harness
            .error(
                "github.pull_create",
                json!([ALPHA, {"key": "p", "head": "task/parser", "base": "main", "title": "Add the parser", "draft": true}]),
            )
            .kind,
        "effect.key_reused"
    );

    // A pull request is not looked at first: its own API refuses a number
    // that is not one.
    harness
        .call(
            "github.pull_update",
            json!([ALPHA, 12, {"key": "pu", "body": "Now with tests."}]),
        )
        .unwrap();

    assert_eq!(
        harness.sent(),
        [
            format!("GET {issue}"),
            format!("PATCH {issue}"),
            format!("GET {issue}"),
            format!("POST {issue}/comments"),
            format!("POST {PULLS}"),
            format!("PATCH {PULLS}/12"),
        ]
    );
    let bodies: Vec<Json> = harness
        .log
        .requests()
        .into_iter()
        .filter_map(|request| request.body)
        .collect();
    assert_eq!(
        bodies,
        [
            json!({"title": "Four, renamed", "body": "New text.", "state": "open"}),
            json!({"body": "Done."}),
            json!({"title": "Add the parser", "head": "task/parser", "base": "main", "draft": false}),
            json!({"body": "Now with tests."}),
        ]
    );
    assert!(harness.log.unused().is_empty());
}

#[test]
fn an_answer_about_another_object_does_not_confirm_a_write() {
    let issue = format!("{ISSUES}/4");
    let fixture = Fixture::new().get(&issue, raw_issue(4, "four")).answer(
        "PATCH",
        &issue,
        Response::json(
            200,
            &json!({"number": 5, "url": format!("https://api.github.com/repos/{ALPHA}/issues/5"), "html_url": format!("https://github.com/{ALPHA}/issues/5"), "updated_at": "2026-11-30T02:04:05Z"}),
        ),
    );
    let mut harness = Harness::new(fixture, ALL);
    let error = harness.error(
        "github.issue_update",
        json!([ALPHA, 4, {"key": "u", "title": "t"}]),
    );
    assert_eq!(error.kind, "effect.unknown_outcome");
    // Nor can it be settled with a result about another object.
    let error = harness.error(
        "effects.settle",
        json!(["u", {"state": "confirmed", "result": {"number": 5, "url": format!("https://github.com/{ALPHA}/issues/5")}}]),
    );
    assert_eq!(error.kind, "host.bad_argument");
    harness
        .call(
            "effects.settle",
            json!(["u", {"state": "confirmed", "result": {"number": 4, "url": format!("https://github.com/{ALPHA}/issues/4")}}]),
        )
        .unwrap();
}

// ----- renamed and moved --------------------------------------------------

#[test]
fn the_first_request_of_a_run_about_a_repository_makes_sure_of_its_name() {
    let repository = "/repos/example-org/alpha";
    let listing = format!("{ISSUES}?{}", issues_query("open"));
    let branches = "/repos/example-org/alpha/branches?per_page=100";
    let fixture = Fixture::new()
        .get(repository, raw_repository("example-org", "alpha", "public"))
        .get(&listing, json!([raw_issue(1, "one")]))
        .get(branches, json!([]))
        // GitHub spells a name as its owner did; that is the same name.
        .get(repository, raw_repository("Example-Org", "Alpha", "public"))
        .get(branches, json!([]));
    let mut harness = Harness::fresh(fixture, READ);
    harness.call("github.issues", json!([ALPHA])).unwrap();
    // Once in a run: the next request about the repository is sent at once.
    harness.call("github.branches", json!([ALPHA])).unwrap();
    assert_eq!(
        harness.sent(),
        [
            format!("GET {repository}"),
            format!("GET {listing}"),
            format!("GET {branches}"),
        ]
    );
    // The next run makes sure again.
    harness.github.finish();
    harness.call("github.branches", json!([ALPHA])).unwrap();
    assert_eq!(
        harness.sent()[3..],
        [format!("GET {repository}"), format!("GET {branches}")]
    );
    assert!(harness.log.unused().is_empty());

    // Reading the repository is itself that request.
    let fixture = Fixture::new()
        .get(repository, raw_repository("example-org", "alpha", "public"))
        .get(branches, json!([]));
    let mut harness = Harness::fresh(fixture, READ);
    harness.call("github.repo", json!([ALPHA])).unwrap();
    harness.call("github.branches", json!([ALPHA])).unwrap();
    assert_eq!(harness.sent().len(), 2);

    // A write makes sure too, before it records or sends anything.
    let fixture = Fixture::new()
        .get(repository, raw_repository("example-org", "alpha", "public"))
        .answer("POST", ISSUES, created(7));
    let mut harness = Harness::fresh(fixture, ALL);
    harness.call("github.issue_create", create("k1")).unwrap();
    assert_eq!(
        harness.sent(),
        [format!("GET {repository}"), format!("POST {ISSUES}")]
    );
    // A replay sends nothing at all, in a run that has seen nothing either.
    harness.github.finish();
    harness.call("github.issue_create", create("k1")).unwrap();
    assert_eq!(harness.sent().len(), 2);
}

#[test]
fn a_repository_that_was_renamed_or_moved_is_not_followed() {
    // For a name it redirects, what comes back is the repository at its new
    // place: the program that runs the requests follows the redirect and
    // does not say so.
    let repository = "/repos/example-org/alpha";
    // (the name GitHub answers with, the part of it that tells where it went)
    for (now_named, telltale) in [
        ("other-org/alpha", "other-org"),
        ("example-org/omega", "omega"),
    ] {
        let (owner, name) = now_named.split_once('/').unwrap();
        let answer = || raw_repository(owner, name, "private");
        for (function, args) in every_read(ALPHA, "example-org")
            .into_iter()
            .filter(|(function, _)| !matches!(*function, "github.repos" | "github.projects"))
        {
            let mut harness = Harness::fresh(Fixture::new().get(repository, answer()), READ);
            let error = harness.error(function, args);
            assert_eq!(error.kind, "github.moved", "{function}: {error}");
            // Where it went is not passed on: the program may have no
            // capability for that name.
            assert!(!error.to_json().to_string().contains(telltale), "{error}");
            assert_eq!(harness.sent(), [format!("GET {repository}")], "{function}");
        }
        for (function, args) in every_write(ALPHA) {
            let mut harness = Harness::fresh(Fixture::new().get(repository, answer()), ALL);
            let error = harness.error(function, args.clone());
            assert_eq!(error.kind, "github.moved", "{function}: {error}");
            // Nothing was written, and nothing recorded.
            assert_eq!(harness.sent(), [format!("GET {repository}")], "{function}");
            let key = args.as_array().unwrap().last().unwrap()["key"].clone();
            assert_eq!(
                harness.call("effects.get", json!([key])).unwrap(),
                Json::Null,
                "{function}"
            );
        }
    }

    // A repository GitHub does not know, or will not show, is not there for a
    // write either; and an answer that does not say which repository it is
    // about is not taken for the one that was asked for.
    for (answer, kind) in [
        (refusal(404, "Not Found"), "github.not_found"),
        (refusal(403, "Forbidden"), "github.forbidden"),
        (
            Response::json(200, &json!({"name": "alpha"})),
            "github.error",
        ),
    ] {
        let fixture = Fixture::new().answer("GET", repository, answer);
        let mut harness = Harness::fresh(fixture, ALL);
        let error = harness.error("github.issue_create", create("k1"));
        assert_eq!(error.kind, kind, "{error}");
        assert_eq!(harness.sent(), [format!("GET {repository}")]);
        assert_eq!(
            harness.call("effects.get", json!(["k1"])).unwrap(),
            Json::Null
        );
    }
}

#[test]
fn an_issue_that_was_moved_to_another_repository_is_not_followed() {
    // The repository is where it was; the Issue is not. GitHub answers for
    // it from the repository it was moved to.
    let issue = format!("{ISSUES}/4");
    let mut moved = raw_issue(4, "four");
    moved["url"] = json!("https://api.github.com/repos/other-org/private/issues/4");
    moved["html_url"] = json!("https://github.com/other-org/private/issues/4");
    moved["title"] = json!("Something of another repository");
    let mut pull_elsewhere = raw_pull(7);
    pull_elsewhere["url"] = json!("https://api.github.com/repos/other-org/private/pulls/7");
    let fixture = Fixture::new()
        .get(&issue, moved.clone())
        .get(&issue, moved.clone())
        .get(&issue, moved)
        .get(&format!("{PULLS}/7"), pull_elsewhere);
    let mut harness = Harness::new(fixture, ALL);

    let error = harness.error("github.issue", json!([ALPHA, 4]));
    assert_eq!(error.kind, "github.moved");
    let said = error.to_json().to_string();
    assert!(
        !said.contains("other-org") && !said.contains("Something"),
        "{said}"
    );
    // A write to it would be a write to the other repository.
    for (function, options) in [
        (
            "github.issue_update",
            json!({"key": "k-update", "state": "closed"}),
        ),
        (
            "github.issue_comment",
            json!({"key": "k-comment", "body": "A comment."}),
        ),
    ] {
        let error = harness.error(function, json!([ALPHA, 4, options]));
        assert_eq!(error.kind, "github.moved", "{function}: {error}");
    }
    assert_eq!(
        harness.error("github.pull", json!([ALPHA, 7])).kind,
        "github.moved"
    );
    // Three looks at the Issue and one at the pull request. The comments
    // were not asked for, nothing was written and nothing recorded.
    assert_eq!(
        harness.sent(),
        [
            format!("GET {issue}"),
            format!("GET {issue}"),
            format!("GET {issue}"),
            format!("GET {PULLS}/7"),
        ]
    );
    for key in ["k-update", "k-comment"] {
        assert_eq!(
            harness.call("effects.get", json!([key])).unwrap(),
            Json::Null
        );
    }
}

#[test]
fn an_answer_from_elsewhere_does_not_confirm_a_write() {
    // A write that GitHub redirects arrives, at the place it is sent on to,
    // as a reading: what comes back has a success status and nothing was
    // written. Only an answer about the object in the repository the write
    // was for confirms it.
    let elsewhere = |number: i64| {
        json!({
            "number": number,
            "url": format!("https://api.github.com/repos/other-org/elsewhere/issues/{number}"),
            "html_url": format!("https://github.com/other-org/elsewhere/issues/{number}"),
            "updated_at": "2026-11-30T02:04:05Z",
        })
    };
    let retitle = json!([ALPHA, 4, {"key": "k", "title": "t"}]);
    let open = json!([ALPHA, {"key": "k", "title": "t", "head": "feature", "base": "main"}]);
    // (the function, its arguments, the path written to, the answer)
    let cases: Vec<(&str, Json, String, Json)> = vec![
        // The same number, in another repository.
        (
            "github.pull_update",
            retitle.clone(),
            format!("{PULLS}/4"),
            elsewhere(4),
        ),
        // An answer that does not say where it is from.
        (
            "github.pull_update",
            retitle,
            format!("{PULLS}/4"),
            json!({"number": 4, "html_url": format!("https://github.com/{ALPHA}/pull/4")}),
        ),
        // A creation that came back as the reading of a listing.
        (
            "github.issue_create",
            create("k"),
            ISSUES.to_string(),
            json!([raw_issue(1, "one")]),
        ),
        (
            "github.issue_create",
            create("k"),
            ISSUES.to_string(),
            elsewhere(9),
        ),
        ("github.pull_create", open, PULLS.to_string(), elsewhere(9)),
    ];
    for (function, args, path, answer) in cases {
        let method = if function.ends_with("_update") {
            "PATCH"
        } else {
            "POST"
        };
        let fixture = Fixture::new().answer(method, &path, Response::json(200, &answer));
        let mut harness = Harness::new(fixture, ALL);
        let error = harness.error(function, args);
        assert_eq!(
            error.kind, "effect.unknown_outcome",
            "{function} {answer}: {error}"
        );
        assert_eq!(
            harness.call("effects.get", json!(["k"])).unwrap()["state"],
            "unknown",
            "{function}"
        );
        assert_eq!(harness.sent().len(), 1, "{function}");
    }
}

#[test]
fn an_account_that_is_not_the_one_asked_for_has_no_repositories_listed() {
    let account = "/users/example-org";
    let listing = "/orgs/example-org/repos?type=all&sort=full_name&direction=asc&per_page=100";
    // GitHub answered for another account.
    let fixture = Fixture::new().get(
        account,
        json!({"login": "renamed-org", "type": "Organization"}),
    );
    let mut harness = Harness::fresh(fixture, READ);
    let error = harness.error("github.repos", json!(["example-org"]));
    assert_eq!(error.kind, "github.moved");
    assert!(!error.message.contains("renamed-org"), "{error}");
    assert_eq!(harness.sent(), [format!("GET {account}")]);

    // An account that does not say what it is, is not taken for either kind:
    // the two are listed in different ways, and the wrong one is incomplete.
    for answer in [
        json!({"login": "example-org"}),
        json!({"login": "example-org", "type": "Bot"}),
        json!({"type": "Organization"}),
    ] {
        let mut harness = Harness::fresh(Fixture::new().get(account, answer.clone()), READ);
        let error = harness.error("github.repos", json!(["example-org"]));
        assert_eq!(error.kind, "github.error", "{answer}: {error}");
        assert_eq!(harness.sent(), [format!("GET {account}")]);
    }

    // A repository of another owner in the listing means the same.
    let fixture = Fixture::new()
        .get(
            account,
            json!({"login": "example-org", "type": "Organization"}),
        )
        .get(
            listing,
            json!([
                raw_repository("example-org", "alpha", "public"),
                raw_repository("other-org", "beta", "private"),
            ]),
        );
    let mut harness = Harness::fresh(fixture, READ);
    let error = harness.error("github.repos", json!(["example-org"]));
    assert_eq!(error.kind, "github.moved");
}

#[test]
fn what_github_says_about_who_asks_does_not_reach_the_program() {
    let path = "/repos/example-org/alpha";
    // Synthetic, in the form such refusals take: an account, an address,
    // what a token may do.
    let about_the_asker = [
        (403, "API rate limit exceeded for user ID 1234567."),
        (
            403,
            "API rate limit exceeded for 203.0.113.7. Authenticated requests get a higher rate limit.",
        ),
        (401, "Bad credentials"),
        (
            403,
            "Resource protected by organization SAML enforcement. You must grant your OAuth token access to this organization.",
        ),
        (429, "You have exceeded a secondary rate limit."),
        (502, "Server Error at edge-node-17"),
    ];
    for (status, said) in about_the_asker {
        let fixture = Fixture::new().answer("GET", path, refusal(status, said));
        let mut harness = Harness::fresh(fixture, READ);
        let error = harness.error("github.repo", json!([ALPHA]));
        let passed_on = error.to_json().to_string();
        for word in [
            "1234567",
            "203.0.113.7",
            "SAML",
            "credentials",
            "secondary",
            "edge-node",
        ] {
            assert!(!passed_on.contains(word), "{status}: {passed_on}");
        }
        assert_eq!(error.detail["status"], status);
    }

    // What it says about the request does.
    let fixture = Fixture::new()
        .answer("GET", path, refusal(404, "Not Found"))
        .answer(
            "POST",
            ISSUES,
            Response::json(
                422,
                &json!({
                    "message": "Validation Failed",
                    "errors": [{"resource": "Issue", "field": "title", "code": "missing_field"}],
                }),
            ),
        );
    let mut harness = Harness::fresh(fixture, ALL);
    let error = harness.error("github.repo", json!([ALPHA]));
    assert!(error.message.contains("Not Found"), "{error}");
    harness.github.known.insert(ALPHA.to_string());
    let error = harness.error("github.issue_create", create("k1"));
    assert!(error.message.contains("Validation Failed"), "{error}");
    assert_eq!(error.detail["errors"][0]["field"], "title");

    // An error of the GraphQL API can say what the host's token is allowed.
    let fixture = Fixture::new().answer(
        "POST",
        "/graphql",
        Response::json(
            200,
            &json!({"errors": [{
                "type": "INSUFFICIENT_SCOPES",
                "message": "Your token has not been granted the required scopes. It has only been granted the: ['repo', 'gist'] scopes.",
            }]}),
        ),
    );
    let mut harness = Harness::new(fixture, READ);
    let error = harness.error("github.projects", json!(["example-org"]));
    assert_eq!(error.kind, "github.forbidden");
    let passed_on = error.to_json().to_string();
    assert!(
        !passed_on.contains("gist") && !passed_on.contains("scopes"),
        "{passed_on}"
    );
}

#[test]
fn if_the_intention_cannot_be_recorded_nothing_is_sent() {
    let (ledger, failure) = FailingLedger::new(Failure::Before(EffectState::Intended));
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::with_ledger(fixture, ALL, ledger);
    let error = harness.error("github.issue_create", create("k1"));
    assert_eq!(error.kind, "effect.ledger_unavailable");
    assert!(harness.log.sent().is_empty());
    // It was not sent, so it does not count against the budget either; once
    // the ledger works, the write goes through.
    failure.set(None);
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, false)
    );
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);

    // A ledger that wrote the intention and could not make it last also
    // reports failure. Nothing is sent then either, and the intention it
    // did write reads as a write whose outcome is not known.
    let (ledger, failure) = FailingLedger::new(Failure::After(EffectState::Intended));
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::with_ledger(fixture, ALL, ledger);
    let error = harness.error("github.issue_create", create("k1"));
    assert_eq!(error.kind, "effect.ledger_unavailable");
    failure.set(None);
    assert_eq!(
        harness.call("effects.get", json!(["k1"])).unwrap()["state"],
        "intended"
    );
    let again = harness.error("github.issue_create", create("k1"));
    assert_eq!(again.kind, "effect.unknown_outcome");
    assert!(harness.log.sent().is_empty());
    // The program knows that nothing was sent, and can say so.
    harness
        .call("effects.settle", json!(["k1", {"state": "failed"}]))
        .unwrap();
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, false)
    );
}

#[test]
fn if_the_outcome_cannot_be_recorded_the_write_reads_as_unknown_and_is_not_sent_again() {
    for (outcome, response, state) in [
        ("confirmed", created(7), EffectState::Confirmed),
        (
            "failed",
            refusal(422, "Validation Failed"),
            EffectState::Failed,
        ),
        ("unknown", refusal(502, "Bad Gateway"), EffectState::Unknown),
    ] {
        let (ledger, failure) = FailingLedger::new(Failure::Before(state));
        let fixture =
            Fixture::new()
                .answer("POST", ISSUES, response)
                .answer("POST", ISSUES, created(8));
        let mut harness = Harness::with_ledger(fixture, ALL, ledger);
        // The request went out, and the ledger could not take the outcome.
        let error = harness.error("github.issue_create", create("k1"));
        assert_eq!(
            error.kind, "effect.ledger_unavailable",
            "{outcome}: {error}"
        );
        assert_eq!(error.detail["outcome"], outcome);
        assert_eq!(error.detail["key"], "k1");
        if outcome == "confirmed" {
            // What was made is not lost with the record.
            assert_eq!(error.detail["result"]["number"], 7);
        }
        failure.set(None);
        // The record is still the intention.
        assert_eq!(
            harness.call("effects.get", json!(["k1"])).unwrap()["state"],
            "intended",
            "{outcome}"
        );
        // Which reads as unknown; the request is not sent a second time.
        let again = harness.error("github.issue_create", create("k1"));
        assert_eq!(again.kind, "effect.unknown_outcome", "{outcome}");
        assert_eq!(harness.sent(), [format!("POST {ISSUES}")], "{outcome}");
    }
}

#[test]
fn an_outcome_that_was_recorded_but_not_for_certain_is_what_the_ledger_holds() {
    // The ledger wrote the outcome and then failed to make it last. The call
    // reports the failure; what the key reads as afterwards is what was
    // written, and none of it sends a write that may have happened again.
    let run = |response: Response, state: EffectState| {
        let (ledger, failure) = FailingLedger::new(Failure::After(state));
        let fixture =
            Fixture::new()
                .answer("POST", ISSUES, response)
                .answer("POST", ISSUES, created(8));
        let mut harness = Harness::with_ledger(fixture, ALL, ledger);
        let error = harness.error("github.issue_create", create("k1"));
        assert_eq!(error.kind, "effect.ledger_unavailable", "{error}");
        assert_eq!(error.detail["outcome"], state.as_str());
        failure.set(None);
        assert_eq!(
            harness.call("effects.get", json!(["k1"])).unwrap()["state"],
            state.as_str()
        );
        harness
    };

    // Confirmed: the write is answered from the ledger, not sent again.
    let mut harness = run(created(7), EffectState::Confirmed);
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, true)
    );
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);

    // Unknown: refused until it is settled.
    let mut harness = run(refusal(502, "Bad Gateway"), EffectState::Unknown);
    let again = harness.error("github.issue_create", create("k1"));
    assert_eq!(again.kind, "effect.unknown_outcome");
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);

    // Failed: GitHub said no, so the write did not happen and may be sent.
    let mut harness = run(refusal(422, "Validation Failed"), EffectState::Failed);
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 8, false)
    );
    assert_eq!(harness.sent().len(), 2);
}

#[test]
fn a_write_that_is_not_well_formed_is_refused_before_anything_happens() {
    let mut harness = Harness::new(Fixture::new(), ANYTHING);
    let long_key = "k".repeat(201);
    let cases: Vec<(&str, Json)> = vec![
        // The key: required, not empty, at most 200 characters.
        ("github.issue_create", json!([ALPHA, {"title": "t"}])),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "", "title": "t"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "  ", "title": "t"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": long_key, "title": "t"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": 7, "title": "t"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": null, "title": "t"}]),
        ),
        // The options: a record with known fields of the right kind.
        ("github.issue_create", json!([ALPHA, null])),
        ("github.issue_create", json!([ALPHA, []])),
        ("github.issue_create", json!([ALPHA, "k"])),
        ("github.issue_create", json!([ALPHA, {"key": "k"}])),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": ""}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": 5}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "tittle": "t"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "body": 5}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "labels": "bug"}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "labels": ["bug", 5]}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "labels": [""]}]),
        ),
        (
            "github.issue_create",
            json!([ALPHA, {"key": "k", "title": "t", "state": "open"}]),
        ),
        // An update changes something, and only what can be changed.
        ("github.issue_update", json!([ALPHA, 4, {"key": "k"}])),
        (
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "expect_updated_at": "2026-11-02T11:00:00Z"}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "state": "merged"}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "title": ""}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "labels": ["bug"]}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, 4, {"key": "k", "title": "t", "expect_updated_at": 5}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, 0, {"key": "k", "title": "t"}]),
        ),
        (
            "github.issue_update",
            json!([ALPHA, "4", {"key": "k", "title": "t"}]),
        ),
        ("github.issue_comment", json!([ALPHA, 4, {"key": "k"}])),
        (
            "github.issue_comment",
            json!([ALPHA, 4, {"key": "k", "body": ""}]),
        ),
        (
            "github.issue_comment",
            json!([ALPHA, 4, {"key": "k", "body": "b", "expect_updated_at": "x"}]),
        ),
        (
            "github.pull_create",
            json!([ALPHA, {"key": "k", "title": "t", "head": "feature"}]),
        ),
        (
            "github.pull_create",
            json!([ALPHA, {"key": "k", "title": "t", "base": "main"}]),
        ),
        (
            "github.pull_create",
            json!([ALPHA, {"key": "k", "head": "feature", "base": "main"}]),
        ),
        (
            "github.pull_create",
            json!([ALPHA, {"key": "k", "title": "t", "head": "feature", "base": "main", "draft": "yes"}]),
        ),
        ("github.pull_update", json!([ALPHA, 7, {"key": "k"}])),
        (
            "github.pull_update",
            json!([ALPHA, 7, {"key": "k", "state": "closed"}]),
        ),
    ];
    for (function, args) in cases {
        let error = harness.error(function, args.clone());
        assert_eq!(
            error.kind, "host.bad_argument",
            "{function} {args}: {error}"
        );
    }
    assert!(harness.log.sent().is_empty());
    assert_eq!(
        harness.call("effects.get", json!(["k"])).unwrap(),
        Json::Null
    );
    // A key of exactly 200 characters, counted as characters, is a key.
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::new(fixture, ALL);
    let key = "\u{e9}".repeat(200);
    let made = harness
        .call(
            "github.issue_create",
            json!([ALPHA, {"key": key, "title": "t"}]),
        )
        .unwrap();
    assert_eq!(made["key"], key);
}

// ----- the ledger ---------------------------------------------------------

/// The record of an `issue_update` of Issue #4 of alpha, as an earlier run
/// of a program left it.
fn left_behind(scope: &str, key: &str, state: EffectState) -> EffectRecord {
    EffectRecord {
        scope: scope.to_string(),
        key: key.to_string(),
        kind: "github.issue_update".to_string(),
        target: format!("{ALPHA}#4"),
        request_hash: "ab".repeat(32),
        state,
        result: (state == EffectState::Confirmed).then(|| {
            json!({"key": key, "number": 4, "url": format!("https://github.com/{ALPHA}/issues/4"), "updated_at": null})
        }),
        attempts: 3,
        detail: None,
    }
}

#[test]
fn a_program_reads_and_settles_its_keys_with_the_capability_of_their_writes() {
    let ledger = MemoryLedger::with_records(vec![
        left_behind(SCOPE, "open-question", EffectState::Unknown),
        left_behind(SCOPE, "left-behind", EffectState::Intended),
        left_behind(SCOPE, "done", EffectState::Confirmed),
        left_behind(SCOPE, "refused", EffectState::Failed),
    ]);
    // What sends an Issue update to alpha is all it takes.
    let mut harness = Harness::with_ledger(
        Fixture::new(),
        &["github.issues:example-org/alpha"],
        Box::new(ledger),
    );
    let seen = harness
        .call("effects.get", json!(["open-question"]))
        .unwrap();
    assert_eq!(
        seen,
        json!({
            "key": "open-question",
            "kind": "github.issue_update",
            "target": format!("{ALPHA}#4"),
            "state": "unknown",
            "result": null,
            "attempts": 3,
            "detail": null,
        })
    );

    // What cannot be settled, and how not to settle.
    let result = json!({"number": 4, "url": format!("https://github.com/{ALPHA}/issues/4")});
    let refused: Vec<(Json, &str)> = vec![
        (
            json!(["nothing-here", {"state": "failed"}]),
            "effect.not_found",
        ),
        (json!(["done", {"state": "failed"}]), "effect.not_unsettled"),
        (
            json!(["done", {"state": "confirmed", "result": result}]),
            "effect.not_unsettled",
        ),
        (
            json!(["refused", {"state": "confirmed", "result": result}]),
            "effect.not_unsettled",
        ),
        (
            json!(["open-question", {"state": "confirmed"}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "confirmed", "result": "made"}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "confirmed", "result": {"number": 4}}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "confirmed", "result": {"url": "https://github.com/example-org/alpha/issues/4"}}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "confirmed", "result": {"number": "4", "url": "u"}}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "confirmed", "result": {"number": 4, "url": "u", "updated_at": 5}}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "failed", "result": result}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "unknown"}]),
            "host.bad_argument",
        ),
        (
            json!(["open-question", {"state": "intended"}]),
            "host.bad_argument",
        ),
        (json!(["open-question", {}]), "host.bad_argument"),
        (json!(["open-question", null]), "host.bad_argument"),
        (
            json!(["open-question", {"state": "failed", "note": "x"}]),
            "host.bad_argument",
        ),
        (json!([7, {"state": "failed"}]), "host.bad_argument"),
    ];
    for (args, kind) in refused {
        let error = harness.error("effects.settle", args.clone());
        assert_eq!(error.kind, kind, "{args}: {error}");
    }
    // None of that changed a record.
    for (key, state) in [
        ("open-question", "unknown"),
        ("left-behind", "intended"),
        ("done", "confirmed"),
        ("refused", "failed"),
    ] {
        assert_eq!(
            harness.call("effects.get", json!([key])).unwrap()["state"],
            state
        );
    }

    let settled = harness
        .call(
            "effects.settle",
            json!(["left-behind", {"state": "confirmed", "result": result}]),
        )
        .unwrap();
    assert_eq!(settled["state"], "confirmed");
    assert_eq!(settled["result"]["key"], "left-behind");
    assert_eq!(settled["attempts"], 3);
    let settled = harness
        .call(
            "effects.settle",
            json!(["open-question", {"state": "failed"}]),
        )
        .unwrap();
    assert_eq!(settled["state"], "failed");
    assert_eq!(settled["detail"], "settled as failed by the program");
    // Settling asks GitHub nothing: the program has already looked.
    assert!(harness.log.sent().is_empty());
}

#[test]
fn a_program_neither_sees_nor_settles_the_keys_of_another() {
    let fixture = Fixture::new().answer("POST", ISSUES, created(8));
    let ledger = MemoryLedger::with_records(vec![
        left_behind(SCOPE, "open-question", EffectState::Unknown),
        left_behind(SCOPE, "done", EffectState::Confirmed),
    ]);
    let mut harness = Harness::with_ledger(fixture, ALL, Box::new(ledger));
    let result = json!({"number": 4, "url": format!("https://github.com/{ALPHA}/issues/4")});
    // A subagent of the same name in another namespace, and another subagent
    // of the same namespace, are other programs. Holding every capability
    // does not make another program's keys theirs.
    for (namespace, subagent) in [("test.other", SUBAGENT), (NAMESPACE, "reader")] {
        harness.run_as(namespace, subagent);
        for key in ["open-question", "done"] {
            assert_eq!(
                harness.call("effects.get", json!([key])).unwrap(),
                Json::Null,
                "{namespace}/{subagent}: {key}"
            );
            for settlement in [
                json!({"state": "failed"}),
                json!({"state": "confirmed", "result": result}),
            ] {
                let error = harness.error("effects.settle", json!([key, settlement]));
                assert_eq!(
                    error.kind, "effect.not_found",
                    "{namespace}/{subagent}: {key}: {error}"
                );
            }
        }
    }
    // The same key is another program's own write: neither a replay of the
    // first program's nor a key used for another write.
    harness.run_as("test.other", SUBAGENT);
    assert_eq!(
        harness.call("github.issue_create", create("done")).unwrap(),
        created_result("done", 8, false)
    );
    assert_eq!(
        harness.call("effects.get", json!(["done"])).unwrap()["kind"],
        "github.issue_create"
    );
    assert_eq!(harness.sent(), [format!("POST {ISSUES}")]);

    // The program whose records they are finds them as it left them, and
    // can still settle what is open.
    harness.run_as(NAMESPACE, SUBAGENT);
    let open = harness
        .call("effects.get", json!(["open-question"]))
        .unwrap();
    assert_eq!(
        (&open["state"], &open["attempts"]),
        (&json!("unknown"), &json!(3))
    );
    let done = harness.call("effects.get", json!(["done"])).unwrap();
    assert_eq!(done["kind"], "github.issue_update");
    assert_eq!(done["result"]["number"], 4);
    let settled = harness
        .call(
            "effects.settle",
            json!(["open-question", {"state": "failed"}]),
        )
        .unwrap();
    assert_eq!(settled["state"], "failed");
}

#[test]
fn a_record_is_seen_and_settled_only_with_a_capability_for_its_repository() {
    let pull_write = EffectRecord {
        kind: "github.pull_update".to_string(),
        target: format!("{ALPHA}#6"),
        ..left_behind(SCOPE, "pull-write", EffectState::Unknown)
    };
    let ledger = MemoryLedger::with_records(vec![
        left_behind(SCOPE, "issue-write", EffectState::Unknown),
        pull_write,
    ]);
    let mut harness = Harness::with_ledger(Fixture::new(), &[], Box::new(ledger));
    let failed = || json!({"state": "failed"});

    // With none of these, the records are not shown, as if they were not
    // there, and they cannot be settled. Each line: the capabilities, and
    // whether the Issue write and the pull-request write are shown.
    let refused: [(&[&str], bool, bool); 6] = [
        (&[], false, false),
        (&["github.read:example-org/alpha"], true, true),
        (&["github.read:example-org/*"], true, true),
        // Another repository's capabilities are not this one's.
        (
            &[
                "github.read:example-org/beta",
                "github.issues:example-org/beta",
                "github.pulls:example-org/beta",
            ],
            false,
            false,
        ),
        // The capability for one kind of write does not settle the other.
        (&["github.issues:example-org/alpha"], true, false),
        (&["github.pulls:example-org/alpha"], false, true),
    ];
    for (capabilities, issue_shown, pull_shown) in refused {
        harness.holding(capabilities);
        for (key, shown) in [("issue-write", issue_shown), ("pull-write", pull_shown)] {
            let seen = harness.call("effects.get", json!([key])).unwrap();
            assert_eq!(seen != Json::Null, shown, "{capabilities:?}: {key}");
            if shown {
                assert_eq!(seen["state"], "unknown");
            }
        }
        // Each settles only with the capability its write was sent with.
        if !capabilities.contains(&"github.issues:example-org/alpha") {
            let error = harness.error("effects.settle", json!(["issue-write", failed()]));
            assert_eq!(error.kind, "capability.denied", "{capabilities:?}: {error}");
            assert_eq!(
                error.detail["capability"],
                "github.issues:example-org/alpha"
            );
        }
        if !capabilities.contains(&"github.pulls:example-org/alpha") {
            let error = harness.error("effects.settle", json!(["pull-write", failed()]));
            assert_eq!(error.kind, "capability.denied", "{capabilities:?}: {error}");
            assert_eq!(error.detail["capability"], "github.pulls:example-org/alpha");
        }
    }
    // Requested is not granted, here as everywhere.
    harness.authority = Authority {
        requested: Capabilities::parse(ALL),
        granted: Capabilities::parse(READ),
    };
    let error = harness.error("effects.settle", json!(["issue-write", failed()]));
    assert_eq!(
        (error.kind.as_str(), &error.detail["missing"]),
        ("capability.denied", &json!("grant"))
    );
    // None of that settled anything.
    harness.holding(ALL);
    for key in ["issue-write", "pull-write"] {
        assert_eq!(
            harness.call("effects.get", json!([key])).unwrap()["state"],
            "unknown"
        );
    }

    // With the capability of its write, each is settled.
    harness.holding(&["github.issues:example-org/alpha"]);
    let settled = harness
        .call("effects.settle", json!(["issue-write", failed()]))
        .unwrap();
    assert_eq!(settled["state"], "failed");
    harness.holding(&["github.pulls:example-org/*"]);
    let settled = harness
        .call(
            "effects.settle",
            json!(["pull-write", {"state": "confirmed", "result": {
                "number": 6,
                "url": format!("https://github.com/{ALPHA}/pull/6"),
            }}]),
        )
        .unwrap();
    assert_eq!(settled["state"], "confirmed");
    assert_eq!(settled["result"]["number"], 6);
    assert!(harness.log.sent().is_empty());
}

#[test]
fn a_run_whose_manifest_names_no_program_has_no_place_in_the_ledger() {
    let fixture = Fixture::new().answer("POST", ISSUES, created(7));
    let mut harness = Harness::new(fixture, ALL);
    for unnamed in [
        Json::Null,
        json!({}),
        json!({"program": {"namespace": NAMESPACE}}),
        json!({"program": {"subagent": {"name": SUBAGENT}}}),
        json!({"program": {"namespace": "", "subagent": {"name": SUBAGENT}}}),
        json!({"program": {"namespace": NAMESPACE, "subagent": {"name": 7}}}),
        // A name with a `/` in it would let two programs share a scope.
        json!({"program": {"namespace": "test/github", "subagent": {"name": SUBAGENT}}}),
        json!({"program": {"namespace": NAMESPACE, "subagent": {"name": "writer/x"}}}),
    ] {
        harness.manifest = unnamed.clone();
        for (function, args) in [
            ("github.issue_create", create("k1")),
            ("effects.get", json!(["k1"])),
            ("effects.settle", json!(["k1", {"state": "failed"}])),
        ] {
            let error = harness.error(function, args);
            assert_eq!(
                error.kind, "effect.ledger_unavailable",
                "{unnamed}: {function}: {error}"
            );
        }
    }
    // Nothing was sent and nothing was recorded: the program, named, starts
    // from nothing.
    assert!(harness.log.sent().is_empty());
    harness.run_as(NAMESPACE, SUBAGENT);
    assert_eq!(
        harness.call("effects.get", json!(["k1"])).unwrap(),
        Json::Null
    );
    assert_eq!(
        harness.call("github.issue_create", create("k1")).unwrap(),
        created_result("k1", 7, false)
    );
}

#[test]
fn a_function_the_module_does_not_have_is_unavailable() {
    let mut harness = Harness::new(Fixture::new(), ANYTHING);
    let manifest = Json::Null;
    let mut open_transactions = 0;
    let mut context = Context {
        authority: &harness.authority,
        manifest: &manifest,
        run_id: "run-test",
        out_dir: None,
        open_transactions: &mut open_transactions,
        cancel: &harness.cancel,
        document: None,
    };
    let error = harness
        .github
        .call("github.merge", &[json!(ALPHA)], &mut context)
        .unwrap_err();
    assert_eq!(error.kind, "host.unavailable");
    assert_eq!(harness.github.namespaces(), ["github", "effects"]);
}

#[test]
fn the_module_serves_every_function_of_its_namespaces() {
    // Every `github.*` and `effects.*` function of the interface is answered
    // by this module with something other than "not provided".
    let mut harness = Harness::new(Fixture::new(), &[]);
    for function in prio_rt::api::HOST_FUNCTIONS {
        let Some((namespace, _)) = function.name.split_once('.') else {
            continue;
        };
        if !harness.github.namespaces().contains(&namespace) {
            continue;
        }
        let args = Json::Array(vec![json!("example-org"); function.min_args as usize]);
        match harness.call(function.name, args) {
            Err(error) => assert_ne!(error.kind, "host.unavailable", "{}", function.name),
            Ok(value) => assert_eq!(value, Json::Null, "{}", function.name),
        }
    }
    assert!(harness.log.sent().is_empty());
}

// ----- trees ------------------------------------------------------------------

fn tree_response(truncated: Option<bool>) -> Response {
    let mut body = json!({
        "sha": "4f1e0c",
        "tree": [
            {"path": "README.md", "mode": "100644", "type": "blob", "sha": "a1", "size": 120},
            {"path": "docs", "mode": "040000", "type": "tree", "sha": "a2"},
            {"path": "docs/guide.md", "mode": "100644", "type": "blob", "sha": "a3", "size": 7},
            {"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": "a4"}
        ]
    });
    if let Some(truncated) = truncated {
        body["truncated"] = json!(truncated);
    }
    Response::json(200, &body)
}

#[test]
fn a_tree_lists_every_entry_at_a_reference() {
    let fixture = Fixture::new().answer(
        "GET",
        "/repos/example-org/alpha/git/trees/release%2F1.0?recursive=1",
        tree_response(Some(false)),
    );
    let mut harness = Harness::new(fixture, READ);
    let tree = harness
        .call("github.tree", json!([ALPHA, "release/1.0"]))
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        tree,
        json!({
            "sha": "4f1e0c",
            "ref": "release/1.0",
            "entries": [
                {"path": "README.md", "type": "blob", "sha": "a1", "size": 120},
                {"path": "docs", "type": "tree", "sha": "a2", "size": null},
                {"path": "docs/guide.md", "type": "blob", "sha": "a3", "size": 7},
                {"path": "vendor/lib", "type": "commit", "sha": "a4", "size": null}
            ]
        })
    );
}

#[test]
fn without_a_reference_a_tree_is_of_the_default_branch() {
    let fixture = Fixture::new()
        .get(
            "/repos/example-org/alpha",
            json!({"name": "alpha", "full_name": ALPHA, "default_branch": "trunk"}),
        )
        .answer(
            "GET",
            "/repos/example-org/alpha/git/trees/trunk?recursive=1",
            tree_response(Some(false)),
        );
    let mut harness = Harness::fresh(fixture, READ);
    let tree = harness
        .call("github.tree", json!([ALPHA]))
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(tree["ref"], json!("trunk"));
    assert_eq!(tree["entries"].as_array().unwrap().len(), 4);
    // The repository is read once: that read is also the check of its name.
    assert_eq!(
        harness.log.sent(),
        [
            "GET /repos/example-org/alpha",
            "GET /repos/example-org/alpha/git/trees/trunk?recursive=1"
        ]
    );
}

#[test]
fn a_tree_listed_in_part_is_never_taken_for_the_whole() {
    let path = "/repos/example-org/alpha/git/trees/main?recursive=1";
    let kind_of = |response: Response| {
        let mut harness = Harness::new(Fixture::new().answer("GET", path, response), READ);
        harness
            .call("github.tree", json!([ALPHA, "main"]))
            .map_err(|error| error.kind.to_string())
    };
    assert_eq!(
        kind_of(tree_response(Some(true))),
        Err("github.too_large".to_string())
    );
    // An answer that does not say whether it is complete is not trusted.
    assert_eq!(
        kind_of(tree_response(None)),
        Err("github.error".to_string())
    );
    assert_eq!(
        kind_of(refusal(404, "Not Found")),
        Err("github.not_found".to_string())
    );
    // A repository without a commit has an empty tree.
    assert_eq!(
        kind_of(refusal(409, "Git Repository is empty.")),
        Ok(json!({"sha": null, "ref": "main", "entries": []}))
    );
}

#[test]
fn a_tree_needs_the_capability_before_anything_is_sent() {
    let mut harness = Harness::new(Fixture::new(), &["github.read:example-org/beta"]);
    let error = harness
        .call("github.tree", json!([ALPHA, "main"]))
        .unwrap_err();
    assert_eq!(error.kind, "capability.denied");
    assert!(harness.log.sent().is_empty());
}
