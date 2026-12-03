//! The diagnostics cases.
//!
//! Every document under `tests/diagnostics` is wrong in known ways. Beside it
//! is a file of the same name ending in `.expect` that lists what must be
//! reported about it, one diagnostic per line:
//!
//! ```text
//! # What the case is about.
//! P2001 14:3
//! ```
//!
//! That is the code and the line and column the diagnostic points at. The
//! list is complete: a diagnostic that is not in it is as much a failure as
//! one that is missing. A line `build` asks for the warnings of `prio build`,
//! which include what the Rust compiler finds, instead of the diagnostics of
//! `prio check`.
//!
//! Every code that `docs/diagnostics.md` documents has a case here.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use prio_lang::SourceFile;
use prio_lang::check::{check, check_linked, imports, script::ScriptInput};
use prio_lang::doc::parse_document;

/// A code, and the line and column it points at.
type Finding = (String, u32, u32);

/// The one documented code no document can produce: it reports a defect of
/// the toolchain itself, the Rust compiler rejecting generated code.
const NOT_PRODUCIBLE: &[&str] = &["P9000"];

#[derive(Clone, Copy)]
enum Mode {
    Check,
    Build,
    Library,
    Linked,
}

struct Expectation {
    mode: Mode,
    findings: Vec<Finding>,
}

fn directory() -> PathBuf {
    common::workspace().join("tests").join("diagnostics")
}

fn files(extension: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(directory())
        .expect("the diagnostics directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .collect();
    found.sort();
    found
}

fn expectation(path: &Path) -> Result<Expectation, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut expectation = Expectation {
        mode: Mode::Check,
        findings: Vec::new(),
    };
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mode = match line {
            "build" => Some(Mode::Build),
            "library" => Some(Mode::Library),
            "linked" => Some(Mode::Linked),
            _ => None,
        };
        if let Some(mode) = mode {
            expectation.mode = mode;
            continue;
        }
        let parsed = line.split_once(' ').and_then(|(code, position)| {
            let (row, column) = position.split_once(':')?;
            Some((code.to_string(), row.parse().ok()?, column.parse().ok()?))
        });
        match parsed {
            Some(finding) => expectation.findings.push(finding),
            None => {
                return Err(format!(
                    "{}:{}: expected 'CODE LINE:COLUMN', found '{line}'",
                    path.display(),
                    index + 1
                ));
            }
        }
    }
    Ok(expectation)
}

fn sorted(mut findings: Vec<Finding>) -> Vec<Finding> {
    findings.sort_by(|a, b| (a.1, a.2, &a.0).cmp(&(b.1, b.2, &b.0)));
    findings
}

/// What `prio check` reports about a document.
fn checked(path: &Path, mode: Mode) -> Result<Vec<Finding>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let file = SourceFile::load(&path.file_name().unwrap().to_string_lossy(), &bytes)
        .map_err(|e| e.to_string())?;
    // A case may nest code as deeply as the parser refuses to follow; the
    // frontend bounds that nesting on a stack made for it.
    let (_, diagnostics) = prio_lang::with_deep_stack(|| match mode {
        Mode::Check => check(&file),
        Mode::Library | Mode::Linked => {
            let (document, mut diagnostics) = parse_document(&file);
            let declarations = imports::declarations(&document, &mut diagnostics);
            assert!(diagnostics.is_empty(), "{diagnostics:?}");
            let entry = ScriptInput {
                file: &file,
                document: &document,
                source: 0,
                library: matches!(mode, Mode::Library),
                bindings: declarations
                    .into_iter()
                    .map(|import| (import.alias.to_string(), 1))
                    .collect(),
            };
            if matches!(mode, Mode::Library) {
                check_linked(&[entry])
            } else {
                let name = path.file_name().unwrap().to_string_lossy();
                let path = directory().join("libraries").join(name.as_ref());
                let library = SourceFile::load(&name, &std::fs::read(path).unwrap()).unwrap();
                let (document, diagnostics) = parse_document(&library);
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
                check_linked(&[
                    ScriptInput {
                        file: &library,
                        document: &document,
                        source: 1,
                        library: true,
                        bindings: Default::default(),
                    },
                    entry,
                ])
            }
        }
        Mode::Build => unreachable!(),
    });
    Ok(diagnostics
        .iter()
        .map(|diagnostic| {
            let (line, column) = file.line_col(diagnostic.span.start);
            (diagnostic.code.to_string(), line, column)
        })
        .collect())
}

