mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn prio(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prio"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

fn ok(root: &Path, args: &[&str]) -> String {
    let output = prio(root, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const LIBRARY: &str = "# Utility\nprio: 0.0.4\nnamespace: test.lib.math\n\n## export public\nfunctions: [answer]\n\n## script lib\n```lua\nfunction answer() return 41 end\n```\n";
const ENTRY: &str = "# Main\nprio: 0.0.4\nnamespace: test.main\n\n## import util\npackage: framework\nmodule: math\n\n## subagent main\nversion: 0.1.0\npurpose: Test a native import\nentry: main\n\n## script main\n```lua\nfunction main()\n  local callback = util.answer\n  print(callback() + 1)\nend\n```\n";

fn fixture(name: &str) -> std::path::PathBuf {
    let root = common::scratch(name);
    fs::create_dir(root.join("framework")).unwrap();
    fs::write(root.join("prio.package.prio"), "# Application\nprio: 0.0.3\nnamespace: test.app\n\n## record package\nformat: 1\nid: test.app\nversion: \"0.1.0\"\n\n## record dependency.framework\nid: test.lib\nversion: \"0.1.0\"\npath: framework\n").unwrap();
    fs::write(root.join("framework/prio.package.prio"), "# Framework\nprio: 0.0.3\nnamespace: test.lib\n\n## record package\nformat: 1\nid: test.lib\nversion: \"0.1.0\"\n\n## record module.math\npath: math.prio\nnamespace: test.lib.math\n").unwrap();
    fs::write(root.join("framework/math.prio"), LIBRARY).unwrap();
    fs::write(root.join("main.prio"), ENTRY).unwrap();
    root
}

#[test]
fn locked_local_function_runs_offline_and_changes_invalidate_the_pin() {
    let root = fixture("package-locked-local");
    ok(&root, &["lock", "--package", "."]);
    ok(&root, &["check", "--package", ".", "main.prio"]);
    let run = ["run", "--package", ".", "--quiet", "main.prio"];
    assert_eq!(ok(&root, &run).trim(), "42");

    fs::write(
        root.join("framework/math.prio"),
        LIBRARY.replace("41", "43"),
    )
    .unwrap();
    let failed = prio(&root, &run);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("stale package lock"));

    ok(&root, &["lock", "--package", "."]);
    assert_eq!(ok(&root, &run).trim(), "44");
}

fn refuses(root: &Path, args: &[&str], why: &str) -> String {
    let output = prio(root, args);
    assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(why), "expected {why:?} in {stderr}");
    stderr
}

#[test]
fn import_rules_are_checked_without_running_and_preserve_file_locations() {
    let root = fixture("package-import-rules");
    let check = ["check", "--package", ".", "main.prio"];
    refuses(&root, &check, "prio.lock.prio");
    ok(&root, &["lock", "--package", "."]);
    refuses(
        &root,
        &["check", "main.prio"],
        "explicit locked package context",
    );

    for (expression, message) in [
        ("util.hidden", "does not export function 'hidden'"),
        ("util[\"answer\"]", "is an import alias"),
        ("util:answer()", "is an import alias"),
    ] {
        fs::write(
            root.join("main.prio"),
            ENTRY.replace("util.answer", expression),
        )
        .unwrap();
        refuses(&root, &check, message);
    }
    fs::write(
        root.join("main.prio"),
        ENTRY.replace("main()", "main(util)"),
    )
    .unwrap();
    refuses(&root, &check, "reserved by an import");

    fs::write(root.join("main.prio"), ENTRY).unwrap();
    fs::write(
        root.join("framework/math.prio"),
        LIBRARY.replace("return 41", "return 1 % 0"),
    )
    .unwrap();
    ok(&root, &["lock", "--package", "."]);
    let failure = refuses(
        &root,
        &["run", "--package", ".", "main.prio"],
        "test.lib/math.prio:10",
    );
    assert!(failure.contains("test.app/main.prio:18"), "{failure}");
}

#[test]
fn aliases_and_diamonds_share_one_function_and_keep_module_scopes() {
    let root = fixture("package-diamond");
    let path = root.join("framework/prio.package.prio");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!(
            "{manifest}\n## record module.bridge\npath: bridge.prio\nnamespace: test.lib.bridge\n"
        ),
    )
    .unwrap();
    fs::write(root.join("framework/bridge.prio"), "# Bridge\nprio: 0.0.4\nnamespace: test.lib.bridge\n\n## import mathlib\npackage: self\nmodule: math\n\n## export public\nfunctions: [answer]\n\n## script main\n```lua\nfunction answer() return mathlib.answer end\n```\n").unwrap();
    let main = ENTRY
        .replace(
            "## subagent main",
            "## import bridge\npackage: framework\nmodule: bridge\n\n## subagent main",
        )
        .replace(
            "  print(callback() + 1)",
            "  assert(callback == bridge.answer())\n  print(callback() + 1)",
        );
    fs::write(root.join("main.prio"), &main).unwrap();
    ok(&root, &["lock", "--package", "."]);
    assert_eq!(
        ok(&root, &["run", "--package", ".", "--quiet", "main.prio"]).trim(),
        "42"
    );

    let cyclic = LIBRARY.replace(
        "## export public",
        "## import bridge\npackage: self\nmodule: bridge\n\n## export public",
    );
    fs::write(root.join("framework/math.prio"), cyclic).unwrap();
    refuses(&root, &["lock", "--package", "."], "module import cycle");
}

