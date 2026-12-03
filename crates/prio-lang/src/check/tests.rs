use super::*;

const HEADER: &str = "# T\nprio: 0.0.1\nnamespace: test.ns\n";

fn run(body: &str) -> (Option<Checked>, Vec<Diagnostic>) {
    check(&SourceFile::new("t.prio", format!("{HEADER}{body}")))
}

fn codes(body: &str) -> Vec<&'static str> {
    run(body).1.iter().map(|d| d.code).collect()
}

fn ok(body: &str) -> Checked {
    let (checked, diags) = run(body);
    assert!(diags.iter().all(|d| !d.is_error()), "{diags:?}");
    checked.unwrap()
}

fn agent(extra: &str, code: &str) -> String {
    format!(
        "## subagent a\nversion: 0.1.0\npurpose: test\nentry: main\n{extra}## script s\n```lua\n{code}\n```\n"
    )
}

#[test]
fn the_header_states_version_and_namespace() {
    let check_text = |text: &str| -> Vec<&'static str> {
        check(&SourceFile::new("t.prio", text.to_string()))
            .1
            .iter()
            .map(|d| d.code)
            .collect()
    };
    assert_eq!(check_text("# T\n"), ["P0020", "P0021"]);
    assert_eq!(check_text("# T\nprio: 0.0.2\nnamespace: a\n"), ["P0020"]);
    assert_eq!(
        check_text("# T\nprio: 0.0.1\nnamespace: Not A Name\n"),
        ["P0021"]
    );
    assert_eq!(
        check_text("# T\nprio: 0.0.1\nnamespace: a.b\nauthor: me\n"),
        ["P0022"]
    );
    assert_eq!(
        check_text("# T\nprio: 0.0.1\nnamespace: a.b\nx-author: me\ndescription: fine\n"),
        Vec::<&str>::new()
    );
}

#[test]
fn a_data_only_document_needs_no_script() {
    let checked = ok(
        "## schema Decision\ntitle: string\nstatus: \"accepted\" | \"proposed\"\ndecided: timestamp?\nrelated: [Decision]?\n## record d.one : Decision\ntitle: Use Rust\nstatus: accepted\n## record d.two : Decision\ntitle: Use PostgreSQL\nstatus: proposed\ndecided: 2026-01-02T03:04:05Z\nrelated: [@d.one]\n## record note\nanything: [1, {a: true}]\n",
    );
    assert_eq!(checked.namespace, "test.ns");
    assert_eq!(checked.records.len(), 3);
    assert_eq!(checked.records[1].schema.as_deref(), Some("Decision"));
    assert_eq!(
        checked.records[1].data.get("related").unwrap().to_json(),
        r#"[{"$ref":"test.ns/d.one"}]"#
    );
    assert!(checked.module.funcs[0].body.is_empty());
    assert!(checked.subagents.is_empty());
}

#[test]
fn typed_records_are_checked_against_their_schema() {
    let schema = "## schema S\nname: string\ncount: integer?\nmode: \"a\" | \"b\"\ntags: [string]\nwhen: timestamp?\nprice: decimal?\n";
    let record = |fields: &str| codes(&format!("{schema}## record r : S\n{fields}"));
    assert_eq!(record("name: x\nmode: a\ntags: []\n"), Vec::<&str>::new());
    assert_eq!(record("mode: a\ntags: []\n"), ["P3301"]);
    assert_eq!(record("name: 1\nmode: a\ntags: []\n"), ["P3301"]);
    assert_eq!(record("name: x\nmode: c\ntags: []\n"), ["P3301"]);
    assert_eq!(record("name: x\nmode: a\ntags: [1]\n"), ["P3301"]);
    assert_eq!(record("name: x\nmode: a\ntags: []\nextra: 1\n"), ["P3301"]);
    assert_eq!(
        record("name: x\nmode: a\ntags: []\nx-note: fine\n"),
        Vec::<&str>::new()
    );
    assert_eq!(
        record("name: x\nmode: a\ntags: []\nwhen: yesterday\n"),
        ["P3301"]
    );
    assert_eq!(
        record("name: x\nmode: a\ntags: []\nprice: 12.50\ncount: null\n"),
        Vec::<&str>::new()
    );
    assert_eq!(codes("## record r : Missing\na: 1\n"), ["P3300"]);
    assert_eq!(codes("## schema S\nother: Missing\n"), ["P3201"]);
    assert_eq!(codes("## record r\nsee: @nowhere\n"), ["P3302"]);
    assert_eq!(
        codes("## schema S\n*: integer\n## record r : S\nanything: 2\nother: x\n"),
        ["P3301"]
    );
}

