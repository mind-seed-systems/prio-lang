//! Static checks of a document: the header, every section's fields, schemas,
//! typed records, index declarations, subagent contracts and scripts.
//!
//! Checking never executes a script.

pub mod imports;
pub mod script;

use std::collections::HashSet;

use crate::data::{self, Data};
use crate::diag::Diagnostic;
use crate::doc::{
    Document, Field, Section, SectionKind, Value, ValueKind, is_name, parse_document,
};
use crate::hir::{FuncId, HostUse, Module, VarKind};
use crate::source::{SourceFile, Span};
use crate::types::{Schema, SchemaField, Type};

/// The capability classes a subagent can request.
pub const CAPABILITY_CLASSES: [(&str, bool); 15] = [
    ("db", true),
    ("index.read", false),
    ("index.query", true),
    ("index.history", true),
    ("index.write", false),
    ("github.read", true),
    ("git.read", true),
    ("git.content", true),
    ("github.issues", true),
    ("github.pulls", true),
    ("fs.read", true),
    ("clock", false),
    ("out.write", false),
    ("subagent.discover", false),
    ("subagent.invoke", true),
];

/// Splits `class:argument` into its parts.
pub fn split_capability(capability: &str) -> (&str, Option<&str>) {
    match capability.split_once(':') {
        Some((class, argument)) => (class, Some(argument)),
        None => (capability, None),
    }
}

/// A subagent contract.
#[derive(Debug, Clone, PartialEq)]
pub struct Subagent {
    pub name: String,
    pub span: Span,
    pub version: String,
    pub purpose: String,
    pub entry: String,
    pub entry_func: Option<FuncId>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub dependencies: Vec<String>,
    pub capabilities: Vec<String>,
    pub state: Vec<String>,
    pub lifecycle: String,
    pub errors: Vec<String>,
    pub cancellation: String,
    pub timeout_seconds: Option<u64>,
    pub memory_bytes: Option<u64>,
}

impl Subagent {
    /// The contract as data, as manifests and discovery present it.
    pub fn to_data(&self, namespace: &str) -> Data {
        let optional = |value: &Option<String>| value.clone().map(Data::Str).unwrap_or(Data::Null);
        let number = |value: Option<u64>| value.map(|n| Data::Int(n as i64)).unwrap_or(Data::Null);
        Data::record(vec![
            ("namespace", Data::str(namespace)),
            ("name", Data::str(&self.name)),
            ("version", Data::str(&self.version)),
            ("purpose", Data::str(&self.purpose)),
            ("entry", Data::str(&self.entry)),
            ("input", optional(&self.input)),
            ("output", optional(&self.output)),
            ("dependencies", Data::list_of_strings(&self.dependencies)),
            ("capabilities", Data::list_of_strings(&self.capabilities)),
            ("state", Data::list_of_strings(&self.state)),
            ("lifecycle", Data::str(&self.lifecycle)),
            ("errors", Data::list_of_strings(&self.errors)),
            ("cancellation", Data::str(&self.cancellation)),
            ("timeout_seconds", number(self.timeout_seconds)),
            ("memory_bytes", number(self.memory_bytes)),
        ])
    }
}

/// An index declaration: what to read and how.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDecl {
    pub name: String,
    pub span: Span,
    /// `fs`, `github` or `local-git`.
    pub source: String,
    /// For `fs`: the directory, relative to the document.
    pub root: Option<String>,
    /// For `github`: the owner and the repositories (`*` for all).
    pub owner: Option<String>,
    pub repos: Vec<String>,
    /// For `github`: which kinds of work-management evidence to read.
    pub work: Vec<String>,
    /// For `local-git`: the exact operator binding and its current digest.
    pub binding: Option<String>,
    pub binding_sha256: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub extract: Vec<String>,
    pub visibility: String,
    pub max_file_bytes: u64,
}

impl IndexDecl {
    pub fn to_data(&self) -> Data {
        let optional = |value: &Option<String>| value.clone().map(Data::Str).unwrap_or(Data::Null);
        let mut data = vec![
            ("name", Data::str(&self.name)),
            ("source", Data::str(&self.source)),
            ("root", optional(&self.root)),
            ("owner", optional(&self.owner)),
            ("repos", Data::list_of_strings(&self.repos)),
            ("work", Data::list_of_strings(&self.work)),
            ("include", Data::list_of_strings(&self.include)),
            ("exclude", Data::list_of_strings(&self.exclude)),
            ("extract", Data::list_of_strings(&self.extract)),
            ("visibility", Data::str(&self.visibility)),
            ("max_file_bytes", Data::Int(self.max_file_bytes as i64)),
        ];
        if self.source == "local-git" {
            data.push(("binding", optional(&self.binding)));
            data.push(("binding_sha256", optional(&self.binding_sha256)));
        }
        Data::record(data)
    }
}

/// Kinds of work-management evidence a GitHub index can read.
pub const WORK_KINDS: [&str; 6] = [
    "issues",
    "pulls",
    "branches",
    "runs",
    "releases",
    "milestones",
];

/// Extractors an index declaration can name.
pub const EXTRACTORS: [&str; 5] = ["text", "markdown", "structured", "rust", "prio"];

/// A knowledge record declared in a document.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: String,
    pub span: Span,
    pub schema: Option<String>,
    pub data: Data,
}

/// A document that passed its checks.
#[derive(Debug, Clone)]
pub struct Checked {
    pub language_version: &'static str,
    pub namespace: String,
    pub title: String,
    pub document: Document,
    pub module: Module,
    pub schemas: Vec<Schema>,
    pub subagents: Vec<Subagent>,
    pub indexes: Vec<IndexDecl>,
    pub records: Vec<Record>,
}

