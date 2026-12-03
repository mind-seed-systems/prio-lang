//! Integrity of the proposed PNBS corpus, not evidence that PNBS parses.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

#[test]
fn proposed_pnbs_fixtures_are_complete_and_payloads_match_source() {
    let root = common::workspace().join("tests/fixtures/pnbs");
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("cases.json")).unwrap()).unwrap();
    assert_eq!(manifest["format"], "pnbs-fixture-v1");
    assert_eq!(manifest["status"], "proposed-not-implemented");

    let mut ids = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut migrations = BTreeSet::new();
    let mut valid = 0;
    let mut invalid = 0;
    for case in manifest["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate fixture id {id}");
        let source = case["source"].as_str().unwrap();
        assert!(sources.insert(source), "duplicate source {source}");
        let expectation = &case["expect"];
        let status = expectation["status"].as_str().unwrap();
        assert!(matches!(status, "valid" | "invalid"));
        assert_eq!(source, format!("{status}/{id}.prio.fixture"));
        let text = std::fs::read_to_string(root.join(source)).unwrap();
        assert!(text.ends_with('\n') && !text.contains('\r'));
        let lines: Vec<_> = text.split_inclusive('\n').collect();

        if status == "valid" {
            valid += 1;
            assert_eq!(expectation["version"], "0.0.2", "{id}: expected version");
            let header = lines
                .iter()
                .map(|line| line.trim())
                .find(|line| line.starts_with("prio: "));
            assert_eq!(header, Some("prio: 0.0.2"), "{id}: fixture target");
            let blocks = expectation["blocks"].as_array().unwrap();
            assert_eq!(blocks.first().unwrap(), "document");
            let scripts = expectation["script_order"].as_array().unwrap();
            assert_eq!(expectation["build_eligible"], !scripts.is_empty());
            let identities = expectation["identities"].as_array().unwrap();
            for script in scripts {
                assert!(identities.contains(script), "{id}: missing script identity");
            }
            let mut payload_paths = BTreeSet::new();
            for payload in expectation["payloads"].as_array().unwrap() {
                let path = &payload["path"];
                assert!(blocks.contains(path), "{id}: unknown payload path {path}");
                assert!(payload_paths.insert(path.as_str().unwrap()));
                let kind = payload["kind"].as_str().unwrap();
                let start = payload["start_line"].as_u64().unwrap() as usize;
                let end = payload["end_line_exclusive"].as_u64().unwrap() as usize;
                assert!(start >= 2 && start <= end && end <= lines.len(), "{id}");
                assert_eq!(
                    lines[start - 1..end - 1].concat(),
                    payload["text"].as_str().unwrap(),
                    "{id}: payload {path}"
                );
                let opener = lines[start - 2].trim();
                let closer = lines[end - 1].trim();
                assert_eq!(
                    opener.split_whitespace().next(),
                    Some(format!("@{kind}").as_str())
                );
                let mut expected = format!("@end {kind}");
                if let Some((_, label)) = opener.rsplit_once(" until ") {
                    expected.push(' ');
                    expected.push_str(label);
                }
                assert_eq!(closer, expected, "{id}: closing delimiter");
            }
            if let Some(legacy) = expectation["migration_from"].as_str() {
                assert!(legacy.starts_with("legacy/") && legacy.ends_with(".prio.fixture"));
                assert!(migrations.insert(legacy));
                let old = std::fs::read_to_string(root.join(legacy)).unwrap();
                assert!(old.lines().any(|line| line == "prio: 0.1"));
            }
        } else {
            invalid += 1;
            assert_eq!(expectation["build_eligible"], false);
            let diagnostic = &expectation["primary_diagnostic"];
            assert!(!diagnostic["category"].as_str().unwrap().is_empty());
            let line = diagnostic["line"].as_u64().unwrap() as usize;
            let column = diagnostic["column"].as_u64().unwrap() as usize;
            assert!((1..=lines.len()).contains(&line), "{id}: line");
            assert!(
                (1..=lines[line - 1].trim_end_matches('\n').chars().count() + 1).contains(&column),
                "{id}: column"
            );
        }
    }
    assert!(valid > 0 && invalid > 0 && !migrations.is_empty());
    assert_eq!(
        sources
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
        files(&root, &["valid", "invalid"])
    );
    assert_eq!(
        migrations
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
        files(&root, &["legacy"])
    );
}

fn files(root: &Path, dirs: &[&str]) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for dir in dirs {
        for entry in std::fs::read_dir(root.join(dir)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            assert!(entry.file_type().unwrap().is_file() && name.ends_with(".prio.fixture"));
            paths.insert(format!("{dir}/{name}"));
        }
    }
    paths
}
