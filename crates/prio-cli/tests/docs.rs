//! Checks that keep the documentation true.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

fn rust_sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
    {
        let path = entry.path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Diagnostic codes written as string literals in a text: "P1234".
fn codes_in(text: &str, quote: char) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let bytes = text.as_bytes();
    for at in 0..bytes.len().saturating_sub(6) {
        if bytes[at] == quote as u8
            && bytes[at + 1] == b'P'
            && bytes[at + 2..at + 6].iter().all(u8::is_ascii_digit)
            && bytes[at + 6] == quote as u8
        {
            found.insert(text[at + 1..at + 6].to_string());
        }
    }
    found
}

#[test]
fn diagnostics_are_documented() {
    let root = common::workspace();
    let mut files = Vec::new();
    for krate in ["prio-lang", "prio-cli", "prio-host", "prio-rt"] {
        rust_sources(&root.join("crates").join(krate).join("src"), &mut files);
    }
    let mut used = BTreeSet::new();
    for file in files {
        used.extend(codes_in(&std::fs::read_to_string(file).unwrap(), '"'));
    }
    let page = std::fs::read_to_string(root.join("docs/diagnostics.md")).unwrap();
    let documented: BTreeSet<String> = page
        .lines()
        .filter_map(|line| line.strip_prefix("| P"))
        .filter_map(|rest| rest.split(' ').next())
        .filter(|code| code.len() == 4 && code.bytes().all(|b| b.is_ascii_digit()))
        .map(|code| format!("P{code}"))
        .collect();
    let undocumented: Vec<&String> = used.difference(&documented).collect();
    let stale: Vec<&String> = documented.difference(&used).collect();
    assert!(
        undocumented.is_empty(),
        "codes used in the source but missing from docs/diagnostics.md: {undocumented:?}"
    );
    assert!(
        stale.is_empty(),
        "codes in docs/diagnostics.md that the source no longer uses: {stale:?}"
    );
}

#[test]
fn the_host_interface_document_lists_every_function() {
    let root = common::workspace();
    let page = std::fs::read_to_string(root.join("docs/spec/host-interface.md")).unwrap();
    let mut missing = Vec::new();
    for function in prio_rt::api::HOST_FUNCTIONS {
        let (namespace, name) = function.name.split_once('.').unwrap();
        // Methods of a handle are documented as `conn:name`.
        let as_method = prio_rt::api::HANDLE_METHODS
            .iter()
            .any(|(_, method, target)| {
                *target == function.name && page.contains(&format!("conn:{method}("))
            });
        let internal = matches!(function.name, "db.begin" | "db.commit" | "db.rollback");
        if !page.contains(&format!("`{namespace}.{name}")) && !as_method && !internal {
            missing.push(function.name);
        }
    }
    assert!(
        missing.is_empty(),
        "host functions missing from docs/spec/host-interface.md: {missing:?}"
    );
}

#[test]
fn the_script_specification_lists_the_library() {
    let root = common::workspace();
    let page = std::fs::read_to_string(root.join("docs/spec/script.md")).unwrap();
    let mut missing = Vec::new();
    for builtin in prio_rt::stdlib::BUILTINS {
        let short = builtin.name.rsplit('.').next().unwrap();
        if !page.contains(&format!("`{short}`")) {
            missing.push(builtin.name);
        }
    }
    for (name, _) in prio_rt::stdlib::CONSTANTS {
        let short = name.rsplit('.').next().unwrap();
        if !page.contains(&format!("`{short}`")) {
            missing.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        "library members missing from docs/spec/script.md: {missing:?}"
    );
}

fn files_with_extension(dir: &Path, extension: &str, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files_with_extension(&path, extension, out);
        } else if path.extension().is_some_and(|ext| ext == extension) {
            out.push(path);
        }
    }
}