impl Checked {
    pub fn subagent(&self, name: &str) -> Option<&Subagent> {
        self.subagents.iter().find(|agent| agent.name == name)
    }

    pub fn schema(&self, name: &str) -> Option<&Schema> {
        self.schemas.iter().find(|schema| schema.name == name)
    }

    /// The schemas as data: name → fields.
    pub fn schemas_data(&self) -> Data {
        Data::Record(
            self.schemas
                .iter()
                .map(|schema| {
                    let mut fields: Vec<(String, Data)> = schema
                        .fields
                        .iter()
                        .map(|field| (field.name.clone(), Data::Str(field.ty.render())))
                        .collect();
                    if let Some(rest) = &schema.rest {
                        fields.push(("*".to_string(), Data::Str(rest.render())));
                    }
                    (schema.name.clone(), Data::Record(fields))
                })
                .collect(),
        )
    }

    /// The declared records as data, each with its identity.
    pub fn records_data(&self) -> Data {
        Data::List(
            self.records
                .iter()
                .map(|record| {
                    Data::record(vec![
                        ("id", Data::str(&record.id)),
                        (
                            "schema",
                            record.schema.clone().map(Data::Str).unwrap_or(Data::Null),
                        ),
                        ("data", record.data.clone()),
                    ])
                })
                .collect(),
        )
    }
}

/// Parses and checks a document. The result is present when there are no
/// errors; warnings do not prevent it.
pub fn check(file: &SourceFile) -> (Option<Checked>, Vec<Diagnostic>) {
    let (document, mut diags) = parse_document(file);
    let declarations = imports::declarations(&document, &mut diags);
    for declaration in declarations {
        diags.push(Diagnostic::error(
            "P0033",
            declaration.span,
            "imports need an explicit locked package context",
        ));
    }
    let input = script::ScriptInput {
        file,
        document: &document,
        source: 0,
        library: false,
        bindings: Default::default(),
    };
    let module = script::check_scripts(&[input], &mut diags);
    check_document(document, Some(module), diags, 0)
}

/// Checks a resolved group of documents. Dependencies precede importers,
/// with source zero reserved for the selected document.
pub fn check_linked(inputs: &[script::ScriptInput<'_>]) -> (Option<Checked>, Vec<Diagnostic>) {
    let entry = inputs
        .iter()
        .find(|input| input.source == 0)
        .expect("a selected document");
    let mut diags = Vec::new();
    let module = script::check_scripts(inputs, &mut diags);
    for library in inputs.iter().filter(|input| input.source != 0) {
        let (_, diagnostics) =
            check_document(library.document.clone(), None, Vec::new(), library.source);
        diags.extend(diagnostics);
    }
    check_document(entry.document.clone(), Some(module), diags, 0)
}

/// Reads declarations without opening a package. A modular document has no
/// checked entry point in this view and cannot be compiled from it.
pub fn inspect_document(file: &SourceFile) -> (Option<Checked>, Vec<Diagnostic>) {
    let (document, mut diags) = parse_document(file);
    let library = document.sections_of(SectionKind::Export).next().is_some();
    if !library && document.sections_of(SectionKind::Import).next().is_none() {
        return check(file);
    }
    imports::declarations(&document, &mut diags);
    imports::exports(&document, library, &mut diags);
    check_document(document, None, diags, 0)
}

/// Checking the records of an inspected document exceeded the caller's budget.
#[derive(Debug)]
pub struct RecordCheckLimit;

/// Checks parsed declarations under a record-check budget. Scripts stay inert
/// and package imports remain unresolved.
pub fn inspect_parsed_declarations(
    document: Document,
    mut diags: Vec<Diagnostic>,
    record_check_budget: usize,
) -> Result<(Option<Checked>, Vec<Diagnostic>), RecordCheckLimit> {
    let library = document.sections_of(SectionKind::Export).next().is_some();
    imports::declarations(&document, &mut diags);
    imports::exports(&document, library, &mut diags);
    check_document_with_budget(document, None, diags, 0, Some(record_check_budget))
}

fn check_document(
    document: Document,
    module: Option<Module>,
    diags: Vec<Diagnostic>,
    source: u32,
) -> (Option<Checked>, Vec<Diagnostic>) {
    check_document_with_budget(document, module, diags, source, None)
        .expect("unbounded record checking cannot exhaust a budget")
}

fn check_document_with_budget(
    document: Document,
    module: Option<Module>,
    mut diags: Vec<Diagnostic>,
    source: u32,
    mut record_check_budget: Option<usize>,
) -> Result<(Option<Checked>, Vec<Diagnostic>), RecordCheckLimit> {
    let structure_start = diags.len();
    let language_version = document
        .language_version()
        .map_err(|diagnostic| diags.push(diagnostic))
        .ok();
    let mut checker = Checker {
        diags: &mut diags,
        namespace: String::new(),
    };
    checker.header(&document);
    let namespace = checker.namespace.clone();
    let schemas = checker.schemas(&document);
    let records = checker.records(&document, &schemas, &mut record_check_budget)?;
    let indexes = checker.indexes(&document);
    let subagents = checker.subagents(&document, module.as_ref(), &schemas, &indexes);
    for section in &document.sections {
        if section.kind == SectionKind::Script {
            checker.unknown_fields(section, &[]);
        }
    }
    for diagnostic in &mut diags[structure_start..] {
        if diagnostic.span.source == 0 {
            diagnostic.span.source = source;
        }
    }
    diags.sort_by_key(|d| (d.span.source, d.span.start, d.code));
    if crate::diag::has_errors(&diags) {
        return Ok((None, diags));
    }
    let checked = language_version.map(|language_version| Checked {
        language_version,
        namespace,
        title: document.title.clone(),
        document,
        module: module.unwrap_or_default(),
        schemas,
        subagents,
        indexes,
        records,
    });
    Ok((checked, diags))
}

struct Checker<'a> {
    diags: &'a mut Vec<Diagnostic>,
    namespace: String,
}

