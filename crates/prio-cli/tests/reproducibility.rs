//! What a build is a function of.

mod common;

use prio_cli::toolchain::sha256_hex;

const PROGRAM: &str = "local greeting = \"hello\"\nlocal function twice(f, v) return f(f(v)) end\n\nfunction main(input)\n  local words = {}\n  for i = 1, 3 do words[#words + 1] = greeting .. i end\n  local t = {b = 2, a = 1, [3] = \"x\"}\n  return twice(function(v) return v .. \"!\" end, table.concat(words, \",\")), t.a + t.b\nend";

#[test]
fn generated_rust_is_a_function_of_the_source() {
    let first = common::scratch("repro-a");
    let second = common::scratch("repro-b");
    let a = common::build_file(
        &common::write_document(&first, "program.prio", &common::program(PROGRAM)),
        &first.join("out"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let b = common::build_file(
        &common::write_document(&second, "program.prio", &common::program(PROGRAM)),
        &second.join("out"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let read = |path: &std::path::Path| std::fs::read(path).unwrap();

    // Two builds of the same source in different directories: the same key,
    // the same Rust, the same source map, the same manifest.
    assert_eq!(a.manifest["build_key"], b.manifest["build_key"]);
    assert_eq!(read(&a.rust), read(&b.rust));
    assert_eq!(
        read(&a.out_dir.join("sourcemap.json")),
        read(&b.out_dir.join("sourcemap.json"))
    );
    assert_eq!(
        read(&a.manifest_path),
        read(&b.manifest_path),
        "the manifest holds no path and no time"
    );

    // The manifest names nothing of the machine it was built on.
    let manifest = String::from_utf8(read(&a.manifest_path)).unwrap();
    assert!(!manifest.contains(&first.display().to_string()));
    assert!(!manifest.contains("/target/"), "{manifest}");

    // Bit-identical executables are observed here, not promised: the test
    // reports what it sees and nothing depends on it.
    let (exe_a, exe_b) = (
        sha256_hex(&read(&a.executable)),
        sha256_hex(&read(&b.executable)),
    );
    eprintln!(
        "observation: two builds of the same source in different directories gave {} executables and {} assembly",
        if exe_a == exe_b {
            "bit-identical"
        } else {
            "different"
        },
        if read(&a.assembly) == read(&b.assembly) {
            "identical"
        } else {
            "different"
        },
    );

    // A different source is a different build.
    let third = common::scratch("repro-c");
    let changed = PROGRAM.replace("hello", "hallo");
    let c = common::build_file(
        &common::write_document(&third, "program.prio", &common::program(&changed)),
        &third.join("out"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_ne!(a.manifest["build_key"], c.manifest["build_key"]);
    assert_ne!(read(&a.rust), read(&c.rust));
}

#[test]
fn the_manifest_records_what_the_build_was_made_from() {
    let dir = common::scratch("manifest");
    let output = common::build_file(
        &common::write_document(&dir, "program.prio", &common::program(PROGRAM)),
        &dir.join("out"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let m = &output.manifest;
    let text = |pointer: &str| {
        m.pointer(pointer)
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("no {pointer}"))
            .to_string()
    };
    assert_eq!(text("/source/name"), "program.prio");
    assert_eq!(
        text("/source/sha256"),
        sha256_hex(&std::fs::read(dir.join("program.prio")).unwrap())
    );
    assert_eq!(m["source"]["modules"], serde_json::json!([]));
    assert_eq!(text("/language/version"), "0.0.1");
    assert_eq!(text("/language/compiler"), "0.3.0");
    assert_eq!(text("/toolchain/release"), text("/toolchain/pinned"));
    assert!(text("/toolchain/rustc").starts_with("rustc "));
    assert_eq!(text("/dependencies/program_crates/0/name"), "prio-rt");
    assert_eq!(text("/dependencies/program_crates/0/version"), "0.3.0");
    assert_eq!(text("/dependencies/program_crates/0/sha256").len(), 64);
    assert_eq!(text("/dependencies/lockfile/sha256").len(), 64);
    assert_eq!(text("/target/linkage"), "static");
    assert!(
        m["target"]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "panic=abort")
    );
    assert!(text("/target/triple").contains("linux"));
    assert_eq!(text("/interface/version"), prio_rt::api::INTERFACE_VERSION);
    assert!(text("/artifacts/assembly/covers").contains("generated program crate only"));
    for artifact in [
        "rust",
        "assembly",
        "executable",
        "source_map",
        "rustc_diagnostics",
    ] {
        let file = text(&format!("/artifacts/{artifact}/file"));
        let recorded = text(&format!("/artifacts/{artifact}/sha256"));
        assert_eq!(
            recorded,
            sha256_hex(&std::fs::read(output.out_dir.join(&file)).unwrap()),
            "{file}"
        );
    }
    assert_eq!(text("/program/subagent/entry"), "main");
    // The assembly is real assembly of this program.
    let assembly = std::fs::read_to_string(&output.assembly).unwrap();
    assert!(
        assembly.contains(".text") && assembly.contains("p_main"),
        "no program code in the assembly"
    );
}

#[test]
fn current_documents_are_labelled_with_their_own_version() {
    let dir = common::scratch("current-manifest");
    let program = common::program(PROGRAM).replacen("prio: 0.0.1", "prio: 0.0.3", 1);
    let output = common::build_file(
        &common::write_document(&dir, "program.prio", &program),
        &dir.join("out"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(output.manifest["language"]["version"], "0.0.3");
    assert_eq!(output.manifest["language"]["compiler"], "0.3.0");
}
