//! The `index` namespace: the host's index of what documents declare and of
//! the sources their index declarations name.
//!
//! The index lives in a PostgreSQL database that the host configuration
//! names. It is the host's own: a program reaches it through these functions
//! only, never with SQL, and a scan uses a session of its own, which no
//! transaction of the program's includes.
//!
//! A program works on its own document. It scans the declarations of that
//! document, and stores the records of that document; it reads the sources
//! of its namespace, and the records of every namespace. Which document that
//! is, and where, the host is told by whoever started the run: the program
//! has no say in it.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Map, Value as Json};

use super::db::Session;
use super::git_observation::GitObservation;
use super::github::{GitHub, IndexRequest};
use super::{Context, Module};
use crate::config::ConnectionConfig;
use crate::error::{HostError, arg_record, arg_str};
use crate::index::extract;
use crate::index::glob::Filter;
use crate::index::query;
use crate::index::store::{
    self, Application, Declared, DocumentFilter, ExtractFilter, ObservationFilter, RebuildFilter,
    RecordFilter, ScanInput, ScanPlan,
};
use crate::index::worker;
use crate::policy::normalize_path;

/// How many matches `index.search` returns unless it is told.
pub const DEFAULT_SEARCH_LIMIT: i64 = 20;

/// The most matches `index.search` returns.
pub const MAX_SEARCH_LIMIT: i64 = 200;

/// The `index` namespace.
pub struct Index {
    /// The connection the index is kept in.
    connection: ConnectionConfig,
    /// The session of the run, opened by its first call.
    session: Option<Session>,
    retained_session: Option<Session>,
    github: Option<Rc<RefCell<GitHub>>>,
    local_git: Option<GitObservation>,
}

impl Index {
    pub fn new(connection: ConnectionConfig) -> Index {
        Index {
            connection,
            session: None,
            retained_session: None,
            github: None,
            local_git: None,
        }
    }

    pub fn with_github(mut self, github: Rc<RefCell<GitHub>>) -> Self {
        self.github = Some(github);
        self
    }

    pub fn with_local_git(mut self, git: GitObservation) -> Self {
        self.local_git = Some(git);
        self
    }
}

// Both namespaces use the configured GitHub transport for this run.
impl Module for Rc<RefCell<GitHub>> {
    fn namespaces(&self) -> &'static [&'static str] {
        self.borrow().namespaces()
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        self.borrow_mut().call(function, args, context)
    }

    fn finish(&mut self) {
        self.borrow_mut().finish();
    }
}
/// The session of the run: opened, and the index's tables brought up to
/// date, the first time a call needs it.
fn session<'s>(
    slot: &'s mut Option<Session>,
    connection: &ConnectionConfig,
    cancel: &Arc<AtomicBool>,
) -> Result<&'s mut Session, HostError> {
    if slot.as_ref().is_some_and(Session::is_lost) {
        *slot = None;
    }
    if slot.is_none() {
        let mut opened = Session::open(connection).map_err(|mut error| {
            error.kind = "index.unavailable".to_string();
            error.message = format!("the index cannot be reached: {}", error.message);
            error
        })?;
        store::migrate(&mut opened, cancel)?;
        *slot = Some(opened);
    }
    match slot {
        Some(session) => Ok(session),
        None => Err(HostError::new(
            "index.unavailable",
            "the index has no session",
        )),
    }
}

fn scan_session<'s>(
    slot: &'s mut Option<Session>,
    connection: &ConnectionConfig,
    cancel: &Arc<AtomicBool>,
    ticket: Option<&worker::Ticket>,
) -> Result<&'s mut Session, HostError> {
    if ticket.is_none() {
        return session(slot, connection, cancel);
    }
    let mut opened = Session::open(connection)?;
    worker::enable_writer(&mut opened, cancel)?;
    Ok(slot.insert(opened))
}

fn unavailable(message: String) -> HostError {
    HostError::new("host.unavailable", message)
}

fn bad_declaration(name: &str, problem: impl std::fmt::Display) -> HostError {
    HostError::new(
        "index.bad_declaration",
        format!("the index declaration '{name}' cannot be scanned: {problem}"),
    )
    .with("name", name)
}

/// The namespace of the program's document.
fn namespace(manifest: &Json) -> Result<&str, HostError> {
    manifest
        .get("program")
        .and_then(|program| program.get("namespace"))
        .and_then(Json::as_str)
        .ok_or_else(|| {
            unavailable(
                "the program's manifest names no namespace, so the index cannot tell whose it is"
                    .to_string(),
            )
        })
}

