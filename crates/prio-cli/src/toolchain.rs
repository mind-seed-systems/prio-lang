//! The Rust toolchain that compiles Prio programs.
//!
//! Prio compiles programs with one pinned release of the stock Rust
//! compiler. The pin is the `channel` of `rust-toolchain.toml` at the time
//! this `prio` was built. A different release is refused: generated code and
//! the runtime are only tested against the pinned one.

use std::path::PathBuf;
use std::process::Command;

use sha2::{Digest, Sha256};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// The version of this compiler.
pub const COMPILER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Flags every program and the runtime are compiled with.
pub const CODEGEN_FLAGS: [&str; 12] = [
    "--edition",
    "2024",
    "-C",
    "opt-level=2",
    "-C",
    "debuginfo=0",
    "-C",
    "panic=abort",
    "-C",
    "codegen-units=1",
    "-C",
    "overflow-checks=on",
];

/// Programs link the C library statically, so that the executable needs no
/// file besides itself inside its sandbox.
pub const LINK_FLAGS: [&str; 2] = ["-C", "target-feature=+crt-static"];

#[derive(Debug, Clone)]
pub struct Toolchain {
    pub rustc: PathBuf,
    /// The full `rustc -vV` output.
    pub verbose_version: String,
    pub release: String,
    pub commit: String,
    pub host: String,
    /// Directory holding the static C library, when the environment names one.
    pub static_libc: Option<PathBuf>,
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

impl Toolchain {
    /// Finds the compiler: `$PRIO_RUSTC`, or `rustc` on the search path.
    pub fn discover() -> Result<Toolchain, String> {
        let rustc = PathBuf::from(std::env::var_os("PRIO_RUSTC").unwrap_or_else(|| "rustc".into()));
        let output = Command::new(&rustc)
            .arg("-vV")
            .output()
            .map_err(|e| format!("cannot run the Rust compiler '{}': {e}", rustc.display()))?;
        if !output.status.success() {
            return Err(format!("'{} -vV' failed", rustc.display()));
        }
        let verbose_version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let field = |name: &str| -> String {
            verbose_version
                .lines()
                .find_map(|line| line.strip_prefix(name).map(|rest| rest.trim().to_string()))
                .unwrap_or_default()
        };
        let toolchain = Toolchain {
            rustc,
            release: field("release:"),
            commit: field("commit-hash:"),
            host: field("host:"),
            verbose_version,
            static_libc: std::env::var_os("PRIO_STATIC_LIBC").map(PathBuf::from),
        };
        if toolchain.release != PINNED_RUSTC {
            return Err(format!(
                "the Rust compiler is {} but Prio {} compiles programs with rustc {} only; \
                 use the project's development shell or install that release",
                toolchain.release, COMPILER_VERSION, PINNED_RUSTC
            ));
        }
        Ok(toolchain)
    }

    /// A short identity of the compiler and the flags, for cache directories.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.verbose_version.as_bytes());
        for flag in CODEGEN_FLAGS.iter().chain(LINK_FLAGS.iter()) {
            hasher.update([0]);
            hasher.update(flag.as_bytes());
        }
        hex(&hasher.finalize())[..16].to_string()
    }
}
