//! An offline, operator-bound view of regular files in an exact Git commit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use command_fds::CommandFdExt;
use serde_json::{Value as Json, json};

use super::{Context, GitCheckout, GitObservation, PinnedCheckout, bind, valid_binding};
use crate::error::{HostError, bad_argument};
use crate::modules::base64;
use crate::modules::core::sha256_hex;
use crate::modules::github::transport::{Ended, run_process_capped};

pub(super) const OPERATION: &str = "git.content";
const MAX_PATHS: usize = 128;
const MAX_PATH_BYTES: usize = 1024;
const MAX_PATH_DEPTH: usize = 32;
const MAX_COMMIT_BYTES: usize = 64 << 10;
const MAX_TREE_BYTES: usize = 4 << 20;
const MAX_FILE_BYTES: usize = 1 << 20;
const MAX_FILE_TOTAL: usize = 4 << 20;
const TIME_LIMIT: Duration = Duration::from_secs(12);

/// A host's complete authorization for one immutable Git content selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitContentBinding {
    checkout: String,
    commit: String,
    paths: BTreeSet<String>,
}

impl GitContentBinding {
    pub fn new(checkout: &str, commit: &str, paths: Vec<String>) -> Result<Self, &'static str> {
        if !valid_binding(checkout) {
            return Err("a Git content binding needs a valid checkout identifier");
        }
        if !matches!(commit.len(), 40 | 64) || !lower_hex(commit) {
            return Err("a Git content binding needs a full lowercase commit ID");
        }
        if paths.is_empty() || paths.len() > MAX_PATHS || paths.iter().any(|path| !valid_path(path))
        {
            return Err("a Git content binding needs 1–128 exact repository-relative file paths");
        }
        let count = paths.len();
        let paths: BTreeSet<String> = paths.into_iter().collect();
        if paths.len() != count {
            return Err("a Git content binding cannot repeat a file path");
        }
        Ok(Self {
            checkout: checkout.to_owned(),
            commit: commit.to_owned(),
            paths,
        })
    }

    pub fn checkout(&self) -> &str {
        &self.checkout
    }
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && !path.contains('\0')
        && path.split('/').count() <= MAX_PATH_DEPTH
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".." | ".git"))
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub commit: String,
    pub files: Vec<SnapshotFile>,
}

#[derive(Debug)]
pub(crate) struct SnapshotFile {
    pub path: String,
    pub object: String,
    pub executable: bool,
    pub bytes: Vec<u8>,
}

impl Snapshot {
    pub(super) fn into_json(self) -> Json {
        let files = self
            .files
            .into_iter()
            .map(|file| {
                let sha256 = sha256_hex(&file.bytes);
                let bytes = file.bytes.len();
                let (encoding, content) = match String::from_utf8(file.bytes) {
                    Ok(text) => ("utf-8", text),
                    Err(error) => ("base64", base64::encode_compact(error.as_bytes())),
                };
                json!({
                    "path": file.path,
                    "object": file.object,
                    "executable": file.executable,
                    "content": content,
                    "encoding": encoding,
                    "bytes": bytes,
                    "sha256": sha256,
                })
            })
            .collect::<Vec<_>>();
        json!({ "commit": self.commit, "files": files })
    }
}

fn unavailable() -> HostError {
    HostError::new(
        "git.content_unavailable",
        "the pinned Git content is unavailable",
    )
}

fn unsupported() -> HostError {
    HostError::new(
        "git.content_unsupported",
        "the pinned selection includes a path other than a regular Git blob",
    )
}

fn limit() -> HostError {
    HostError::new(
        "git.content_limit",
        "the Git content acquisition exceeded its bounds",
    )
}

impl GitObservation {
    pub fn with_content(mut self, content: BTreeMap<String, GitContentBinding>) -> Self {
        self.content = content;
        self
    }

    fn configured_content(
        &self,
        id: &str,
    ) -> Result<(&GitContentBinding, &GitCheckout), HostError> {
        let binding = self.content.get(id).ok_or_else(unavailable)?;
        let checkout = self
            .checkouts
            .get(&binding.checkout)
            .filter(|_| self.has_disjoint_bindings)
            .ok_or_else(unavailable)?;
        Ok((binding, checkout))
    }

    /// The current binding pin the Index operator provisions in its worker document.
    pub fn content_binding_sha256(&self, id: &str) -> Result<String, HostError> {
        self.content_pins(id).map(|(_, pin)| pin)
    }