#[test]
fn imported_host_calls_use_entry_requests_and_closure_pinned_grants() {
    let root = fixture("package-authority");
    let helper = LIBRARY.replace("return 41", "return clock.now()");
    fs::write(root.join("framework/math.prio"), &helper).unwrap();
    fs::write(
        root.join("main.prio"),
        ENTRY.replace("print(callback() + 1)", "print(callback())"),
    )
    .unwrap();
    ok(&root, &["lock", "--package", "."]);
    let stderr = refuses(
        &root,
        &["check", "--package", ".", "main.prio"],
        "does not request",
    );
    assert!(stderr.contains("test.lib/math.prio:10"), "{stderr}");
    assert!(
        stderr.contains("request belongs to this subagent at test.app/main.prio:9"),
        "{stderr}"
    );
    assert!(
        stderr.contains("reachable through this function reference at test.app/main.prio:17"),
        "{stderr}"
    );

    let source = fs::read_to_string(root.join("main.prio")).unwrap();
    fs::write(
        root.join("main.prio"),
        source.replace("entry: main", "entry: main\ncapabilities: [clock]"),
    )
    .unwrap();
    ok(
        &root,
        &["build", "--package", ".", "--out-dir", "build", "main.prio"],
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("build/manifest.json")).unwrap()).unwrap();
    let pin = manifest["source"]["program_sha256"].as_str().unwrap();
    let grant = |pin: &str| {
        format!(
            "[grants.\"test.main/main\"]\nsource = {:?}\ncapabilities = [\"clock\"]\n{pin}",
            root.join("main.prio").display().to_string()
        )
    };
    let run = [
        "run",
        "--package",
        ".",
        "--config",
        "config.toml",
        "main.prio",
    ];
    fs::write(root.join("config.toml"), grant("")).unwrap();
    refuses(
        &root,
        &run,
        "imports require a matching 'program-sha256' pin",
    );
    fs::write(
        root.join("config.toml"),
        grant(&format!("program-sha256 = \"{pin}\"\n")),
    )
    .unwrap();
    ok(&root, &run);

    fs::write(
        root.join("framework/math.prio"),
        helper.replace("return clock.now()", "return clock.now() + 1"),
    )
    .unwrap();
    ok(&root, &["lock", "--package", "."]);
    refuses(
        &root,
        &run,
        "imports require a matching 'program-sha256' pin",
    );
}

