//! `prio run` and signals. An interrupt or a termination signal cancels the
//! run, as `docs/spec/host-interface.md` says, instead of ending `prio` where
//! it stands. These tests start the `prio` command itself, in a process group
//! of its own, and signal it the way a terminal or a service manager would.

mod common;

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use prio_host::Isolation;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};

/// Says it has started, then calls the host again and again.
const CALLING: &str =
    "function main()\n  print(\"started\")\n  while true do\n    hash.sha256(\"x\")\n  end\nend";

/// Says it has started, then never calls the host again.
const SPINNING: &str = "function main()\n  print(\"started\")\n  local n = 0\n  while true do\n    n = n + 1\n  end\nend";

/// How long the first run may take to build and start the program.
const START: Duration = Duration::from_secs(300);
/// How long a cancelled run may take to end: the host's grace period for a
/// program that makes no call, its wait for the program to exit, and room.
const END: Duration = Duration::from_secs(30);

struct Running {
    child: Child,
    pid: Pid,
    stdout: mpsc::Receiver<String>,
    stderr: std::thread::JoinHandle<String>,
}

/// `prio run` of a program, in a process group of its own, as a shell puts
/// a command it starts; returns once the program has printed `started`.
fn start(name: &str, code: &str) -> Running {
    let dir = common::scratch(name);
    let source = common::write_document(&dir, "program.prio", &common::program(code));
    let isolation = match common::isolation() {
        Isolation::None => "none",
        Isolation::Bwrap => "bwrap",
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_prio"))
        .arg("run")
        .arg(&source)
        .arg("--out-dir")
        .arg(dir.join("out"))
        .arg("--isolation")
        .arg(isolation)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start prio: {e}"));
    let pid = Pid::from_raw(child.id() as i32).expect("a process id");
    let (lines, stdout) = mpsc::channel();
    let pipe = child.stdout.take().expect("stdout");
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut pipe = child.stderr.take().expect("stderr");
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        text
    });
    let mut running = Running {
        child,
        pid,
        stdout,
        stderr,
    };
    match running.stdout.recv_timeout(START) {
        Ok(line) if line == "started" => running,
        other => {
            let _ = kill_process_group(running.pid, Signal::KILL);
            let _ = running.child.wait();
            let stderr = running.stderr.join().unwrap_or_default();
            panic!("the program did not start: {other:?}\n{stderr}");
        }
    }
}

/// Waits for `prio` to end; returns how it ended and what it wrote to its
/// standard error.
fn end(mut running: Running) -> (ExitStatus, String) {
    let deadline = Instant::now() + END;
    let status = loop {
        match running.child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = kill_process_group(running.pid, Signal::KILL);
                let _ = running.child.wait();
                let stderr = running.stderr.join().unwrap_or_default();
                panic!("prio did not end within {END:?} of the signal\n{stderr}");
            }
        }
    };
    (status, running.stderr.join().unwrap_or_default())
}

fn assert_cancelled(status: ExitStatus, stderr: &str) {
    assert_eq!(status.code(), Some(130), "{status:?}\n{stderr}");
    assert!(
        stderr.contains("prio: the run was cancelled"),
        "{status:?}\n{stderr}"
    );
}

#[test]
fn an_interrupt_typed_at_the_terminal_cancels_the_run() {
    // A terminal sends the interrupt to its whole foreground group: `prio`,
    // and whatever is in its group with it.
    let running = start("signal-interrupt", CALLING);
    kill_process_group(running.pid, Signal::INT).expect("the interrupt is sent");
    let (status, stderr) = end(running);
    assert_cancelled(status, &stderr);
}

#[test]
fn a_termination_signal_cancels_the_run() {
    let running = start("signal-terminate", CALLING);
    kill_process(running.pid, Signal::TERM).expect("the signal is sent");
    let (status, stderr) = end(running);
    assert_cancelled(status, &stderr);
}

#[test]
fn a_cancelled_program_that_makes_no_call_is_stopped_after_the_grace_period() {
    let running = start("signal-spinning", SPINNING);
    kill_process_group(running.pid, Signal::INT).expect("the interrupt is sent");
    let (status, stderr) = end(running);
    assert_cancelled(status, &stderr);
}
