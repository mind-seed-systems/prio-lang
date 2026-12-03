//! Offline local package resolution and provenance. The language frontend
//! receives only source snapshots and resolved bindings, never filesystem paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use prio_lang::check::{check_linked, imports, script::ScriptInput};
use prio_lang::data::{Data, from_value};
use prio_lang::diag::{has_errors, printable};
use prio_lang::doc::{Document, SectionKind, is_key, is_name, parse_document, quote};
use prio_lang::{Diagnostic, SourceFile, Span};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, open, openat, renameat, statat, unlinkat};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::driver::{BuildError, Loaded};
use crate::toolchain::sha256_hex;

const MANIFEST: &str = "prio.package.prio";
const LOCK: &str = "prio.lock.prio";
const MAX_PACKAGES: usize = 64;
const MAX_MODULES: usize = 256;
const MAX_EDGES: usize = 1024;
const MAX_NAME: usize = 256;
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_TOTAL: u64 = 32 * 1024 * 1024;

type Result<T> = std::result::Result<T, BuildError>;
type Records = BTreeMap<String, BTreeMap<String, Data>>;

#[derive(Debug)]
pub(crate) struct Provenance {
    pub digest: String,
    pub lock_digest: String,
    pub modules: Vec<Json>,
    pub edges: Vec<Json>,
    pub packages: Vec<Json>,
}

#[derive(Clone)]
struct Source {
    file: SourceFile,
    document: Document,
    bytes: Vec<u8>,
    hash: String,
}

struct Library {
    path: String,
    source: Source,
    imports: Bindings,
}

struct Package {
    mount: String,
    version: String,
    hash: String,
    entry: Option<String>,
    dependencies: BTreeMap<String, String>,
}

type ModuleId = (String, String);
type Bindings = BTreeMap<String, Binding>;

struct Binding {
    target: ModuleId,
    span: Span,
}

struct Graph {
    root: String,
    location: PathBuf,
    dir: rustix::fd::OwnedFd,
    packages: BTreeMap<String, Package>,
    libraries: BTreeMap<ModuleId, Library>,
    files: BTreeMap<(u64, u64), String>,
    total: u64,
    edges: usize,
}

fn problem(message: impl AsRef<str>) -> BuildError {
    BuildError::Io(printable(message.as_ref()))
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\\', ':'])
                && !part.chars().any(char::is_control)
        })
}

fn joined(mount: &str, path: &str) -> String {
    if mount.is_empty() {
        path.to_string()
    } else {
        format!("{mount}/{path}")
    }
}

fn within(path: &str, folder: &str) -> bool {
    path == folder
        || path
            .strip_prefix(folder)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn package_name(name: &str) -> bool {
    name.len() <= MAX_NAME && is_name(name)
}

fn version(text: &str) -> bool {
    let parts: Vec<_> = text.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && (*p == "0" || !p.starts_with('0'))
                && p.parse::<u64>().is_ok()
                && p.bytes().all(|b| b.is_ascii_digit())
        })
}

fn source(name: &str, bytes: Vec<u8>) -> Result<Source> {
    let file = SourceFile::load(name, &bytes).map_err(|why| problem(format!("{name}: {why}")))?;
    let (document, mut diagnostics) = parse_document(&file);
    if let Err(why) = document.language_version() {
        diagnostics.push(why);
    }
    if has_errors(&diagnostics) {
        return Err(BuildError::Source {
            file: Box::new(file),
            libraries: Vec::new(),
            diagnostics,
        });
    }
    let hash = sha256_hex(&bytes);
    Ok(Source {
        file,
        document,
        bytes,
        hash,
    })
}

fn records(source: &Source) -> Result<Records> {
    let mut records = Records::new();
    for section in &source.document.sections {
        if section.kind != SectionKind::Record || section.schema.is_some() {
            return Err(problem(format!(
                "{}: package metadata uses only untyped record sections",
                source.file.name
            )));
        }
        let fields = section
            .fields
            .iter()
            .map(|field| (field.key.text.clone(), from_value(&field.value, "")))
            .collect();
        records.insert(section.name.text.clone(), fields);
    }
    if source.document.fields.iter().any(|field| {
        !matches!(
            field.key.text.as_str(),
            "prio" | "namespace" | "description"
        )
    }) {
        return Err(problem(format!(
            "{}: unknown package metadata header",
            source.file.name
        )));
    }
    Ok(records)
}