    pub(crate) fn content_pins(&self, id: &str) -> Result<(String, String), HostError> {
        let (binding, checkout) = self.configured_content(id)?;
        let strict_path =
            |path: &std::path::Path| path.to_str().map(str::to_owned).ok_or_else(unavailable);
        let selection = json!({
            "version": 1,
            "binding": id,
            "checkout": binding.checkout,
            "path": strict_path(&checkout.path)?,
            "git_dir": strict_path(&checkout.git_dir)?,
            "common_dir": strict_path(&checkout.common_dir)?,
            "paths": binding.paths,
        });
        let scope = sha256_hex(selection.to_string().as_bytes());
        let definition = json!({
            "version": 1,
            "selection": scope,
            "commit": binding.commit,
            "program": strict_path(&self.program)?,
            "runtime_files": self.runtime_files.iter().map(|path| strict_path(path)).collect::<Result<Vec<_>, _>>()?,
        });
        let pin = sha256_hex(definition.to_string().as_bytes());
        Ok((scope, pin))
    }

    pub(crate) fn read_content(
        &self,
        id: &str,
        context: &Context<'_>,
        deadline: Option<Instant>,
    ) -> Result<Snapshot, HostError> {
        if !valid_binding(id) {
            return Err(bad_argument(OPERATION, 0, "a host Git content binding"));
        }
        context.authority.require(OPERATION, Some(id))?;
        let (binding, checkout) = self.configured_content(id)?;
        let pinned = PinnedCheckout::open(checkout).map_err(|_| unavailable())?;
        let limit_at = Instant::now() + TIME_LIMIT;
        let reader = ObjectReader {
            host: self,
            pinned: &pinned,
            context,
            config: synthetic_config(binding.commit.len()),
            deadline: deadline.map_or(limit_at, |earlier| earlier.min(limit_at)),
            object_bytes: binding.commit.len() / 2,
        };
        let snapshot = reader.read(binding)?;
        pinned.verify(checkout).map_err(|_| unavailable())?;
        Ok(snapshot)
    }
}

/// The child sees objects, a valid HEAD and a generated object-format config.
fn synthetic_config(oid_length: usize) -> &'static str {
    if oid_length == 64 {
        "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectformat = sha256\n"
    } else {
        "[core]\nrepositoryformatversion = 0\n"
    }
}

struct ObjectReader<'a, 'run> {
    host: &'a GitObservation,
    pinned: &'a PinnedCheckout,
    context: &'a Context<'run>,
    config: &'static str,
    deadline: Instant,
    object_bytes: usize,
}

