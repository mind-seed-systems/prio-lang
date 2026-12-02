//! Checks that keep the documentation true.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use prio_host::modules::core::markdown_outline;
use prio_lang::SourceFile;
use prio_lang::check::check;
use prio_lang::diag::printable;
use prio_lang::doc::SectionKind;
use serde_json::Value as Json;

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

fn git_paths(root: &Path, include_untracked: bool) -> BTreeSet<PathBuf> {
    let mut list = std::process::Command::new("git");
    list.current_dir(root).args(["ls-files", "-z", "--cached"]);
    if include_untracked {
        list.args(["--others", "--exclude-standard"]);
    }
    let listed = list
        .output()
        .expect("git is needed to list repository files");
    assert!(
        listed.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    std::str::from_utf8(&listed.stdout)
        .expect("repository paths are UTF-8")
        .split_terminator('\0')
        .map(PathBuf::from)
        .collect()
}

fn markdown_sources<'a>(
    root: &'a Path,
    paths: &'a BTreeSet<PathBuf>,
) -> impl Iterator<Item = &'a Path> {
    paths
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .filter(move |path| {
            root.join(path)
                .canonicalize()
                .is_ok_and(|source| source.starts_with(root) && source.is_file())
        })
        .map(PathBuf::as_path)
}

fn external_link(target: &str) -> bool {
    target.starts_with("//")
        || target.split_once(':').is_some_and(|(scheme, _)| {
            let mut chars = scheme.bytes();
            chars.next().is_some_and(|b| b.is_ascii_alphabetic())
                && chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        })
}

fn decode_link(part: &str) -> Option<String> {
    let mut encoded = part.bytes();
    let mut decoded = Vec::new();
    while let Some(mut byte) = encoded.next() {
        if byte == b'%' {
            let high = char::from(encoded.next()?).to_digit(16)? as u8;
            let low = char::from(encoded.next()?).to_digit(16)? as u8;
            byte = high * 16 + low;
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
}

fn resolve_path(from: &Path, to: &str) -> Option<PathBuf> {
    if to.is_empty() {
        return Some(from.to_path_buf());
    }
    let (parent, to) = match to.strip_prefix('/') {
        Some(to) => (Path::new(""), to),
        None => (from.parent()?, to),
    };
    let mut path = parent.to_path_buf();
    for part in Path::new(to).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            Component::ParentDir if path.pop() => {}
            _ => return None,
        }
    }
    Some(path)
}

fn heading_anchors(outline: &Json) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    for heading in outline["headings"].as_array().unwrap() {
        let base = heading["anchor"].as_str().unwrap();
        let mut anchor = base.to_owned();
        let mut suffix = 0;
        while !anchors.insert(anchor) {
            suffix += 1;
            anchor = format!("{base}-{suffix}");
        }
    }
    anchors
}

/// Check relative inline links and their Markdown heading fragments.
#[test]
fn links_between_documents_resolve() {
    let root = common::workspace();
    let paths = git_paths(&root, true);
    let directories: BTreeSet<_> = paths
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .collect();
    let outlines: BTreeMap<_, _> = markdown_sources(&root, &paths)
        .map(|path| {
            let text = std::fs::read_to_string(root.join(path)).unwrap();
            (path, markdown_outline(&text))
        })
        .collect();
    let anchors: BTreeMap<_, _> = outlines
        .iter()
        .map(|(&path, outline)| (path, heading_anchors(outline)))
        .collect();
    let mut broken = Vec::new();
    let mut checked = 0;
    for (file, outline) in &outlines {
        for link in outline["links"].as_array().unwrap() {
            let target = link["target"].as_str().unwrap();
            if external_link(target) {
                continue;
            }
            checked += 1;
            let (path, fragment) = target.split_once('#').unwrap_or((target, ""));
            let path = path.split_once('?').map_or(path, |(path, _)| path);
            let check = || {
                let path = decode_link(path).ok_or("invalid path encoding")?;
                let resolved = resolve_path(file, &path).ok_or("path leaves the repository")?;
                if !(paths.contains(&resolved) || directories.contains(resolved.as_path()))
                    || !root
                        .join(&resolved)
                        .canonicalize()
                        .is_ok_and(|target| target.starts_with(&root))
                {
                    return Err("no such repository file or directory");
                }
                let fragment = decode_link(fragment).ok_or("invalid fragment encoding")?;
                if !fragment.is_empty()
                    && let Some(headings) = anchors.get(resolved.as_path())
                    && !headings.contains(&fragment)
                {
                    return Err("no such heading");
                }
                Ok(())
            };
            if let Err(reason) = check() {
                broken.push(format!(
                    "{}:{}: {target}: {reason}",
                    printable(&file.to_string_lossy()),
                    link["line"],
                    target = printable(target)
                ));
            }
        }
    }
    assert!(checked > 30, "only {checked} links were found");
    assert!(broken.is_empty(), "\n{}", broken.join("\n"));
}