/// The warnings of `prio build` for a document that builds.
fn built(path: &Path, scratch: &Path) -> Result<Vec<Finding>, String> {
    let name = path.file_stem().unwrap().to_string_lossy();
    let output = common::build_file(path, &scratch.join(name.as_ref()))?;
    Ok(output
        .warnings
        .iter()
        .map(|warning| {
            let (line, column) = output.file.line_col(warning.span.start);
            (warning.code.to_string(), line, column)
        })
        .collect())
}

fn show(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "    (nothing)".to_string();
    }
    findings
        .iter()
        .map(|(code, line, column)| format!("    {code} {line}:{column}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_case_reports_exactly_what_it_expects() {
    let cases = files("prio");
    assert!(!cases.is_empty(), "no diagnostics cases found");
    let scratch = common::scratch("diagnostics");
    let mut failures = Vec::new();
    for case in &cases {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        let result = expectation(&case.with_extension("expect")).and_then(|expected| {
            let reported = match expected.mode {
                Mode::Build => built(case, &scratch)?,
                mode => checked(case, mode)?,
            };
            let (reported, expected) = (sorted(reported), sorted(expected.findings));
            if reported == expected {
                Ok(())
            } else {
                Err(format!(
                    "reported:\n{}\nexpected:\n{}",
                    show(&reported),
                    show(&expected)
                ))
            }
        });
        if let Err(message) = result {
            failures.push(format!("--- {name}\n{message}"));
        }
    }
    // An expectation without its document tests nothing.
    for expect in files("expect") {
        if !expect.with_extension("prio").is_file() {
            failures.push(format!(
                "--- {}\nthere is no document of that name",
                expect.file_name().unwrap().to_string_lossy()
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

#[test]
fn every_documented_diagnostic_has_a_case() {
    let page = std::fs::read_to_string(common::workspace().join("docs/diagnostics.md")).unwrap();
    let documented: BTreeSet<String> = page
        .lines()
        .filter_map(|line| line.strip_prefix("| P"))
        .filter_map(|rest| rest.split(' ').next())
        .filter(|code| code.len() == 4 && code.bytes().all(|b| b.is_ascii_digit()))
        .map(|code| format!("P{code}"))
        .collect();
    assert!(
        documented.len() > 50,
        "docs/diagnostics.md was not read: {documented:?}"
    );
    let mut covered = BTreeSet::new();
    for expect in files("expect") {
        let expected = expectation(&expect).unwrap_or_else(|e| panic!("{e}"));
        covered.extend(expected.findings.into_iter().map(|(code, _, _)| code));
    }
    let exempt: BTreeSet<String> = NOT_PRODUCIBLE.iter().map(|code| code.to_string()).collect();
    let missing: Vec<&String> = documented
        .difference(&covered)
        .filter(|code| !exempt.contains(*code))
        .collect();
    assert!(
        missing.is_empty(),
        "documented diagnostics without a case under tests/diagnostics: {missing:?}"
    );
    let unknown: Vec<&String> = covered.difference(&documented).collect();
    assert!(
        unknown.is_empty(),
        "cases expect codes that docs/diagnostics.md does not document: {unknown:?}"
    );
    // The exemption holds only while it is needed.
    let needless: Vec<&String> = exempt.intersection(&covered).collect();
    assert!(
        needless.is_empty(),
        "exempt codes that have a case: {needless:?}"
    );
}
