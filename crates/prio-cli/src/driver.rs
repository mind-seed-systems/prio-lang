//! The build pipeline:
//!
//! ```text
//! .prio source → parse and check → checked representation → generated Rust
//!              → pinned rustc → native executable and assembly
//! ```
//!
//! Every artifact is written to one output directory together with a manifest
//! that records what it was built from. Before anything is reused, the
//! manifest and the files are compared with what a fresh build would use.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use prio_lang::check::{Checked, Subagent, check};
use prio_lang::codegen::{BuildInfo, MapEntry, MapKind, generate_with_sources};
use prio_lang::data::Data;
use prio_lang::{Diagnostic, SourceFile};
use prio_rt::api::INTERFACE_VERSION;
use serde_json::Value as Json;

use crate::toolchain::{
    CODEGEN_FLAGS, COMPILER_VERSION, LINK_FLAGS, LOCKFILE_SHA256, PINNED_RUSTC, RUNTIME_SHA256,
    Toolchain, sha256_hex,
};
use crate::{package, runtime};

/// Version of the manifest layout.
pub const MANIFEST_VERSION: i64 = 1;

/// The files of a build besides the Rust, the assembly and the executable,
/// which are named after the program.
const MANIFEST_FILE: &str = "manifest.json";
const MAP_FILE: &str = "sourcemap.json";
const DIAGNOSTICS_FILE: &str = "rustc-diagnostics.jsonl";

/// A document as it was read and checked, once: whatever is done with it
/// afterwards is done with exactly these bytes.
pub struct Loaded {
    pub file: SourceFile,
    pub checked: Checked,
    pub warnings: Vec<Diagnostic>,
    pub bytes: Vec<u8>,
    pub(crate) libraries: Vec<SourceFile>,
    pub(crate) package: Option<package::Provenance>,
    /// The SHA-256 of `bytes`.
    pub sha256: String,
}

pub struct BuildOptions {
    pub source: PathBuf,
    /// The subagent to build. May be omitted when the document has one.
    pub agent: Option<String>,
    /// Where artifacts go. Defaults to `prio-out/<name>` beside the source.
    pub out_dir: Option<PathBuf>,
    /// Rebuild even when the existing artifacts are current.
    pub force: bool,
}

#[derive(Debug)]
pub struct BuildOutput {
    pub out_dir: PathBuf,
    pub executable: PathBuf,
    pub rust: PathBuf,
    pub assembly: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: Json,
    /// Warnings, from Prio's checks and from the Rust compiler.
    pub warnings: Vec<Diagnostic>,
    /// The existing artifacts were current and were kept.
    pub reused: bool,
    pub file: SourceFile,
    pub libraries: Vec<SourceFile>,
    /// The SHA-256 of the document's bytes, as they were read for this build.
    pub source_sha256: String,
}

#[derive(Debug)]
pub enum BuildError {
    /// The source file or the output directory cannot be used.
    Io(String),
    /// The document has errors.
    Source {
        file: Box<SourceFile>,
        libraries: Vec<SourceFile>,
        diagnostics: Vec<Diagnostic>,
    },
    /// The request does not select a buildable subagent.
    Selection(String),
    /// The toolchain is missing or is not the pinned one.
    Toolchain(String),
    /// The Rust compiler rejected generated code. This is a defect in Prio.
    Internal {
        message: String,
        nearest: Option<Box<Diagnostic>>,
        file: Box<SourceFile>,
        libraries: Vec<SourceFile>,
        raw: PathBuf,
    },
}

impl BuildError {
    pub fn render(&self) -> String {
        match self {
            BuildError::Io(message)
            | BuildError::Selection(message)
            | BuildError::Toolchain(message) => {
                format!("error: {message}\n")
            }
            BuildError::Source {
                file,
                libraries,
                diagnostics,
            } => diagnostics
                .iter()
                .map(|d| d.render_in(file, libraries))
                .collect::<Vec<_>>()
                .join("\n"),
            BuildError::Internal {
                message,
                nearest,
                file,
                libraries,
                raw,
            } => {
                let mut out = format!(
                    "error[P9000]: the Rust compiler rejected the code Prio generated\n  = note: this is a defect in Prio, not in your program\n  = note: {message}\n  = note: the compiler's own output is in {}\n",
                    raw.display()
                );
                if let Some(nearest) = nearest {
                    out.push_str("  = note: the nearest Prio source is:\n");
                    out.push_str(&nearest.render_in(file, libraries));
                }
                out
            }
        }
    }
}