/// The document the program was built from, as the index names it.
fn document<'c>(context: &Context<'c>, function: &str) -> Result<(&'c Path, &'c str), HostError> {
    let Some(document) = context.document else {
        return Err(unavailable(format!(
            "'{function}' needs to know which document the program was built from, and this host was not told"
        )));
    };
    let Some(name) = document.to_str() else {
        return Err(unavailable(format!(
            "'{function}' names documents by their paths, and the path of this one is not UTF-8"
        )));
    };
    Ok((document, name))
}

/// The fields of an option record: those of `allowed` and no others.
struct Options<'a> {
    function: &'a str,
    fields: Option<&'a Map<String, Json>>,
}

impl<'a> Options<'a> {
    fn of(
        args: &'a [Json],
        index: usize,
        function: &'a str,
        allowed: &[&str],
    ) -> Result<Options<'a>, HostError> {
        let fields = arg_record(args, index, function)?;
        if let Some(unknown) = fields
            .into_iter()
            .flat_map(|fields| fields.keys())
            .find(|key| !allowed.contains(&key.as_str()))
        {
            return Err(HostError::new(
                "host.bad_argument",
                format!(
                    "the options of '{function}' are {}; '{unknown}' is not one of them",
                    allowed.join(", ")
                ),
            ));
        }
        Ok(Options { function, fields })
    }

    fn field(&self, key: &str) -> Option<&'a Json> {
        self.fields.and_then(|fields| fields.get(key))
    }

    fn wrong(&self, key: &str, expected: &str) -> HostError {
        HostError::new(
            "host.bad_argument",
            format!(
                "the option '{key}' of '{}' must be {expected}",
                self.function
            ),
        )
    }

    fn text(&self, key: &str) -> Result<Option<&'a str>, HostError> {
        match self.field(key) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::String(text)) => Ok(Some(text)),
            Some(_) => Err(self.wrong(key, "a string")),
        }
    }

    fn one_of(&self, key: &str, values: &[&str]) -> Result<Option<&'a str>, HostError> {
        match self.text(key)? {
            Some(text) if !values.contains(&text) => {
                Err(self.wrong(key, &format!("one of {}", values.join(", "))))
            }
            other => Ok(other),
        }
    }

    fn flag(&self, key: &str) -> Result<Option<bool>, HostError> {
        match self.field(key) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(self.wrong(key, "a boolean")),
        }
    }

    fn integer(&self, key: &str) -> Result<Option<i64>, HostError> {
        match self.field(key) {
            None | Some(Json::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .map(Some)
                .ok_or_else(|| self.wrong(key, "an integer")),
        }
    }
}

/// The strings of a list field of a declaration.
fn strings(declaration: &Json, key: &str) -> Vec<String> {
    declaration
        .get(key)
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(str::to_string)
        .collect()
}