/// Ordinals are generated labels. Semantic identity comes from the fields.
fn lock_records(source: &Source) -> Result<BTreeMap<Vec<String>, BTreeMap<String, Data>>> {
    let mut result = BTreeMap::new();
    for (name, fields) in records(source)? {
        let identity = match name.split_once('.') {
            None if name == "root" => vec![name.clone()],
            Some(("package", id)) if package_name(id) => {
                vec!["package".to_string(), id.to_string()]
            }
            Some((kind @ ("edge" | "module"), suffix))
                if suffix.parse::<u64>().is_ok_and(|number| number > 0) =>
            {
                let keys = if kind == "edge" {
                    ["owner", "alias"]
                } else {
                    ["package", "module"]
                };
                vec![
                    kind.to_string(),
                    field(&name, &fields, keys[0], package_name)?.to_string(),
                    field(&name, &fields, keys[1], package_name)?.to_string(),
                ]
            }
            _ => return Err(problem(format!("invalid package lock record '{name}'"))),
        };
        if result.insert(identity, fields).is_some() {
            return Err(problem(format!(
                "duplicate package lock identity at '{name}'"
            )));
        }
    }
    Ok(result)
}

fn only(record: &str, fields: &BTreeMap<String, Data>, allowed: &[&str]) -> Result<()> {
    for name in fields.keys() {
        if !allowed.contains(&name.as_str()) {
            return Err(problem(format!("{record}: unknown field '{name}'")));
        }
    }
    Ok(())
}

fn field<'a>(
    record: &str,
    fields: &'a BTreeMap<String, Data>,
    name: &str,
    validate: impl FnOnce(&str) -> bool,
) -> Result<&'a str> {
    fields
        .get(name)
        .and_then(Data::as_str)
        .filter(|value| validate(value))
        .ok_or_else(|| problem(format!("{record}: missing or invalid '{name}'")))
}

impl Graph {
    fn open(root: &Path) -> Result<Self> {
        let location = std::path::absolute(root).map_err(|e| problem(e.to_string()))?;
        let dir = open(
            &location,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| problem(format!("package root {}: {e}", location.display())))?;
        let mut graph = Self {
            root: String::new(),
            location,
            dir,
            packages: BTreeMap::new(),
            libraries: BTreeMap::new(),
            files: BTreeMap::new(),
            total: 0,
            edges: 0,
        };
        graph.root = graph.package("", None)?;
        graph.resolve_libraries()?;
        graph.order(graph.libraries.keys().cloned())?;
        Ok(graph)
    }

    fn read(&mut self, path: &str) -> Result<Vec<u8>> {
        if !valid_path(path) {
            return Err(problem(format!("invalid package-relative path '{path}'")));
        }
        let mut parts = path.split('/').peekable();
        let mut parent = None;
        while let Some(part) = parts.next() {
            let at = parent.as_ref().unwrap_or(&self.dir);
            let mode = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let fd = if parts.peek().is_some() {
                openat(at, part, mode | OFlags::DIRECTORY, Mode::empty())
            } else {
                openat(at, part, mode, Mode::empty())
            }
            .map_err(|e| problem(format!("cannot open package file '{path}': {e}")))?;
            parent = Some(fd);
        }
        let file = File::from(parent.expect("a path has at least one component"));
        let metadata = file
            .metadata()
            .map_err(|e| problem(format!("{path}: {e}")))?;
        if !metadata.is_file() || metadata.len() > MAX_FILE {
            return Err(problem(format!(
                "{path}: expected a regular package file of at most {MAX_FILE} bytes"
            )));
        }
        let identity = (metadata.dev(), metadata.ino());
        if let Some(prior) = self.files.get(&identity)
            && prior != path
        {
            return Err(problem(format!("{path} aliases package source '{prior}'")));
        }
        self.files.insert(identity, path.to_string());
        let available = if path == LOCK {
            MAX_FILE
        } else {
            MAX_FILE.min(MAX_TOTAL - self.total)
        };
        let mut bytes = Vec::new();
        file.take(available + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| problem(format!("{path}: {e}")))?;
        if bytes.len() as u64 > available {
            return Err(problem(format!(
                "{path}: package source byte limit exceeded"
            )));
        }
        if path != LOCK {
            self.total += bytes.len() as u64;
        }
        Ok(bytes)
    }