/// Reads and checks a document.
pub fn load(source: &Path) -> Result<(SourceFile, Checked, Vec<Diagnostic>), BuildError> {
    let loaded = read(source)?;
    Ok((loaded.file, loaded.checked, loaded.warnings))
}

/// Reads a document once and checks it.
pub fn read(source: &Path) -> Result<Loaded, BuildError> {
    let bytes = fs::read(source)
        .map_err(|e| BuildError::Io(format!("cannot read {}: {e}", source.display())))?;
    let (file, checked, warnings) = check_bytes(source, &bytes, check)?;
    let sha256 = sha256_hex(&bytes);
    Ok(Loaded {
        file,
        checked,
        warnings,
        bytes,
        libraries: Vec::new(),
        package: None,
        sha256,
    })
}

/// Checks the bytes of a document read from `source`.
pub(crate) fn inspect(source: &Path) -> Result<(SourceFile, Checked, Vec<Diagnostic>), BuildError> {
    let bytes = fs::read(source)
        .map_err(|why| BuildError::Io(format!("cannot read {}: {why}", source.display())))?;
    check_bytes(source, &bytes, prio_lang::check::inspect_document)
}

fn check_bytes(
    source: &Path,
    bytes: &[u8],
    inspect: fn(&SourceFile) -> (Option<Checked>, Vec<Diagnostic>),
) -> Result<(SourceFile, Checked, Vec<Diagnostic>), BuildError> {
    let name = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "document.prio".to_string());
    let file = SourceFile::load(&name, bytes)
        .map_err(|e| BuildError::Io(format!("{}: {e}", source.display())))?;
    let (checked, diagnostics) = inspect(&file);
    match checked {
        Some(checked) => Ok((file, checked, diagnostics)),
        None => Err(BuildError::Source {
            file: Box::new(file),
            libraries: Vec::new(),
            diagnostics,
        }),
    }
}

