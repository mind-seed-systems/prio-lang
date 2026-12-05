//! Read-only, checkout-scoped Git observations from host-owned bindings.

mod content;

pub use content::GitContentBinding;
pub(crate) use content::Snapshot as GitSnapshot;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use command_fds::{CommandFdExt, FdMapping};
use rustix::fs::{FileType, Mode, OFlags, Stat, fstat, open, openat};
use serde_json::{Value as Json, json};

use super::github::transport::{Ended, run_process};
use super::{Context, Module, core::rfc3339};
use crate::error::{HostError, arg_str, bad_argument};
use crate::index::scan_fs::open_root;
use crate::policy::normalize_path;
use crate::sandbox::find_program;

const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CONFIG: usize = 64 << 10;
const MAX_POINTER: u64 = 4096;
const OPERATION: &str = "git.observe";

/// A host-approved checkout and its administrative paths. The caller cannot
/// supply or enumerate bindings. `git_dir` is private to the worktree and
/// `common_dir` owns its repository's object and ref stores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitCheckout {
    pub path: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

/// The `git` namespace. The binary and its runtime files are trusted host
/// provisioning. Runtime paths are individual files (e.g. ELF libraries),
/// mounted at their original absolute paths, never whole host trees.
pub struct GitObservation {
    checkouts: BTreeMap<String, GitCheckout>,
    content: BTreeMap<String, GitContentBinding>,
    program: PathBuf,
    runtime_files: Vec<PathBuf>,
    has_disjoint_bindings: bool,
}

impl GitObservation {
    pub fn new(
        checkouts: BTreeMap<String, GitCheckout>,
        program: PathBuf,
        runtime_files: Vec<PathBuf>,
    ) -> Self {
        let has_disjoint_bindings = disjoint_checkouts(&checkouts);
        Self {
            checkouts,
            content: BTreeMap::new(),
            program,
            runtime_files,
            has_disjoint_bindings,
        }
    }
}

/// Approved descriptors for hint collection. They do not attest checkout
/// state; the confined inspector always opens and checks the binding again.
pub(crate) struct GitWatchRoots {
    pub(crate) checkout: OwnedFd,
    pub(crate) local: Option<OwnedFd>,
    pub(crate) common: OwnedFd,
    pub(crate) refs: OwnedFd,
    pub(crate) info: Option<OwnedFd>,
    pub(crate) objects: OwnedFd,
    pub(crate) object_info: OwnedFd,
}

/// The caller checks the exact Git capability before opening any descriptors.
pub(crate) fn watch_roots(checkout: &GitCheckout) -> Result<GitWatchRoots, HostError> {
    let pinned = PinnedCheckout::open(checkout)?;
    let info = open_child(&pinned.common_dir, "info", FileType::Directory)?;
    let object_info = required_child(&pinned.objects, "info", FileType::Directory)?;
    Ok(GitWatchRoots {
        checkout: pinned.checkout,
        local: pinned.linked.then_some(pinned.git_dir),
        common: pinned.common_dir,
        refs: pinned.refs,
        info,
        objects: pinned.objects,
        object_info,
    })
}

impl Module for GitObservation {
    fn namespaces(&self) -> &'static [&'static str] {
        &["git"]
    }

    fn call(
        &mut self,
        function: &str,
        args: &[Json],
        context: &mut Context<'_>,
    ) -> Result<Vec<Json>, HostError> {
        let binding = arg_str(args, 0, function)?;
        match function {
            OPERATION => self.observe(binding, context, None),
            content::OPERATION => self
                .read_content(binding, context, None)
                .map(|view| view.into_json()),
            _ => Err(unavailable()),
        }
        .map(|report| vec![report])
    }
}