    fn package(&mut self, mount: &str, expected: Option<(&str, &str)>) -> Result<String> {
        if let Some((id, version)) = expected
            && let Some(package) = self.packages.get(id)
        {
            if package.mount == mount && package.version == version {
                return Ok(id.to_string());
            }
            return Err(problem(format!(
                "conflicting package '{id}': '{}' ({}) and '{mount}' ({version})",
                package.mount, package.version
            )));
        }
        if self.packages.len() >= MAX_PACKAGES {
            return Err(problem("package graph exceeds its package limit"));
        }
        let path = joined(mount, MANIFEST);
        let metadata = source(&path, self.read(&path)?)?;
        let mut records = records(&metadata)?;
        let manifest = records
            .remove("package")
            .ok_or_else(|| problem(format!("{path}: missing package record")))?;
        only(&path, &manifest, &["format", "id", "version", "entry"])?;
        if manifest.get("format") != Some(&Data::Int(1)) {
            return Err(problem(format!("{path}: expected package format 1")));
        }
        let id = field(&path, &manifest, "id", package_name)?.to_string();
        let vers = field(&path, &manifest, "version", version)?.to_string();
        if metadata.document.namespace() != Some(&id)
            || expected.is_some_and(|requested| requested != (&id, &vers))
        {
            return Err(problem(format!(
                "{path}: package ID, namespace or version does not match its declaration"
            )));
        }
        if self.packages.contains_key(&id) {
            return Err(problem(format!("{path}: duplicate package ID '{id}'")));
        }
        let entry = if manifest.contains_key("entry") {
            Some(
                field(&path, &manifest, "entry", |p| {
                    valid_path(p) && p.ends_with(".prio")
                })?
                .to_string(),
            )
        } else {
            None
        };
        let mut dependencies = Vec::new();
        let mut modules = Vec::new();
        for (name, fields) in &records {
            let label = format!("{path}: record {name}");
            if let Some(alias) = name.strip_prefix("dependency.")
                && alias.len() <= MAX_NAME
                && is_key(alias)
                && alias != "self"
            {
                only(&label, fields, &["id", "version", "path"])?;
                let dependency = field(&label, fields, "id", package_name)?;
                let requested = field(&label, fields, "version", version)?;
                let relative = field(&label, fields, "path", valid_path)?;
                if self.edges == MAX_EDGES {
                    return Err(problem("package graph exceeds its dependency edge limit"));
                }
                self.edges += 1;
                dependencies.push((alias, dependency, requested, relative));
            } else if let Some(module) = name.strip_prefix("module.")
                && package_name(module)
            {
                only(&label, fields, &["path", "namespace"])?;
                let relative = field(&label, fields, "path", |p| {
                    valid_path(p) && p.ends_with(".prio") && !matches!(p, MANIFEST | LOCK)
                })?;
                let namespace = field(&label, fields, "namespace", package_name)?;
                modules.push((module, relative, namespace));
            } else {
                return Err(problem(format!("{label}: invalid package record")));
            }
        }
        for (i, &(_, dep, vers, relative)) in dependencies.iter().enumerate() {
            for &(_, other_dep, other_version, other) in &dependencies[..i] {
                if (within(relative, other) || within(other, relative))
                    && (relative != other || dep != other_dep || vers != other_version)
                {
                    return Err(problem(format!(
                        "{path}: overlapping dependency mounts '{relative}' and '{other}'"
                    )));
                }
            }
        }
        self.packages.insert(
            id.clone(),
            Package {
                mount: mount.to_string(),
                version: vers,
                hash: metadata.hash,
                entry,
                dependencies: BTreeMap::new(),
            },
        );
        let mut paths = BTreeSet::new();
        for (module, relative, namespace) in modules {
            if self.libraries.len() >= MAX_MODULES {
                return Err(problem("package graph exceeds its module limit"));
            }
            if !paths.insert(relative)
                || dependencies
                    .iter()
                    .any(|(_, _, _, dep)| within(relative, dep))
            {
                return Err(problem(format!(
                    "{path}: module '{module}' has a duplicate path or uses a dependency mount"
                )));
            }
            let physical = joined(mount, relative);
            let library = source(&format!("{id}/{relative}"), self.read(&physical)?)?;
            if library.document.namespace() != Some(namespace) {
                return Err(problem(format!(
                    "{physical}: expected module namespace '{namespace}'"
                )));
            }
            self.libraries.insert(
                (id.clone(), module.to_string()),
                Library {
                    path: relative.to_string(),
                    source: library,
                    imports: Bindings::new(),
                },
            );
        }
        let mut bindings = BTreeMap::new();
        for (alias, dependency, vers, relative) in dependencies {
            let path = joined(mount, relative);
            let target = self.package(&path, Some((dependency, vers)))?;
            bindings.insert(alias.to_string(), target);
        }
        self.packages
            .get_mut(&id)
            .expect("package was inserted")
            .dependencies = bindings;
        Ok(id)
    }