#[test]
fn symlinked_modules_are_rejected_without_replacing_the_lock() {
    let root = fixture("package-symlink");
    ok(&root, &["lock", "--package", "."]);
    let before = fs::read(root.join("prio.lock.prio")).unwrap();
    fs::rename(root.join("framework/math.prio"), root.join("helper.prio")).unwrap();
    std::os::unix::fs::symlink("../helper.prio", root.join("framework/math.prio")).unwrap();
    refuses(
        &root,
        &["lock", "--package", "."],
        "cannot open package file 'framework/math.prio'",
    );
    assert_eq!(fs::read(root.join("prio.lock.prio")).unwrap(), before);
}

#[test]
fn cache_identity_is_portable_and_tracks_only_the_linked_source_closure() {
    fn prepare(name: &str) -> std::path::PathBuf {
        let root = fixture(name);
        let path = root.join("framework/prio.package.prio");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            format!(
                "{text}\n## record module.unused\npath: unused.prio\nnamespace: test.lib.unused\n"
            ),
        )
        .unwrap();
        fs::write(
            root.join("framework/unused.prio"),
            LIBRARY.replace("test.lib.math", "test.lib.unused"),
        )
        .unwrap();
        ok(&root, &["lock", "--package", "."]);
        root
    }
    let one = prepare("package-portable-one");
    let two = prepare("package-portable-two");
    let args = ["build", "--package", ".", "--out-dir", "build", "main.prio"];
    ok(&one, &args);
    ok(&two, &args);
    for file in ["main.rs", "sourcemap.json", "manifest.json"] {
        assert_eq!(
            fs::read(one.join("build").join(file)).unwrap(),
            fs::read(two.join("build").join(file)).unwrap(),
            "{file}"
        );
    }
    let manifest = |root: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(root.join("build/manifest.json")).unwrap()).unwrap()
    };
    let before = manifest(&one);
    let lock = one.join("prio.lock.prio");
    let pins = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, pins.replace("## record edge.1", "## record edge.9")).unwrap();
    assert!(ok(&one, &args).starts_with("current:"));
    assert_eq!(
        manifest(&one)["source"]["lock_sha256"],
        before["source"]["lock_sha256"]
    );
    let duplicate = pins
        .split_once("## record edge.1\n")
        .unwrap()
        .1
        .split_once("\n## record module.")
        .unwrap()
        .0;
    fs::write(&lock, format!("{pins}\n## record edge.9\n{duplicate}")).unwrap();
    refuses(&one, &args, "duplicate package lock identity");
    fs::write(&lock, &pins).unwrap();
    let path = one.join("framework/unused.prio");
    let unused = fs::read_to_string(&path).unwrap();
    fs::write(path, unused.replace("41", "52")).unwrap();
    refuses(&one, &args, "stale package lock");
    ok(&one, &["lock", "--package", "."]);
    assert!(ok(&one, &args).starts_with("current:"));
    let after = manifest(&one);
    assert_eq!(before["build_key"], after["build_key"]);
    assert_ne!(
        before["source"]["lock_sha256"],
        after["source"]["lock_sha256"]
    );
    fs::copy(one.join("build/main"), one.join("build/alternate")).unwrap();
    let manifest_path = one.join("build/manifest.json");
    let mut renamed = after;
    renamed["artifacts"]["executable"]["file"] = serde_json::json!("alternate");
    fs::write(&manifest_path, serde_json::to_vec(&renamed).unwrap()).unwrap();
    fs::write(one.join("build/main"), "bad artifact").unwrap();
    assert!(ok(&one, &args).starts_with("built:"));
}

#[test]
fn inspection_is_local_and_old_formats_reject_import_sections() {
    let root = fixture("package-inspection");
    let description = ok(&root, &["inspect", "--json", "main.prio"]);
    let json: serde_json::Value = serde_json::from_str(&description).unwrap();
    assert_eq!(json["imports"][0]["module"], "math");
    fs::write(root.join("main.prio"), ENTRY.replace("0.0.4", "0.0.3")).unwrap();
    refuses(
        &root,
        &["check", "main.prio"],
        "import sections require 'prio: 0.0.4'",
    );

    fs::write(
        root.join("framework/math.prio"),
        LIBRARY.replace("function answer()", "print(42)\nfunction answer()"),
    )
    .unwrap();
    refuses(&root, &["lock", "--package", "."], "library top-level code");
}