#[test]
fn examples_check_and_are_formatted() {
    let root = common::workspace();
    let mut paths = Vec::new();
    files_with_extension(&root.join("examples"), "prio", &mut paths);
    paths.sort();
    assert!(!paths.is_empty(), "no examples found");
    let mut namespaces = BTreeSet::new();
    for path in paths {
        let (file, checked, warnings) = prio_cli::driver::load(&path)
            .unwrap_or_else(|error| panic!("{}:\n{}", path.display(), error.render()));
        assert!(warnings.is_empty(), "{}: {warnings:?}", path.display());
        assert!(
            namespaces.insert(checked.namespace.clone()),
            "{}: repeated example namespace {}",
            path.display(),
            checked.namespace
        );
        assert_eq!(
            prio_lang::fmt::format_document(&file, &checked.document),
            std::fs::read_to_string(&path).unwrap(),
            "{} is not in canonical form",
            path.display()
        );
    }
}

/// A link from one document of the repository to another leads somewhere:
/// the file is there, and so is the heading when the link names one.
#[test]
fn links_between_documents_resolve() {
    let root = common::workspace();
    let mut files = Vec::new();
    files_with_extension(&root.join("docs"), "md", &mut files);
    files_with_extension(&root.join("examples"), "md", &mut files);
    for name in ["README.md", "AGENTS.md", "NOTICE.md"] {
        files.push(root.join(name));
    }
    let outline = |path: &Path| {
        prio_host::modules::core::markdown_outline(&std::fs::read_to_string(path).unwrap())
    };
    let anchors = |path: &Path| -> BTreeSet<String> {
        outline(path)["headings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|heading| heading["anchor"].as_str().map(str::to_string))
            .collect()
    };
    let mut broken = Vec::new();
    let mut checked = 0;
    for file in &files {
        let here = file.strip_prefix(&root).unwrap().display().to_string();
        for link in outline(file)["links"].as_array().into_iter().flatten() {
            let target = link["target"].as_str().unwrap_or_default();
            // Links to other sites are not this test's business.
            if target.contains("://") || target.starts_with("mailto:") {
                continue;
            }
            let (path, anchor) = match target.split_once('#') {
                Some((path, anchor)) => (path, Some(anchor)),
                None => (target, None),
            };
            let resolved = if path.is_empty() {
                file.clone()
            } else {
                file.parent().unwrap().join(path)
            };
            checked += 1;
            if !resolved.exists() {
                broken.push(format!("{here}:{}: {target}: no such file", link["line"]));
                continue;
            }
            if let Some(anchor) = anchor
                && resolved.extension().is_some_and(|ext| ext == "md")
                && !anchors(&resolved).contains(anchor)
            {
                broken.push(format!(
                    "{here}:{}: {target}: no such heading",
                    link["line"]
                ));
            }
        }
    }
    assert!(checked > 30, "only {checked} links were found");
    assert!(broken.is_empty(), "\n{}", broken.join("\n"));
}

/// The extensions of what compilers and linkers produce.
const BUILD_OUTPUT: &[&str] = &[".o", ".a", ".so", ".rlib", ".rmeta", ".dylib", ".exe"];

/// Nothing a compiler produced is tracked: such files are derived, can
/// embed the paths of the machine that made them, and are never the
/// authority (AGENTS.md, invariant 7). Ignore rules keep them out; this
/// catches what an ignore rule did not.
#[test]
fn no_build_output_is_tracked() {
    let root = common::workspace();
    let listed = std::process::Command::new("git")
        .args(["-C", root.to_str().unwrap(), "ls-files", "-z"])
        .output()
        .expect("git is needed to list the tracked files");
    assert!(
        listed.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let mut found = Vec::new();
    for path in listed.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let path = String::from_utf8_lossy(path).into_owned();
        let named = BUILD_OUTPUT.iter().any(|ext| path.ends_with(ext));
        // An executable or object file of any name, by its first bytes.
        let content = std::fs::read(root.join(&path)).unwrap_or_default();
        let object = content.starts_with(b"\x7fELF") || content.starts_with(b"!<arch>\n");
        if named || object {
            found.push(path);
        }
    }
    assert!(found.is_empty(), "tracked build output: {found:?}");
}