    fn resolve(&self, owner: &str, source: &Source) -> Result<Bindings> {
        let mut diagnostics = Vec::new();
        let mut bindings = Bindings::new();
        for import in imports::declarations(&source.document, &mut diagnostics) {
            let package = &self.packages[owner];
            let target = if import.package == "self" {
                Some(owner)
            } else {
                package.dependencies.get(import.package).map(String::as_str)
            };
            let target = target.map(|p| (p.to_string(), import.module.to_string()));
            if let Some(target) = target.filter(|id| self.libraries.contains_key(id)) {
                bindings.insert(
                    import.alias.to_string(),
                    Binding {
                        target,
                        span: import.span,
                    },
                );
            } else {
                diagnostics.push(Diagnostic::error(
                    "P0033",
                    import.span,
                    format!(
                        "unresolved import '{}': no declared module '{}.{}'",
                        import.alias, import.package, import.module
                    ),
                ));
            }
        }
        if has_errors(&diagnostics) {
            Err(BuildError::Source {
                file: Box::new(source.file.clone()),
                libraries: Vec::new(),
                diagnostics,
            })
        } else {
            Ok(bindings)
        }
    }

    fn resolve_libraries(&mut self) -> Result<()> {
        let mut namespaces = BTreeSet::new();
        let mut bindings = Vec::new();
        for (id, library) in &self.libraries {
            let namespace = library
                .source
                .document
                .namespace()
                .expect("namespace checked on load");
            if !namespaces.insert(namespace) {
                return Err(problem(format!(
                    "duplicate package document namespace '{namespace}'"
                )));
            }
            bindings.push((id.clone(), self.resolve(&id.0, &library.source)?));
        }
        for (id, imports) in bindings {
            self.libraries
                .get_mut(&id)
                .expect("library was resolved")
                .imports = imports;
        }
        Ok(())
    }

    fn order(&self, roots: impl IntoIterator<Item = ModuleId>) -> Result<Vec<ModuleId>> {
        let mut pending = BTreeSet::new();
        let mut stack: Vec<_> = roots.into_iter().collect();
        while let Some(id) = stack.pop() {
            if pending.insert(id.clone()) {
                stack.extend(
                    self.libraries[&id]
                        .imports
                        .values()
                        .map(|binding| binding.target.clone()),
                );
            }
        }
        let mut order = Vec::new();
        let mut ready = BTreeSet::new();
        while !pending.is_empty() {
            let next = pending
                .iter()
                .find(|id| {
                    self.libraries[*id]
                        .imports
                        .values()
                        .all(|binding| ready.contains(&binding.target))
                })
                .cloned();
            let Some(id) = next else {
                let mut walk = Vec::new();
                let mut id = pending.first().expect("one pending library");
                while !walk.iter().any(|(visited, _)| visited == id) {
                    let library = &self.libraries[id];
                    let binding = library
                        .imports
                        .values()
                        .find(|binding| pending.contains(&binding.target))
                        .expect("blocked library has a pending dependency");
                    walk.push((id.clone(), binding.span));
                    id = &binding.target;
                }
                let chain = walk
                    .iter()
                    .skip_while(|(visited, _)| visited != id)
                    .map(|(visited, span)| {
                        let file = &self.libraries[visited].source.file;
                        format!("{}:{}", file.name, file.line_col(span.start).0)
                    })
                    .collect::<Vec<_>>()
                    .join(" -> ");
                return Err(problem(format!(
                    "module import cycle: {chain} -> {}",
                    self.libraries[id].source.file.name
                )));
            };
            pending.remove(&id);
            ready.insert(id.clone());
            order.push(id);
        }
        Ok(order)
    }