impl GitObservation {
    pub(crate) fn observe(
        &self,
        binding: &str,
        context: &Context<'_>,
        deadline: Option<Instant>,
    ) -> Result<Json, HostError> {
        if !valid_binding(binding) {
            return Err(bad_argument(OPERATION, 0, "a host Git checkout identifier"));
        }
        context.authority.require("git.read", Some(binding))?;
        if !self.has_disjoint_bindings {
            return Err(unavailable());
        }
        let checkout = self.checkouts.get(binding).ok_or_else(unavailable)?;
        let started_at = now();
        let pinned = PinnedCheckout::open(checkout)?;
        let preferences = self.preferences(&pinned, context, deadline)?;
        let (config, variables) = preferences.status_config();
        let mut command = self.command()?;
        pinned.bind(&mut command)?;
        command
            .args(["--file", "0", "/metadata/config"])
            .args(["--setenv", "GIT_WORK_TREE", "/checkout"])
            .args(["--setenv", "GIT_DIR", "/metadata"]);
        for (index, (key, value)) in variables.iter().enumerate() {
            command
                .args(["--setenv", &format!("GIT_CONFIG_KEY_{index}"), key])
                .args(["--setenv", &format!("GIT_CONFIG_VALUE_{index}"), value]);
        }
        command.args([
            "--setenv",
            "GIT_CONFIG_COUNT",
            &variables.len().to_string(),
            "--chdir",
            "/checkout",
            "--remount-ro",
            "/",
            "/tool/git",
            "--no-pager",
            "status",
            "--porcelain=v2",
            "--branch",
            "--ahead-behind",
            "--untracked-files=normal",
            "--ignore-submodules=all",
            "--no-renames",
            "-z",
        ]);
        let output = run(command, Some(config.into_bytes()), context, deadline)?;
        pinned.verify(checkout)?;
        let mut report = report(&output, pinned.branch.as_deref())?;
        report["checkout_id"] = json!(binding);
        report["started_at"] = json!(started_at);
        report["observed_at"] = json!(now());
        report["shallow"] = json!(pinned.shallow.is_some());
        report["checkout_kind"] = json!(if checkout.git_dir == checkout.common_dir {
            "primary"
        } else {
            "linked"
        });
        Ok(report)
    }
}

