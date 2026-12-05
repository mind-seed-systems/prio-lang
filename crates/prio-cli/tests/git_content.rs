mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value as Json, json};

fn git(checkout: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(checkout)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn run(root: &Path, binding: &str, grant: &str) -> Json {
    let report = root.join("report.json");
    if report.exists() {
        fs::remove_file(&report).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_prio"))
        .arg("run")
        .arg(root.join("read.prio"))
        .arg("--config")
        .arg(root.join("host.toml"))
        .arg("--out-dir")
        .arg(root.join("build"))
        .arg("--report")
        .arg(&report)
        .arg("--input")
        .arg(json!(binding).to_string())
        .args(["--grant", grant])
        .output()
        .unwrap();
    let result: Json = serde_json::from_slice(
        &fs::read(report).unwrap_or_else(|_| panic!("missing run report: {output:?}")),
    )
    .unwrap();
    assert_eq!(output.status.success(), result["status"] == "completed");
    result
}

fn write_config(root: &Path, checkout: &Path, commit: &str) {
    let program = prio_host::sandbox::find_program("git")
        .unwrap()
        .canonicalize()
        .unwrap();
    let output = Command::new("ldd").arg(&program).output().unwrap();
    let libraries = String::from_utf8(output.stdout).unwrap();
    let libraries = libraries
        .lines()
        .filter_map(|line| {
            line.split_ascii_whitespace()
                .find(|word| word.starts_with('/'))
                .map(PathBuf::from)
        })
        .collect::<Vec<_>>();
    let git_dir = checkout.join(".git");
    let mut definition = format!(
        "[git]\nprogram = {program:?}\nruntime_files = {libraries:?}\n\
         [git.checkouts.fixture]\npath = {checkout:?}\ngit_dir = {git_dir:?}\ncommon_dir = {git_dir:?}\n"
    );
    for (binding, paths) in [
        ("selection", &["hidden/binary", "visible/note"][..]),
        ("missing", &["hidden/absent", "visible/note"][..]),
        ("symlink", &["hidden/link"][..]),
        ("over_limit", &["hidden/large"][..]),
    ] {
        definition.push_str(&format!(
            "\n[git.content.{binding}]\ncheckout = \"fixture\"\ncommit = {commit:?}\npaths = {paths:?}\n"
        ));
    }
    fs::write(root.join("host.toml"), definition).unwrap();
}

#[test]
fn the_native_content_binding_reads_and_verifies_a_sparse_commit() {
    for format in ["sha1", "sha256"] {
        let root = common::scratch(&format!("git-content-{format}"));
        let checkout = root.join("checkout");
        fs::create_dir(&checkout).unwrap();
        git(
            &checkout,
            &[
                "init",
                "--initial-branch=main",
                "--template=",
                &format!("--object-format={format}"),
            ],
        );
        fs::create_dir(checkout.join("hidden")).unwrap();
        fs::create_dir(checkout.join("visible")).unwrap();
        fs::write(checkout.join("hidden/binary"), [0, 0xff]).unwrap();
        fs::set_permissions(
            checkout.join("hidden/binary"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(checkout.join("hidden/large"), vec![b'x'; (1 << 20) + 1]).unwrap();
        symlink("../visible/note", checkout.join("hidden/link")).unwrap();
        fs::write(checkout.join("visible/note"), "committed\n").unwrap();
        git(&checkout, &["add", "--", "hidden", "visible"]);
        git(
            &checkout,
            &[
                "-c",
                "user.name=Fictional Operator",
                "-c",
                "user.email=operator@example.invalid",
                "commit",
                "-m",
                "Publish synthetic fixture",
            ],
        );
        let commit = git(&checkout, &["rev-parse", "HEAD"]);
        let blob = git(&checkout, &["rev-parse", "HEAD:hidden/binary"]);
        git(
            &checkout,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "visible",
            ],
        );
        assert!(!checkout.join("hidden/binary").exists());
        fs::write(checkout.join("visible/note"), "later worktree edit\n").unwrap();
        write_config(&root, &checkout, &commit);
        fs::write(
            root.join("read.prio"),
            concat!(
                "# Read approved Git data\nprio: 0.0.3\nnamespace: examples.git_content\n\n",
                "## subagent read_content\nversion: 0.1.0\n",
                "purpose: Read an approved immutable selection\nentry: main\n",
                "capabilities:\n- git.content:selection\n- git.content:missing\n",
                "- git.content:symlink\n- git.content:over_limit\n\n",
                "## script main\n\x60\x60\x60lua\nfunction main(binding)\n  return git.content(binding)\nend\n\x60\x60\x60\n"
            ),
        )
        .unwrap();

        for grant in ["git.read:fixture", "git.content:*"] {
            let denied = run(&root, "selection", grant);
            assert_eq!(
                denied["detail"]["error"]["kind"], "capability.denied",
                "{denied}"
            );
        }
        let result = run(&root, "selection", "git.content:selection");
        let snapshot = &result["detail"]["values"][0];
        assert_eq!(snapshot["commit"], commit, "{result}");
        assert_eq!(snapshot["files"].as_array().unwrap().len(), 2);
        let binary = &snapshot["files"][0];
        assert_eq!(binary["path"], "hidden/binary");
        assert_eq!(binary["object"], blob);
        assert_eq!(binary["encoding"], "base64");
        assert_eq!(binary["content"], "AP8=");
        assert_eq!(binary["bytes"], 2);
        assert_eq!(binary["executable"], true);
        let note = &snapshot["files"][1];
        assert_eq!(note["path"], "visible/note");
        assert_eq!(note["encoding"], "utf-8");
        assert_eq!(note["content"], "committed\n");

        for (binding, kind) in [
            ("missing", "git.content_unavailable"),
            ("symlink", "git.content_unsupported"),
            ("over_limit", "git.content_limit"),
        ] {
            let failed = run(&root, binding, &format!("git.content:{binding}"));
            assert_eq!(failed["detail"]["error"]["kind"], kind, "{failed}");
            assert!(failed["detail"].get("values").is_none());
        }

        // A corrupt loose object and then an absent object each
        // invalidate the whole result, including a different authorized blob.
        let objects = checkout.join(".git/objects");
        let approved = objects.join(&blob[..2]).join(&blob[2..]);
        let changed = git(&checkout, &["hash-object", "-w", "visible/note"]);
        fs::remove_file(&approved).unwrap();
        fs::copy(objects.join(&changed[..2]).join(&changed[2..]), &approved).unwrap();
        let corrupt = run(&root, "selection", "git.content:selection");
        assert_eq!(
            corrupt["detail"]["error"]["kind"], "git.content_unavailable",
            "{corrupt}"
        );
        fs::remove_file(approved).unwrap();
        let absent = run(&root, "selection", "git.content:selection");
        assert_eq!(
            absent["detail"]["error"]["kind"], "git.content_unavailable",
            "{absent}"
        );
    }
}
