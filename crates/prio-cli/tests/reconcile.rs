//! The reconciliation example, end to end: `examples/reconcile/reconcile.prio`,
//! compiled through the real pipeline and run under the host against a
//! synthetic organisation that a scripted transport plays. Nothing here
//! reaches the network or needs a credential.
//!
//! The organisation, `example-org`:
//! - `alpha` (public): its README links to a file that is not there, names a
//!   repository of the organisation that does not exist, and has an open
//!   Issue that a merged pull request says it closes;
//! - `beta` (private): a build manifest and no workflow, and the latest run
//!   on its default branch failed;
//! - `old` (archived): listed, and not examined.

mod common;

use std::path::{Path, PathBuf};

use prio_host::modules::Module;
use prio_host::modules::github::{Fixture, FixtureLog, GitHub, Response, TransportError};
use prio_host::{FileLedger, Outcome};
use serde_json::{Value as Json, json};

const OWNER: &str = "example-org";
const GRANTS: &[&str] = &[
    "github.read:example-org/*",
    "github.issues:example-org/*",
    "clock",
    "out.write",
];

fn document() -> PathBuf {
    common::workspace().join("examples/reconcile/reconcile.prio")
}

fn repository(name: &str, visibility: &str, archived: bool) -> Json {
    json!({
        "id": 1000, "name": name, "full_name": format!("{OWNER}/{name}"),
        "owner": {"login": OWNER, "type": "Organization"},
        "private": visibility != "public", "visibility": visibility,
        "fork": false, "archived": archived, "default_branch": "main",
        "description": "A synthetic repository", "pushed_at": "2026-11-01T00:00:00Z",
        "updated_at": "2026-11-01T00:00:00Z", "open_issues_count": 1,
        "has_issues": true, "license": null,
        "html_url": format!("https://github.com/{OWNER}/{name}")
    })
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn file(repo: &str, path: &str, text: &str, sha: &str) -> Json {
    json!({
        "type": "file", "encoding": "base64", "path": path, "name": path,
        "sha": format!("blob-{path}"), "size": text.len(),
        "content": base64(text.as_bytes()),
        "url": format!("https://api.github.com/repos/{OWNER}/{repo}/contents/{path}?ref={sha}")
    })
}

fn tree(sha: &str, paths: &[(&str, &str)]) -> Json {
    let entries: Vec<Json> = paths
        .iter()
        .map(|(path, kind)| json!({"path": path, "type": kind, "sha": format!("s-{path}"), "size": 10}))
        .collect();
    json!({"sha": sha, "truncated": false, "tree": entries})
}

const ALPHA_TREE: &str = "a1a1a1a1a1a1a1a1";
const BETA_TREE: &str = "b2b2b2b2b2b2b2b2";

const ALPHA_README: &str = "# Alpha\n\nSee [the guide](docs/guide.md) and [the missing page](docs/missing.md).\n\nIt works with example-org/beta and with example-org/gamma.\n";

fn listing(repo: &str, what: &str) -> String {
    format!("/repos/{OWNER}/{repo}/{what}")
}

/// Everything a run in plan mode asks, scripted once.
fn reads(fixture: Fixture) -> Fixture {
    let issue = |number: u64, title: &str, state: &str| {
        json!({
            "number": number, "title": title, "state": state, "state_reason": null,
            "labels": [], "user": {"login": "someone"},
            "created_at": "2026-10-01T00:00:00Z", "updated_at": "2026-11-25T00:00:00Z",
            "closed_at": null, "body": "Synthetic.", "comments": 0,
            "html_url": format!("https://github.com/{OWNER}/alpha/issues/{number}")
        })
    };
    let merged_pull = json!({
        "number": 7, "title": "Write the guide", "state": "closed", "draft": false,
        "merged_at": "2026-11-20T00:00:00Z", "merge_commit_sha": "m7",
        "head": {"ref": "task/guide", "sha": "h7", "repo": {"full_name": format!("{OWNER}/alpha")}},
        "base": {"ref": "main", "sha": "b7"}, "labels": [], "user": {"login": "someone"},
        "created_at": "2026-11-18T00:00:00Z", "updated_at": "2026-11-20T00:00:00Z",
        "closed_at": "2026-11-20T00:00:00Z", "body": "Closes #3.",
        "html_url": format!("https://github.com/{OWNER}/alpha/pull/7")
    });
    fixture
        .get(&format!("/users/{OWNER}"), json!({"login": OWNER, "type": "Organization"}))
        .get(
            &format!("/orgs/{OWNER}/repos?type=all&sort=full_name&direction=asc&per_page=100"),
            json!([
                repository("alpha", "public", false),
                repository("beta", "private", false),
                repository("old", "private", true)
            ]),
        )
        // alpha
        .get(&format!("/repos/{OWNER}/alpha"), repository("alpha", "public", false))
        .get(
            &format!("{}?recursive=1", listing("alpha", "git/trees/main")),
            tree(ALPHA_TREE, &[("README.md", "blob"), ("docs", "tree"), ("docs/guide.md", "blob"), (".github/workflows/ci.yml", "blob")]),
        )
        .get(
            &format!("{}?state=all&sort=created&direction=asc&per_page=100", listing("alpha", "issues")),
            json!([issue(3, "Write the guide", "open")]),
        )
        .get(
            &format!("{}?state=all&sort=created&direction=asc&per_page=100", listing("alpha", "pulls")),
            json!([merged_pull]),
        )
        .get(&format!("{}?per_page=100", listing("alpha", "branches")), json!([{"name": "main", "commit": {"sha": "c-main"}, "protected": true}]))
        .get(
            &format!("{}?branch=main&per_page=20", listing("alpha", "actions/runs")),
            json!({"total_count": 1, "workflow_runs": [{
                "id": 11, "name": "CI", "event": "push", "status": "completed", "conclusion": "success",
                "head_branch": "main", "head_sha": "c-main", "created_at": "2026-11-25T00:00:00Z",
                "updated_at": "2026-11-25T00:10:00Z", "html_url": format!("https://github.com/{OWNER}/alpha/actions/runs/11")
            }]}),
        )
        .get(&format!("{}?per_page=100", listing("alpha", "releases")), json!([]))
        .get(&format!("{}?state=all&per_page=100", listing("alpha", "milestones")), json!([]))
        .get(
            &format!("{}?ref={ALPHA_TREE}", listing("alpha", "contents/README.md")),
            file("alpha", "README.md", ALPHA_README, ALPHA_TREE),
        )
        .get(
            &format!("{}?ref={ALPHA_TREE}", listing("alpha", "contents/docs/guide.md")),
            file("alpha", "docs/guide.md", "# Guide\n\nBack to [the readme](../README.md).\n", ALPHA_TREE),
        )
        // beta
        .get(&format!("/repos/{OWNER}/beta"), repository("beta", "private", false))
        .get(
            &format!("{}?recursive=1", listing("beta", "git/trees/main")),
            tree(BETA_TREE, &[("Cargo.toml", "blob"), ("src", "tree"), ("src/main.rs", "blob")]),
        )
        .get(&format!("{}?state=all&sort=created&direction=asc&per_page=100", listing("beta", "issues")), json!([]))
        .get(&format!("{}?state=all&sort=created&direction=asc&per_page=100", listing("beta", "pulls")), json!([]))
        .get(&format!("{}?per_page=100", listing("beta", "branches")), json!([{"name": "main", "commit": {"sha": "c-beta"}, "protected": false}]))
        .get(
            &format!("{}?branch=main&per_page=20", listing("beta", "actions/runs")),
            json!({"total_count": 1, "workflow_runs": [{
                "id": 21, "name": "Nightly", "event": "schedule", "status": "completed", "conclusion": "failure",
                "head_branch": "main", "head_sha": "c-beta", "created_at": "2026-11-28T00:00:00Z",
                "updated_at": "2026-11-28T00:05:00Z", "html_url": format!("https://github.com/{OWNER}/beta/actions/runs/21")
            }]}),
        )
        .get(&format!("{}?per_page=100", listing("beta", "releases")), json!([]))
        .get(&format!("{}?state=all&per_page=100", listing("beta", "milestones")), json!([]))
}

struct Run {
    output: Json,
    report: String,
    plan: Vec<String>,
    log: FixtureLog,
}

fn run(dir: &Path, fixture: Fixture, input: Json) -> Run {
    let built =
        common::build_file(&document(), &dir.join("build")).unwrap_or_else(|e| panic!("{e}"));
    let log = fixture.log();
    let ledger_dir = dir.join("ledger");
    std::fs::create_dir_all(&ledger_dir).unwrap();
    std::fs::set_permissions(
        &ledger_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let ledger =
        FileLedger::open(ledger_dir.join("effects.json")).unwrap_or_else(|e| panic!("{e}"));
    let module: Box<dyn Module> = Box::new(GitHub::new(Box::new(fixture), Box::new(ledger)));
    let out = dir.join("out");
    let (report, _) = common::run_built_with(&built, input, GRANTS, Some(&out), vec![module]);
    let output = match &report.outcome {
        Outcome::Completed { values } => values.first().cloned().unwrap_or(Json::Null),
        other => panic!(
            "the run did not complete: {other:?}\nstderr: {}\nunscripted: {:#?}",
            report.stderr,
            log.unscripted()
        ),
    };
    Run {
        output,
        report: std::fs::read_to_string(out.join("reconciliation.md")).unwrap_or_default(),
        plan: std::fs::read_to_string(out.join("plan.txt"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        log,
    }
}

#[test]
fn a_plan_accounts_for_every_repository_and_changes_nothing() {
    let dir = common::scratch("reconcile-plan");
    let run = run(
        &dir,
        reads(Fixture::new()),
        json!({"owner": OWNER, "mode": "plan"}),
    );
    assert!(
        run.log.unscripted().is_empty(),
        "{:#?}",
        run.log.unscripted()
    );
    // Nothing but reads.
    assert!(
        run.log.sent().iter().all(|line| line.starts_with("GET ")),
        "{:#?}",
        run.log.sent()
    );
    assert_eq!(run.output["repositories"], json!(3));
    assert_eq!(run.output["examined"], json!(2));
    // Every repository is in the coverage table, the archived one marked.
    for row in [
        "| alpha | public | active |",
        "| beta | private | active |",
        "| old | private | archived |",
    ] {
        assert!(run.report.contains(row), "{row}\n{}", run.report);
    }
    for finding in [
        "README.md links to docs/missing.md",
        "README.md names example-org/gamma",
        "issue #3 is open, and merged pull request #7 says it closes it",
        "the repository has a build manifest and no workflow",
        "the latest completed run on main (Nightly) ended failure",
    ] {
        assert!(run.report.contains(finding), "{finding}\n{}", run.report);
    }
    // What is there is not reported: the guide exists, the link back
    // resolves, beta is a repository of the owner, alpha's CI passed.
    for absent in [
        "docs/guide.md, which",
        "names example-org/beta",
        "../README.md, which",
        "(CI) ended",
    ] {
        assert!(!run.report.contains(absent), "{absent}\n{}", run.report);
    }
    // One planned action per repository with something its records should
    // carry, and a public repository's Issue does not name what is private.
    assert_eq!(run.plan.len(), 2, "{:?}", run.plan);
    assert!(run.plan[0].starts_with("reconcile/example-org/alpha/"));
    assert!(run.plan[1].starts_with("reconcile/example-org/beta/"));
}

#[test]
fn apply_creates_once_and_a_second_run_is_a_verified_no_op() {
    let dir = common::scratch("reconcile-apply");
    let planned = run(
        &dir,
        reads(Fixture::new()),
        json!({"owner": OWNER, "mode": "plan"}),
    );
    let key = planned.plan[1].clone();
    let issues = listing("beta", "issues");
    let open = format!("{issues}?state=open&sort=created&direction=asc&per_page=100");
    let issue = |body: &str| {
        json!({
            "number": 12, "title": "Reconciliation: 2 findings", "state": "open", "state_reason": null,
            "labels": [], "user": {"login": "host"}, "created_at": "2026-11-30T00:00:00Z",
            "updated_at": "2026-11-30T00:00:00Z", "closed_at": null, "body": body, "comments": 0,
            "url": format!("https://api.github.com/repos/{OWNER}/beta/issues/12"),
            "html_url": format!("https://github.com/{OWNER}/beta/issues/12")
        })
    };

    // Apply the plan for beta only. The run refreshes beta's open Issues,
    // finds none carrying the marker, creates one, and reads it back. The
    // answer to the read-back is what GitHub would hold: the body that was
    // sent, which the test learns from a first attempt below.
    let marker = format!("<!-- prio-reconcile:v1 {OWNER}/beta -->");
    let first_attempt = reads(Fixture::new())
        .get(&open, json!([]))
        .answer("POST", &issues, Response::json(201, &issue("")))
        .get(&format!("{issues}/12"), issue(&marker))
        .get(&format!("{issues}/12/comments?per_page=100"), json!([]));
    let applied = run(
        &dir,
        first_attempt,
        json!({"owner": OWNER, "mode": "apply", "approve": [key.clone()]}),
    );
    assert!(
        applied.log.unscripted().is_empty(),
        "{:#?}",
        applied.log.unscripted()
    );
    let writes: Vec<_> = applied
        .log
        .requests()
        .into_iter()
        .filter(|request| request.method != "GET")
        .collect();
    assert_eq!(writes.len(), 1, "{:#?}", applied.log.sent());
    assert_eq!(writes[0].path, issues);
    let sent = writes[0].body.clone().expect("the Issue that was created");
    let body = sent["body"].as_str().unwrap().to_string();
    assert!(body.contains(&marker), "{body}");
    assert!(
        body.contains("verification.none") && body.contains("verification.failing"),
        "{body}"
    );
    assert_eq!(applied.output["applied"], json!(1));
    assert!(
        applied
            .report
            .contains(&format!("`{key}`: created; verified")),
        "{}",
        applied.report
    );

    // The same plan again, against what is there now: the Issue is found by
    // its marker, says what it should, and nothing is written.
    let again = reads(Fixture::new())
        .get(&open, json!([issue(&body)]))
        .get(&format!("{issues}/12"), issue(&body))
        .get(&format!("{issues}/12/comments?per_page=100"), json!([]));
    let second = run(
        &dir,
        again,
        json!({"owner": OWNER, "mode": "apply", "approve": [key.clone()]}),
    );
    assert!(
        second.log.unscripted().is_empty(),
        "{:#?}",
        second.log.unscripted()
    );
    assert!(
        second
            .log
            .sent()
            .iter()
            .all(|line| line.starts_with("GET ")),
        "{:#?}",
        second.log.sent()
    );
    assert!(
        second.report.contains(&format!("`{key}`: already correct")),
        "{}",
        second.report
    );

    // What a person wrote outside the managed section survives an update.
    let edited = format!("Notes from a person.\n\n{body}\n\nMore notes.");
    let changed = body.replace("verification.failing", "verification.stale");
    let edited_stale = edited.replace(&body, &changed);
    let update = reads(Fixture::new())
        .get(&open, json!([issue(&edited_stale)]))
        .get(&format!("{issues}/12"), issue(&edited_stale))
        // The host reads what the number names before it updates it.
        .get(&format!("{issues}/12"), issue(&edited_stale))
        .get(&format!("{issues}/12/comments?per_page=100"), json!([]))
        .answer(
            "PATCH",
            &format!("{issues}/12"),
            Response::json(200, &issue(&edited)),
        )
        .get(&format!("{issues}/12"), issue(&edited))
        .get(&format!("{issues}/12/comments?per_page=100"), json!([]));
    let third = run(
        &dir,
        update,
        json!({"owner": OWNER, "mode": "apply", "approve": [key.clone()]}),
    );
    let patches: Vec<_> = third
        .log
        .requests()
        .into_iter()
        .filter(|request| request.method == "PATCH")
        .collect();
    assert_eq!(patches.len(), 1, "{:#?}", third.log.sent());
    let patched = patches[0].body.as_ref().unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(patched.starts_with("Notes from a person."), "{patched}");
    assert!(patched.ends_with("More notes."), "{patched}");
    assert!(
        patched.contains("verification.failing") && !patched.contains("verification.stale"),
        "{patched}"
    );
    assert!(
        third
            .report
            .contains(&format!("`{key}`: updated; verified")),
        "{}",
        third.report
    );
}

#[test]
fn a_creation_whose_outcome_is_unknown_is_never_sent_again() {
    let dir = common::scratch("reconcile-unknown");
    let planned = run(
        &dir,
        reads(Fixture::new()),
        json!({"owner": OWNER, "mode": "plan"}),
    );
    let key = planned.plan[1].clone();
    let issues = listing("beta", "issues");
    let open = format!("{issues}?state=open&sort=created&direction=asc&per_page=100");
    let input = json!({"owner": OWNER, "mode": "apply", "approve": [key.clone()]});

    // The request goes out and no answer comes back: the Issue may or may not
    // exist now.
    let lost = reads(Fixture::new()).get(&open, json!([])).fail(
        "POST",
        &issues,
        TransportError::NoResponse("the connection was reset".to_string()),
    );
    let first = run(&dir, lost, input.clone());
    let posts = |run: &Run| {
        run.log
            .sent()
            .iter()
            .filter(|line| line.starts_with("POST "))
            .count()
    };
    assert_eq!(posts(&first), 1);
    assert!(
        first.report.contains(&format!("`{key}`: failed:")),
        "{}",
        first.report
    );

    // The next run does not find the Issue (a listing can lag behind a
    // write), and still does not send the creation again: the ledger says
    // its outcome is unknown, and that is reported for a person to settle.
    let again = reads(Fixture::new()).get(&open, json!([]));
    let second = run(&dir, again, input);
    assert_eq!(posts(&second), 0, "{:#?}", second.log.sent());
    assert!(
        second
            .report
            .contains(&format!("`{key}`: outcome of an earlier attempt unknown")),
        "{}",
        second.report
    );
}