pub(crate) fn valid_binding(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(crate) fn disjoint_checkouts(checkouts: &BTreeMap<String, GitCheckout>) -> bool {
    let mut roots: Vec<_> = checkouts.values().map(|checkout| &checkout.path).collect();
    roots.sort_unstable();
    roots.windows(2).all(|pair| !pair[1].starts_with(pair[0]))
}

fn unavailable() -> HostError {
    HostError::new("git.unavailable", "a scoped Git observation is unavailable").retryable()
}

fn unsupported() -> HostError {
    HostError::new(
        "git.unsupported",
        "the checkout uses Git features outside the isolated observation profile",
    )
}

fn now() -> String {
    rfc3339(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
}

/// Bind descriptors in the child, where the mapping is close-on-exec until
/// just before launch. The child binds the pinned inode through /proc/self/fd
/// and bubblewrap closes these descriptors before running Git in the jail.
fn bind(
    command: &mut Command,
    files: &mut Vec<FdMapping>,
    fd: &OwnedFd,
    target: &str,
) -> Result<(), HostError> {
    let child_fd = 3 + files.len() as i32;
    files.push(FdMapping {
        parent_fd: fd.try_clone().map_err(|_| unavailable())?,
        child_fd,
    });
    command.args(["--ro-bind", &format!("/proc/self/fd/{child_fd}"), target]);
    Ok(())
}

fn open_child(dir: &OwnedFd, name: &str, ty: FileType) -> Result<Option<OwnedFd>, HostError> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let descriptor = match openat(dir, name, flags, Mode::empty()) {
        Ok(descriptor) => descriptor,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    let metadata = fstat(&descriptor).map_err(|_| unavailable())?;
    if FileType::from_raw_mode(metadata.st_mode) != ty {
        return Err(unavailable());
    }
    Ok(Some(descriptor))
}

fn required_child(dir: &OwnedFd, name: &str, ty: FileType) -> Result<OwnedFd, HostError> {
    open_child(dir, name, ty)?.ok_or_else(unavailable)
}

fn io(root: &Path) -> Result<OwnedFd, HostError> {
    if !root.is_absolute() || root == Path::new("/") || root != normalize_path(root) {
        return Err(unavailable());
    }
    open_root(Path::new("/"), root).map_err(|_| unavailable())
}

fn pointer(dir: &OwnedFd, name: &str, base: &Path, prefix: &str) -> Result<PathBuf, HostError> {
    let file = required_child(dir, name, FileType::RegularFile)?;
    let text = small_file(&file)?;
    let value = text.strip_prefix(prefix).ok_or_else(unavailable)?;
    if value.is_empty() || value.contains(['\n', '\r', '\0']) {
        return Err(unavailable());
    }
    Ok(normalize_path(&base.join(value)))
}

fn small_file(file: &OwnedFd) -> Result<String, HostError> {
    // procfs refers to the verified regular-file inode, even if its old
    // pathname has since been replaced. It is never a repository-provided link.
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let file = std::fs::File::from(
        open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).map_err(|_| unavailable())?,
    );
    let mut text = String::new();
    file.take(MAX_POINTER + 1)
        .read_to_string(&mut text)
        .map_err(|_| unavailable())?;
    if text.len() as u64 > MAX_POINTER {
        return Err(unavailable());
    }
    text.truncate(text.trim_end_matches(['\n', '\r']).len());
    Ok(text)
}

fn same_inode(left: &OwnedFd, right: &OwnedFd) -> Result<bool, HostError> {
    let left = fstat(left).map_err(|_| unavailable())?;
    let right = fstat(right).map_err(|_| unavailable())?;
    Ok((left.st_dev, left.st_ino) == (right.st_dev, right.st_ino))
}

fn same_version(old: &Stat, new: &Stat) -> bool {
    (old.st_dev, old.st_ino, old.st_size) == (new.st_dev, new.st_ino, new.st_size)
        && (old.st_mtime, old.st_mtime_nsec) == (new.st_mtime, new.st_mtime_nsec)
        && (old.st_ctime, old.st_ctime_nsec) == (new.st_ctime, new.st_ctime_nsec)
}

struct PinnedCheckout {
    checkout: OwnedFd,
    git_dir: OwnedFd,
    common_dir: OwnedFd,
    head: OwnedFd,
    index: Option<OwnedFd>,
    refs: OwnedFd,
    objects: OwnedFd,
    config: OwnedFd,
    packed_refs: Option<OwnedFd>,
    shallow: Option<OwnedFd>,
    spec: Vec<(&'static str, OwnedFd)>,
    linked: bool,
    branch: Option<String>,
    file_versions: Vec<(&'static str, Stat)>,
}

impl PinnedCheckout {
    fn open(binding: &GitCheckout) -> Result<Self, HostError> {
        let checkout = io(&binding.path)?;
        let git_dir = io(&binding.git_dir)?;
        let common_dir = io(&binding.common_dir)?;
        let local_marker = binding.path.join(".git");
        if binding.git_dir == binding.common_dir {
            if binding.git_dir != local_marker
                || !same_inode(
                    &git_dir,
                    &required_child(&checkout, ".git", FileType::Directory)?,
                )?
            {
                return Err(unavailable());
            }
        } else if pointer(&checkout, ".git", &binding.path, "gitdir: ")? != binding.git_dir
            || pointer(&git_dir, "gitdir", &binding.git_dir, "")? != local_marker
            || pointer(&git_dir, "commondir", &binding.git_dir, "")? != binding.common_dir
        {
            return Err(unavailable());
        }

        let mut spec = Vec::new();
        if let Some(info) = open_child(&common_dir, "info", FileType::Directory)? {
            for name in ["exclude", "attributes"] {
                if let Some(file) = open_child(&info, name, FileType::RegularFile)? {
                    spec.push((name, file));
                }
            }
        }
        let head = required_child(&git_dir, "HEAD", FileType::RegularFile)?;
        let branch = small_file(&head)?
            .strip_prefix("ref: refs/heads/")
            .map(str::to_owned);
        let objects = required_child(&common_dir, "objects", FileType::Directory)?;
        let object_info = required_child(&objects, "info", FileType::Directory)?;
        for name in ["alternates", "http-alternates"] {
            if open_child(&object_info, name, FileType::RegularFile)?.is_some() {
                return Err(unsupported());
            }
        }
        let mut pinned = Self {
            head,
            index: open_child(&git_dir, "index", FileType::RegularFile)?,
            refs: required_child(&common_dir, "refs", FileType::Directory)?,
            objects,
            config: required_child(&common_dir, "config", FileType::RegularFile)?,
            packed_refs: open_child(&common_dir, "packed-refs", FileType::RegularFile)?,
            shallow: open_child(&common_dir, "shallow", FileType::RegularFile)?,
            checkout,
            git_dir,
            common_dir,
            spec,
            linked: binding.git_dir != binding.common_dir,
            branch,
            file_versions: Vec::new(),
        };
        pinned.file_versions = pinned.file_versions()?;
        Ok(pinned)
    }

    fn bind(&self, command: &mut Command) -> Result<(), HostError> {
        let mut files = Vec::new();
        bind(command, &mut files, &self.checkout, "/checkout")?;
        // The working tree may include a `.git` administrative directory
        // containing sibling worktree locators. Mask it before executing Git.
        if self.linked {
            command.args(["--ro-bind", "/dev/null", "/checkout/.git"]);
        } else {
            command.args([
                "--tmpfs",
                "/checkout/.git",
                "--remount-ro",
                "/checkout/.git",
            ]);
        }
        command.args(["--dir", "/metadata", "--dir", "/metadata/info"]);
        bind(command, &mut files, &self.head, "/metadata/HEAD")?;
        bind(command, &mut files, &self.objects, "/metadata/objects")?;
        // A newly created alternates file cannot expand the object scope after
        // the preflight. Commit graphs in this directory are optional to Git.
        command.args([
            "--tmpfs",
            "/metadata/objects/info",
            "--remount-ro",
            "/metadata/objects/info",
        ]);
        bind(command, &mut files, &self.refs, "/metadata/refs")?;
        for (target, file) in [
            ("/metadata/index", &self.index),
            ("/metadata/packed-refs", &self.packed_refs),
            ("/metadata/shallow", &self.shallow),
        ] {
            if let Some(file) = file {
                bind(command, &mut files, file, target)?;
            }
        }
        for (name, file) in &self.spec {
            bind(command, &mut files, file, &format!("/metadata/info/{name}"))?;
        }
        command.fd_mappings(files).map_err(|_| unavailable())?;
        Ok(())
    }

    fn verify(&self, binding: &GitCheckout) -> Result<(), HostError> {
        let current = Self::open(binding)?;
        if self.branch != current.branch
            || self.file_versions.len() != current.file_versions.len()
            || !self.file_versions.iter().zip(&current.file_versions).all(
                |((old_name, old), (new_name, new))| old_name == new_name && same_version(old, new),
            )
        {
            return Err(unavailable());
        }
        for (old, new) in [
            (&self.checkout, &current.checkout),
            (&self.git_dir, &current.git_dir),
            (&self.common_dir, &current.common_dir),
            (&self.refs, &current.refs),
            (&self.objects, &current.objects),
        ] {
            if !same_inode(old, new)? {
                return Err(unavailable());
            }
        }
        Ok(())
    }

    fn file_versions(&self) -> Result<Vec<(&'static str, Stat)>, HostError> {
        let files = [
            ("HEAD", Some(&self.head)),
            ("config", Some(&self.config)),
            ("index", self.index.as_ref()),
            ("packed-refs", self.packed_refs.as_ref()),
            ("shallow", self.shallow.as_ref()),
        ];
        files
            .into_iter()
            .filter_map(|(name, file)| file.map(|file| (name, file)))
            .chain(self.spec.iter().map(|(name, file)| (*name, file)))
            .map(|(name, file)| {
                fstat(file)
                    .map(|version| (name, version))
                    .map_err(|_| unavailable())
            })
            .collect()
    }
}

impl GitObservation {
    fn trusted_tool(&self, path: &Path) -> Result<PathBuf, HostError> {
        if !path.is_absolute() {
            return Err(unavailable());
        }
        let tool = path.canonicalize().map_err(|_| unavailable())?;
        if !tool.is_file()
            || self.checkouts.values().any(|checkout| {
                [&checkout.path, &checkout.git_dir, &checkout.common_dir]
                    .iter()
                    .any(|directory| tool.starts_with(directory))
            })
        {
            return Err(unavailable());
        }
        Ok(tool)
    }

    fn command(&self) -> Result<Command, HostError> {
        let limit = self.trusted_tool(&find_program("prlimit").ok_or_else(unavailable)?)?;
        let bwrap = self.trusted_tool(&find_program("bwrap").ok_or_else(unavailable)?)?;
        let program = self.trusted_tool(&self.program)?;
        if self.runtime_files.len() > 32 {
            return Err(unavailable());
        }
        let mut command = Command::new(limit);
        command
            .env_clear()
            .args(["--as=536870912", "--cpu=6", "--nofile=64", "--core=0", "--"])
            .arg(bwrap)
            .args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--die-with-parent",
                "--new-session",
                "--clearenv",
                "--cap-drop",
                "ALL",
                "--dev",
                "/dev",
                "--setenv",
                "LC_ALL",
                "C",
                "--setenv",
                "GIT_CONFIG_NOSYSTEM",
                "1",
                "--setenv",
                "GIT_CONFIG_GLOBAL",
                "/dev/null",
                "--setenv",
                "GIT_OPTIONAL_LOCKS",
                "0",
                "--setenv",
                "GIT_ATTR_NOSYSTEM",
                "1",
                "--setenv",
                "GIT_NO_REPLACE_OBJECTS",
                "1",
                "--setenv",
                "GIT_TERMINAL_PROMPT",
                "0",
                "--ro-bind",
            ])
            .arg(program)
            .arg("/tool/git");
        for path in &self.runtime_files {
            if !path.is_absolute()
                || path != &normalize_path(path)
                || !path
                    .components()
                    .skip(1)
                    .all(|part| matches!(part, Component::Normal(_)))
                || [
                    "/checkout",
                    "/metadata",
                    "/proc",
                    "/dev",
                    "/tool",
                    "/repo-config",
                ]
                .iter()
                .any(|reserved| path.starts_with(reserved))
            {
                return Err(unavailable());
            }
            command
                .arg("--ro-bind")
                .arg(self.trusted_tool(path)?)
                .arg(path);
        }
        Ok(command)
    }

    fn preferences(
        &self,
        pinned: &PinnedCheckout,
        context: &Context<'_>,
        deadline: Option<Instant>,
    ) -> Result<Preferences, HostError> {
        let metadata = fstat(&pinned.config).map_err(|_| unavailable())?;
        if metadata.st_size > MAX_CONFIG as i64 {
            return Err(unsupported());
        }
        let mut command = self.command()?;
        let mut files = Vec::new();
        bind(&mut command, &mut files, &pinned.config, "/repo-config")?;
        command.fd_mappings(files).map_err(|_| unavailable())?;
        command.args([
            "--chdir",
            "/",
            "--remount-ro",
            "/",
            "/tool/git",
            "--no-pager",
            "config",
            "--file",
            "/repo-config",
            "--no-includes",
            "--null",
            "--list",
        ]);
        Preferences::parse(&run(command, None, context, deadline)?)
    }
}

fn run(
    command: Command,
    input: Option<Vec<u8>>,
    context: &Context<'_>,
    deadline: Option<Instant>,
) -> Result<Vec<u8>, HostError> {
    let cancelled = || context.cancel.load(Ordering::Relaxed);
    if cancelled() {
        return Err(HostError::new("cancelled", "the run was cancelled"));
    }
    let now = Instant::now();
    let timeout = deadline.map_or(TIMEOUT, |deadline| {
        deadline.saturating_duration_since(now).min(TIMEOUT)
    });
    if timeout.is_zero() {
        return Err(HostError::new(
            "index.budget",
            "Git observation exhausted the worker time budget",
        ));
    }
    let (ended, _) = run_process(command, input, timeout);
    if cancelled() {
        return Err(HostError::new("cancelled", "the run was cancelled"));
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(HostError::new(
            "index.budget",
            "Git observation exhausted the worker time budget",
        ));
    }
    match ended {
        Ended::Exited {
            success: true,
            stdout,
            whole: true,
        } => Ok(stdout),
        _ => Err(unavailable()),
    }
}

type Settings = Vec<(String, String)>;

struct Preferences {
    sha256: bool,
    variables: Settings,
}

impl Preferences {
    fn parse(output: &[u8]) -> Result<Self, HostError> {
        if output.len() > MAX_CONFIG {
            return Err(unsupported());
        }
        let output = std::str::from_utf8(output).map_err(|_| unsupported())?;
        let mut sha256 = false;
        let mut variables = Vec::new();
        for entry in output.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            let stable = match key {
                "core.filemode" | "core.symlinks" | "core.ignorecase" | "core.autocrlf" => true,
                "extensions.objectformat" if value == "sha256" => {
                    sha256 = true;
                    false
                }
                "extensions.objectformat" if value == "sha1" => {
                    sha256 = false;
                    false
                }
                "extensions.refstorage" if value == "files" => false,
                "core.repositoryformatversion" if matches!(value, "0" | "1") => false,
                "extensions.preciousobjects" | "extensions.noop" => false,
                "core.sparsecheckout" | "core.bare"
                    if matches!(value, "false" | "no" | "off" | "0") =>
                {
                    false
                }
                _ if key.starts_with("include.")
                    || key.starts_with("includeif.")
                    || key.starts_with("extensions.")
                    || key.starts_with("filter.")
                    || matches!(
                        key,
                        "core.sparsecheckout"
                            | "core.bare"
                            | "core.attributesfile"
                            | "core.splitindex"
                            | "core.worktree"
                            | "core.repositoryformatversion"
                    ) =>
                {
                    return Err(unsupported());
                }
                _ if key.starts_with("branch.") => {
                    key.ends_with(".remote") || key.ends_with(".merge")
                }
                _ if key.starts_with("remote.") => key.ends_with(".fetch"),
                _ => false,
            };
            if stable {
                if variables.len() >= 128 || key.len() > 512 || value.len() > 1024 {
                    return Err(unsupported());
                }
                variables.push((key.to_owned(), value.to_owned()));
            }
        }
        Ok(Self { sha256, variables })
    }

    fn status_config(self) -> (String, Settings) {
        let mut variables = self.variables;
        for (key, value) in [
            ("core.fsmonitor", "false"),
            ("core.hookspath", "/dev/null"),
            ("core.untrackedcache", "false"),
            ("submodule.recurse", "false"),
        ] {
            variables.push((key.to_owned(), value.to_owned()));
        }
        let config = if self.sha256 {
            "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectformat = sha256\n"
        } else {
            "[core]\nrepositoryformatversion = 0\n"
        };
        (config.to_owned(), variables)
    }
}