/// The subagent a build is of: the one named, or the only one.
pub fn select<'c>(
    checked: &'c Checked,
    requested: Option<&str>,
) -> Result<&'c Subagent, BuildError> {
    match requested {
        Some(name) => checked.subagent(name).ok_or_else(|| {
            let available: Vec<&str> = checked.subagents.iter().map(|a| a.name.as_str()).collect();
            BuildError::Selection(format!(
                "the document has no subagent '{}'; it declares: {}",
                name,
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ))
        }),
        None => match checked.subagents.as_slice() {
            [only] => Ok(only),
            [] => Err(BuildError::Selection(
                "the document declares no subagent, so there is nothing to execute; \
                 use 'prio check' to validate it or 'prio inspect' to see what it declares"
                    .to_string(),
            )),
            many => Err(BuildError::Selection(format!(
                "the document declares several subagents; choose one with --agent: {}",
                many.iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        },
    }
}

fn artifact_name(source: &Path, agent: &Subagent, alone: bool) -> String {
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".to_string());
    let name = if alone {
        stem
    } else {
        format!("{}-{}", stem, agent.name)
    };
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn json_of(data: &Data) -> Json {
    serde_json::from_str(&data.to_json()).unwrap_or(Json::Null)
}

/// What decides whether two builds are the same build: everything the
/// artifacts are made from. That includes the source file's name, because
/// the program reports positions by it and the artifacts are named after it.
fn build_key(
    file: &SourceFile,
    source_hash: &str,
    language_version: &str,
    agent: &Subagent,
    toolchain: &Toolchain,
) -> String {
    let mut identity = String::new();
    for part in [
        "prio-build-key-v3",
        language_version,
        COMPILER_VERSION,
        INTERFACE_VERSION,
        source_hash,
        &file.name,
        &agent.name,
        prio_rt::RUNTIME_VERSION,
        RUNTIME_SHA256,
        &toolchain.verbose_version,
        &CODEGEN_FLAGS.join(" "),
        &LINK_FLAGS.join(" "),
    ] {
        identity.push_str(&part.len().to_string());
        identity.push(':');
        identity.push_str(part);
        identity.push('\n');
    }
    sha256_hex(identity.as_bytes())
}

fn file_hash(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|bytes| sha256_hex(&bytes))
}

/// Whether the artifacts in an output directory are the ones the manifest
/// describes and the manifest describes this build.
fn is_current(
    manifest_path: &Path,
    out_dir: &Path,
    key: &str,
    files: [(&str, &str); 5],
) -> Option<Json> {
    let manifest: Json = serde_json::from_slice(&fs::read(manifest_path).ok()?).ok()?;
    if manifest.get("build_key")?.as_str()? != key {
        return None;
    }
    let artifacts = manifest.get("artifacts")?.as_object()?;
    for (kind, file) in files {
        let artifact = artifacts.get(kind)?;
        if artifact.get("file")?.as_str()? != file {
            return None;
        }
        let bytes = fs::read(out_dir.join(file)).ok()?;
        if sha256_hex(&bytes) != artifact.get("sha256")?.as_str()? {
            return None;
        }
        if kind == "executable"
            && !bytes
                .windows(key.len())
                .any(|window| window == key.as_bytes())
        {
            return None;
        }
    }
    Some(manifest)
}

fn map_json(map: &[MapEntry], entry_file: &SourceFile, libraries: &[SourceFile]) -> Json {
    Json::Array(
        map.iter()
            .map(|entry| {
                let source = entry.span.source as usize;
                let file = if source == 0 {
                    entry_file
                } else {
                    &libraries[source - 1]
                };
                let (line, column) = file.line_col(entry.span.start);
                let (kind, name) = match &entry.kind {
                    MapKind::Statement => ("statement", None),
                    MapKind::Local(name) => ("local", Some(name)),
                    MapKind::Assignment(name) => ("assignment", Some(name)),
                    MapKind::Function(name) => ("function", Some(name)),
                    MapKind::ModuleVariable(name) => ("module-variable", Some(name)),
                };
                serde_json::json!({
                    "rust": [entry.line_start, entry.col_start, entry.line_end, entry.col_end],
                    "prio": [line, column],
                    "source_id": source,
                    "source": file.name,
                    "span": [entry.span.start, entry.span.end],
                    "kind": kind,
                    "name": name,
                })
            })
            .collect(),
    )
}

/// Where the artifacts of a subagent go when no directory is given:
/// `prio-out/<name>` beside the document.
pub fn out_dir_for(source: &Path, checked: &Checked, agent: &Subagent) -> PathBuf {
    let name = artifact_name(source, agent, checked.subagents.len() == 1);
    source
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("prio-out")
        .join(name)
}

/// Builds a subagent of a document.
pub fn build(options: &BuildOptions) -> Result<BuildOutput, BuildError> {
    build_loaded(options, read(&options.source)?)
}

/// Builds a subagent of a document that [`read`] read from
/// `options.source`. The bytes that were read are the ones compiled, and the
/// hash in the manifest is theirs, which is what a grant pinned to that hash
/// relies on.
pub fn build_loaded(options: &BuildOptions, loaded: Loaded) -> Result<BuildOutput, BuildError> {
    let _guard = lock_output(options, &loaded)?;
    build_locked(options, loaded)
}

pub(crate) fn lock_output(options: &BuildOptions, loaded: &Loaded) -> Result<fs::File, BuildError> {
    let agent = select(&loaded.checked, options.agent.as_deref())?;
    let out = options
        .out_dir
        .clone()
        .unwrap_or_else(|| out_dir_for(&options.source, &loaded.checked, agent));
    lock_directory(&out)
}

fn lock_directory(dir: &Path) -> Result<fs::File, BuildError> {
    let lock = (|| {
        fs::create_dir_all(dir)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(dir.join(".prio-build.lock"))?;
        file.lock()?;
        Ok::<_, std::io::Error>(file)
    })();
    lock.map_err(|why| BuildError::Io(format!("cannot lock {}: {why}", dir.display())))
}

pub(crate) fn build_locked(
    options: &BuildOptions,
    loaded: Loaded,
) -> Result<BuildOutput, BuildError> {
    let Loaded {
        file,
        checked,
        mut warnings,
        bytes: source_bytes,
        libraries,
        package,
        sha256: source_hash,
    } = loaded;
    let agent = select(&checked, options.agent.as_deref())?;
    let toolchain = Toolchain::discover().map_err(BuildError::Toolchain)?;
    let key = build_key(
        &file,
        package
            .as_ref()
            .map_or(source_hash.as_str(), |package| package.digest.as_str()),
        checked.language_version,
        agent,
        &toolchain,
    );

    let name = artifact_name(&options.source, agent, checked.subagents.len() == 1);
    let out_dir = match &options.out_dir {
        Some(dir) => dir.clone(),
        None => out_dir_for(&options.source, &checked, agent),
    };
    let rust_file = format!("{name}.rs");
    let assembly_file = format!("{name}.s");
    let diagnostics_file = DIAGNOSTICS_FILE;
    let map_file = MAP_FILE;
    let manifest_path = out_dir.join(MANIFEST_FILE);
    let executable = out_dir.join(&name);

    if !options.force
        && let Some(mut manifest) = is_current(
            &manifest_path,
            &out_dir,
            &key,
            [
                ("rust", &rust_file),
                ("assembly", &assembly_file),
                ("executable", &name),
                ("source_map", map_file),
                ("rustc_diagnostics", diagnostics_file),
            ],
        )
    {
        if let Some(package) = &package
            && manifest["source"]["lock_sha256"] != package.lock_digest
        {
            manifest["source"]["lock_sha256"] = Json::String(package.lock_digest.clone());
            package::atomic_write(&manifest_path, &manifest_bytes(&manifest)).map_err(|why| {
                BuildError::Io(format!("cannot update the validated lock receipt: {why}"))
            })?;
        }
        let raw = fs::read_to_string(out_dir.join(diagnostics_file)).unwrap_or_default();
        let map: Json = fs::read(out_dir.join(map_file))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Json::Null);
        warnings.extend(crate::rustc_diag::warnings(
            &crate::rustc_diag::parse(&raw),
            &map,
            &rust_file,
        ));
        return Ok(BuildOutput {
            rust: out_dir.join(&rust_file),
            assembly: out_dir.join(&assembly_file),
            executable,
            manifest_path,
            manifest,
            warnings,
            reused: true,
            out_dir,
            file,
            libraries,
            source_sha256: source_hash,
        });
    }

    // Invalidate the previous commit record and executable before starting a
    // rebuild. The selected output directory stays locked through publication.
    for stale in [&manifest_path, &executable, &out_dir.join(&assembly_file)] {
        match fs::remove_file(stale) {
            Ok(()) => {}
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => {}
            Err(why) => {
                return Err(BuildError::Io(format!(
                    "cannot remove {}: {why}",
                    stale.display()
                )));
            }
        }
    }
    let stage = PrivateDir::create_in(&out_dir, ".prio-stage-").map_err(BuildError::Io)?;
    let runtime = runtime::ensure(&toolchain).map_err(BuildError::Toolchain)?;
    let info = BuildInfo {
        build_key: &key,
        compiler_version: COMPILER_VERSION,
        source_hash: &source_hash,
    };
    let generated = generate_with_sources(&file, &libraries, &checked, agent, &info);
    let write = |path: PathBuf, bytes: &[u8]| -> Result<(), BuildError> {
        fs::write(&path, bytes)
            .map_err(|e| BuildError::Io(format!("cannot write {}: {e}", path.display())))
    };
    write(stage.path().join(&rust_file), generated.rust.as_bytes())?;
    let map = map_json(&generated.map, &file, &libraries);
    write(
        stage.path().join(map_file),
        serde_json::to_string_pretty(&map)
            .unwrap_or_default()
            .as_bytes(),
    )?;

    let mut command = Command::new(&toolchain.rustc);
    command
        .current_dir(stage.path())
        .args(CODEGEN_FLAGS)
        .args(LINK_FLAGS)
        .args([
            "--crate-type",
            "bin",
            "--crate-name",
            &name.replace('-', "_"),
        ])
        .arg("--extern")
        .arg(format!("prio_rt={}", runtime.rlib.display()))
        .arg("-L")
        .arg(format!("dependency={}", runtime.dir.display()))
        .arg("--emit")
        .arg(format!("asm={assembly_file},link={name}"))
        .args(["--error-format", "json"])
        .arg("--remap-path-prefix")
        .arg(format!("{}=.", stage.path().display()));
    if let Some(libc) = &toolchain.static_libc {
        command.arg("-L").arg(format!("native={}", libc.display()));
    }
    command.arg(&rust_file);
    let output = command
        .output()
        .map_err(|e| BuildError::Toolchain(format!("cannot run the Rust compiler: {e}")))?;
    let raw = String::from_utf8_lossy(&output.stderr).into_owned();
    write(stage.path().join(diagnostics_file), raw.as_bytes())?;
    let publish_artifact = |file: &str| {
        fs::rename(stage.path().join(file), out_dir.join(file))
            .map_err(|why| BuildError::Io(format!("cannot publish {file}: {why}")))
    };
    for file in [&*rust_file, map_file, diagnostics_file] {
        publish_artifact(file)?;
    }

    let rustc = crate::rustc_diag::parse(&raw);
    if !output.status.success() {
        let (message, nearest) = crate::rustc_diag::first_error(&rustc, &map);
        return Err(BuildError::Internal {
            message,
            nearest: nearest.map(Box::new),
            file: Box::new(file),
            libraries,
            raw: out_dir.join(diagnostics_file),
        });
    }
    warnings.extend(crate::rustc_diag::warnings(&rustc, &map, &rust_file));

    publish_artifact(&assembly_file)?;
    let artifact = |file: &str, covers: Option<&str>| -> Json {
        let mut entry = serde_json::json!({
            "file": file,
            "sha256": file_hash(&if file == name { stage.path().join(file) } else { out_dir.join(file) }),
        });
        if let (Some(covers), Some(object)) = (covers, entry.as_object_mut()) {
            object.insert("covers".to_string(), Json::String(covers.to_string()));
        }
        entry
    };
    let flags: Vec<&str> = CODEGEN_FLAGS
        .iter()
        .chain(LINK_FLAGS.iter())
        .copied()
        .collect();
    let mut manifest = serde_json::json!({
        "manifest_version": MANIFEST_VERSION,
        "build_key": key,
        "program": {
            "title": checked.title,
            "namespace": checked.namespace,
            "subagent": json_of(&agent.to_data(&checked.namespace)),
        },
        "source": {
            "name": file.name,
            "sha256": source_hash,
            "bytes": source_bytes.len(),
            "modules": [],
        },
        "language": {
            "version": checked.language_version,
            "compiler": COMPILER_VERSION,
        },
        "toolchain": {
            "rustc": toolchain.verbose_version.lines().next().unwrap_or_default(),
            "release": toolchain.release,
            "commit": toolchain.commit,
            "pinned": PINNED_RUSTC,
        },
        "dependencies": {
            "lockfile": { "file": "Cargo.lock", "sha256": LOCKFILE_SHA256, "note": "the lockfile of the prio toolchain build" },
            "program_crates": [
                { "name": "prio-rt", "version": prio_rt::RUNTIME_VERSION, "sha256": RUNTIME_SHA256, "features": [] }
            ],
        },
        "target": {
            "triple": toolchain.host,
            "flags": flags,
            "linkage": "static",
        },
        "interface": {
            "version": INTERFACE_VERSION,
            "protocol": prio_rt::rt::PROTOCOL_VERSION,
        },
        "artifacts": {
            "rust": artifact(&rust_file, None),
            "assembly": artifact(
                &assembly_file,
                Some("the generated program crate only; the runtime and the standard library are linked from their own objects"),
            ),
            "executable": artifact(&name, None),
            "source_map": artifact(map_file, None),
            "rustc_diagnostics": artifact(diagnostics_file, None),
            "runtime_assembly": {
                "sha256": file_hash(&runtime.assembly),
                "covers": "the prio-rt crate; kept in the toolchain cache, not in this directory",
            },
        },
        "schemas": json_of(&checked.schemas_data()),
        "indexes": checked.indexes.iter().map(|index| json_of(&index.to_data())).collect::<Vec<_>>(),
        "records": json_of(&checked.records_data()),
    });
    if let Some(package) = package {
        let source = &mut manifest["source"];
        source["program_sha256"] = Json::String(package.digest);
        source["lock_sha256"] = Json::String(package.lock_digest);
        source["modules"] = Json::Array(package.modules);
        source["import_edges"] = Json::Array(package.edges);
        source["packages"] = Json::Array(package.packages);
    }
    publish_artifact(&name)?;
    if let Err(why) = package::atomic_write(&manifest_path, &manifest_bytes(&manifest)) {
        let _ = fs::remove_file(&executable);
        return Err(BuildError::Io(format!(
            "cannot write {}: {why}",
            manifest_path.display()
        )));
    }
    Ok(BuildOutput {
        rust: out_dir.join(&rust_file),
        assembly: out_dir.join(&assembly_file),
        executable,
        manifest_path,
        manifest,
        warnings,
        reused: false,
        out_dir,
        file,
        libraries,
        source_sha256: source_hash,
    })
}

fn manifest_bytes(manifest: &Json) -> Vec<u8> {
    format!(
        "{}\n",
        serde_json::to_string_pretty(manifest).expect("JSON is serializable")
    )
    .into_bytes()
}

/// Distinguishes the private directories of one process.
static PRIVATE: AtomicU64 = AtomicU64::new(0);

/// A directory for one build that is run from where it was made, which no
/// other user can change: `runs/<unique>` under the cache directory, open to
/// its owner only. It is removed when dropped.
pub struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    pub fn create() -> Result<PrivateDir, String> {
        let runs = runtime::cache_root().join("runs");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&runs)
            .map_err(|e| format!("cannot create {}: {e}", runs.display()))?;
        let private = Self::create_in(&runs, "")?;
        // Whoever may write to the directory around it could put another
        // directory in its place.
        let around = fs::symlink_metadata(&runs)
            .map_err(|e| format!("cannot inspect {}: {e}", runs.display()))?;
        let own = fs::symlink_metadata(&private.path)
            .map_err(|e| format!("cannot inspect {}: {e}", private.path.display()))?;
        if !around.is_dir() || around.uid() != own.uid() || around.mode() & 0o022 != 0 {
            return Err(format!(
                "{} must be a directory that only its owner can change, and it is not",
                runs.display()
            ));
        }
        Ok(private)
    }

    fn create_in(parent: &Path, prefix: &str) -> Result<Self, String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let path = parent.join(format!(
            "{prefix}{}-{}{:09}-{}",
            std::process::id(),
            stamp.as_secs(),
            stamp.subsec_nanos(),
            PRIVATE.fetch_add(1, Ordering::SeqCst)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|why| format!("cannot create {}: {why}", path.display()))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Copies the artifacts of a build into a directory where they can be looked
/// at. A file in the way is replaced, never written through: a link there is
/// removed, not followed.
pub fn publish(output: &BuildOutput, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("cannot create {}: {e}", to.display()))?;
    let is_link = fs::symlink_metadata(to)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(true);
    if is_link {
        return Err(format!("{} is a link", to.display()));
    }
    let _guard = lock_directory(to).map_err(|why| why.render())?;
    for file in [
        output.rust.clone(),
        output.assembly.clone(),
        output.executable.clone(),
        output.out_dir.join(MAP_FILE),
        output.out_dir.join(DIAGNOSTICS_FILE),
        output.manifest_path.clone(),
    ] {
        let Some(name) = file.file_name() else {
            continue;
        };
        let target = to.join(name);
        let bytes = fs::read(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let mode = fs::metadata(&file)
            .map(|metadata| metadata.permissions().mode() & 0o777)
            .unwrap_or(0o644);
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot replace {}: {e}", target.display())),
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&target)
            .and_then(|mut copy| copy.write_all(&bytes))
            .map_err(|e| format!("cannot write {}: {e}", target.display()))?;
    }
    Ok(())
}
