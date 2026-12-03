//! The document-level part of local function imports.

use std::collections::{BTreeMap, BTreeSet};

use crate::diag::Diagnostic;
use crate::doc::{Document, Section, SectionKind, is_key, is_name};
use crate::source::Span;

#[derive(Debug)]
pub struct Import<'a> {
    pub alias: &'a str,
    pub package: &'a str,
    pub module: &'a str,
    pub span: Span,
}

fn lua_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && bytes.all(|c| c == b'_' || c.is_ascii_alphanumeric())
        && ![
            "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto",
            "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until",
            "while",
        ]
        .contains(&name)
}

fn fields(section: &Section, allowed: &[&str], diags: &mut Vec<Diagnostic>) {
    for field in &section.fields {
        if !allowed.contains(&field.key.text.as_str()) {
            diags.push(Diagnostic::error(
                "P0031",
                field.key.span,
                format!(
                    "unknown {} field '{}'",
                    section.kind.as_str(),
                    field.key.text
                ),
            ));
        }
    }
}

pub fn declarations<'a>(document: &'a Document, diags: &mut Vec<Diagnostic>) -> Vec<Import<'a>> {
    let mut imports = Vec::new();
    for section in document.sections_of(SectionKind::Import) {
        fields(section, &["package", "module"], diags);
        let alias = section.name.text.as_str();
        if !lua_name(alias) || super::script::reserved_import_alias(alias) {
            diags.push(Diagnostic::error(
                "P0031",
                section.name.span,
                format!("'{alias}' cannot be used as an import alias"),
            ));
        }
        let package = section.field("package").and_then(|f| f.value.as_text());
        let module = section.field("module").and_then(|f| f.value.as_text());
        match (package.filter(|p| is_key(p)), module.filter(|m| is_name(m))) {
            (Some(package), Some(module)) => imports.push(Import {
                alias,
                package,
                module,
                span: section.span,
            }),
            _ => diags.push(Diagnostic::error(
                "P0031",
                section.span,
                "an import needs a package alias and a module name",
            )),
        }
    }
    imports
}

pub(super) fn exports<'a>(
    document: &'a Document,
    library: bool,
    diags: &mut Vec<Diagnostic>,
) -> BTreeMap<&'a str, Span> {
    let mut names = BTreeMap::new();
    let mut seen = BTreeSet::new();
    if library {
        for section in &document.sections {
            if matches!(section.kind, SectionKind::Subagent | SectionKind::Index) {
                diags.push(Diagnostic::error(
                    "P0032",
                    section.span,
                    "an importable library cannot declare a subagent or an index",
                ));
            }
        }
    }
    for section in document.sections_of(SectionKind::Export) {
        fields(section, &["functions"], diags);
        if !library || section.name.text != "public" {
            diags.push(Diagnostic::error(
                "P0032",
                section.span,
                "'## export public' belongs in a package library",
            ));
            continue;
        }
        match section.field("functions").and_then(|f| f.value.as_list()) {
            Some(items) => {
                for item in items {
                    match item.as_text().filter(|name| lua_name(name)) {
                        Some(name) if seen.insert(name) => {
                            names.insert(name, item.span);
                        }
                        _ => diags.push(Diagnostic::error(
                            "P0032",
                            item.span,
                            "an export must name a unique bare function identifier",
                        )),
                    }
                }
            }
            None => diags.push(Diagnostic::error(
                "P0032",
                section.span,
                "an export needs a list of functions",
            )),
        }
    }
    if library && document.sections_of(SectionKind::Export).next().is_none() {
        diags.push(Diagnostic::error(
            "P0032",
            document.title_span,
            "a package library needs an '## export public' section",
        ));
    }
    names
}