fn report(output: &[u8], symbolic_branch: Option<&str>) -> Result<Json, HostError> {
    let mut reported_branch = None;
    let mut revision = None;
    let mut upstream = None;
    let mut divergence = None;
    let mut dirty = false;
    for entry in BufReader::new(output).split(0) {
        let entry = entry.map_err(|_| unavailable())?;
        if let Some(heading) = entry.strip_prefix(b"# branch.") {
            let text = std::str::from_utf8(heading).map_err(|_| unsupported())?;
            let (key, value) = text.split_once(' ').ok_or_else(unavailable)?;
            match key {
                "head" => reported_branch = Some(value.to_owned()),
                "oid" if value == "(initial)" => revision = Some(None),
                "oid"
                    if matches!(value.len(), 40 | 64)
                        && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
                {
                    revision = Some(Some(value.to_owned()));
                }
                "upstream" => upstream = Some(value.to_owned()),
                "ab" => {
                    let (ahead, behind) = value.split_once(' ').ok_or_else(unavailable)?;
                    if let (Some(ahead), Some(behind)) =
                        (ahead.strip_prefix('+'), behind.strip_prefix('-'))
                        && let (Ok(ahead), Ok(behind)) =
                            (ahead.parse::<u64>(), behind.parse::<u64>())
                    {
                        divergence = Some((ahead, behind));
                    }
                }
                _ => return Err(unavailable()),
            }
        } else if entry.starts_with(b"1 ") || entry.starts_with(b"u ") || entry.starts_with(b"? ") {
            dirty = true;
        } else {
            return Err(unavailable());
        }
    }
    let branch = reported_branch.ok_or_else(unavailable)?;
    if symbolic_branch.unwrap_or("(detached)") != branch {
        return Err(unavailable());
    }
    Ok(json!({
        "branch": symbolic_branch,
        "revision": revision.ok_or_else(unavailable)?,
        "dirty": dirty,
        "divergence": upstream.zip(divergence).map(|(tracking_ref, (ahead, behind))| json!({
            "tracking_ref": tracking_ref, "ahead": ahead, "behind": behind,
        })),
        "coverage": "local-worktree-no-submodules",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Authority, Capabilities};
    use std::fs;
    use std::sync::{Arc, atomic::AtomicBool};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("prio-git-fixture-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn git(&self, checkout: &Path, args: &[&str]) -> String {
            let output = Command::new("git")
                .current_dir(checkout)
                .args(args)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {:?}", output);
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn observation(
        module: &mut GitObservation,
        id: &str,
        grant: Option<&str>,
    ) -> Result<Json, HostError> {
        let requested = Capabilities::parse(&["git.read:*"]);
        let granted = Capabilities::parse(&grant.into_iter().collect::<Vec<_>>());
        let mut context = Context {
            authority: &Authority { requested, granted },
            manifest: &Json::Null,
            run_id: "synthetic",
            out_dir: None,
            open_transactions: &mut 0,
            cancel: &Arc::new(AtomicBool::new(false)),
            document: None,
        };
        module
            .call(OPERATION, &[json!(id)], &mut context)
            .map(|mut values| values.remove(0))
    }

    fn dynamic_libraries(program: &Path) -> Vec<PathBuf> {
        let output = Command::new("ldd").arg(program).output().unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                line.split_ascii_whitespace()
                    .find(|word| word.starts_with('/'))
                    .map(PathBuf::from)
            })
            .collect()
    }

    #[test]
    fn git_observation_reports_ordinary_edits_and_selected_worktrees_only() {
        let fixture = Fixture::new();
        let primary = fixture.0.join("project");
        let linked = fixture.0.join("linked-target");
        let hidden = fixture.0.join("another-host-only-target");
        fs::create_dir(&primary).unwrap();
        fs::create_dir(primary.join("nested")).unwrap();
        fixture.git(&primary, &["init", "--initial-branch=main", "--template="]);
        let tracked = primary.join("nested/document");
        fs::write(&tracked, "first\n").unwrap();
        fixture.git(&primary, &["add", "--", "nested/document"]);
        fixture.git(
            &primary,
            &[
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.test",
                "commit",
                "-m",
                "Synthetic",
            ],
        );
        let head = fixture.git(&primary, &["rev-parse", "HEAD"]);
        fixture.git(&primary, &["update-ref", "refs/remotes/origin/main", &head]);
        fixture.git(
            &primary,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        fixture.git(&primary, &["config", "branch.main.remote", "origin"]);
        fixture.git(
            &primary,
            &["config", "branch.main.merge", "refs/heads/main"],
        );
        fixture.git(
            &primary,
            &["worktree", "add", "-b", "example", linked.to_str().unwrap()],
        );
        fixture.git(
            &primary,
            &["worktree", "add", "-b", "another", hidden.to_str().unwrap()],
        );
        let admin = primary.join(".git");
        let git_dir =
            |path: &Path| PathBuf::from(fixture.git(path, &["rev-parse", "--absolute-git-dir"]));
        let mut module = GitObservation::new(
            BTreeMap::from([
                (
                    "main".into(),
                    GitCheckout {
                        path: primary.clone(),
                        common_dir: admin.clone(),
                        git_dir: admin.clone(),
                    },
                ),
                (
                    "linked".into(),
                    GitCheckout {
                        path: linked.clone(),
                        common_dir: admin.clone(),
                        git_dir: git_dir(&linked),
                    },
                ),
                (
                    "hidden".into(),
                    GitCheckout {
                        path: hidden.clone(),
                        common_dir: admin.clone(),
                        git_dir: git_dir(&hidden),
                    },
                ),
            ]),
            find_program("git").unwrap().canonicalize().unwrap(),
            dynamic_libraries(&find_program("git").unwrap().canonicalize().unwrap()),
        );

        let helper = fixture.0.join("would-run");
        fs::write(&helper, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.git(
            &primary,
            &["config", "core.fsmonitor", helper.to_str().unwrap()],
        );
        fixture.git(
            &primary,
            &["config", "core.hooksPath", helper.to_str().unwrap()],
        );
        let index = fs::read(admin.join("index")).unwrap();
        let clean = observation(&mut module, "main", Some("git.read:main")).unwrap();
        assert_eq!(clean["dirty"], false);
        assert_eq!(clean["revision"], head);
        assert_eq!(
            clean["divergence"],
            json!({"tracking_ref": "origin/main", "ahead": 0, "behind": 0})
        );
        assert!(!clean.to_string().contains(hidden.to_str().unwrap()));

        fs::write(&tracked, "other\n").unwrap(); // same length, unchanged Git metadata
        let dirty = observation(&mut module, "main", Some("git.read:main")).unwrap();
        assert_eq!(dirty["dirty"], true);
        assert_eq!(dirty["revision"], clean["revision"]);
        assert_eq!(fs::read(admin.join("index")).unwrap(), index);
        fs::write(linked.join("nested/untracked"), "new file\n").unwrap();
        let worktree = observation(&mut module, "linked", Some("git.read:linked")).unwrap();
        assert_eq!(worktree["checkout_kind"], "linked");
        assert_eq!(worktree["branch"], "example");
        assert_eq!(worktree["dirty"], true);
        assert!(!worktree.to_string().contains(linked.to_str().unwrap()));
        assert_eq!(
            observation(&mut module, "hidden", Some("git.read:linked"))
                .unwrap_err()
                .kind,
            "capability.denied"
        );
        assert_eq!(
            observation(&mut module, "absent", Some("git.read:linked"))
                .unwrap_err()
                .kind,
            "capability.denied"
        );

        // Alternates are not followed even when their target looks like Git
        // storage. The hidden path must stay out of the refusal.
        let alternates = admin.join("objects/info/alternates");
        fs::write(
            &alternates,
            format!("{}\n", hidden.join("objects").display()),
        )
        .unwrap();
        let error = observation(&mut module, "main", Some("git.read:main")).unwrap_err();
        assert_eq!(error.kind, "git.unsupported");
        assert!(!error.to_string().contains(hidden.to_str().unwrap()));
        fs::remove_file(alternates).unwrap();

        // A forged worktree pointer cannot redirect acquisition to an unapproved target.
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", git_dir(&hidden).display()),
        )
        .unwrap();
        assert_eq!(
            observation(&mut module, "linked", Some("git.read:linked"))
                .unwrap_err()
                .kind,
            "git.unavailable"
        );
    }

    #[test]
    fn worktree_hints_follow_nested_edits_and_recover_a_replaced_subscription() {
        use crate::index::watch;

        let fixture = Fixture::new();
        let primary = fixture.0.join("project");
        let linked = fixture.0.join("review");
        fs::create_dir_all(primary.join("nested/.hg")).unwrap();
        fixture.git(&primary, &["init", "--initial-branch=main", "--template="]);
        fs::write(primary.join("nested/document"), "first\n").unwrap();
        fs::write(primary.join("nested/.hg/ordinary"), "tracked by Git\n").unwrap();
        fixture.git(&primary, &["add", "--", "nested"]);
        fixture.git(
            &primary,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        fixture.git(
            &primary,
            &["worktree", "add", "-b", "review", linked.to_str().unwrap()],
        );
        let meta = primary.join(".git");
        let primary_binding = GitCheckout {
            path: primary.clone(),
            git_dir: meta.clone(),
            common_dir: meta.clone(),
        };
        let linked_binding = GitCheckout {
            path: linked.clone(),
            git_dir: meta.join("worktrees/review"),
            common_dir: meta.clone(),
        };
        let cancel = AtomicBool::new(false);
        let subscribe = |checkout| watch::git(watch_roots(checkout).unwrap(), &cancel).unwrap();
        let main_watch = subscribe(&primary_binding);
        let review_watch = subscribe(&linked_binding);
        let metadata = [
            meta.join("HEAD"),
            meta.join("index"),
            linked_binding.git_dir.join("HEAD"),
            linked_binding.git_dir.join("index"),
        ];
        let before = metadata.each_ref().map(|path| fs::read(path).unwrap());

        fs::write(linked.join("nested/document"), "updated independently\n").unwrap();
        let hint = watch::wait(Some(&review_watch), 2, &cancel);
        assert!(
            hint.dirty && !hint.topology,
            "a tracked edit must invalidate the linked checkout"
        );
        assert!(
            !watch::pending(&main_watch),
            "a sibling checkout edit must not wake the primary"
        );
        fs::write(
            primary.join("nested/.hg/ordinary"),
            "still a normal tracked file\n",
        )
        .unwrap();
        let hint = watch::wait(Some(&main_watch), 2, &cancel);
        assert!(
            hint.dirty && !hint.topology,
            "Git can track names the file index skips"
        );
        assert_eq!(
            before,
            metadata.each_ref().map(|path| fs::read(path).unwrap())
        );

        fs::create_dir(primary.join("nested/new")).unwrap();
        assert!(watch::wait(Some(&main_watch), 2, &cancel).topology);
        let main_watch = subscribe(&primary_binding);
        fs::write(primary.join("nested/new/new-file"), "new nested content\n").unwrap();
        let hint = watch::wait(Some(&main_watch), 2, &cancel);
        assert!(
            hint.dirty && !hint.topology,
            "the renewed watch covers new directories"
        );

        // Ordinary ref updates are shared by both selected worktrees. A
        // move of the linked root then invalidates only its topology.
        fixture.git(&primary, &["update-ref", "refs/heads/another", "HEAD"]);
        assert!(watch::wait(Some(&main_watch), 2, &cancel).dirty);
        assert!(watch::wait(Some(&review_watch), 2, &cancel).dirty);
        let temporarily_missing = fixture.0.join("temporarily-missing");
        fs::rename(&linked, &temporarily_missing).unwrap();
        assert!(watch::wait(Some(&review_watch), 2, &cancel).topology);
        assert!(watch_roots(&linked_binding).is_err());
        fs::rename(&temporarily_missing, &linked).unwrap();
        let review_watch = subscribe(&linked_binding);
        fs::write(
            linked.join("nested/document"),
            "edited after reattachment\n",
        )
        .unwrap();
        assert!(watch::wait(Some(&review_watch), 2, &cancel).dirty);
    }

    #[test]
    fn unsafe_config_is_neither_followed_nor_forwarded() {
        assert!(Preferences::parse(b"filter.example.clean\ncommand\0").is_err());
        assert!(Preferences::parse(b"include.path\n/elsewhere\0").is_err());
        assert!(Preferences::parse(b"extensions.refstorage\nreftable\0").is_err());
        let (_, values) =
            Preferences::parse(b"core.fsmonitor\ncommand\0core.hookspath\n/elsewhere\0")
                .unwrap()
                .status_config();
        assert!(
            values
                .iter()
                .any(|(key, value)| key == "core.fsmonitor" && value == "false")
        );
        assert!(
            values
                .iter()
                .any(|(key, value)| key == "core.hookspath" && value == "/dev/null")
        );
        assert!(
            !values
                .iter()
                .any(|(_, value)| ["command", "/elsewhere"].contains(&value.as_str()))
        );
    }

    #[test]
    fn stale_or_detached_head_does_not_invent_a_branch() {
        let porcelain =
            b"# branch.oid 8d40fc00e7d2a35bb12140bafb47ab2061a1e480\0# branch.head (detached)\0";
        assert!(report(porcelain, None).unwrap()["branch"].is_null());
        assert_eq!(
            report(porcelain, Some("(detached)")).unwrap()["branch"],
            "(detached)"
        );
        assert!(report(porcelain, Some("main")).is_err());
    }
}