    fn pin_text(&self) -> String {
        let mut text = format!(
            "# Prio package lock\n\nprio: 0.0.3\nnamespace: {}\n\n## record root\nformat: 1\nid: {}\n",
            self.root,
            quote(&self.root)
        );
        for (id, pkg) in &self.packages {
            text.push_str(&format!(
                "\n## record package.{id}\nversion: {}\nmanifest-sha256: {}\nsource: {}\n",
                quote(&pkg.version),
                quote(&pkg.hash),
                if pkg.mount.is_empty() { "root" } else { "path" }
            ));
            if !pkg.mount.is_empty() {
                text.push_str(&format!("mount: {}\n", quote(&pkg.mount)));
            }
        }
        let edges = self.packages.iter().flat_map(|(id, package)| {
            package
                .dependencies
                .iter()
                .map(move |(alias, target)| (id, alias, target))
        });
        for (ordinal, (id, alias, target)) in edges.enumerate() {
            text.push_str(&format!(
                "\n## record edge.{}\nowner: {}\nalias: {}\ntarget: {}\n",
                ordinal + 1,
                quote(id),
                quote(alias),
                quote(target)
            ));
        }
        for (ordinal, ((owner, name), library)) in self.libraries.iter().enumerate() {
            text.push_str(&format!("\n## record module.{}\npackage: {}\nmodule: {}\npath: {}\nnamespace: {}\nbytes: {}\nsha256: {}\n",
                ordinal + 1, quote(owner), quote(name), quote(&library.path),
                quote(library.source.document.namespace().expect("validated namespace")),
                library.source.bytes.len(), quote(&library.source.hash)));
        }
        text
    }

    fn verify_lock(&mut self) -> Result<String> {
        let current = source(LOCK, self.read(LOCK)?)?;
        let text = self.pin_text();
        let expected = source(LOCK, text.as_bytes().to_vec())?;
        let payload = lock_records(&expected)?;
        if current.document.namespace() != Some(&self.root) || lock_records(&current)? != payload {
            return Err(problem(
                "stale package lock; review dependency changes and run 'prio lock --package <dir>'",
            ));
        }
        let rows: Vec<_> = payload
            .into_iter()
            .map(|(identity, fields)| {
                let data = Data::Record(fields.into_iter().collect());
                json!([
                    identity,
                    serde_json::from_str::<Json>(&data.to_json()).expect("Prio data is JSON")
                ])
            })
            .collect();
        Ok(digest("prio-package-lock-v1", &Json::Array(rows)))
    }

    fn selected(&mut self, entry: &Path) -> Result<(Source, Option<ModuleId>)> {
        let absolute = std::path::absolute(entry).map_err(|why| problem(why.to_string()))?;
        let logical = absolute
            .strip_prefix(&self.location)
            .map_err(|_| {
                problem(format!(
                    "{} is outside the selected package",
                    entry.display()
                ))
            })?
            .to_str()
            .filter(|p| valid_path(p) && p.ends_with(".prio"))
            .ok_or_else(|| problem("package entry must be a normalized .prio path"))?
            .to_string();
        if matches!(logical.as_str(), MANIFEST | LOCK)
            || self
                .packages
                .values()
                .any(|package| !package.mount.is_empty() && within(&logical, &package.mount))
        {
            return Err(problem(
                "the selected document belongs to package metadata or a dependency mount",
            ));
        }
        let library = self
            .libraries
            .iter()
            .find(|((owner, _), library)| owner == &self.root && library.path == logical)
            .map(|(id, _)| id.clone());
        let name = format!("{}/{logical}", self.root);
        let entry = if let Some(id) = &library {
            self.libraries[id].source.clone()
        } else {
            source(&name, self.read(&logical)?)?
        };
        if library.is_none()
            && self
                .libraries
                .values()
                .any(|library| library.source.document.namespace() == entry.document.namespace())
        {
            return Err(problem(
                "the selected document claims a package library namespace",
            ));
        }
        Ok((entry, library))
    }

