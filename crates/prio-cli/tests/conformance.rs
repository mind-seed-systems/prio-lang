//! The conformance suite.
//!
//! Every document under `tests/conformance` is a program together with what
//! it must do, stated in a record named `expect`:
//!
//! * `stdout` — the exact text the program prints;
//! * `status` — `completed` (the default) or `failed`;
//! * `error` — text the failure message must contain, when it fails;
//! * `lua` — `true` when the script is also valid Lua 5.4 whose behaviour
//!   Prio promises to match. Such a program is run under the reference Lua
//!   as well, and Lua must print the same text.
//!
//! Programs under `lua/` state Lua-compatible behaviour; programs under
//! `prio/` state behaviour that is Prio's own.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use prio_host::Outcome;
use prio_lang::SourceFile;
use prio_lang::check::check;
use prio_lang::doc::SectionKind;
use serde_json::Value as Json;

struct Case {
    path: PathBuf,
    name: String,
    stdout: String,
    status: String,
    error: Option<String>,
    lua: bool,
    input: Json,
    code: String,
    grants: Vec<String>,
}

fn load(path: &Path) -> Result<Case, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let file = SourceFile::load(&path.file_name().unwrap().to_string_lossy(), &bytes)
        .map_err(|e| e.to_string())?;
    let (checked, diagnostics) = check(&file);
    let Some(checked) = checked else {
        return Err(diagnostics
            .iter()
            .map(|d| d.render(&file))
            .collect::<Vec<_>>()
            .join("\n"));
    };
    let expect = checked
        .document
        .sections_of(SectionKind::Record)
        .find(|section| section.name.text == "expect")
        .ok_or("the document has no 'expect' record")?;
    let text = |key: &str| {
        expect
            .field(key)
            .and_then(|field| field.value.as_text())
            .map(str::to_string)
    };
    let mut stdout = text("stdout").unwrap_or_default();
    if !stdout.is_empty() {
        stdout.push('\n');
    }
    let code = checked
        .document
        .sections_of(SectionKind::Script)
        .filter_map(|section| section.code.as_ref())
        .map(|code| file.slice(code.span).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let input = match text("input") {
        Some(json) => {
            serde_json::from_str(&json).map_err(|e| format!("'input' is not JSON: {e}"))?
        }
        None => Json::Null,
    };
    Ok(Case {
        path: path.to_path_buf(),
        name: path.file_stem().unwrap().to_string_lossy().into_owned(),
        stdout,
        status: text("status").unwrap_or_else(|| "completed".to_string()),
        error: text("error"),
        lua: text("lua").as_deref() == Some("true"),
        input,
        code,
        grants: checked
            .subagents
            .first()
            .map(|agent| agent.capabilities.clone())
            .unwrap_or_default(),
    })
}

fn find_lua() -> Option<PathBuf> {
    let lua = prio_host::sandbox::find_program("lua")?;
    let version = Command::new(&lua).arg("-v").output().ok()?;
    let banner = format!(
        "{}{}",
        String::from_utf8_lossy(&version.stdout),
        String::from_utf8_lossy(&version.stderr)
    );
    if banner.contains("Lua 5.4") {
        Some(lua)
    } else {
        None
    }
}

/// The value as a Lua expression.
fn lua_literal(value: &Json) -> String {
    match value {
        Json::Null => "nil".to_string(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        Json::String(s) => format!("{s:?}"),
        Json::Array(items) => format!(
            "{{{}}}",
            items.iter().map(lua_literal).collect::<Vec<_>>().join(", ")
        ),
        Json::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("[{k:?}] = {}", lua_literal(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn run_case(case: &Case, scratch: &Path, lua: Option<&Path>) -> Result<(), String> {
    let output = common::build_file(&case.path, &scratch.join(&case.name))?;
    let grants: Vec<&str> = case.grants.iter().map(String::as_str).collect();
    let written = scratch.join(format!("{}-written", case.name));
    let (report, printed) =
        common::run_built_in(&output, case.input.clone(), &grants, Some(&written));
    match (&report.outcome, case.status.as_str()) {
        (Outcome::Completed { .. }, "completed") => {}
        (Outcome::Failed { message, .. }, "failed") => {
            if let Some(expected) = &case.error
                && !message.contains(expected)
            {
                return Err(format!(
                    "the failure message {message:?} does not contain {expected:?}"
                ));
            }
        }
        (outcome, expected) => {
            return Err(format!(
                "expected the run to be '{expected}', but it was: {outcome:?}\nstderr: {}\nprinted: {printed}",
                report.stderr
            ));
        }
    }
    if printed != case.stdout {
        return Err(format!(
            "prio printed:\n{printed}\nbut the expected output is:\n{}",
            case.stdout
        ));
    }
    if case.lua {
        let Some(lua) = lua else {
            return Ok(());
        };
        let script = scratch.join(format!("{}.lua", case.name));
        let program = format!("{}\nmain({})\n", case.code, lua_literal(&case.input));
        std::fs::write(&script, program).map_err(|e| e.to_string())?;
        let reference = Command::new(lua)
            .arg(&script)
            .output()
            .map_err(|e| e.to_string())?;
        let reference_out = String::from_utf8_lossy(&reference.stdout);
        if case.status == "completed" && !reference.status.success() {
            return Err(format!(
                "reference Lua failed: {}",
                String::from_utf8_lossy(&reference.stderr)
            ));
        }
        if reference_out != case.stdout {
            return Err(format!(
                "reference Lua printed:\n{reference_out}\nbut the expected output is:\n{}",
                case.stdout
            ));
        }
    }
    Ok(())
}

#[test]
fn conformance() {
    let root = common::workspace().join("tests").join("conformance");
    let mut paths = Vec::new();
    for group in ["lua", "prio"] {
        if !root.join(group).is_dir() {
            continue;
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(root.join(group))
            .expect("the conformance directory")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "prio"))
            .collect();
        entries.sort();
        paths.extend(entries);
    }
    assert!(!paths.is_empty(), "no conformance programs found");
    let lua = find_lua();
    if lua.is_none() {
        assert!(
            std::env::var_os("PRIO_REQUIRE_LUA").is_none(),
            "PRIO_REQUIRE_LUA is set but no Lua 5.4 interpreter is on the search path"
        );
        eprintln!(
            "note: no Lua 5.4 interpreter found; the comparison with reference Lua is NOT run"
        );
    }
    let scratch = common::scratch("conformance");
    let failures = Mutex::new(Vec::new());
    let next = Mutex::new(0usize);
    let compared = Mutex::new(0usize);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().min(6))
        .unwrap_or(2);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = {
                        let mut next = next.lock().unwrap();
                        let index = *next;
                        *next += 1;
                        index
                    };
                    let Some(path) = paths.get(index) else { break };
                    let label = path
                        .strip_prefix(&root)
                        .unwrap_or(path)
                        .display()
                        .to_string();
                    let result = load(path).and_then(|case| {
                        if case.lua && lua.is_some() {
                            *compared.lock().unwrap() += 1;
                        }
                        run_case(&case, &scratch, lua.as_deref())
                    });
                    if let Err(message) = result {
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("--- {label}\n{message}"));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    eprintln!(
        "conformance: {} programs, {} compared with reference Lua, {} failed",
        paths.len(),
        compared.into_inner().unwrap(),
        failures.len()
    );
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}
