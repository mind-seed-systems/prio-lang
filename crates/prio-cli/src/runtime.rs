//! The guest runtime as a compiled library.
//!
//! `prio` carries the source of `prio-rt` inside itself. The first build with
//! a given compiler writes that source to a cache directory and compiles it
//! to an `rlib`; later builds link the cached library.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::toolchain::{CODEGEN_FLAGS, RUNTIME_SHA256, RUNTIME_SOURCES, Toolchain};

/// One build of the runtime at a time within a process.
static BUILDING: Mutex<()> = Mutex::new(());
/// Distinguishes the staging directories of one process.
static STAGING: AtomicU64 = AtomicU64::new(0);

/// A compiled runtime.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub dir: PathBuf,
    pub rlib: PathBuf,
    /// Assembly of the runtime crate.
    pub assembly: PathBuf,
}

/// The cache directory: `$PRIO_CACHE_DIR`, `$XDG_CACHE_HOME/prio`, or
/// `$HOME/.cache/prio`.
pub fn cache_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRIO_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(dir).join("prio");
    }
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(".cache").join("prio"),
        None => std::env::temp_dir().join("prio-cache"),
    }
}

/// The compiled runtime for a toolchain, building it when the cache has none.
pub fn ensure(toolchain: &Toolchain) -> Result<Runtime, String> {
    let dir = cache_root()
        .join("runtime")
        .join(prio_rt::RUNTIME_VERSION)
        .join(format!(
            "{}-{}",
            &RUNTIME_SHA256[..16],
            toolchain.fingerprint()
        ));
    let runtime = Runtime {
        rlib: dir.join("libprio_rt.rlib"),
        assembly: dir.join("prio_rt.s"),
        dir: dir.clone(),
    };
    if runtime.rlib.is_file() && runtime.assembly.is_file() {
        return Ok(runtime);
    }
    let _guard = BUILDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if runtime.rlib.is_file() && runtime.assembly.is_file() {
        return Ok(runtime);
    }
    // Build in a private directory and move it into place, so that a
    // concurrent or interrupted build never leaves a half-written cache.
    let staging = dir.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        STAGING.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&staging);
    let source_dir = staging.join("src");
    for (relative, content) in RUNTIME_SOURCES {
        let path = source_dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        fs::write(&path, content).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    let output = Command::new(&toolchain.rustc)
        .current_dir(&staging)
        // The embedded runtime also needs the package version without Cargo.
        .env("CARGO_PKG_VERSION", prio_rt::RUNTIME_VERSION)
        .args(CODEGEN_FLAGS)
        .args(["--crate-type", "rlib", "--crate-name", "prio_rt"])
        .args(["--emit", "asm,link", "--out-dir", "."])
        .args([
            "--remap-path-prefix",
            &format!("{}=prio-rt", staging.display()),
        ])
        .args(["--cap-lints", "allow"])
        .arg("src/lib.rs")
        .output()
        .map_err(|e| format!("cannot run the Rust compiler: {e}"))?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!(
            "the Prio runtime did not compile; this is a defect in Prio, not in your program:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    match fs::rename(&staging, &dir) {
        Ok(()) => {}
        Err(_) if runtime.rlib.is_file() => {
            // Another build won the race; its result is equivalent.
            let _ = fs::remove_dir_all(&staging);
        }
        Err(e) => {
            return Err(format!(
                "cannot move the runtime into {}: {e}",
                dir.display()
            ));
        }
    }
    Ok(runtime)
}

/// Whether a path is inside the runtime cache. For tests.
pub fn is_cached(path: &Path) -> bool {
    path.starts_with(cache_root())
}