    fn check_all_libraries(&self) -> Result<()> {
        let empty = source(
            "package lock",
            b"# Package lock\nprio: 0.0.3\nnamespace: prio.lock\n".to_vec(),
        )?;
        let order = self.order(self.libraries.keys().cloned())?;
        self.check(&empty, &order, &Bindings::new(), false)?;
        Ok(())
    }

    fn check(
        &self,
        entry: &Source,
        order: &[ModuleId],
        imports: &Bindings,
        is_library: bool,
    ) -> Result<(prio_lang::check::Checked, Vec<Diagnostic>, Vec<SourceFile>)> {
        let ids: BTreeMap<_, _> = order
            .iter()
            .enumerate()
            .map(|(i, id)| (id, i as u32 + 1))
            .collect();
        let bind = |imports: &Bindings| {
            imports
                .iter()
                .map(|(alias, binding)| (alias.clone(), ids[&binding.target]))
                .collect()
        };
        let mut inputs: Vec<_> = order
            .iter()
            .map(|id| {
                let library = &self.libraries[id];
                ScriptInput {
                    file: &library.source.file,
                    document: &library.source.document,
                    source: ids[id],
                    library: true,
                    bindings: bind(&library.imports),
                }
            })
            .collect();
        inputs.push(ScriptInput {
            file: &entry.file,
            document: &entry.document,
            source: 0,
            library: is_library,
            bindings: bind(imports),
        });
        let libraries = order
            .iter()
            .map(|id| self.libraries[id].source.file.clone())
            .collect();
        let (checked, diagnostics) = check_linked(&inputs);
        match checked {
            Some(checked) => Ok((checked, diagnostics, libraries)),
            None => Err(BuildError::Source {
                file: Box::new(entry.file.clone()),
                libraries,
                diagnostics,
            }),
        }
    }
}

// Domain-separated typed encoding. Object keys are bytewise sorted, lists
// retain canonical traversal order, and strings have explicit byte lengths.
fn digest(domain: &str, payload: &Json) -> String {
    fn length(hash: &mut Sha256, value: usize) {
        hash.update((value as u64).to_be_bytes());
    }
    fn text(hash: &mut Sha256, value: &str) {
        length(hash, value.len());
        hash.update(value.as_bytes());
    }
    fn value(hash: &mut Sha256, data: &Json) {
        match data {
            Json::Null => hash.update([0]),
            Json::Bool(flag) => hash.update([1, u8::from(*flag)]),
            Json::Number(number) => {
                hash.update([2]);
                text(hash, &number.to_string());
            }
            Json::String(string) => {
                hash.update([3]);
                text(hash, string);
            }
            Json::Array(items) => {
                hash.update([4]);
                length(hash, items.len());
                for item in items {
                    value(hash, item);
                }
            }
            Json::Object(fields) => {
                hash.update([5]);
                length(hash, fields.len());
                for (key, item) in fields.iter().collect::<BTreeMap<_, _>>() {
                    text(hash, key);
                    value(hash, item);
                }
            }
        }
    }
    let mut hash = Sha256::new();
    text(&mut hash, domain);
    value(&mut hash, payload);
    format!("{:x}", hash.finalize())
}

pub(crate) fn load(root: &Path, path: &Path, check_library: bool) -> Result<Loaded> {
    load_graph(Graph::open(root)?, path, check_library)
}