impl Index {
    /// A trusted worker uses its operator grant, independently of any guest
    /// contract or CLI grant. The ticket is rechecked in the store.
    pub fn reconcile_worker(
        &mut self,
        ticket: &worker::Ticket,
        binding: &worker::Binding<'_>,
        declaration: Json,
        request: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Json, HostError> {
        ticket.require_binding(binding)?;
        let manifest =
            serde_json::json!({"program":{"namespace":binding.namespace}, "indexes":[declaration]});
        let authority = crate::policy::Authority {
            requested: ticket.capabilities.clone(),
            granted: ticket.capabilities.clone(),
        };
        let mut context = Context {
            authority: &authority,
            manifest: &manifest,
            run_id: request,
            out_dir: None,
            open_transactions: &mut 0,
            cancel,
            document: Some(binding.document),
        };
        let result = self.scan(
            "index.reconcile",
            &[
                serde_json::json!(binding.source),
                serde_json::json!(request),
            ],
            &mut context,
            Some(ticket),
        );
        // A stopped worker leaves no acquisition session or its temporary stage alive.
        self.session = None;
        result
    }

    fn scan(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
        worker: Option<&worker::Ticket>,
    ) -> Result<Json, HostError> {
        context.authority.require("index.write", None)?;
        let name = arg_str(args, 0, function)?;
        let request = if function == "index.reconcile" {
            let key = arg_str(args, 1, function)?;
            if !(1..=128).contains(&key.len())
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            {
                return Err(HostError::new(
                    "host.bad_argument",
                    "a reconciliation request key must use 1 to 128 ASCII letters, digits or _.:-",
                ));
            }
            Some(key)
        } else {
            None
        };
        let namespace = namespace(context.manifest)?;
        let declaration = context
            .manifest
            .get("indexes")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .find(|index| index.get("name").and_then(Json::as_str) == Some(name))
            .ok_or_else(|| {
                HostError::new(
                    "index.unknown_declaration",
                    format!("the document has no index declaration '{name}'"),
                )
                .with("name", name)
            })?;
        let (document, declared_in) = document(context, "index.scan")?;
        let filter = Filter::new(
            &strings(declaration, "include"),
            &strings(declaration, "exclude"),
        )
        .map_err(|problem| bad_declaration(name, problem))?;
        let mut extractors = Vec::new();
        for extractor in strings(declaration, "extract") {
            match extract::version_of(&extractor) {
                Some(known) if !extractors.contains(&known) => extractors.push(known),
                Some(_) => {}
                None => {
                    return Err(bad_declaration(
                        name,
                        format!("this host has no extractor '{extractor}'"),
                    ));
                }
            }
        }
        if extractors.is_empty() {
            extractors.extend(extract::version_of("text"));
        }
        let visibility = match declaration.get("visibility").and_then(Json::as_str) {
            Some(visibility @ ("private" | "public")) => visibility,
            None => "private",
            Some(other) => {
                return Err(bad_declaration(
                    name,
                    format!("its visibility is '{other}', and a visibility is private or public"),
                ));
            }
        };
        let max_file_bytes = match declaration.get("max_file_bytes") {
            None => 1 << 20,
            Some(limit) => limit.as_u64().filter(|limit| *limit > 0).ok_or_else(|| {
                bad_declaration(name, "its max-file-bytes is not a positive integer")
            })?,
        };
        let plan = ScanPlan {
            namespace,
            name,
            declared_in,
            declaration,
            visibility,
            filter: &filter,
            max_file_bytes,
            extractors: &extractors,
            request,
            run_id: context.run_id,
            worker,
        };
        match declaration.get("source").and_then(Json::as_str) {
            Some("fs") => {
                let Some(root) = declaration.get("root").and_then(Json::as_str) else {
                    return Err(bad_declaration(name, "it has no root"));
                };
                let directory = document.parent().unwrap_or(Path::new("/"));
                let root = normalize_path(&directory.join(root));
                let location = root.to_str().ok_or_else(|| {
                    unavailable(format!("the root of '{name}' is not a UTF-8 path"))
                })?;
                context.authority.require("fs.read", Some(location))?;
                let base = context
                    .authority
                    .granted
                    .directory_covering(&root)
                    .ok_or_else(|| {
                        HostError::new(
                            "capability.denied",
                            format!("no directory the host granted holds {location}"),
                        )
                        .with("capability", format!("fs.read:{location}"))
                        .with("missing", "grant")
                    })?;
                let opened =
                    scan_session(&mut self.session, &self.connection, context.cancel, worker)?;
                let input = ScanInput::FileSystem {
                    root: &root,
                    base: &base,
                };
                store::scan(opened, &self.connection, &plan, input, context.cancel)
            }
            Some("github") => {
                let owner = declaration
                    .get("owner")
                    .and_then(Json::as_str)
                    .ok_or_else(|| bad_declaration(name, "it has no repository owner"))?;
                let repos = strings(declaration, "repos");
                let work = strings(declaration, "work");
                if repos.is_empty() || (repos.len() > 1 && repos.iter().any(|repo| repo == "*")) {
                    return Err(bad_declaration(
                        name,
                        "repos must name repositories or contain only '*'",
                    ));
                }
                for repo in &repos {
                    context
                        .authority
                        .require("github.read", Some(&format!("{owner}/{repo}")))?;
                }
                let github = self.github.as_ref().ok_or_else(|| {
                    unavailable(format!(
                        "'{name}' requires GitHub access configured for this run"
                    ))
                })?;
                let request = IndexRequest {
                    owner,
                    repos: &repos,
                    work: &work,
                    filter: &filter,
                    max_file_bytes: max_file_bytes.min(store::MAX_SCAN_FILE_BYTES),
                };
                let input = ScanInput::GitHub {
                    owner,
                    acquire: Box::new(|deadline, visit| {
                        github
                            .borrow_mut()
                            .scan_index(&request, context, deadline, visit)
                    }),
                };
                let opened =
                    scan_session(&mut self.session, &self.connection, context.cancel, worker)?;
                store::scan(opened, &self.connection, &plan, input, context.cancel)
            }
            Some("local-git") => {
                let ticket = worker.ok_or_else(|| {
                    HostError::new(
                        "index.policy_denied",
                        "a local Git Index source requires its operator-provisioned worker",
                    )
                })?;
                let binding = declaration
                    .get("binding")
                    .and_then(Json::as_str)
                    .ok_or_else(|| bad_declaration(name, "it has no local Git content binding"))?;
                ticket.require_acquisition(&format!("git.content:{binding}"))?;
                let git = self.local_git.as_ref().ok_or_else(|| {
                    unavailable("local Git content acquisition is not configured".to_string())
                })?;
                let (selection, pin) = git.content_pins(binding)?;
                if declaration.get("binding_sha256").and_then(Json::as_str) != Some(pin.as_str()) {
                    return Err(HostError::new(
                        "index.policy_denied",
                        "the local Git content binding differs from the worker document pin",
                    ));
                }
                let input = ScanInput::LocalGit {
                    selection: &selection,
                    acquire: Box::new(|deadline| {
                        git.read_content(binding, context, Some(deadline))
                    }),
                };
                let opened =
                    scan_session(&mut self.session, &self.connection, context.cancel, worker)?;
                store::scan(opened, &self.connection, &plan, input, context.cancel)
            }
            other => Err(bad_declaration(
                name,
                format!("its source is {other:?}, and a source is fs, github or local-git"),
            )),
        }
    }

    fn apply(&mut self, context: &mut Context<'_>) -> Result<Json, HostError> {
        context.authority.require("index.write", None)?;
        let namespace = namespace(context.manifest)?;
        let (_, declared_in) = document(context, "index.apply")?;
        let listed = context
            .manifest
            .get("records")
            .and_then(Json::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut records = Vec::with_capacity(listed.len());
        for record in listed {
            let Some(id) = record.get("id").and_then(Json::as_str) else {
                return Err(unavailable(
                    "the program's manifest has a record without an id".to_string(),
                ));
            };
            records.push(Declared {
                id,
                schema: record.get("schema").and_then(Json::as_str),
                data: record.get("data").unwrap_or(&Json::Null),
            });
        }
        let session = session(&mut self.session, &self.connection, context.cancel)?;
        store::apply(
            session,
            context.cancel,
            Application {
                namespace,
                document: declared_in,
                records: &records,
                schemas: context.manifest.get("schemas").and_then(Json::as_object),
                source_revision: context
                    .manifest
                    .pointer("/source/sha256")
                    .and_then(Json::as_str),
                run_id: context.run_id,
            },
        )
    }

    fn read(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Json, HostError> {
        context.authority.require("index.read", None)?;
        let cancel = context.cancel;
        match function {
            "index.records" => {
                let options = Options::of(args, 0, function, &["namespace", "schema", "id"])?;
                let filter = RecordFilter {
                    namespace: options.text("namespace")?,
                    schema: options.text("schema")?,
                    id: options.text("id")?,
                };
                let session = session(&mut self.session, &self.connection, cancel)?;
                store::records(session, cancel, &filter)
            }
            _ => {
                let namespace = namespace(context.manifest)?;
                match function {
                    "index.sources" => {
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::sources(session, cancel, namespace)
                    }
                    "index.documents" => {
                        let options =
                            Options::of(args, 0, function, &["source", "state", "stale"])?;
                        let filter = DocumentFilter {
                            source: options.text("source")?,
                            state: options.one_of("state", &["present", "deleted"])?,
                            stale: options.flag("stale")?,
                        };
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::documents(session, cancel, namespace, &filter)
                    }
                    "index.read" => {
                        let source = arg_str(args, 0, function)?;
                        let path = arg_str(args, 1, function)?;
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::read(session, cancel, namespace, source, path)
                    }
                    "index.search" => {
                        let query = arg_str(args, 0, function)?;
                        let options = Options::of(args, 1, function, &["source", "limit"])?;
                        let limit = match options.integer("limit")? {
                            None => DEFAULT_SEARCH_LIMIT,
                            Some(limit) if (1..=MAX_SEARCH_LIMIT).contains(&limit) => limit,
                            Some(_) => {
                                return Err(options.wrong(
                                    "limit",
                                    &format!("an integer from 1 to {MAX_SEARCH_LIMIT}"),
                                ));
                            }
                        };
                        let source = options.text("source")?;
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::search(session, cancel, namespace, query, source, limit)
                    }
                    "index.extracts" => {
                        let options = Options::of(args, 0, function, &["source", "path", "kind"])?;
                        let filter = ExtractFilter {
                            source: options.text("source")?,
                            path: options.text("path")?,
                            kind: options.text("kind")?,
                        };
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::extracts(session, cancel, namespace, &filter)
                    }
                    "index.observations" => {
                        let options =
                            Options::of(args, 0, function, &["source", "kind", "key", "state"])?;
                        let filter = ObservationFilter {
                            source: options.text("source")?,
                            kind: options.text("kind")?,
                            key: options.text("key")?,
                            state: options.text("state")?,
                        };
                        let session = session(&mut self.session, &self.connection, cancel)?;
                        store::observations(session, cancel, namespace, &filter)
                    }
                    other => Err(unavailable(format!("this host does not provide '{other}'"))),
                }
            }
        }
    }

    fn rebuild(&mut self, args: &[Json], context: &mut Context<'_>) -> Result<Json, HostError> {
        context.authority.require("index.write", None)?;
        let options = Options::of(args, 0, "index.rebuild", &["source", "path", "extractor"])?;
        let filter = RebuildFilter {
            source: options.text("source")?,
            path: options.text("path")?,
            extractor: options.text("extractor")?,
        };
        if filter.path.is_some() && filter.source.is_none() {
            return Err(options.wrong("source", "specified for a path-qualified rebuild"));
        }
        if filter
            .extractor
            .is_some_and(|name| extract::version_of(name).is_none())
        {
            return Err(options.wrong("extractor", "a registered extractor name"));
        }
        let namespace = namespace(context.manifest)?;
        let session = session(&mut self.session, &self.connection, context.cancel)?;
        store::rebuild(session, context.cancel, namespace, &filter, context.run_id)
    }
}

impl Module for Index {
    fn namespaces(&self) -> &'static [&'static str] {
        &["index"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let result = match function {
            "index.scan" | "index.reconcile" => self.scan(function, args, context, None),
            "index.apply" => self.apply(context),
            "index.rebuild" => self.rebuild(args, context),
            "index.get" | "index.payload" | "index.query" | "index.history"
            | "index.provenance" | "index.related" | "index.resolve" | "index.status" => {
                let request = query::Request::parse(function, args, context)?;
                if self.retained_session.as_ref().is_some_and(Session::is_lost) {
                    self.retained_session = None;
                }
                if self.retained_session.is_none() {
                    self.retained_session =
                        Some(Session::open(&self.connection).map_err(|_| {
                            HostError::new("index.unavailable", "the Index could not be reached")
                                .retryable()
                        })?);
                }
                match self.retained_session.as_mut() {
                    Some(opened) => request.execute(function, context, opened),
                    None => Err(HostError::new(
                        "index.unavailable",
                        "the Index has no read session",
                    )),
                }
            }
            "index.sources" | "index.documents" | "index.read" | "index.search"
            | "index.extracts" | "index.observations" | "index.records" => {
                self.read(function, args, context)
            }
            other => Err(unavailable(format!("this host does not provide '{other}'"))),
        };
        // A session the server ended is opened again by the next call.
        if self.session.as_ref().is_some_and(Session::is_lost) {
            self.session = None;
        }
        result.map(|value| vec![value])
    }

    fn finish(&mut self) {
        self.session = None;
        self.retained_session = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn options_take_the_fields_shown_and_no_others() {
        let args = [json!({"source": "docs", "stale": true, "limit": 5})];
        let options = Options::of(&args, 0, "index.x", &["source", "stale", "limit"]).unwrap();
        assert_eq!(options.text("source").unwrap(), Some("docs"));
        assert_eq!(options.flag("stale").unwrap(), Some(true));
        assert_eq!(options.integer("limit").unwrap(), Some(5));
        assert_eq!(options.text("state").unwrap(), None);
        assert_eq!(options.text("stale").unwrap_err().kind, "host.bad_argument");
        assert_eq!(
            options.flag("source").unwrap_err().kind,
            "host.bad_argument"
        );
        let unknown = Options::of(&args, 0, "index.x", &["source"]).err().unwrap();
        assert_eq!(unknown.kind, "host.bad_argument");
        assert!(
            unknown.message.contains("'stale' is not one of them"),
            "{}",
            unknown.message
        );
        // No options, and an empty table, are the same.
        for empty in [vec![], vec![json!([])], vec![Json::Null]] {
            let options = Options::of(&empty, 0, "index.x", &["source"]).unwrap();
            assert_eq!(options.text("source").unwrap(), None);
        }
        assert_eq!(
            Options::of(&[json!("docs")], 0, "index.x", &["source"])
                .err()
                .unwrap()
                .kind,
            "host.bad_argument"
        );
        let state = [json!({"state": "gone"})];
        let options = Options::of(&state, 0, "index.x", &["state"]).unwrap();
        assert!(options.one_of("state", &["present", "deleted"]).is_err());
    }
}
