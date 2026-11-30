//! Embeds what `prio build` needs to compile programs on its own: the source
//! of the guest runtime, and the identity of the toolchain and of the
//! dependency lockfile this build of the compiler was made with.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn collect(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, base, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path
                .strip_prefix(base)
                .expect("a path under the runtime sources");
            out.push((relative.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir.join("../..");
    let runtime = manifest_dir.join("../prio-rt/src");
    println!("cargo:rerun-if-changed={}", runtime.display());

    let mut files = Vec::new();
    collect(&runtime, &runtime, &mut files);
    let mut hasher = Sha256::new();
    let mut table = String::from("pub static RUNTIME_SOURCES: &[(&str, &str)] = &[\n");
    for (relative, path) in &files {
        let content =
            fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(&content);
        let _ = writeln!(
            table,
            "    ({relative:?}, include_str!({:?})),",
            path.canonicalize().expect("a real path")
        );
    }
    table.push_str("];\n");
    let _ = writeln!(
        table,
        "pub const RUNTIME_SHA256: &str = {:?};",
        hex(&hasher.finalize())
    );

    let toolchain_path = workspace.join("rust-toolchain.toml");
    println!("cargo:rerun-if-changed={}", toolchain_path.display());
    let toolchain = fs::read_to_string(&toolchain_path).expect("rust-toolchain.toml");
    let channel = toolchain
        .lines()
        .find_map(|line| {
            let value = line
                .trim()
                .strip_prefix("channel")?
                .trim()
                .strip_prefix('=')?
                .trim();
            Some(value.trim_matches('"').to_string())
        })
        .expect("a channel in rust-toolchain.toml");
    let _ = writeln!(table, "pub const PINNED_RUSTC: &str = {channel:?};");

    let lock_path = workspace.join("Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock_path.display());
    let lock = fs::read(&lock_path).expect("Cargo.lock");
    let _ = writeln!(
        table,
        "pub const LOCKFILE_SHA256: &str = {:?};",
        hex(&Sha256::digest(&lock))
    );

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("embedded.rs");
    fs::write(&out, table).expect("the embedded table");
}