impl Checker<'_> {
    fn error(&mut self, code: &'static str, span: Span, message: impl Into<String>) {
        self.diags.push(Diagnostic::error(code, span, message));
    }

    fn warning(&mut self, code: &'static str, span: Span, message: impl Into<String>) {
        self.diags.push(Diagnostic::warning(code, span, message));
    }

    fn header(&mut self, document: &Document) {
        match document.field("namespace") {
            Some(field) => match field.value.as_text() {
                Some(namespace) if is_name(namespace) => self.namespace = namespace.to_string(),
                _ => self.error(
                    "P0021",
                    field.value.span,
                    "'namespace' must be a dotted name such as team.project",
                ),
            },
            None => self.error(
                "P0021",
                document.title_span,
                "the document has no namespace; add 'namespace: some.name'",
            ),
        }
        for field in &document.fields {
            let key = field.key.text.as_str();
            if !matches!(key, "prio" | "namespace" | "description") && !key.starts_with("x-") {
                self.error(
                    "P0022",
                    field.key.span,
                    format!(
                        "unknown header field '{key}'; expected prio, namespace or description"
                    ),
                );
            }
        }
        if let Some(field) = document.field("description")
            && field.value.as_str().is_none()
        {
            self.error("P0024", field.value.span, "'description' must be a string");
        }
    }

    fn unknown_fields(&mut self, section: &Section, known: &[&str]) {
        for field in &section.fields {
            let key = field.key.text.as_str();
            if !known.contains(&key) && !key.starts_with("x-") {
                let expected = if known.is_empty() {
                    "it takes no fields".to_string()
                } else {
                    format!("expected one of: {}", known.join(", "))
                };
                self.error(
                    "P0023",
                    field.key.span,
                    format!(
                        "unknown field '{}' in a {} section; {}",
                        key,
                        section.kind.as_str(),
                        expected
                    ),
                );
            }
        }
    }

    fn text(&mut self, section: &Section, key: &str, required: bool) -> Option<String> {
        match section.field(key) {
            Some(field) => match field.value.as_text() {
                Some(text) => Some(text.to_string()),
                None => {
                    self.error(
                        "P0024",
                        field.value.span,
                        format!("'{}' must be a string, not {}", key, field.value.describe()),
                    );
                    None
                }
            },
            None => {
                if required {
                    self.error(
                        "P0025",
                        section.span,
                        format!(
                            "{} '{}' has no '{}' field",
                            section.kind.as_str(),
                            section.name.text,
                            key
                        ),
                    );
                }
                None
            }
        }
    }

    fn text_list(&mut self, section: &Section, key: &str) -> Vec<(String, Span)> {
        let Some(field) = section.field(key) else {
            return Vec::new();
        };
        let Some(items) = field.value.as_list() else {
            self.error(
                "P0024",
                field.value.span,
                format!("'{}' must be a list, not {}", key, field.value.describe()),
            );
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            match item.as_text() {
                Some(text) => out.push((text.to_string(), item.span)),
                None => self.error(
                    "P0024",
                    item.span,
                    format!(
                        "items of '{}' must be strings, not {}",
                        key,
                        item.describe()
                    ),
                ),
            }
        }
        out
    }

    // ----- schemas ------------------------------------------------------

    fn schemas(&mut self, document: &Document) -> Vec<Schema> {
        let mut schemas = Vec::new();
        for section in document.sections_of(SectionKind::Schema) {
            let mut fields = Vec::new();
            let mut rest = None;
            for field in &section.fields {
                let ValueKind::Type(ty) = &field.value.kind else {
                    self.error(
                        "P3200",
                        field.value.span,
                        "a schema field needs a type on its line",
                    );
                    continue;
                };
                if field.key.text == "*" {
                    rest = Some(ty.clone());
                } else {
                    fields.push(SchemaField {
                        name: field.key.text.clone(),
                        ty: ty.clone(),
                        span: field.value.span,
                    });
                }
            }
            schemas.push(Schema {
                name: section.name.text.clone(),
                fields,
                rest,
                span: section.name.span,
            });
        }
        let names: HashSet<String> = schemas.iter().map(|schema| schema.name.clone()).collect();
        for schema in &schemas {
            for (ty, span) in schema
                .fields
                .iter()
                .map(|f| (&f.ty, f.span))
                .chain(schema.rest.iter().map(|ty| (ty, schema.span)))
            {
                let mut referenced = Vec::new();
                ty.named(&mut referenced);
                for name in referenced {
                    if !names.contains(&name) {
                        self.error(
                            "P3201",
                            span,
                            format!("schema '{}' refers to '{}', which is not a schema of this document", schema.name, name),
                        );
                    }
                }
            }
        }
        schemas
    }

    // ----- records ------------------------------------------------------

    fn records(
        &mut self,
        document: &Document,
        schemas: &[Schema],
        budget: &mut Option<usize>,
    ) -> Result<Vec<Record>, RecordCheckLimit> {
        let ids: HashSet<&str> = document
            .sections_of(SectionKind::Record)
            .map(|section| section.name.text.as_str())
            .collect();
        let mut records = Vec::new();
        for section in document.sections_of(SectionKind::Record) {
            if section.name.text.is_empty() {
                continue;
            }
            if section.schema.is_some() {
                spend_record_work(budget, schemas.len())?;
            }
            let schema = match &section.schema {
                Some(name) => match schemas.iter().find(|schema| schema.name == name.text) {
                    Some(schema) => Some(schema),
                    None => {
                        self.error(
                            "P3300",
                            name.span,
                            format!("'{}' is not a schema of this document", name.text),
                        );
                        None
                    }
                },
                None => None,
            };
            if let Some(schema) = schema {
                self.record_against_schema(section, schema, schemas, budget)?;
            }
            for field in &section.fields {
                self.references(&field.value, &ids);
            }
            let data = Data::Record(
                section
                    .fields
                    .iter()
                    .filter(|field| field.value.kind != ValueKind::Null)
                    .map(|field| {
                        (
                            field.key.text.clone(),
                            data::from_value(&field.value, &self.namespace),
                        )
                    })
                    .collect(),
            );
            records.push(Record {
                id: section.name.text.clone(),
                span: section.name.span,
                schema: section.schema.as_ref().map(|name| name.text.clone()),
                data,
            });
        }
        Ok(records)
    }

    fn references(&mut self, value: &Value, ids: &HashSet<&str>) {
        match &value.kind {
            ValueKind::Ref(reference)
                if reference.namespace.is_none() && !ids.contains(reference.id.as_str()) =>
            {
                self.warning(
                    "P3302",
                    value.span,
                    format!(
                        "'@{}' does not name a record of this document",
                        reference.id
                    ),
                );
            }
            ValueKind::List(items) => items.iter().for_each(|item| self.references(item, ids)),
            ValueKind::Record(fields) => fields
                .iter()
                .for_each(|(_, item)| self.references(item, ids)),
            _ => {}
        }
    }

    fn record_against_schema(
        &mut self,
        section: &Section,
        schema: &Schema,
        schemas: &[Schema],
        budget: &mut Option<usize>,
    ) -> Result<(), RecordCheckLimit> {
        let fields: Vec<(&str, Span, &Value)> = section
            .fields
            .iter()
            .map(|field| (field.key.text.as_str(), field.key.span, &field.value))
            .collect();
        for (message, span) in conforms_fields(&fields, section.span, schema, schemas, budget)? {
            self.error("P3301", span, message);
        }
        Ok(())
    }

    // ----- index declarations -------------------------------------------

    fn indexes(&mut self, document: &Document) -> Vec<IndexDecl> {
        let mut indexes = Vec::new();
        for section in document.sections_of(SectionKind::Index) {
            self.unknown_fields(
                section,
                &[
                    "source",
                    "root",
                    "owner",
                    "repos",
                    "work",
                    "binding",
                    "binding-sha256",
                    "include",
                    "exclude",
                    "extract",
                    "visibility",
                    "max-file-bytes",
                ],
            );
            let source = self.text(section, "source", true).unwrap_or_default();
            let root = self.text(section, "root", false);
            let owner = self.text(section, "owner", false);
            let binding = self.text(section, "binding", false);
            let binding_sha256 = self.text(section, "binding-sha256", false);
            let repos: Vec<String> = self
                .text_list(section, "repos")
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            match source.as_str() {
                // A field that is there with the wrong kind of value was
                // reported as that; it is not also missing.
                "fs" => {
                    if section.field("root").is_none() {
                        self.error(
                            "P3101",
                            section.span,
                            "an fs index needs 'root', the directory to read",
                        );
                    }
                    for key in ["owner", "repos", "work"] {
                        if let Some(field) = section.field(key) {
                            self.error(
                                "P3101",
                                field.key.span,
                                format!("'{key}' applies to github indexes only"),
                            );
                        }
                    }
                }
                "github" => {
                    if section.field("owner").is_none() {
                        self.error("P3101", section.span, "a github index needs 'owner'");
                    }
                    let listed = section.field("repos").map(|field| field.value.as_list());
                    if matches!(listed, None | Some(Some([]))) {
                        self.error(
                            "P3101",
                            section.span,
                            "a github index needs 'repos': a list of repository names, or [\"*\"] for all",
                        );
                    }
                    if let Some(field) = section.field("root") {
                        self.error("P3101", field.key.span, "'root' applies to fs indexes only");
                    }
                }
                "local-git" => {
                    if !binding.as_deref().is_some_and(|id| {
                        (1..=128).contains(&id.len())
                            && id
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                    }) {
                        let span = section
                            .field("binding")
                            .map_or(section.span, |field| field.value.span);
                        self.error(
                            "P3101",
                            span,
                            "a local Git index needs one exact 'binding' identifier",
                        );
                    }
                    if !binding_sha256.as_deref().is_some_and(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    }) {
                        let span = section
                            .field("binding-sha256")
                            .map_or(section.span, |field| field.value.span);
                        self.error(
                            "P3101",
                            span,
                            "a local Git index needs a lowercase 'binding-sha256' digest",
                        );
                    }
                    for key in ["root", "owner", "repos", "work", "include", "exclude"] {
                        if let Some(field) = section.field(key) {
                            self.error(
                                "P3101",
                                field.key.span,
                                format!("'{key}' does not apply to a local Git index; the operator binding owns the complete selection"),
                            );
                        }
                    }
                }
                "" => {}
                other => {
                    let span = section
                        .field("source")
                        .map(|f| f.value.span)
                        .unwrap_or(section.span);
                    self.error(
                        "P3100",
                        span,
                        format!("unknown index source '{other}'; expected fs, github or local-git"),
                    );
                }
            }
            if matches!(source.as_str(), "fs" | "github") {
                for key in ["binding", "binding-sha256"] {
                    if let Some(field) = section.field(key) {
                        self.error(
                            "P3101",
                            field.key.span,
                            format!("'{key}' applies to local-git indexes only"),
                        );
                    }
                }
            }
            let checked_list =
                |checker: &mut Checker<'_>, key: &str, allowed: &[&str]| -> Vec<String> {
                    let mut out = Vec::new();
                    for (item, span) in checker.text_list(section, key) {
                        if allowed.contains(&item.as_str()) {
                            out.push(item);
                        } else {
                            checker.error(
                                "P3102",
                                span,
                                format!(
                                    "unknown {} '{}'; expected one of: {}",
                                    key,
                                    item,
                                    allowed.join(", ")
                                ),
                            );
                        }
                    }
                    out
                };
            let work = checked_list(self, "work", &WORK_KINDS);
            let mut extract = checked_list(self, "extract", &EXTRACTORS);
            if extract.is_empty() {
                extract.push("text".to_string());
            }
            let visibility = self
                .text(section, "visibility", false)
                .unwrap_or_else(|| "private".to_string());
            if !matches!(visibility.as_str(), "private" | "public") {
                let span = section
                    .field("visibility")
                    .map(|f| f.value.span)
                    .unwrap_or(section.span);
                self.error("P3102", span, "'visibility' is private or public");
            }
            let max_file_bytes = match section.field("max-file-bytes") {
                Some(field) => match field.value.kind {
                    ValueKind::Int(n) if n > 0 => n as u64,
                    _ => {
                        self.error(
                            "P0024",
                            field.value.span,
                            "'max-file-bytes' must be a positive integer",
                        );
                        0
                    }
                },
                None => 1 << 20,
            };
            indexes.push(IndexDecl {
                name: section.name.text.clone(),
                span: section.name.span,
                source,
                root,
                owner,
                repos,
                work,
                binding,
                binding_sha256,
                include: self
                    .text_list(section, "include")
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect(),
                exclude: self
                    .text_list(section, "exclude")
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect(),
                extract,
                visibility,
                max_file_bytes,
            });
        }
        indexes
    }

    // ----- subagents ----------------------------------------------------

    fn subagents(
        &mut self,
        document: &Document,
        module: Option<&Module>,
        schemas: &[Schema],
        indexes: &[IndexDecl],
    ) -> Vec<Subagent> {
        let mut subagents = Vec::new();
        for section in document.sections_of(SectionKind::Subagent) {
            self.unknown_fields(
                section,
                &[
                    "version",
                    "purpose",
                    "entry",
                    "input",
                    "output",
                    "dependencies",
                    "capabilities",
                    "state",
                    "lifecycle",
                    "errors",
                    "cancellation",
                    "timeout",
                    "memory",
                ],
            );
            let version = self.text(section, "version", true).unwrap_or_default();
            if !version.is_empty() && !is_version(&version) {
                let span = section
                    .field("version")
                    .map(|f| f.value.span)
                    .unwrap_or(section.span);
                self.error(
                    "P3002",
                    span,
                    "'version' must have the form MAJOR.MINOR.PATCH, for example 0.1.0",
                );
            }
            let purpose = self.text(section, "purpose", true).unwrap_or_default();
            let entry = self.text(section, "entry", true).unwrap_or_default();
            let entry_func = module
                .filter(|_| !entry.is_empty())
                .and_then(|module| self.entry(section, &entry, module));
            let schema_ref = |checker: &mut Checker<'_>, key: &str| -> Option<String> {
                let name = checker.text(section, key, false)?;
                if !schemas.iter().any(|schema| schema.name == name) {
                    let span = section
                        .field(key)
                        .map(|f| f.value.span)
                        .unwrap_or(section.span);
                    checker.error(
                        "P3012",
                        span,
                        format!("'{name}' is not a schema of this document"),
                    );
                }
                Some(name)
            };
            let input = schema_ref(self, "input");
            let output = schema_ref(self, "output");
            let dependencies = self.dependencies(section);
            let capabilities = self.capabilities(section);
            let state = self.state(section, &capabilities);
            let lifecycle = self.choice(section, "lifecycle", &["oneshot", "resumable"], "oneshot");
            if lifecycle == "resumable" && state.is_empty() {
                self.error(
                    "P3005",
                    section.span,
                    "a resumable subagent must declare the 'state' it resumes from",
                );
            }
            let cancellation = self.choice(
                section,
                "cancellation",
                &["at-host-call", "immediate"],
                "at-host-call",
            );
            let errors: Vec<String> = self
                .text_list(section, "errors")
                .into_iter()
                .filter_map(|(name, span)| {
                    if is_name(&name) {
                        Some(name)
                    } else {
                        self.error(
                            "P3006",
                            span,
                            "an error kind is a dotted name such as db.unavailable",
                        );
                        None
                    }
                })
                .collect();
            let timeout_seconds = self.quantity(
                section,
                "timeout",
                parse_duration,
                "a duration such as 90s, 15m or 2h",
            );
            let memory_bytes = self.quantity(
                section,
                "memory",
                parse_bytes,
                "a size such as 512MiB or 2GiB",
            );
            let subagent = Subagent {
                name: section.name.text.clone(),
                span: section.name.span,
                version,
                purpose,
                entry,
                entry_func,
                input,
                output,
                dependencies,
                capabilities,
                state,
                lifecycle,
                errors,
                cancellation,
                timeout_seconds,
                memory_bytes,
            };
            if let Some(module) = module {
                self.capability_use(&subagent, module, indexes, document);
            }
            subagents.push(subagent);
        }
        subagents
    }

    fn entry(&mut self, section: &Section, entry: &str, module: &Module) -> Option<FuncId> {
        let span = section
            .field("entry")
            .map(|f| f.value.span)
            .unwrap_or(section.span);
        let candidate = module.vars.iter().find(|var| {
            var.span.source == 0 && var.module && var.name == entry && var.kind == VarKind::Function
        });
        let Some(function) = candidate.and_then(|var| var.function) else {
            self.error(
                "P3010",
                span,
                format!(
                    "entry point '{entry}' is not a function declared at the top level of a script"
                ),
            );
            return None;
        };
        let func = module.func(function);
        if !func.is_static {
            self.error(
                "P3010",
                span,
                format!("entry point '{entry}' must be declared with 'function {entry}(...)' and never reassigned"),
            );
            return None;
        }
        if func.params.len() > 1 {
            self.error(
                "P3011",
                span,
                format!(
                    "entry point '{entry}' takes {} parameters; an entry point takes at most one, its input",
                    func.params.len()
                ),
            );
            return None;
        }
        Some(function)
    }

    fn dependencies(&mut self, section: &Section) -> Vec<String> {
        let mut out = Vec::new();
        for (dependency, span) in self.text_list(section, "dependencies") {
            let valid = match dependency.split_once('@') {
                Some((path, version)) => is_agent_path(path) && is_version(version),
                None => is_agent_path(&dependency),
            };
            if valid {
                out.push(dependency);
            } else {
                self.error(
                    "P3003",
                    span,
                    "a dependency names another subagent as namespace/name or namespace/name@1.2.3",
                );
            }
        }
        out
    }

    fn capabilities(&mut self, section: &Section) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (capability, span) in self.text_list(section, "capabilities") {
            let (class, argument) = split_capability(&capability);
            match CAPABILITY_CLASSES.iter().find(|(name, _)| *name == class) {
                None => {
                    let classes: Vec<&str> =
                        CAPABILITY_CLASSES.iter().map(|(name, _)| *name).collect();
                    self.error(
                        "P3004",
                        span,
                        format!(
                            "unknown capability '{}'; the classes are: {}",
                            class,
                            classes.join(", ")
                        ),
                    );
                }
                Some((_, true)) if argument.is_none_or(str::is_empty) => {
                    self.error(
                        "P3004",
                        span,
                        format!("capability '{class}' needs an argument: write {class}:<what it applies to>"),
                    );
                }
                Some((_, false)) if argument.is_some() => {
                    self.error(
                        "P3004",
                        span,
                        format!("capability '{class}' takes no argument"),
                    );
                }
                Some(_) => {
                    if out.contains(&capability) {
                        self.warning(
                            "P3007",
                            span,
                            format!("capability '{capability}' is requested twice"),
                        );
                    } else {
                        out.push(capability);
                    }
                }
            }
        }
        out
    }

    fn state(&mut self, section: &Section, capabilities: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for (item, span) in self.text_list(section, "state") {
            if capabilities.contains(&item) {
                out.push(item);
            } else {
                self.error(
                    "P3005",
                    span,
                    format!("state '{item}' is not among the requested capabilities; state lives in something the subagent may use"),
                );
            }
        }
        out
    }

    fn choice(&mut self, section: &Section, key: &str, allowed: &[&str], default: &str) -> String {
        match self.text(section, key, false) {
            Some(value) if allowed.contains(&value.as_str()) => value,
            Some(value) => {
                let span = section
                    .field(key)
                    .map(|f| f.value.span)
                    .unwrap_or(section.span);
                self.error(
                    "P3008",
                    span,
                    format!(
                        "'{}' is not a {}; expected one of: {}",
                        value,
                        key,
                        allowed.join(", ")
                    ),
                );
                default.to_string()
            }
            None => default.to_string(),
        }
    }

    fn quantity(
        &mut self,
        section: &Section,
        key: &str,
        parse: fn(&str) -> Option<u64>,
        expected: &str,
    ) -> Option<u64> {
        let text = self.text(section, key, false)?;
        match parse(&text) {
            Some(value) if value > 0 => Some(value),
            _ => {
                let span = section
                    .field(key)
                    .map(|f| f.value.span)
                    .unwrap_or(section.span);
                self.error("P3009", span, format!("'{key}' must be {expected}"));
                None
            }
        }
    }

    /// Compares what the subagent can call with what its contract requests.
    /// This is a convenience for authors: the host decides at run time.
    ///
    /// A document can hold several subagents over the same scripts. Only the
    /// code a subagent can run counts for it: the top-level statements, its
    /// entry point and what those can reach.
    fn capability_use(
        &mut self,
        subagent: &Subagent,
        module: &Module,
        indexes: &[IndexDecl],
        document: &Document,
    ) {
        let requested: Vec<(&str, Option<&str>)> = subagent
            .capabilities
            .iter()
            .map(|c| split_capability(c))
            .collect();
        // Without an entry point there is another error already, and nothing
        // to measure the requests against.
        let Some(entry) = subagent.entry_func else {
            return;
        };
        let reachable = module.reachable(entry);
        let runs = |host_use: &&HostUse| reachable.contains(host_use.func);
        let missing_request = |host_use: &HostUse, message: String| {
            let mut diagnostic = Diagnostic::error("P3001", host_use.span, message);
            if host_use.span.source != 0 {
                diagnostic = diagnostic.related(subagent.span, "request belongs to this subagent");
                for location in reachable.reference_path(host_use.func) {
                    diagnostic =
                        diagnostic.related(location, "reachable through this function reference");
                }
            }
            diagnostic
        };
        let mut used_classes: HashSet<&str> = HashSet::new();
        for host_use in module.host_uses.iter().filter(runs) {
            let class = host_use.function.capability;
            if class.is_empty() {
                continue;
            }
            used_classes.insert(class);
            if matches!(host_use.function.name, "index.get" | "index.payload") {
                used_classes.insert("index.history");
            }
            if host_use.function.name == "index.payload"
                && !requested.iter().any(|(class, _)| *class == "index.history")
            {
                self.diags.push(missing_request(host_use, format!(
                    "'index.payload' needs the capability 'index.history:<...>', which subagent '{}' does not request",
                    subagent.name
                )));
            }
            let matching: Vec<Option<&str>> = requested
                .iter()
                .filter(|(requested_class, _)| *requested_class == class)
                .map(|(_, argument)| *argument)
                .collect();
            if matching.is_empty() {
                let takes_argument = CAPABILITY_CLASSES
                    .iter()
                    .any(|(name, argument)| *name == class && *argument);
                let example = if takes_argument {
                    format!("{class}:<...>")
                } else {
                    class.to_string()
                };
                self.diags.push(missing_request(
                    host_use,
                    format!(
                        "'{}' needs the capability '{}', which subagent '{}' does not request",
                        host_use.function.name, example, subagent.name
                    ),
                ));
                continue;
            }
            // A connection named by a literal can be checked exactly.
            if host_use.function.name == "db.connect"
                && let Some(connection) = &host_use.subject
                && !matching.contains(&Some(connection.as_str()))
            {
                self.diags.push(missing_request(
                    host_use,
                    format!(
                        "connection '{}' is not requested; subagent '{}' requests {}",
                        connection,
                        subagent.name,
                        matching
                            .iter()
                            .flatten()
                            .map(|c| format!("db:{c}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
        }
        // Scanning reads the sources the declarations name.
        let scans = module
            .host_uses
            .iter()
            .filter(runs)
            .any(|u| matches!(u.function.name, "index.scan" | "index.reconcile"));
        if scans {
            for index in indexes {
                used_classes.insert(match index.source.as_str() {
                    "github" => "github.read",
                    "local-git" => "git.content",
                    _ => "fs.read",
                });
            }
        }
        let section = document
            .sections_of(SectionKind::Subagent)
            .find(|section| section.name.text == subagent.name);
        for capability in &subagent.capabilities {
            let (class, _) = split_capability(capability);
            if !used_classes.contains(class) {
                let span = section
                    .and_then(|s| s.field("capabilities"))
                    .and_then(|f| f.value.as_list())
                    .and_then(|items| {
                        items
                            .iter()
                            .find(|item| item.as_text() == Some(capability.as_str()))
                    })
                    .map(|item| item.span)
                    .unwrap_or(subagent.span);
                self.warning(
                    "P3013",
                    span,
                    format!(
                        "capability '{capability}' is requested but nothing in the scripts needs it"
                    ),
                );
            }
        }
    }
}

// ----- conformance ------------------------------------------------------

fn spend_record_work(budget: &mut Option<usize>, work: usize) -> Result<(), RecordCheckLimit> {
    if let Some(remaining) = budget {
        *remaining = remaining.checked_sub(work).ok_or(RecordCheckLimit)?;
    }
    Ok(())
}

/// Checks record fields against a schema. Returns each problem with the place
/// it applies to.
fn conforms_fields(
    fields: &[(&str, Span, &Value)],
    whole: Span,
    schema: &Schema,
    schemas: &[Schema],
    budget: &mut Option<usize>,
) -> Result<Vec<(String, Span)>, RecordCheckLimit> {
    // Both passes compare the declared and supplied field names.
    let comparisons = schema.fields.len().saturating_mul(fields.len());
    spend_record_work(
        budget,
        comparisons
            .saturating_mul(2)
            .saturating_add(fields.len())
            .saturating_add(schema.fields.len()),
    )?;
    let mut problems = Vec::new();
    for declared in &schema.fields {
        match fields.iter().find(|(name, _, _)| *name == declared.name) {
            Some((_, _, value)) => conforms(
                value,
                &declared.ty,
                schemas,
                &declared.name,
                &mut problems,
                budget,
            )?,
            None => {
                if !declared.ty.is_optional() {
                    problems.push((
                        format!(
                            "missing field '{}' required by schema '{}'",
                            declared.name, schema.name
                        ),
                        whole,
                    ));
                }
            }
        }
    }
    for (name, span, value) in fields {
        if schema.fields.iter().any(|declared| declared.name == *name) || name.starts_with("x-") {
            continue;
        }
        match &schema.rest {
            Some(rest) => conforms(value, rest, schemas, name, &mut problems, budget)?,
            None => problems.push((
                format!("schema '{}' has no field '{}'", schema.name, name),
                *span,
            )),
        }
    }
    Ok(problems)
}

fn conforms(
    value: &Value,
    ty: &Type,
    schemas: &[Schema],
    path: &str,
    problems: &mut Vec<(String, Span)>,
    budget: &mut Option<usize>,
) -> Result<(), RecordCheckLimit> {
    spend_record_work(budget, path.len().saturating_add(1))?;
    let mismatch = |problems: &mut Vec<(String, Span)>| {
        problems.push((
            format!(
                "'{}' must be {}, not {}",
                path,
                type_phrase(ty),
                value.describe()
            ),
            value.span,
        ));
    };
    match (ty, &value.kind) {
        (Type::Any, _) => {}
        (Type::Optional(_) | Type::Null, ValueKind::Null) => {}
        (Type::Optional(inner), _) => conforms(value, inner, schemas, path, problems, budget)?,
        (Type::String, ValueKind::Str(_)) => {}
        (Type::Integer, ValueKind::Int(_)) => {}
        (Type::Float, ValueKind::Float(_)) => {}
        (Type::Number, ValueKind::Int(_) | ValueKind::Float(_)) => {}
        (Type::Boolean, ValueKind::Bool(_)) => {}
        (Type::Timestamp, ValueKind::Str(text)) => {
            if !is_timestamp(text) {
                problems.push((
                    format!("'{path}' must be an RFC 3339 timestamp such as 2026-01-02T03:04:05Z"),
                    value.span,
                ));
            }
        }
        (Type::Decimal, ValueKind::Str(_) | ValueKind::Int(_) | ValueKind::Float(_)) => {
            if !value.as_text().is_some_and(is_decimal) {
                problems.push((
                    format!("'{path}' must be a decimal number such as 12.50"),
                    value.span,
                ));
            }
        }
        (Type::Literal(expected), ValueKind::Str(text)) if expected == text => {}
        (Type::List(inner), ValueKind::List(items)) => {
            for (index, item) in items.iter().enumerate() {
                conforms(
                    item,
                    inner,
                    schemas,
                    &format!("{}[{}]", path, index + 1),
                    problems,
                    budget,
                )?;
            }
        }
        (Type::Map(inner), ValueKind::Record(fields)) => {
            for (key, item) in fields {
                conforms(
                    item,
                    inner,
                    schemas,
                    &format!("{}.{}", path, key.text),
                    problems,
                    budget,
                )?;
            }
        }
        // A reference stands for a record; whether that record has the
        // schema is checked where both are known, when records are indexed.
        (Type::Named(_), ValueKind::Ref(_)) => {}
        (Type::Named(name), ValueKind::Record(fields)) => {
            spend_record_work(budget, schemas.len())?;
            if let Some(schema) = schemas.iter().find(|schema| &schema.name == name) {
                let fields: Vec<(&str, Span, &Value)> = fields
                    .iter()
                    .map(|(key, item)| (key.text.as_str(), key.span, item))
                    .collect();
                for (message, span) in
                    conforms_fields(&fields, value.span, schema, schemas, budget)?
                {
                    problems.push((format!("{path}: {message}"), span));
                }
            }
        }
        (Type::Union(members), _) => {
            for member in members {
                let mut attempt = Vec::new();
                conforms(value, member, schemas, path, &mut attempt, budget)?;
                if attempt.is_empty() {
                    return Ok(());
                }
            }
            mismatch(problems);
        }
        _ => mismatch(problems),
    }
    Ok(())
}

fn type_phrase(ty: &Type) -> String {
    match ty {
        Type::String => "a string".to_string(),
        Type::Integer => "an integer".to_string(),
        Type::Float => "a float".to_string(),
        Type::Number => "a number".to_string(),
        Type::Boolean => "a boolean".to_string(),
        Type::Timestamp => "a timestamp".to_string(),
        Type::Decimal => "a decimal".to_string(),
        Type::Null => "null".to_string(),
        Type::List(_) => format!("a list ({})", ty.render()),
        Type::Map(_) => format!("a record ({})", ty.render()),
        other => other.render(),
    }
}

// ----- small grammars ---------------------------------------------------

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `MAJOR.MINOR.PATCH`.
pub fn is_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| all_digits(part))
}

fn is_agent_path(text: &str) -> bool {
    match text.split_once('/') {
        Some((namespace, name)) => is_name(namespace) && is_name(name),
        None => false,
    }
}

/// An exact decimal: optional sign, digits, optional fraction.
pub fn is_decimal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    match digits.split_once('.') {
        Some((whole, fraction)) => all_digits(whole) && all_digits(fraction),
        None => all_digits(digits),
    }
}

/// An RFC 3339 timestamp with a `T` separator and a `Z` or numeric offset.
pub fn is_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    if bytes.len() < 20
        || !digits(0..4)
        || bytes[4] != b'-'
        || !digits(5..7)
        || bytes[7] != b'-'
        || !digits(8..10)
        || bytes[10] != b'T'
        || !digits(11..13)
        || bytes[13] != b':'
        || !digits(14..16)
        || bytes[16] != b':'
        || !digits(17..19)
    {
        return false;
    }
    let number = |range: std::ops::Range<usize>| text[range].parse::<u32>().unwrap_or(u32::MAX);
    if !(1..=12).contains(&number(5..7))
        || !(1..=31).contains(&number(8..10))
        || number(11..13) > 23
        || number(14..16) > 59
        || number(17..19) > 60
    {
        return false;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let length = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if length == 0 {
            return false;
        }
        rest = &fraction[length..];
    }
    if rest == "Z" {
        return true;
    }
    let offset = rest.as_bytes();
    offset.len() == 6
        && matches!(offset[0], b'+' | b'-')
        && offset[1..3].iter().all(u8::is_ascii_digit)
        && offset[3] == b':'
        && offset[4..6].iter().all(u8::is_ascii_digit)
}

/// `90s`, `15m`, `2h` as seconds.
pub fn parse_duration(text: &str) -> Option<u64> {
    let (number, unit) = text.split_at(text.len().checked_sub(1)?);
    let number: u64 = if all_digits(number) {
        number.parse().ok()?
    } else {
        return None;
    };
    match unit {
        "s" => Some(number),
        "m" => number.checked_mul(60),
        "h" => number.checked_mul(3600),
        _ => None,
    }
}

/// `512MiB`, `2GiB`, `64KiB` as bytes.
pub fn parse_bytes(text: &str) -> Option<u64> {
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(split);
    let number: u64 = if all_digits(number) {
        number.parse().ok()?
    } else {
        return None;
    };
    match unit {
        "KiB" => number.checked_mul(1 << 10),
        "MiB" => number.checked_mul(1 << 20),
        "GiB" => number.checked_mul(1 << 30),
        _ => None,
    }
}

/// The fields of a section as (key, value) pairs. For tools that present a
/// section without interpreting it.
pub fn fields_data(fields: &[Field], namespace: &str) -> Data {
    Data::Record(
        fields
            .iter()
            .map(|field| {
                (
                    field.key.text.clone(),
                    data::from_value(&field.value, namespace),
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests;