fn load_graph(mut graph: Graph, path: &Path, check_library: bool) -> Result<Loaded> {
    let lock_digest = graph.verify_lock()?;
    let (entry, library) = graph.selected(path)?;
    if library.is_some() && !check_library {
        return Err(problem("a package library cannot be built as an entry"));
    }
    let imports = graph.resolve(&graph.root, &entry)?;
    let order = graph.order(imports.values().map(|binding| binding.target.clone()))?;
    if order.len() + usize::from(library.is_some()) < graph.libraries.len() {
        graph.check_all_libraries()?;
    }
    let (checked, warnings, libraries) =
        graph.check(&entry, &order, &imports, library.is_some())?;
    let mut owners = BTreeSet::from([&graph.root]);
    let mut edges = Vec::new();
    let mut modules = Vec::new();
    let edge = |from: &str, alias: &str, target: &ModuleId| {
        json!({
            "from": from, "alias": alias, "package": target.0, "module": target.1
        })
    };
    for (alias, target) in &imports {
        edges.push(edge(&entry.file.name, alias, &target.target));
    }
    for id in &order {
        let library = &graph.libraries[id];
        owners.insert(&id.0);
        modules.push(json!({ "package": id.0, "module": id.1, "name": library.source.file.name,
            "sha256": library.source.hash, "bytes": library.source.bytes.len(),
            "namespace": library.source.document.namespace(), "language": library.source.document.language_version().ok() }));
        for (alias, target) in &library.imports {
            edges.push(edge(&library.source.file.name, alias, &target.target));
        }
    }
    let packages: Vec<_> = owners.into_iter().map(|id| {
        let package = &graph.packages[id];
        json!({ "id": id, "version": package.version, "mount": package.mount, "manifest_sha256": package.hash })
    }).collect();
    let identity = digest(
        "prio-program-source-v1",
        &json!({
            "entry": entry.file.name, "sha256": entry.hash, "packages": &packages,
            "modules": &modules, "edges": &edges,
        }),
    );
    Ok(Loaded {
        file: entry.file,
        checked,
        warnings,
        bytes: entry.bytes,
        sha256: entry.hash,
        libraries,
        package: Some(Provenance {
            digest: identity,
            lock_digest,
            modules,
            edges,
            packages,
        }),
    })
}

pub(crate) fn load_default(root: &Path) -> Result<(PathBuf, Loaded)> {
    let graph = Graph::open(root)?;
    let path = graph.packages[&graph.root]
        .entry
        .as_ref()
        .map(|path| root.join(path))
        .ok_or_else(|| problem("the package manifest does not declare a default entry"))?;
    let loaded = load_graph(graph, &path, false)?;
    Ok((path, loaded))
}

/// Replace a generated file without publishing a partial write.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    write_at(
        &dir,
        path.file_name().expect("a destination filename"),
        bytes,
    )
}

fn write_at(
    dir: &rustix::fd::OwnedFd,
    path: &std::ffi::OsStr,
    bytes: &[u8],
) -> std::io::Result<()> {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let temp = format!(".prio-write-{}-{nonce}", std::process::id());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        match openat(dir, temp.as_str(), flags, Mode::from_bits_truncate(0o644)) {
            Ok(file) => break (temp, File::from(file)),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    };
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            drop(file);
            renameat(dir, temp.as_str(), dir, path).map_err(Into::into)
        });
    if result.is_err() {
        let _ = unlinkat(dir, temp.as_str(), AtFlags::empty());
    }
    result
}

pub(crate) fn lock(root: &Path) -> Result<Vec<String>> {
    let mut graph = Graph::open(root)?;
    graph.check_all_libraries()?;
    let next = graph.pin_text();
    if next.len() as u64 > MAX_FILE {
        return Err(problem("the generated package lock exceeds its byte limit"));
    }
    let old = match statat(&graph.dir, LOCK, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(meta) if FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile => {
            Some(graph.read(LOCK)?)
        }
        Ok(_) => return Err(problem("refusing to replace a non-regular package lock")),
        Err(rustix::io::Errno::NOENT) => None,
        Err(error) => return Err(problem(format!("cannot inspect package lock: {error}"))),
    };
    if old.as_deref() == Some(next.as_bytes()) {
        return Ok(Vec::new());
    }
    let previous = old
        .and_then(|bytes| source(LOCK, bytes).ok())
        .and_then(|source| records(&source).ok());
    let current = records(&source(LOCK, next.as_bytes().to_vec())?)?;
    let changes = match previous {
        Some(previous) => previous
            .keys()
            .chain(current.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|key| previous.get(*key) != current.get(*key))
            .map(|key| printable(key))
            .collect(),
        None => current.keys().map(|key| printable(key)).collect(),
    };
    write_at(&graph.dir, std::ffi::OsStr::new(LOCK), next.as_bytes())
        .map_err(|why| problem(format!("write package lock: {why}")))?;
    Ok(changes)
}
