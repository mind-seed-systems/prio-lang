//! GitHub access, end to end: a compiled Prio program, the real host and its
//! protocol, and scripted, synthetic responses where GitHub would be. Nothing here
//! reaches the network or needs a credential.

mod common;

use prio_host::modules::Module;
use prio_host::modules::github::{Fixture, FixtureLog, GitHub};
use prio_host::{FileLedger, Isolation, Outcome, Report};
use serde_json::{Value as Json, json};

/// Lists the Issues of a repository and opens one, twice under the same key.
const TRIAGE: &str = r#"# Triage

prio: 0.0.1
namespace: test.github

## subagent triage
version: 0.1.0
purpose: List the Issues of a repository and open one, at most once
entry: main
capabilities:
- github.read:example-org/*
- github.issues:example-org/alpha

## script main
```lua
local repository = "example-org/alpha"

local function open_once(key)
  return github.issue_create(repository, {
    key = key,
    title = "Write down the release steps",
    body = "The release steps are not written down anywhere.",
    labels = {"documentation"}
  })
end

function main(input)
  local issues = github.issues(repository, {state = "all"})
  local titles = {}
  for index, issue in ipairs(issues) do
    titles[index] = issue.number .. " " .. issue.title
  end
  local first = open_once(input.key)
  local second = open_once(input.key)
  local recorded = effects.get(input.key)
  return {
    titles = titles,
    number = first.number,
    url = first.url,
    first_replayed = first.replayed,
    second_replayed = second.replayed,
    same_number = first.number == second.number,
    state = recorded.state,
    attempts = recorded.attempts
  }
end
```
"#;

const READ: &str = "github.read:example-org/*";
const ISSUES: &str = "github.issues:example-org/alpha";

/// What a run asks first about a repository: whether the name is still its own.
const REPOSITORY: &str = "GET /repos/example-org/alpha";
const LISTING: &str =
    "GET /repos/example-org/alpha/issues?state=all&sort=created&direction=asc&per_page=100";
const CREATION: &str = "POST /repos/example-org/alpha/issues";

/// A host module that answers from the shared scripted responses and keeps
/// its ledger in a file.
fn recorded(ledger: &std::path::Path) -> (Box<dyn Module>, FixtureLog) {
    let fixture =
        Fixture::load(&common::workspace().join("tests/fixtures/github/example-org.json"))
            .unwrap_or_else(|problem| panic!("{problem}"));
    let log = fixture.log();
    let ledger = FileLedger::open(ledger).unwrap_or_else(|error| panic!("{error}"));
    (
        Box::new(GitHub::new(Box::new(fixture), Box::new(ledger))),
        log,
    )
}

/// A directory that can hold a ledger: one that exists, is the user's own
/// and in which nobody else may write, whatever the umask is.
fn ledger_directory(dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn completed(report: &Report) -> Json {
    match &report.outcome {
        Outcome::Completed { values } => values[0].clone(),
        other => panic!("expected a completed run, got {other:?}"),
    }
}

#[test]
fn a_program_reads_issues_and_opens_one_exactly_once() {
    let dir = common::scratch("github-triage");
    let source = common::write_document(&dir, "triage.prio", TRIAGE);
    let output = common::build_file(&source, &dir.join("out")).unwrap_or_else(|e| panic!("{e}"));
    // A ledger lives in a directory that is already there, and private.
    ledger_directory(&dir.join("ledger"));
    let ledger = dir.join("ledger").join("effects.json");
    let input = json!({"key": "release-steps"});

    // The first run: the listing arrives whole and without the pull request,
    // the Issue is opened, and the second call under the same key is answered
    // from the ledger.
    let (module, log) = recorded(&ledger);
    let (report, _) =
        common::run_built_with(&output, input.clone(), &[READ, ISSUES], None, vec![module]);
    assert_eq!(
        completed(&report),
        json!({
            "titles": [
                "1 Describe the build",
                "3 Tests fail on a clean checkout",
                "4 Name the supported platforms",
            ],
            "number": 5,
            "url": "https://github.com/example-org/alpha/issues/5",
            "first_replayed": false,
            "second_replayed": true,
            "same_number": true,
            "state": "confirmed",
            "attempts": 1,
        })
    );
    assert_eq!(report.denied_calls, 0);
    // The repository was made sure of, two pages were read and exactly one
    // write was sent.
    assert_eq!(
        log.sent(),
        [
            REPOSITORY.to_string(),
            LISTING.to_string(),
            format!("{LISTING}&page=2"),
            CREATION.to_string(),
        ]
    );
    assert!(log.unscripted().is_empty(), "{:?}", log.unscripted());
    assert_eq!(
        log.requests()[3].body,
        Some(json!({
            "title": "Write down the release steps",
            "body": "The release steps are not written down anywhere.",
            "labels": ["documentation"],
        }))
    );

    // The ledger outlives the run.
    let stored: Json = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    assert_eq!(stored["effects"].as_array().unwrap().len(), 1);
    let effect = &stored["effects"][0];
    // Kept under the program: its namespace and its subagent.
    assert_eq!(effect["scope"], "test.github/triage");
    assert_eq!(effect["key"], "release-steps");
    assert_eq!(effect["kind"], "github.issue_create");
    assert_eq!(effect["target"], "example-org/alpha");
    assert_eq!(effect["state"], "confirmed");
    assert_eq!(effect["result"]["number"], 5);

    // The same program run again, by another host, with the same ledger:
    // both calls are replays, and nothing is written to GitHub.
    let (module, log) = recorded(&ledger);
    let (report, _) =
        common::run_built_with(&output, input.clone(), &[READ, ISSUES], None, vec![module]);
    let again = completed(&report);
    assert_eq!(again["first_replayed"], true);
    assert_eq!(again["second_replayed"], true);
    assert_eq!(again["number"], 5);
    assert_eq!(again["attempts"], 1);
    assert_eq!(
        log.sent(),
        [
            REPOSITORY.to_string(),
            LISTING.to_string(),
            format!("{LISTING}&page=2")
        ]
    );

    // Requested is not granted: without the grant for Issues the program
    // reads, and its write is refused before anything is sent or recorded.
    let other_ledger = dir.join("ledger").join("ungranted.json");
    let (module, log) = recorded(&other_ledger);
    let (report, _) = common::run_built_with(&output, input, &[READ], None, vec![module]);
    match &report.outcome {
        Outcome::Failed { error, .. } => {
            let error = error.as_ref().expect("an error value");
            assert_eq!(error["kind"], "capability.denied");
            assert_eq!(error["capability"], ISSUES);
            assert_eq!(error["missing"], "grant");
        }
        other => panic!("expected a failed run, got {other:?}"),
    }
    assert_eq!(report.denied_calls, 1);
    assert_eq!(
        log.sent(),
        [
            REPOSITORY.to_string(),
            LISTING.to_string(),
            format!("{LISTING}&page=2")
        ]
    );
    assert!(!other_ledger.exists());
}

/// A subagent of the same name in another namespace: another program. It
/// asks the ledger about the key the triage program used, tries to settle
/// it, and then writes under it.
const ELSEWHERE: &str = r#"# Elsewhere

prio: 0.0.1
namespace: test.elsewhere

## subagent triage
version: 0.1.0
purpose: Use a key another program has used
entry: main
capabilities:
- github.issues:example-org/alpha

## script main
```lua
function main(input)
  local before = effects.get(input.key)
  local settled, refusal = pcall(function()
    return effects.settle(input.key, {state = "failed"})
  end)
  local made = github.issue_create("example-org/alpha", {
    key = input.key,
    title = "Write down the release steps",
    body = "The release steps are not written down anywhere.",
    labels = {"documentation"}
  })
  local after = effects.get(input.key)
  return {
    seen_before = before ~= nil,
    settled = settled,
    refusal = refusal.kind,
    replayed = made.replayed,
    state = after.state,
    attempts = after.attempts
  }
end
```
"#;

#[test]
fn another_program_has_keys_of_its_own() {
    let dir = common::scratch("github-elsewhere");
    let triage = common::build_file(
        &common::write_document(&dir, "triage.prio", TRIAGE),
        &dir.join("triage"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let elsewhere = common::build_file(
        &common::write_document(&dir, "elsewhere.prio", ELSEWHERE),
        &dir.join("elsewhere"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    ledger_directory(&dir.join("ledger"));
    let ledger = dir.join("ledger").join("effects.json");
    let input = json!({"key": "release-steps"});
    let (module, _) = recorded(&ledger);
    let (report, _) =
        common::run_built_with(&triage, input.clone(), &[READ, ISSUES], None, vec![module]);
    assert_eq!(completed(&report)["state"], "confirmed");

    // The other program, with the same ledger and every capability it asks
    // for, neither sees nor settles the triage program's key; under the
    // same key, its write is its own and is sent.
    let (module, log) = recorded(&ledger);
    let (report, _) =
        common::run_built_with(&elsewhere, input.clone(), &[ISSUES], None, vec![module]);
    assert_eq!(
        completed(&report),
        json!({
            "seen_before": false,
            "settled": false,
            "refusal": "effect.not_found",
            "replayed": false,
            "state": "confirmed",
            "attempts": 1,
        })
    );
    assert_eq!(log.sent(), [REPOSITORY.to_string(), CREATION.to_string()]);
    let stored: Json = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    let scopes: Vec<(&str, &str, &str)> = stored["effects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|effect| {
            (
                effect["scope"].as_str().unwrap(),
                effect["key"].as_str().unwrap(),
                effect["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        scopes,
        [
            ("test.github/triage", "release-steps", "confirmed"),
            ("test.elsewhere/triage", "release-steps", "confirmed"),
        ]
    );

    // The triage program's record is as it left it: its calls are replays.
    let (module, log) = recorded(&ledger);
    let (report, _) = common::run_built_with(&triage, input, &[READ, ISSUES], None, vec![module]);
    let again = completed(&report);
    assert_eq!(again["first_replayed"], true);
    assert_eq!(again["attempts"], 1);
    assert!(!log.sent().contains(&CREATION.to_string()));
}

#[test]
fn a_contract_must_request_what_its_script_writes() {
    // The same program without the request for Issues does not get as far as
    // being built: the check sees the call.
    let dir = common::scratch("github-unrequested");
    let document = TRIAGE.replace("- github.issues:example-org/alpha\n", "");
    assert_ne!(document, TRIAGE);
    let source = common::write_document(&dir, "triage.prio", &document);
    let problem = common::build_file(&source, &dir.join("out")).expect_err("a rejected document");
    assert!(problem.contains("P3001"), "{problem}");
    assert!(problem.contains("github.issue_create"), "{problem}");
}

/// Asks for GitHub in every way a program can, and prints what came of it.
const ASKING: &str = r#"# Asking

prio: 0.0.1
namespace: test.github

## subagent asking
version: 0.1.0
purpose: Ask for GitHub and say what the host answered
entry: main
capabilities:
- github.read:example-org/alpha
- github.issues:example-org/alpha

## script main
```lua
local function kind_of(call)
  local ok, err = pcall(call)
  if ok then
    return "answered"
  end
  return err.kind
end

function main()
  print(kind_of(function() return github.repo("example-org/alpha") end))
  print(kind_of(function() return github.issue_create("example-org/alpha", {key = "k", title = "t"}) end))
  print(kind_of(function() return effects.get("k") end))
  return nil
end
```
"#;

#[test]
fn prio_run_gives_no_github_access_unless_it_is_asked_for() {
    let dir = common::scratch("github-off");
    let source = common::write_document(&dir, "asking.prio", ASKING);
    let run = |further: &[&str]| {
        let mut args: Vec<String> = vec![
            source.display().to_string(),
            "--out-dir".to_string(),
            dir.join("out").display().to_string(),
            "--grant-requested".to_string(),
            "--isolation".to_string(),
            match common::isolation() {
                Isolation::None => "none".to_string(),
                Isolation::Bwrap => "bwrap".to_string(),
            },
        ];
        args.extend(further.iter().map(|argument| argument.to_string()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = prio_cli::commands::run(&args, &mut out, &mut err);
        (
            result,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    };
    let unavailable = "host.unavailable\nhost.unavailable\nhost.unavailable\n";

    // Granting the capabilities does not provide the functions: by default,
    // and when it is said outright, the host has no GitHub.
    let (result, printed, errors) = run(&[]);
    assert_eq!(result, Ok(0), "{errors}");
    assert_eq!(printed, unavailable);
    let (result, printed, errors) = run(&["--github", "off"]);
    assert_eq!(result, Ok(0), "{errors}");
    assert_eq!(printed, unavailable);

    // The options are checked before the program is started.
    let ledger = dir.join("ledger.json");
    let ledger_text = ledger.display().to_string();
    let refused: [(&[&str], &str); 4] = [
        (&["--github", "somehow"], "unknown --github 'somehow'"),
        // Writes are not sent without somewhere to remember them.
        (&["--github", "gh"], "--ledger"),
        // A ledger without GitHub access would not be used; that is said.
        (&["--ledger", ledger_text.as_str()], "--github gh"),
        (
            &["--github", "off", "--ledger", ledger_text.as_str()],
            "--github gh",
        ),
    ];
    for (further, expected) in refused {
        let (result, printed, _) = run(further);
        let problem = result.expect_err("a usage error");
        assert!(problem.contains(expected), "{further:?}: {problem}");
        assert_eq!(printed, "", "{further:?}");
    }
    // None of that made a ledger.
    assert!(!ledger.exists());
    assert!(!dir.join("ledger.json.lock").exists());
}