struct Fence<'a> {
    info: &'a str,
    line: usize,
    body: Option<&'a str>,
}

fn markdown_fences(text: &str) -> Vec<Fence<'_>> {
    let mut fences: Vec<Fence<'_>> = Vec::new();
    let mut open: Option<(u8, usize, usize)> = None;
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += line.len();
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent > 3 {
            continue;
        }
        let line = &line[indent..];
        let Some(&marker @ (b'`' | b'~')) = line.as_bytes().first() else {
            continue;
        };
        let count = line.bytes().take_while(|&b| b == marker).count();
        if count < 3 {
            continue;
        }
        let info = line[count..].trim();
        match open {
            Some((opening, minimum, content_start))
                if marker == opening && count >= minimum && info.is_empty() =>
            {
                fences.last_mut().unwrap().body = Some(&text[content_start..line_start]);
                open = None;
            }
            None if marker == b'~' || !info.contains('`') => {
                fences.push(Fence {
                    info,
                    line: index + 1,
                    body: None,
                });
                open = Some((marker, count, offset));
            }
            _ => {}
        }
    }
    fences
}

fn check_data_snippet(label: &str, body: &str) -> Result<(), String> {
    let file = SourceFile::load(label, body.as_bytes()).map_err(|error| error.to_string())?;
    let (checked, diagnostics) = prio_lang::with_deep_stack(|| check(&file));
    if !diagnostics.is_empty() {
        return Err(diagnostics
            .iter()
            .map(|diagnostic| diagnostic.render(&file))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let checked = checked.expect("checking without diagnostics yields a document");
    if checked
        .document
        .sections
        .iter()
        .any(|section| matches!(section.kind, SectionKind::Script | SectionKind::Subagent))
    {
        return Err("scripted documents must mirror a public example source".into());
    }
    Ok(())
}

fn check_prio_fence(
    root: &Path,
    paths: &BTreeSet<PathBuf>,
    fence: Fence<'_>,
    label: &str,
) -> Result<(), String> {
    let body = fence.body.ok_or("unclosed Prio fence")?;
    let first = body
        .lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty() && !line.starts_with('>'))
        .ok_or("empty Prio fence")?;
    let annotation = fence.info.strip_prefix("prio").unwrap().trim();
    if let Some(mirror) = annotation.strip_prefix("example=") {
        let path = Path::new(mirror);
        let source = root.join(path);
        if !path.starts_with("examples")
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || path.extension().is_none_or(|ext| ext != "prio")
            || !paths.contains(path)
            || !source
                .canonicalize()
                .is_ok_and(|resolved| resolved == source)
        {
            return Err("example= requires a .prio source under examples/".into());
        }
        let expected = std::fs::read_to_string(source).map_err(|error| error.to_string())?;
        if body != expected {
            return Err(format!("snippet differs from {}", printable(mirror)));
        }
        return Ok(());
    }
    match annotation {
        "check" => check_data_snippet(label, body),
        "fragment" if !first.starts_with("# ") && !first.starts_with('@') => Ok(()),
        "fragment" => Err("complete documents and PNBS blocks need their own annotation".into()),
        "pnbs" if first.starts_with('@') => Ok(()),
        "pnbs" => Err("a PNBS block starts with a native block marker".into()),
        _ => Err("annotate Prio fences with example=<path>, check, fragment or pnbs".into()),
    }
}

/// Complete runnable documents mirror the examples whose native runs the
/// example and integration suites verify. The remaining fences declare
/// explicitly which ones exercise the checker and which are explanatory.
#[test]
fn embedded_prio_is_current_and_identified() {
    let root = common::workspace();
    let paths = git_paths(&root, true);
    let mut failures = Vec::new();
    let mut checked = 0;
    for page in markdown_sources(&root, &paths) {
        let text = std::fs::read_to_string(root.join(page)).unwrap();
        for fence in markdown_fences(&text) {
            if fence.info.split_whitespace().next() != Some("prio") {
                continue;
            }
            checked += 1;
            let label = format!("{}:{}", printable(&page.to_string_lossy()), fence.line);
            if let Err(error) = check_prio_fence(&root, &paths, fence, &label) {
                failures.push(format!("{label}: {error}"));
            }
        }
    }
    assert!(checked > 0, "no embedded Prio fences found");
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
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
    let mut found = Vec::new();
    for path in git_paths(&root, false) {
        let named = BUILD_OUTPUT
            .iter()
            .any(|ext| path.to_string_lossy().ends_with(ext));
        // An executable or object file of any name, by its first bytes.
        let content = std::fs::read(root.join(&path)).unwrap_or_default();
        let object = content.starts_with(b"\x7fELF") || content.starts_with(b"!<arch>\n");
        if named || object {
            found.push(path);
        }
    }
    assert!(found.is_empty(), "tracked build output: {found:?}");
}
