//! Isolation of a running program.
//!
//! A compiled Prio program is a statically linked executable that needs
//! nothing but its standard input and output. The host therefore runs it:
//!
//! * in new user, mount, PID, network, IPC, UTS and cgroup namespaces
//!   (bubblewrap), //!   and is read-only, no network interface besides an isolated loopback, no
//!   capabilities and no inherited environment;
//! * under resource limits (`prlimit`): address space, CPU time, open files,
//!   no core dumps;
//! * where a systemd user manager is available, in its own cgroup scope with
//!   a memory and task limit;
//! * with a wall-clock limit that the host enforces by killing the program.
//!
//! What is *not* provided: a system-call filter. The program can still make
//! any system call the kernel allows an unprivileged process in empty
//! namespaces. The run report lists the layers that were actually applied.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::HostError;

/// How a program is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Namespaces through bubblewrap. The default.
    Bwrap,
    /// No confinement by the host: the program runs as an ordinary child
    /// process. It still reaches the outside only through the host protocol
    /// as far as generated code goes, but nothing enforces that.
    None,
}

/// Resource limits of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub wall_seconds: u64,
    pub cpu_seconds: u64,
    pub memory_bytes: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            wall_seconds: 900,
            cpu_seconds: 600,
            memory_bytes: 2 << 30,
        }
    }
}

/// A program on the search path.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn systemd_scope_works(systemd_run: &Path) -> bool {
    Command::new(systemd_run)
        .args(["--user", "--scope", "--quiet", "--", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// A command ready to be spawned, and the confinement it carries.
pub struct Launch {
    pub command: Command,
    /// The layers applied, for the run report.
    pub layers: Vec<String>,
}

/// Prepares the command that runs `executable` under the given confinement.
pub fn launch(
    executable: &Path,
    isolation: Isolation,
    limits: &Limits,
    use_cgroup: bool,
) -> Result<Launch, HostError> {
    let executable = executable.canonicalize().map_err(|e| {
        HostError::new(
            "run.unavailable",
            format!("cannot find the executable {}: {e}", executable.display()),
        )
    })?;
    // Detach before any wrapper forks. All descendants then share the
    // session leader's process group, even during bubblewrap startup.
    let setsid = find_program("setsid").ok_or_else(|| {
        HostError::new(
            "run.unavailable",
            "starting a confined run requires setsid from util-linux",
        )
    })?;
    let mut words: Vec<std::ffi::OsString> = vec![setsid.into(), "--".into()];
    let mut layers = Vec::new();

    if use_cgroup
        && let Some(systemd_run) = find_program("systemd-run")
        && systemd_scope_works(&systemd_run)
    {
        words.push(systemd_run.into());
        for word in ["--user", "--scope", "--quiet"] {
            words.push(word.into());
        }
        words.push("-p".into());
        words.push(format!("MemoryMax={}", limits.memory_bytes).into());
        words.push("-p".into());
        words.push("MemorySwapMax=0".into());
        words.push("-p".into());
        words.push("TasksMax=64".into());
        words.push("--".into());
        layers.push(format!(
            "cgroup scope (memory {} bytes, 64 tasks)",
            limits.memory_bytes
        ));
    }

    match find_program("prlimit") {
        Some(prlimit) => {
            words.push(prlimit.into());
            // The address-space limit leaves room for the program's reserved
            // stack on top of the memory it may use.
            let address_space = limits
                .memory_bytes
                .saturating_add(prio_rt::rt::STACK_BYTES as u64);
            words.push(format!("--as={address_space}").into());
            words.push(format!("--cpu={}", limits.cpu_seconds).into());
            words.push("--nofile=32".into());
            words.push("--core=0".into());
            words.push("--".into());
            layers.push(format!(
                "resource limits (address space {} bytes, cpu {} s, 32 open files, no core dump)",
                address_space, limits.cpu_seconds
            ));
        }
        None => layers.push("resource limits: NOT APPLIED (prlimit not found)".to_string()),
    }

    match isolation {
        Isolation::Bwrap => {
            let bwrap = find_program("bwrap").ok_or_else(|| {
                HostError::new(
                    "run.unavailable",
                    "isolation needs the bubblewrap program (bwrap), which was not found; \
                     install it, or pass --isolation none to run without a sandbox",
                )
            })?;
            words.push(bwrap.into());
            for word in [
                "--unshare-all",
                "--die-with-parent",
                "--clearenv",
                "--cap-drop",
                "ALL",
                "--hostname",
                "prio",
                "--ro-bind",
            ] {
                words.push(word.into());
            }
            words.push(executable.clone().into());
            for word in ["/program", "--remount-ro", "/", "--chdir", "/", "/program"] {
                words.push(word.into());
            }
            layers.push(
                "namespaces (user, mount, pid, net, ipc, uts, cgroup): read-only root holding only the executable, no network, no capabilities, no inherited environment"
                    .to_string(),
            );
        }
        Isolation::None => {
            words.push(executable.into());
            layers.push("namespaces: NOT APPLIED (isolation none was requested)".to_string());
        }
    }

    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    if isolation == Isolation::None {
        command.env_clear();
    }
    Ok(Launch { command, layers })
}