#[test]
fn index_declarations_are_validated() {
    assert_eq!(
        codes(
            "## index docs\nsource: fs\nroot: ./docs\ninclude: [\"**/*.md\"]\nextract: [text, markdown]\n"
        ),
        Vec::<&str>::new()
    );
    assert_eq!(codes("## index docs\nsource: fs\n"), ["P3101"]);
    assert_eq!(codes("## index docs\nsource: ftp\n"), ["P3100"]);
    assert_eq!(codes("## index docs\nroot: x\n"), ["P0025"]);
    assert_eq!(
        codes(
            "## index org\nsource: github\nowner: example\nrepos: [\"*\"]\nwork: [issues, wiki]\n"
        ),
        ["P3102"]
    );
    assert_eq!(
        codes("## index org\nsource: github\nowner: example\n"),
        ["P3101"]
    );
    assert_eq!(
        codes("## index docs\nsource: fs\nroot: x\nowner: y\n"),
        ["P3101"]
    );
    assert_eq!(
        codes("## index docs\nsource: fs\nroot: x\ncolour: blue\n"),
        ["P0023"]
    );
    assert_eq!(
        codes("## index docs\nsource: fs\nroot: x\nvisibility: secret\n"),
        ["P3102"]
    );
    let checked = ok("## index docs\nsource: fs\nroot: x\n");
    assert_eq!(checked.indexes[0].extract, ["text"]);
    assert_eq!(checked.indexes[0].visibility, "private");
    assert_eq!(checked.indexes[0].max_file_bytes, 1 << 20);
}

#[test]
fn a_contract_names_a_real_entry_point() {
    let checked = ok(&agent("", "function main(input) return input end"));
    let contract = &checked.subagents[0];
    assert_eq!(contract.lifecycle, "oneshot");
    assert_eq!(contract.cancellation, "at-host-call");
    assert!(contract.entry_func.is_some());
    // A local function is as good, as long as nothing replaces it.
    assert!(
        ok(&agent("", "local function main() end")).subagents[0]
            .entry_func
            .is_some()
    );
    assert_eq!(
        codes(&agent("", "local function main() end\nmain = nil")),
        ["P3010"]
    );
    assert_eq!(codes(&agent("", "function other() end")), ["P3010"]);
    assert_eq!(codes(&agent("", "function main(a, b) end")), ["P3011"]);
    assert_eq!(codes("## subagent a\nversion: 0.1.0\n"), ["P0025", "P0025"]);
    assert_eq!(
        codes(&agent("input: Nope\n", "function main() end")),
        ["P3012"]
    );
}

#[test]
fn contract_fields_are_validated() {
    let with = |extra: &str| codes(&agent(extra, "function main() end"));
    assert_eq!(with("version-note: x\n"), ["P0023"]);
    assert_eq!(
        codes(
            "## subagent a\nversion: 1.0\npurpose: p\nentry: main\n## script s\n```lua\nfunction main() end\n```\n"
        ),
        ["P3002"]
    );
    assert_eq!(with("dependencies: [other]\n"), ["P3003"]);
    assert_eq!(
        with("dependencies: [\"ns.x/agent@1.2.3\", ns/agent]\n"),
        Vec::<&str>::new()
    );
    assert_eq!(with("capabilities: [telepathy]\n"), ["P3004"]);
    assert_eq!(with("capabilities: [db]\n"), ["P3004"]);
    assert_eq!(with("capabilities: [\"clock:utc\"]\n"), ["P3004"]);
    assert_eq!(with("lifecycle: forever\n"), ["P3008"]);
    assert_eq!(with("lifecycle: resumable\n"), ["P3005"]);
    assert_eq!(with("cancellation: never\n"), ["P3008"]);
    assert_eq!(with("timeout: soon\n"), ["P3009"]);
    assert_eq!(with("memory: 512MB\n"), ["P3009"]);
    assert_eq!(with("errors: [\"not a name\"]\n"), ["P3006"]);
    let checked = ok(&agent(
        "capabilities:\n- db:main\nstate: [\"db:main\"]\nlifecycle: resumable\ntimeout: 15m\nmemory: 512MiB\nerrors: [db.unavailable]\n",
        "function main() local c = db.connect('main') return c end",
    ));
    let contract = &checked.subagents[0];
    assert_eq!(contract.timeout_seconds, Some(900));
    assert_eq!(contract.memory_bytes, Some(512 << 20));
    assert_eq!(contract.state, ["db:main"]);
}