impl ObjectReader<'_, '_> {
    fn object(&self, kind: &str, oid: &str, budget: usize) -> Result<Vec<u8>, HostError> {
        use std::sync::atomic::Ordering;

        let check_cancel = || {
            if self.context.cancel.load(Ordering::Relaxed) {
                Err(HostError::new("cancelled", "the run was cancelled"))
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        let time = self.deadline.saturating_duration_since(Instant::now());
        if time.is_zero() {
            return Err(limit());
        }
        let mut command = self.host.command().map_err(|_| unavailable())?;
        let mut files = Vec::new();
        command.args(["--dir", "/metadata", "--dir", "/metadata/refs"]);
        bind(
            &mut command,
            &mut files,
            &self.pinned.head,
            "/metadata/HEAD",
        )?;
        bind(
            &mut command,
            &mut files,
            &self.pinned.objects,
            "/metadata/objects",
        )?;
        command.fd_mappings(files).map_err(|_| unavailable())?;
        command.args([
            "--file",
            "0",
            "/metadata/config",
            "--tmpfs",
            "/metadata/objects/info",
            "--remount-ro",
            "/metadata/objects/info",
            "--setenv",
            "GIT_DIR",
            "/metadata",
            "--setenv",
            "GIT_NO_LAZY_FETCH",
            "1",
            "--chdir",
            "/",
            "--remount-ro",
            "/",
            "/tool/git",
            "--no-pager",
            "cat-file",
            kind,
            oid,
        ]);
        let (ended, _) = run_process_capped(
            command,
            Some(self.config.as_bytes().to_vec()),
            time,
            budget as u64,
        );
        check_cancel()?;
        if Instant::now() >= self.deadline {
            return Err(limit());
        }
        let bytes = match ended {
            Ended::Exited {
                success: true,
                stdout,
                whole: true,
            } => stdout,
            Ended::Exited {
                success: true,
                whole: false,
                ..
            }
            | Ended::TimedOut => return Err(limit()),
            _ => return Err(unavailable()),
        };
        if object_hash(kind, &bytes, self.object_bytes) != oid {
            return Err(unavailable());
        }
        Ok(bytes)
    }

    fn read(&self, binding: &GitContentBinding) -> Result<Snapshot, HostError> {
        let commit = self.object("commit", &binding.commit, MAX_COMMIT_BYTES)?;
        let root = commit
            .split(|byte| *byte == b'\n')
            .next()
            .and_then(|line| line.strip_prefix(b"tree "))
            .and_then(|oid| std::str::from_utf8(oid).ok())
            .filter(|oid| oid.len() == self.object_bytes * 2 && lower_hex(oid))
            .ok_or_else(unavailable)?;
        let mut tables = BTreeMap::new();
        let mut tree_budget = MAX_TREE_BYTES;
        let mut file_budget = MAX_FILE_TOTAL;
        let mut files = Vec::new();
        for path in &binding.paths {
            let entry = self.entry(root, path, &mut tables, &mut tree_budget)?;
            if !matches!(entry.mode, Mode::File | Mode::Executable) {
                return Err(unsupported());
            }
            let bytes = self.object("blob", &entry.oid, file_budget.min(MAX_FILE_BYTES))?;
            file_budget -= bytes.len();
            files.push(SnapshotFile {
                path: path.clone(),
                object: entry.oid,
                executable: entry.mode == Mode::Executable,
                bytes,
            });
        }
        Ok(Snapshot {
            commit: binding.commit.clone(),
            files,
        })
    }

    fn entry(
        &self,
        root: &str,
        path: &str,
        tables: &mut BTreeMap<String, Tree>,
        budget: &mut usize,
    ) -> Result<Entry, HostError> {
        let mut tree_oid = root.to_owned();
        let mut components = path.split('/').peekable();
        while let Some(part) = components.next() {
            if !tables.contains_key(&tree_oid) {
                let bytes = self.object("tree", &tree_oid, *budget)?;
                *budget -= bytes.len();
                tables.insert(tree_oid.clone(), Tree::parse(&bytes, self.object_bytes)?);
            }
            let entry = tables[&tree_oid]
                .0
                .get(part.as_bytes())
                .ok_or_else(unavailable)?;
            if components.peek().is_none() {
                return Ok(entry.clone());
            }
            if entry.mode != Mode::Tree {
                return Err(unsupported());
            }
            tree_oid = entry.oid.clone();
        }
        Err(unavailable())
    }
}

struct Tree(BTreeMap<Vec<u8>, Entry>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Tree,
    File,
    Executable,
    Other,
}

#[derive(Clone, Debug)]
struct Entry {
    mode: Mode,
    oid: String,
}

impl Tree {
    fn parse(mut bytes: &[u8], object_bytes: usize) -> Result<Self, HostError> {
        let mut entries = BTreeMap::new();
        while !bytes.is_empty() {
            let space = bytes
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(unavailable)?;
            let mode = match &bytes[..space] {
                b"40000" => Mode::Tree,
                b"100644" => Mode::File,
                b"100755" => Mode::Executable,
                _ => Mode::Other,
            };
            let rest = &bytes[space + 1..];
            let nul = rest
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(unavailable)?;
            let name = &rest[..nul];
            if name.is_empty() || name.contains(&b'/') || matches!(name, b"." | b"..") {
                return Err(unavailable());
            }
            let (oid, next) = rest[nul + 1..]
                .split_at_checked(object_bytes)
                .ok_or_else(unavailable)?;
            if entries
                .insert(
                    name.to_vec(),
                    Entry {
                        mode,
                        oid: hex(oid),
                    },
                )
                .is_some()
            {
                return Err(unavailable());
            }
            bytes = next;
        }
        Ok(Self(entries))
    }
}

fn object_hash(kind: &str, bytes: &[u8], object_bytes: usize) -> String {
    let header = format!("{kind} {}\0", bytes.len());
    if object_bytes == 20 {
        let mut digest = openssl::sha::Sha1::new();
        digest.update(header.as_bytes());
        digest.update(bytes);
        hex(&digest.finish())
    } else {
        let mut digest = openssl::sha::Sha256::new();
        digest.update(header.as_bytes());
        digest.update(bytes);
        hex(&digest.finish())
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a string cannot fail");
    }
    output
}