#[test]
fn host_calls_need_requested_capabilities() {
    let with = |capabilities: &str, code: &str| codes(&agent(capabilities, code));
    assert_eq!(
        with("", "function main() return clock.now() end"),
        ["P3001"]
    );
    assert_eq!(
        with(
            "capabilities: [clock]\n",
            "function main() return clock.now() end"
        ),
        Vec::<&str>::new()
    );
    assert_eq!(
        with(
            "capabilities: [\"db:main\"]\n",
            "function main() return db.connect('other') end"
        ),
        ["P3001"]
    );
    assert_eq!(
        with(
            "capabilities: [\"db:main\"]\n",
            "function main(n) return db.connect(n) end"
        ),
        Vec::<&str>::new()
    );
    // Parsing needs nothing.
    assert_eq!(
        with("", "function main(t) return parse.json(t) end"),
        Vec::<&str>::new()
    );
    // A capability nothing uses is worth a warning, not an error.
    let (checked, diags) = run(&agent("capabilities: [clock]\n", "function main() end"));
    assert!(checked.is_some());
    assert_eq!(diags.iter().map(|d| d.code).collect::<Vec<_>>(), ["P3013"]);
}

/// Two subagents over the same scripts: each answers for the code it can run.
fn two_agents(code: &str) -> Vec<(&'static str, String)> {
    let body = format!(
        "## subagent reader\nversion: 0.1.0\npurpose: reads the clock\nentry: read\ncapabilities: [clock]\n## subagent quiet\nversion: 0.1.0\npurpose: needs nothing\nentry: quiet\n## script s\n```lua\n{code}\n```\n"
    );
    run(&body)
        .1
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

#[test]
fn a_capability_counts_for_the_subagent_that_can_reach_the_call() {
    let clock = "function read() return clock.now() end\n";
    // Declared in the same module, never mentioned by `quiet`: not its call.
    assert_eq!(two_agents(&format!("{clock}function quiet() end")), []);
    // Called, directly or through another function.
    let through = two_agents(&format!(
        "{clock}local function middle() return read() end\nfunction quiet() return middle() end"
    ));
    assert_eq!(through.len(), 1, "{through:?}");
    assert_eq!(through[0].0, "P3001");
    assert!(through[0].1.contains("subagent 'quiet'"), "{through:?}");
    // Mentioned without being called: a value that names the function can
    // reach a call anywhere, so that counts.
    for mention in [
        "function quiet() local f = read return f end",
        "function quiet() return pcall(read) end",
        "function quiet() return {handler = read} end",
        "local handlers = {}\nfunction handlers.go() return clock.now() end\nfunction quiet() end",
        "local now = clock.now()\nfunction quiet() return now end",
        "function quiet() return (function() return clock.now() end)() end",
        "function quiet() local function inner() return clock.now() end return inner end",
    ] {
        let found = two_agents(&format!("{clock}{mention}"));
        assert_eq!(found.len(), 1, "{mention}: {found:?}");
        assert_eq!(found[0].0, "P3001", "{mention}");
        assert!(
            found[0].1.contains("subagent 'quiet'"),
            "{mention}: {found:?}"
        );
    }
    // A function nobody reaches does not count for anyone: the capability
    // the reader requests is then requested for nothing.
    let unused = two_agents(
        "local function orphan() return clock.now() end\nfunction read() end\nfunction quiet() end",
    );
    assert_eq!(unused.len(), 1, "{unused:?}");
    assert_eq!(unused[0].0, "P3013");
}

#[test]
fn small_grammars() {
    assert!(is_version("0.1.0") && !is_version("0.1") && !is_version("a.b.c"));
    assert!(is_decimal("12.50") && is_decimal("-3") && !is_decimal("1e3") && !is_decimal("."));
    assert!(is_timestamp("2026-01-02T03:04:05Z"));
    assert!(is_timestamp("2026-01-02T03:04:05.123+01:00"));
    assert!(!is_timestamp("2026-01-02 03:04:05Z"));
    assert!(!is_timestamp("2026-13-02T03:04:05Z"));
    assert!(!is_timestamp("2026-01-02T03:04:05"));
    assert_eq!(parse_duration("90s"), Some(90));
    assert_eq!(parse_duration("2h"), Some(7200));
    assert_eq!(parse_duration("h"), None);
    assert_eq!(parse_bytes("2GiB"), Some(2 << 30));
    assert_eq!(parse_bytes("2GB"), None);
}
