//! The index against a real PostgreSQL server.
//!
//! Each test has a database of its own and a synthetic tree under the
//! workspace's `target/`, and calls the `index` namespace the way the host
//! does: through the `Module` trait, with the context of a run.

#[path = "index/evidence.rs"]
mod evidence;
#[path = "index/maintenance.rs"]
mod maintenance;
#[path = "index/payload.rs"]
mod payload;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use prio_host::modules::core::sha256_hex;
use prio_host::modules::index::Index;
use prio_host::modules::{Context, Module};
use prio_host::{Authority, Capabilities, ConnectionConfig, HostError};
use serde_json::{Value as Json, json};

/// Makes everything under a directory readable again, so that it can be
/// removed: a test that failed may have left a part of its tree closed.
fn reopen(path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            reopen(&entry.path());
        }
    } else if metadata.is_file() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    }
}

/// A directory of the test's own under the workspace's `target/`, empty,
/// with every symbolic link resolved.
fn scratch(name: &str) -> PathBuf {
    let dir = support::scratch_root().join("index").join(name);
    reopen(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, content).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Waits until something holds, for at most half a minute.
fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !holds() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An index declaration as a manifest has it, with the defaults of the
/// document format and the fields of `changes`.
fn declaration(name: &str, root: &str, changes: Json) -> Json {
    let mut declaration = json!({
        "name": name,
        "source": "fs",
        "root": root,
        "owner": null,
        "repos": [],
        "work": [],
        "include": [],
        "exclude": [],
        "extract": ["text"],
        "visibility": "private",
        "max_file_bytes": 1_048_576,
    });
    if let (Some(fields), Json::Object(changes)) = (declaration.as_object_mut(), changes) {
        fields.extend(changes);
    }
    declaration
}

/// A run of a program, as much of it as a module sees.
struct Run {
    index: Index,
    authority: Authority,
    manifest: Json,
    document: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
}

impl Run {
    fn call(&mut self, function: &str, args: Json) -> Result<Json, HostError> {
        let args = args.as_array().cloned().expect("the arguments as a list");
        let definition =
            prio_rt::api::host_function(function).expect("a function of the interface");
        assert!(
            (definition.min_args as usize..=definition.max_args as usize).contains(&args.len()),
            "'{function}' does not take {} arguments",
            args.len()
        );
        let mut open_transactions = 0;
        let mut context = Context {
            authority: &self.authority,
            manifest: &self.manifest,
            run_id: "run-test",
            out_dir: None,
            open_transactions: &mut open_transactions,
            cancel: &self.cancel,
            document: self.document.as_deref(),
        };
        let mut values = self.index.call(function, &args, &mut context)?;
        assert_eq!(values.len(), 1, "'{function}' returns one value");
        Ok(values.remove(0))
    }

    fn ok(&mut self, function: &str, args: Json) -> Json {
        self.call(function, args)
            .unwrap_or_else(|error| panic!("{function}: {error} {:?}", error.detail))
    }

    fn error(&mut self, function: &str, args: Json) -> HostError {
        match self.call(function, args) {
            Ok(value) => panic!("'{function}' was expected to fail and returned {value}"),
            Err(error) => error,
        }
    }
}

/// A database, a directory with a document in it, and runs of the
/// document's program.
struct Fixture {
    pg: &'static support::Server,
    database: String,
    url: String,
    dir: PathBuf,
    document: PathBuf,
}

impl Fixture {
    fn new(pg: &'static support::Server, name: &str) -> Fixture {
        let url = pg.database(name);
        let dir = scratch(name);
        // What the document says is in the manifest; the index does not
        // read the document itself.
        let document = dir.join("notes.prio");
        std::fs::write(&document, "# Notes\n").unwrap();
        Fixture {
            pg,
            database: name.to_string(),
            url,
            dir,
            document,
        }
    }

    /// What `psql` prints for a query on the test's database.
    fn sql(&self, sql: &str) -> String {
        self.pg.psql(
            &self.database,
            &format!("set prio_index.writer_format = '3'; {sql}"),
        )
    }

    /// The capabilities to scan and read the directory `root` of the
    /// fixture.
    fn grants(&self, root: &str) -> Vec<String> {
        vec![
            "index.write".to_string(),
            "index.read".to_string(),
            format!("fs.read:{}", self.dir.join(root).display()),
        ]
    }

    /// A run of a program of the namespace `test.notes`, which declares
    /// `indexes` and `records` and is requested and granted `capabilities`.
    fn run(&self, indexes: Json, records: Json, capabilities: &[String]) -> Run {
        self.run_of(&self.document, "test.notes", indexes, records, capabilities)
    }

    fn run_of(
        &self,
        document: &Path,
        namespace: &str,
        indexes: Json,
        records: Json,
        capabilities: &[String],
    ) -> Run {
        Run {
            index: Index::new(ConnectionConfig::new(&self.url)),
            authority: Authority {
                requested: Capabilities::parse(capabilities),
                granted: Capabilities::parse(capabilities),
            },
            manifest: json!({
                "program": {"namespace": namespace, "subagent": {"name": "test"}},
                "indexes": indexes,
                "records": records,
            }),
            document: Some(document.to_path_buf()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// The document of a listing at a path.
fn at<'a>(documents: &'a Json, path: &str) -> &'a Json {
    documents
        .as_array()
        .expect("a list")
        .iter()
        .find(|document| document["path"] == path)
        .unwrap_or_else(|| panic!("no document {path} in {documents}"))
}

fn paths(listing: &Json) -> Vec<String> {
    listing
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_string())
        .collect()
}

fn counts(scan: &Json) -> [i64; 7] {
    [
        "seen",
        "added",
        "changed",
        "unchanged",
        "deleted",
        "unreadable",
        "unconfirmed",
    ]
    .map(|count| scan[count].as_i64().unwrap_or(-1))
}

// ----- what a scan stores ----------------------------------------------------

#[test]
fn the_first_scan_records_every_file_with_what_could_be_read_of_it() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_first");
    let tree = fixture.dir.join("tree");
    let readme = "# Lanterns\n\nSee [the guide](guide.md).\n\nA lantern lights the way.\n";
    write(&tree, "README.md", readme);
    write(&tree, "notes.txt", "plain notes\n");
    write(&tree, "config.json", "{\"name\": \"lantern\", \"size\": 3}");
    write(&tree, "src/lib.rs", "pub fn light() {}\n");
    let image = [0x89u8, b'P', b'N', b'G', 0, 1, 2, 3];
    write(&tree, "image.bin", image);
    write(&tree, "large.txt", "x".repeat(2_000));
    write(&tree, "secret.txt", "a secret");
    write(&tree, ".git/config", "[core]\n");
    write(&tree, "drafts/wip.md", "# Not yet\n");
    // A link from inside the tree to a file outside it.
    let outside = fixture.dir.join("outside");
    write(&outside, "marmalade.txt", "marmalade is outside the tree");
    std::os::unix::fs::symlink(outside.join("marmalade.txt"), tree.join("escape")).unwrap();

    let mut run = fixture.run(
        json!([declaration(
            "tree",
            "./tree",
            json!({
                "exclude": ["drafts/**"],
                "extract": ["text", "markdown", "structured", "rust"],
                "max_file_bytes": 1_000,
            })
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    set_mode(&tree.join("secret.txt"), 0o000);
    let scan = run.call("index.scan", json!(["tree"]));
    set_mode(&tree.join("secret.txt"), 0o644);
    assert_eq!(
        scan.unwrap(),
        json!({
            "scan": 1, "source": "tree", "status": "complete", "complete": true,
            "seen": 8, "added": 5, "changed": 0, "unchanged": 0, "deleted": 0,
            "unreadable": 3, "unconfirmed": 0,
        })
    );

    // Every file that was selected, and nothing else: not what version
    // control keeps, not what the patterns exclude.
    let documents = run.ok("index.documents", json!([]));
    assert_eq!(
        paths(&documents),
        [
            "README.md",
            "config.json",
            "escape",
            "image.bin",
            "large.txt",
            "notes.txt",
            "secret.txt",
            "src/lib.rs"
        ]
    );
    let readme_entry = at(&documents, "README.md");
    assert_eq!(readme_entry["source"], "tree");
    assert_eq!(readme_entry["state"], "present");
    assert_eq!(readme_entry["stale"], false);
    assert_eq!(readme_entry["hash"], sha256_hex(readme.as_bytes()));
    assert!(readme_entry.get("revision").is_none(), "{readme_entry}");
    assert!(
        readme_entry["retrieved_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "{readme_entry}"
    );
    assert_eq!(
        readme_entry["extraction"],
        json!({
            "status": "read",
            "bytes": readme.len(),
            "binary": false,
            "extractors": {
                "text": {"status": "ok", "version": 1},
                "markdown": {"status": "ok", "version": 1},
                "structured": {"status": "not-applicable", "version": 1},
                "rust": {"status": "not-applicable", "version": 1},
            },
        })
    );
    // Binary content: its size and its hash, and nothing read from it.
    let image_entry = at(&documents, "image.bin");
    assert_eq!(image_entry["hash"], sha256_hex(&image));
    assert_eq!(
        image_entry["extraction"],
        json!({"status": "read", "bytes": 8, "binary": true, "extractors": {}})
    );
    // What could not be read is there, with the reason, and with no content.
    let large = at(&documents, "large.txt");
    assert!(large.get("hash").is_none());
    assert_eq!(
        large["extraction"],
        json!({"status": "too-large", "reason": "larger than the limit of the declaration", "bytes": 2000, "extractors": {}})
    );
    let secret = at(&documents, "secret.txt");
    assert_eq!(secret["extraction"]["status"], "unreadable");
    assert_eq!(secret["stale"], true);
    assert!(
        secret["extraction"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert!(secret.get("hash").is_none() && secret["extraction"].get("bytes").is_none());
    assert_eq!(
        at(&documents, "escape")["extraction"],
        json!({"status": "unsupported", "reason": "a symbolic link; links are not followed", "extractors": {}})
    );

    // Text is stored, binary is not.
    assert_eq!(
        run.ok("index.read", json!(["tree", "README.md"]))["text"],
        readme
    );
    let image_read = run.ok("index.read", json!(["tree", "image.bin"]));
    assert!(image_read.get("text").is_none(), "{image_read}");
    assert_eq!(image_read["extraction"]["binary"], true);
    assert_eq!(
        fixture
            .sql("select count(*) from prio_index.documents where text is not null and \"binary\""),
        "0"
    );
    assert_eq!(
        run.ok("index.read", json!(["tree", "nowhere.md"])),
        Json::Null
    );
    assert_eq!(
        run.ok("index.read", json!(["elsewhere", "README.md"])),
        Json::Null
    );

    // What the extractors found.
    assert_eq!(
        run.ok("index.extracts", json!([{"path": "README.md"}])),
        json!([
            {"source": "tree", "path": "README.md", "kind": "heading", "name": "Lanterns", "line": 1, "data": {"level": 1, "anchor": "lanterns"}},
            {"source": "tree", "path": "README.md", "kind": "link", "name": "guide.md", "line": 3, "data": {"text": "the guide", "image": false}},
        ])
    );
    assert_eq!(
        run.ok("index.extracts", json!([{"path": "config.json"}])),
        json!([
            {"source": "tree", "path": "config.json", "kind": "key", "name": "name", "data": {"value": "lantern"}},
            {"source": "tree", "path": "config.json", "kind": "key", "name": "size", "data": {"value": 3}},
        ])
    );
    let functions = run.ok("index.extracts", json!([{"kind": "rust.fn"}]));
    assert_eq!(functions.as_array().unwrap().len(), 1);
    assert_eq!(functions[0]["path"], "src/lib.rs");
    assert_eq!(functions[0]["name"], "light");
    assert_eq!(functions[0]["line"], 1);
    assert_eq!(functions[0]["data"]["visibility"], "pub");

    // The link was not followed: nothing of what it leads to is anywhere.
    assert_eq!(run.ok("index.search", json!(["marmalade"])), json!([]));
    assert_eq!(
        fixture.sql("select count(*) from prio_index.documents where text like '%marmalade%'"),
        "0"
    );

    // The source and its scan.
    let sources = run.ok("index.sources", json!([]));
    assert_eq!(sources.as_array().unwrap().len(), 1, "{sources}");
    let source = &sources[0];
    assert_eq!(source["source"], "tree");
    assert_eq!(source["kind"], "fs");
    assert_eq!(source["location"], tree.display().to_string());
    assert_eq!(source["visibility"], "private");
    assert_eq!(
        source["declared_in"],
        fixture.document.display().to_string()
    );
    let last = &source["last_scan"];
    assert_eq!(last["scan"], 1);
    assert_eq!(last["status"], "complete");
    assert_eq!(last["complete"], true);
    assert_eq!(last["run_id"], "run-test");
    assert_eq!(last["seen"], 8);
    assert_eq!(last["problems"], json!([]));
    assert!(last.get("reason").is_none());
    assert!(last["started_at"].as_str().is_some() && last["ended_at"].as_str().is_some());
}

#[test]
fn a_second_scan_stores_what_changed_and_deletes_only_what_is_gone() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_second");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.md", "# Alpha\n");
    write(&tree, "b.txt", "bravo\n");
    write(&tree, "c.json", "{\"c\": 1}");
    write(&tree, "d.bin", [0u8, 1, 2]);
    let mut run = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"extract": ["text", "markdown", "structured"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [4, 4, 0, 0, 0, 0, 0]
    );
    let before = run.ok("index.documents", json!([]));

    write(&tree, "b.txt", "bravo, changed\n");
    write(&tree, "e.md", "# Echo\n");
    std::fs::remove_file(tree.join("c.json")).unwrap();
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(scan["scan"], 2);
    assert_eq!(scan["status"], "complete");
    // seen, added, changed, unchanged, deleted, unreadable, unconfirmed
    assert_eq!(counts(&scan), [4, 1, 1, 2, 1, 0, 0]);

    let after = run.ok("index.documents", json!([]));
    assert_eq!(paths(&after), ["a.md", "b.txt", "c.json", "d.bin", "e.md"]);
    // Unchanged documents are untouched: their content was not stored
    // again, and their extracts were not made again.
    for path in ["a.md", "d.bin"] {
        assert_eq!(at(&after, path), at(&before, path), "{path}");
    }
    assert_eq!(
        fixture.sql(
            "select d.path, d.first_seen, d.last_seen, x.extractor, x.scan from prio_index.documents d \
             join prio_index.extracts x on x.document = d.id where d.path = 'a.md' order by x.extractor"
        ),
        "a.md|1|2|markdown|1\na.md|1|2|structured|1\na.md|1|2|text|1"
    );
    // The changed one has its new content and new extracts.
    let changed = run.ok("index.read", json!(["tree", "b.txt"]));
    assert_eq!(changed["text"], "bravo, changed\n");
    assert_eq!(changed["hash"], sha256_hex(b"bravo, changed\n"));
    assert_eq!(
        fixture.sql(
            "select distinct x.scan from prio_index.extracts x join prio_index.documents d on d.id = x.document where d.path = 'b.txt'"
        ),
        "2"
    );
    // The one that is gone is deleted by this scan, its text and its
    // extracts with it; what says it was there stays.
    let gone = at(&after, "c.json");
    assert_eq!(gone["state"], "deleted");
    assert_eq!(gone["stale"], false);
    assert_eq!(gone["hash"], sha256_hex(b"{\"c\": 1}"));
    assert_eq!(gone["extraction"]["extractors"], json!({}));
    assert!(
        run.ok("index.read", json!(["tree", "c.json"]))
            .get("text")
            .is_none()
    );
    assert_eq!(
        fixture.sql(
            "select state, deleted_by, first_seen, last_seen from prio_index.documents where path = 'c.json'"
        ),
        "deleted|2|1|1"
    );
    assert_eq!(at(&after, "e.md")["state"], "present");
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"state": "deleted"}]))),
        ["c.json"]
    );
    assert_eq!(
        paths(&run.ok("index.extracts", json!([{"kind": "key"}]))),
        Vec::<String>::new()
    );

    // Nothing changed, nothing is written.
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [4, 0, 0, 4, 0, 0, 0]
    );
    // A file that comes back is a document that starts anew.
    write(&tree, "c.json", "{\"c\": 1}");
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [5, 1, 0, 4, 0, 0, 0]
    );
    assert_eq!(
        fixture.sql(
            "select state, deleted_by is null, first_seen, last_seen from prio_index.documents where path = 'c.json'"
        ),
        "present|t|4|4"
    );
    assert_eq!(
        paths(&run.ok("index.extracts", json!([{"kind": "key"}]))),
        ["c.json"]
    );

    // A file that cannot be read now keeps what was read of it before.
    set_mode(&tree.join("a.md"), 0o000);
    let scan = run.call("index.scan", json!(["tree"]));
    set_mode(&tree.join("a.md"), 0o644);
    assert_eq!(counts(&scan.unwrap()), [5, 0, 0, 4, 0, 1, 0]);
    let kept = run.ok("index.read", json!(["tree", "a.md"]));
    assert_eq!(kept["state"], "present");
    assert_eq!(kept["stale"], true);
    assert_eq!(kept["extraction"]["status"], "unreadable");
    assert_eq!(kept["text"], "# Alpha\n");
    assert_eq!(kept["hash"], sha256_hex(b"# Alpha\n"));
    assert_eq!(kept["retrieved_at"], at(&before, "a.md")["retrieved_at"]);
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"stale": true}]))),
        ["a.md"]
    );
    assert_eq!(run.ok("index.search", json!(["alpha"])), json!([]));
    assert_eq!(
        run.ok(
            "index.extracts",
            json!([{"path": "a.md", "kind": "heading"}])
        ),
        json!([])
    );
    // Read again, it is what it was.
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [5, 0, 0, 5, 0, 0, 0]
    );
    let restored = run.ok("index.read", json!(["tree", "a.md"]));
    assert_eq!(restored["extraction"]["status"], "read");
    assert_eq!(restored["stale"], false);
    assert_eq!(paths(&run.ok("index.search", json!(["alpha"]))), ["a.md"]);
    assert_eq!(
        paths(&run.ok(
            "index.extracts",
            json!([{"path": "a.md", "kind": "heading"}])
        )),
        ["a.md"]
    );

    // When the declaration asks for other extractors, the documents that
    // did not change get them, from the content that was read.
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({"extract": ["text"]}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [5, 0, 0, 5, 0, 0, 0]
    );
    assert_eq!(
        fixture.sql("select distinct extractor from prio_index.extracts order by 1"),
        "text"
    );
}

#[test]
fn a_walk_that_is_not_complete_deletes_nothing() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_partial");
    let tree = fixture.dir.join("tree");
    write(&tree, "open/a.txt", "lantern");
    write(&tree, "open/x.txt", "x");
    write(&tree, "closed/b.txt", "lantern");
    write(&tree, "closed/c.txt", "c");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    assert_eq!(
        counts(&run.ok("index.scan", json!(["tree"]))),
        [4, 4, 0, 0, 0, 0, 0]
    );

    // Two files go, and one directory cannot be read.
    std::fs::remove_file(tree.join("closed/c.txt")).unwrap();
    std::fs::remove_file(tree.join("open/x.txt")).unwrap();
    set_mode(&tree.join("closed"), 0o000);
    let scan = run.call("index.scan", json!(["tree"]));
    set_mode(&tree.join("closed"), 0o755);
    let scan = scan.unwrap();
    assert_eq!(scan["status"], "partial");
    assert_eq!(scan["complete"], false);
    // Only a.txt was seen. Nothing is deleted: what was not seen may be in
    // what was not read.
    assert_eq!(counts(&scan), [1, 0, 0, 1, 0, 0, 3]);
    let documents = run.ok("index.documents", json!([]));
    for path in ["closed/b.txt", "closed/c.txt", "open/a.txt", "open/x.txt"] {
        assert_eq!(at(&documents, path)["state"], "present", "{path}");
    }
    assert_eq!(at(&documents, "open/a.txt")["stale"], false);
    assert_eq!(at(&documents, "closed/b.txt")["stale"], true);
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"stale": true}]))),
        ["closed/b.txt", "closed/c.txt", "open/x.txt"]
    );
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"stale": false}]))),
        ["open/a.txt"]
    );
    assert_eq!(
        paths(&run.ok("index.search", json!(["lantern"]))),
        ["open/a.txt"]
    );
    // What kept the walk from being complete is recorded with the scan.
    let last = &run.ok("index.sources", json!([]))[0]["last_scan"];
    assert_eq!(last["status"], "partial");
    assert_eq!(last["unconfirmed"], 3);
    let problems = last["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].as_str().unwrap().starts_with("closed: "),
        "{problems:?}"
    );

    // A complete scan concludes: what it does not see is gone.
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(scan["status"], "complete");
    assert_eq!(counts(&scan), [2, 0, 0, 2, 2, 0, 0]);
    let documents = run.ok("index.documents", json!([]));
    for (path, state) in [
        ("closed/b.txt", "present"),
        ("closed/c.txt", "deleted"),
        ("open/a.txt", "present"),
        ("open/x.txt", "deleted"),
    ] {
        assert_eq!(at(&documents, path)["state"], state, "{path}");
    }
    assert_eq!(
        run.ok("index.documents", json!([{"stale": true}])),
        json!([])
    );
    assert_eq!(
        paths(&run.ok("index.search", json!(["lantern"]))),
        ["closed/b.txt", "open/a.txt"]
    );
}

#[test]
fn a_changed_filter_keeps_unseen_paths_until_comparable_coverage_returns() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_filter_change");
    let tree = fixture.dir.join("tree");
    write(&tree, "active.txt", "lantern");
    write(&tree, "omitted.txt", "lantern");
    let grants = fixture.grants("tree");
    let broad = json!([declaration("tree", "tree", json!({"include": ["*.txt"]}))]);
    let mut run = fixture.run(broad.clone(), json!([]), &grants);
    run.ok("index.scan", json!(["tree"]));

    std::fs::remove_file(tree.join("omitted.txt")).unwrap();
    let mut narrow = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"exclude": ["omitted.txt"]})
        )]),
        json!([]),
        &grants,
    );
    for _ in 0..2 {
        let scan = narrow.ok("index.scan", json!(["tree"]));
        assert_eq!(scan["status"], "complete");
        assert_eq!(scan["deleted"], 0);
        let retained = narrow.ok("index.read", json!(["tree", "omitted.txt"]));
        assert_eq!(retained["state"], "present");
        assert_eq!(retained["text"], "lantern");
        assert_eq!(retained["stale"], true);
        assert_eq!(
            paths(&narrow.ok("index.search", json!(["lantern"]))),
            ["active.txt"]
        );
    }

    let mut original = fixture.run(broad, json!([]), &grants);
    let scan = original.ok("index.scan", json!(["tree"]));
    assert_eq!(scan["deleted"], 1);
    let deleted = original.ok("index.read", json!(["tree", "omitted.txt"]));
    assert_eq!(deleted["state"], "deleted");
    assert!(deleted.get("text").is_none());
}

#[test]
fn a_replacement_directory_at_the_same_root_cannot_delete_prior_paths() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_root_replaced");
    let tree = fixture.dir.join("tree");
    let saved = fixture.dir.join("saved");
    write(&tree, "original.txt", "original");
    write(&tree, "shared.txt", "first root");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    run.ok("index.scan", json!(["tree"]));

    std::fs::rename(&tree, &saved).unwrap();
    write(&tree, "replacement.txt", "replacement");
    write(&tree, "shared.txt", "second root");
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(scan["status"], "complete");
    assert_eq!(scan["deleted"], 0);
    let retained = run.ok("index.read", json!(["tree", "original.txt"]));
    assert_eq!(retained["state"], "present");
    assert_eq!(retained["stale"], true);
    assert_eq!(retained["text"], "original");
    let shared = run.ok("index.read", json!(["tree", "shared.txt"]));
    assert_eq!(shared["text"], "second root");
    assert_eq!(shared["stale"], false);

    std::fs::rename(&tree, fixture.dir.join("replacement")).unwrap();
    std::fs::rename(&saved, &tree).unwrap();
    std::fs::remove_file(tree.join("original.txt")).unwrap();
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(scan["deleted"], 1);
    let documents = run.ok("index.documents", json!([]));
    assert_eq!(at(&documents, "original.txt")["state"], "deleted");
    assert_eq!(at(&documents, "replacement.txt")["state"], "present");
    assert_eq!(at(&documents, "replacement.txt")["stale"], true);
    assert_eq!(
        run.ok("index.read", json!(["tree", "shared.txt"]))["text"],
        "first root"
    );
}

#[test]
fn a_scan_that_fails_in_the_middle_keeps_prior_content_stale_until_retry() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_failure");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.txt", "alpha");
    write(&tree, "c.txt", "charlie");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    run.ok("index.scan", json!(["tree"]));
    let snapshot = "select path, state, sha256, last_seen from prio_index.documents order by path";
    let before = fixture.sql(snapshot);
    let extracts_before = fixture.sql("select count(*) from prio_index.extracts");

    // The next scan changes a.txt and then meets b.txt, which the database
    // refuses to take.
    write(&tree, "a.txt", "alpha, changed");
    write(&tree, "b.txt", "bravo");
    fixture.sql(
        "create function prio_index.refuse() returns trigger language plpgsql as $$ \
         begin if new.path = 'b.txt' then raise exception 'refused by the test'; end if; return new; end $$",
    );
    fixture.sql(
        "create trigger refuse before insert on prio_index.documents \
         for each row execute function prio_index.refuse()",
    );
    let error = run.error("index.scan", json!(["tree"]));
    assert_eq!(error.kind, "index.error", "{error}");
    assert!(error.message.contains("refused by the test"), "{error}");
    assert_eq!(error.detail["scan"], 2);
    assert_eq!(error.detail["source"], "tree");
    assert_eq!(fixture.sql(snapshot), before);
    assert_eq!(
        fixture.sql("select count(*) from prio_index.extracts"),
        extracts_before
    );
    assert_eq!(
        fixture.sql("select status, complete is null, reason like '%refused by the test%' from prio_index.scans where id = 2"),
        "failed|t|t"
    );

    // The connection is lost in the middle of the scan: the server ends the
    // session while b.txt is being stored.
    fixture.sql(
        "create or replace function prio_index.refuse() returns trigger language plpgsql as $$ \
         begin if new.path = 'b.txt' then perform pg_terminate_backend(pg_backend_pid()); end if; return new; end $$",
    );
    let error = run.error("index.scan", json!(["tree"]));
    assert_eq!(error.kind, "index.unavailable", "{error}");
    assert!(error.retryable);
    assert_eq!(error.detail["scan"], 3);
    assert_eq!(fixture.sql(snapshot), before);
    // The failure was recorded through another session.
    assert_eq!(
        fixture.sql("select status from prio_index.scans where id = 3"),
        "failed"
    );
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"stale": true}]))),
        ["a.txt", "c.txt"]
    );
    let retained = run.ok("index.read", json!(["tree", "a.txt"]));
    assert_eq!(retained["text"], "alpha");
    assert_eq!(retained["stale"], true);
    assert_eq!(run.ok("index.search", json!(["alpha"])), json!([]));

    // Once the database takes it, the scan goes through, on a new session.
    fixture.sql("drop trigger refuse on prio_index.documents");
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(counts(&scan), [3, 1, 1, 1, 0, 0, 0]);
    let sources = run.ok("index.sources", json!([]));
    assert_eq!(sources[0]["last_scan"]["scan"], 4);
    let refreshed = run.ok("index.read", json!(["tree", "a.txt"]));
    assert_eq!(refreshed["text"], "alpha, changed");
    assert_eq!(refreshed["stale"], false);
    assert_eq!(paths(&run.ok("index.search", json!(["alpha"]))), ["a.txt"]);
}

#[test]
fn a_cancelled_scan_stops_its_walk_and_changes_nothing() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_cancel");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.txt", "alpha");
    write(&tree, "b.txt", "bravo");
    write(&tree, "c.txt", "charlie");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    // The tables are made by the first call.
    assert_eq!(run.ok("index.sources", json!([])), json!([]));
    // Storing a.txt takes long enough for the run to be cancelled meanwhile.
    fixture.sql(
        "create function prio_index.slow() returns trigger language plpgsql as $$ \
         begin if new.path = 'a.txt' then perform pg_sleep(2); end if; return new; end $$",
    );
    fixture.sql(
        "create trigger slow before insert on prio_index.documents \
         for each row execute function prio_index.slow()",
    );
    let cancel = run.cancel.clone();
    let database = fixture.database.clone();
    let canceller = std::thread::spawn(move || {
        wait_until("a.txt being stored", || {
            pg.psql(
                "postgres",
                &format!(
                    "select count(*) from pg_stat_activity where datname = '{database}' and wait_event = 'PgSleep'"
                ),
            ) == "1"
        });
        cancel.store(true, Ordering::SeqCst);
    });
    let error = run.error("index.scan", json!(["tree"]));
    canceller.join().unwrap();
    assert_eq!(error.kind, "cancelled", "{error}");
    assert_eq!(error.detail["scan"], 1);
    // a.txt was stored in the scan's transaction, and is gone with it.
    assert_eq!(
        fixture.sql("select count(*) from prio_index.documents"),
        "0"
    );
    assert_eq!(
        fixture.sql("select status, reason from prio_index.scans"),
        "failed|the run was cancelled"
    );
    fixture.sql("drop trigger slow on prio_index.documents");
    let mut retry = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    assert_eq!(
        counts(&retry.ok("index.scan", json!(["tree"]))),
        [3, 3, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        fixture.sql("select status from prio_index.scans order by id"),
        "failed\ncomplete"
    );
}

// ----- extracts, search, reads -------------------------------------------------

#[test]
fn rebuild_restores_missing_and_outdated_extracts_from_stored_text() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_rebuild");
    let tree = fixture.dir.join("tree");
    write(&tree, "README.md", "# Old title\n");
    write(&tree, "data.json", "{\"k\": 1}");
    let mut run = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"extract": ["text", "markdown", "structured"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    run.ok("index.scan", json!(["tree"]));
    // Outdated structure and missing search data are unavailable to queries.
    fixture.sql("update prio_index.extracts set version = 0 where extractor = 'markdown'");
    fixture.sql(
        "delete from prio_index.extracts x using prio_index.documents d \
         where x.document = d.id and d.path = 'README.md' and x.extractor = 'text'",
    );
    fixture.sql("update prio_index.documents set search = null");
    assert_eq!(
        run.ok("index.extracts", json!([{"kind": "heading"}])),
        json!([])
    );
    assert_eq!(run.ok("index.search", json!(["old"])), json!([]));
    // The file says something else now, and cannot be read at all.
    write(&tree, "README.md", "# New title\n");
    set_mode(&tree, 0o000);
    let mut rebuild = fixture.run(json!([]), json!([]), &["index.write".into()]);
    let rebuilt = rebuild.call("index.rebuild", json!([]));
    let named = rebuild.call("index.rebuild", json!([{"source": "elsewhere"}]));
    set_mode(&tree, 0o755);
    assert_eq!(rebuilt.unwrap(), json!({"documents": 2, "rebuilt": 3}));
    assert_eq!(named.unwrap(), json!({"documents": 0, "rebuilt": 0}));
    // From the stored text: the old title, not what the file says now.
    let headings = run.ok("index.extracts", json!([{"kind": "heading"}]));
    assert_eq!(headings[0]["name"], "Old title");
    assert_eq!(
        paths(&run.ok("index.search", json!(["old"]))),
        ["README.md"]
    );
    assert_eq!(run.ok("index.search", json!(["new"])), json!([]));
    assert_eq!(
        fixture.sql(
            "select d.path, x.version, x.status, x.scan is null, x.run_id from prio_index.extracts x \
             join prio_index.documents d on d.id = x.document where x.extractor = 'markdown' order by d.path"
        ),
        "README.md|1|ok|t|run-test\ndata.json|1|not-applicable|t|run-test"
    );
    // What is of the current version is left as it is.
    assert_eq!(
        fixture.sql("select count(*) from prio_index.extracts where scan = 1"),
        "3"
    );
    assert_eq!(
        run.ok("index.rebuild", json!([{"source": "tree"}])),
        json!({"documents": 0, "rebuilt": 0})
    );
    // Rebuild also repairs a damaged extract that bears the current version.
    fixture.sql("update prio_index.extracts set elements = '[]' where status = 'ok' and extractor = 'markdown'");
    assert_eq!(
        run.ok("index.rebuild", json!([{"source": "tree"}])),
        json!({"documents": 1, "rebuilt": 1})
    );
    assert_eq!(
        run.ok("index.extracts", json!([{"kind": "heading"}]))[0]["name"],
        "Old title"
    );
}

#[test]
fn search_finds_words_and_ranks_them_and_reads_give_the_text() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_search");
    let docs = fixture.dir.join("docs");
    write(&docs, "many.md", "lantern lantern lantern, and a lamp\n");
    write(&docs, "one.md", "a single lantern\n");
    write(&docs, "none.md", "nothing to see\n");
    let other = fixture.dir.join("other");
    write(&other, "far.md", "a lantern far away\n");
    let plain = fixture.dir.join("plain");
    write(&plain, "unsearched.md", "# A lantern\n");
    let mut grants = fixture.grants("docs");
    grants.push(format!("fs.read:{}", other.display()));
    grants.push(format!("fs.read:{}", plain.display()));
    let mut run = fixture.run(
        json!([
            declaration("docs", "docs", json!({})),
            declaration("other", "other", json!({})),
            // Without the text extractor nothing is made searchable.
            declaration("plain", "plain", json!({"extract": ["markdown"]})),
        ]),
        json!([]),
        &grants,
    );
    for name in ["docs", "other", "plain"] {
        run.ok("index.scan", json!([name]));
    }

    let found = run.ok("index.search", json!(["lantern"]));
    let found_paths: Vec<(&str, &str)> = found
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["source"].as_str().unwrap(),
                hit["path"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        found_paths,
        [("docs", "many.md"), ("docs", "one.md"), ("other", "far.md")]
    );
    // Ranked: the document that says it most is first.
    let ranks: Vec<f64> = found
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["rank"].as_f64().unwrap())
        .collect();
    assert!(ranks[0] > ranks[1], "{ranks:?}");
    assert_eq!(ranks[1], ranks[2]);
    assert_eq!(found[0].as_object().unwrap().len(), 3);
    // Within one source, and to a limit.
    assert_eq!(
        paths(&run.ok("index.search", json!(["lantern", {"source": "docs"}]))),
        ["many.md", "one.md"]
    );
    assert_eq!(
        paths(&run.ok("index.search", json!(["lantern", {"limit": 1}]))),
        ["many.md"]
    );
    // The query language of the web search form.
    assert_eq!(
        paths(&run.ok("index.search", json!(["lantern -lamp", {"source": "docs"}]))),
        ["one.md"]
    );
    assert_eq!(
        paths(&run.ok("index.search", json!(["\"single lantern\""]))),
        ["one.md"]
    );
    assert_eq!(run.ok("index.search", json!(["absent"])), json!([]));
    assert_eq!(run.ok("index.search", json!([""])), json!([]));
    // The unsearched document is there, and its text can be read.
    assert_eq!(
        run.ok("index.read", json!(["plain", "unsearched.md"]))["text"],
        "# A lantern\n"
    );
    for (options, problem) in [
        (json!({"limit": 0}), "from 1 to 200"),
        (json!({"limit": 201}), "from 1 to 200"),
        (json!({"limit": 2.0}), "an integer"),
        (json!({"source": 3}), "a string"),
        (json!({"sources": "docs"}), "'sources' is not one of them"),
    ] {
        let error = run.error("index.search", json!(["lantern", options]));
        assert_eq!(error.kind, "host.bad_argument");
        assert!(error.message.contains(problem), "{}", error.message);
    }

    // Filters of documents and extracts.
    assert_eq!(
        paths(&run.ok("index.documents", json!([{"source": "docs"}]))),
        ["many.md", "none.md", "one.md"]
    );
    assert_eq!(
        paths(&run.ok(
            "index.documents",
            json!([{"source": "docs", "state": "present"}])
        )),
        ["many.md", "none.md", "one.md"]
    );
    assert_eq!(
        run.ok("index.documents", json!([{"source": "nowhere"}])),
        json!([])
    );
    assert_eq!(
        paths(&run.ok(
            "index.extracts",
            json!([{"source": "plain", "kind": "heading"}])
        )),
        ["unsearched.md"]
    );
    for (function, options) in [
        ("index.documents", json!({"state": "gone"})),
        ("index.documents", json!({"stale": "yes"})),
        ("index.documents", json!({"path": "a"})),
        ("index.extracts", json!({"line": 1})),
        ("index.records", json!({"source": "docs"})),
        ("index.observations", json!({"path": "a"})),
        ("index.rebuild", json!({"path": "a"})),
    ] {
        assert_eq!(
            run.error(function, json!([options])).kind,
            "host.bad_argument",
            "{function} {options}"
        );
    }
}

#[test]
fn observations_are_read_as_they_were_recorded() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_observations");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.txt", "a");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    run.ok("index.scan", json!(["tree"]));
    assert_eq!(run.ok("index.observations", json!([])), json!([]));
    // Test the query projection independently of the GitHub transport.
    fixture.sql(
        "insert into prio_index.observations \
         (source, repository_id, kind, remote_key, key, state, remote_version, retrieved_at, scan, data) \
         select source, '17', 'issue', '1', 'example/repo#1', 'open', 'v1', '2026-11-30T02:04:05Z', \
         id, '{\"title\": \"A thing\"}' from prio_index.scans",
    );
    let observed = json!({
        "source": "tree", "kind": "issue", "key": "example/repo#1", "state": "open",
        "remote_version": "v1", "retrieved_at": "2026-11-30T02:04:05Z", "data": {"title": "A thing"},
    });
    assert_eq!(
        run.ok("index.observations", json!([])),
        json!([observed.clone()])
    );
    assert_eq!(
        run.ok(
            "index.observations",
            json!([{"kind": "issue", "state": "open"}])
        ),
        json!([observed])
    );
    assert_eq!(
        run.ok("index.observations", json!([{"kind": "pull"}])),
        json!([])
    );
}

// ----- declared records ----------------------------------------------------------

#[test]
fn apply_stores_the_declared_records_and_removes_what_is_no_longer_declared() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_apply");
    let grants = fixture.grants(".");
    let records = json!([
        {"id": "note.one", "schema": "Note", "data": {"title": "First", "tags": ["a", "b"], "zeta": 1, "alpha": 2}},
        {"id": "note.two", "schema": null, "data": {"text": "free"}},
    ]);
    let mut run = fixture.run(json!([]), records.clone(), &grants);
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 2, "changed": 2, "removed": 0})
    );
    let document = fixture.document.display().to_string();
    let stored = run.ok("index.records", json!([]));
    assert_eq!(
        stored,
        json!([
            {"namespace": "test.notes", "id": "note.one", "schema": "Note", "data": {"title": "First", "tags": ["a", "b"], "zeta": 1, "alpha": 2}, "declared_in": document},
            {"namespace": "test.notes", "id": "note.two", "data": {"text": "free"}, "declared_in": document},
        ])
    );
    // The fields keep the order the document gives them.
    let keys: Vec<&String> = stored[0]["data"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["title", "tags", "zeta", "alpha"]);
    // The same declarations again change nothing.
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 2, "changed": 0, "removed": 0})
    );
    assert_eq!(
        fixture.sql("select count(*) from prio_index.records where run_id = 'run-test'"),
        "2"
    );

    // A record taken out of the document is taken out of the index.
    let mut run = fixture.run(
        json!([]),
        json!([{"id": "note.one", "schema": "Note", "data": {"title": "First, again"}}]),
        &grants,
    );
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 1, "changed": 1, "removed": 1})
    );
    assert_eq!(
        run.ok("index.records", json!([{"id": "note.one"}]))[0]["data"],
        json!({"title": "First, again"})
    );

    // Another document of the namespace cannot declare what this one does,
    // and nothing of what it declares is stored.
    let elsewhere = fixture.dir.join("elsewhere.prio");
    std::fs::write(&elsewhere, "# Elsewhere\n").unwrap();
    let mut other = fixture.run_of(
        &elsewhere,
        "test.notes",
        json!([]),
        json!([
            {"id": "note.three", "data": {}},
            {"id": "note.one", "data": {"title": "Mine"}},
        ]),
        &grants,
    );
    let conflict = other.error("index.apply", json!([]));
    assert_eq!(conflict.kind, "index.conflict");
    assert_eq!(
        conflict.detail["conflicts"],
        json!([{"id": "note.one", "declared_in": document}])
    );
    assert_eq!(
        fixture.sql("select string_agg(id, ',' order by id) from prio_index.records"),
        "note.one"
    );
    // Of another namespace it may.
    let mut other = fixture.run_of(
        &elsewhere,
        "test.other",
        json!([]),
        json!([{"id": "note.one", "data": {"title": "Mine"}}]),
        &grants,
    );
    assert_eq!(
        other.ok("index.apply", json!([])),
        json!({"records": 1, "changed": 1, "removed": 0})
    );
    // Records are read across namespaces, and by namespace and schema.
    let all = run.ok("index.records", json!([]));
    let identities: Vec<String> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            format!(
                "{}/{}",
                record["namespace"].as_str().unwrap(),
                record["id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(identities, ["test.notes/note.one", "test.other/note.one"]);
    assert_eq!(
        run.ok("index.records", json!([{"namespace": "test.other"}]))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        run.ok("index.records", json!([{"schema": "Note"}]))[0]["namespace"],
        "test.notes"
    );
    // A document whose namespace changed declares nothing of its old one.
    let mut renamed = fixture.run_of(&elsewhere, "test.renamed", json!([]), json!([]), &grants);
    assert_eq!(
        renamed.ok("index.apply", json!([])),
        json!({"records": 0, "changed": 0, "removed": 1})
    );

    // A record that could not cross back to a program is not stored.
    let mut bad = fixture.run(
        json!([]),
        json!([{"id": "note.handle", "data": {"inner": {"$prio": "handle"}}}]),
        &grants,
    );
    let error = bad.error("index.apply", json!([]));
    assert_eq!(error.kind, "index.bad_record");
    assert_eq!(error.detail["id"], "note.handle");
    assert_eq!(
        fixture.sql("select count(*) from prio_index.records where namespace = 'test.notes'"),
        "1"
    );
}

#[test]
fn apply_preserves_schema_ownership_and_stamps_the_manifest_revision() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_apply_schemas");
    let grants = fixture.grants(".");
    let records = json!([{"id": "note.one", "schema": "Note", "data": {"title": "First"}}]);
    let fields = json!({"title": "string"});
    let mut run = fixture.run(json!([]), records, &grants);
    run.manifest["schemas"] = json!({"Note": fields});
    let revision = sha256_hex(b"# Notes\n");
    run.manifest["source"] = json!({"sha256": revision});
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 1, "changed": 1, "removed": 0})
    );

    let provenance = || -> Json {
        serde_json::from_str(&fixture.sql(
            "select json_build_object('fields', s.data, 'document', s.declared_in, \
             'schema_revision', s.source_revision, 'record_revision', r.source_revision, \
             'run', s.run_id)::text from prio_index.schemas s join prio_index.records r \
             on r.namespace = s.namespace and r.schema = s.name and r.declared_in = s.declared_in \
             where s.namespace = 'test.notes' and s.name = 'Note' and r.id = 'note.one'",
        ))
        .unwrap()
    };
    let document = fixture.document.display().to_string();
    assert_eq!(
        provenance(),
        json!({"fields": fields, "document": document, "schema_revision": revision,
               "record_revision": revision, "run": "run-test"})
    );

    let edited = b"# Notes, revised\n";
    std::fs::write(&fixture.document, edited).unwrap();
    let edited_revision = sha256_hex(edited);
    run.manifest["source"]["sha256"] = json!(edited_revision);
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 1, "changed": 0, "removed": 0})
    );
    let latest = provenance();
    assert_eq!(latest["schema_revision"], edited_revision);
    assert_eq!(latest["record_revision"], edited_revision);

    let elsewhere = fixture.dir.join("elsewhere.prio");
    std::fs::write(&elsewhere, "# Elsewhere\n").unwrap();
    let mut other = fixture.run_of(&elsewhere, "test.notes", json!([]), json!([]), &grants);
    other.manifest["schemas"] = json!({"Other": {"size": "integer"}});
    other.ok("index.apply", json!([]));
    other.manifest["schemas"] = json!({"Note": {"title": "boolean"}});
    let conflict = other.error("index.apply", json!([]));
    assert_eq!(conflict.kind, "index.conflict");
    assert_eq!(conflict.detail["namespace"], "test.notes");
    assert_eq!(conflict.detail["schema"], "Note");
    assert_eq!(conflict.detail["declared_in"], document);
    assert_eq!(provenance(), latest);

    other.manifest["program"]["namespace"] = json!("test.other");
    let third = fixture.dir.join("third.prio");
    std::fs::write(&third, "# Third\n").unwrap();
    other.document = Some(third);
    other.ok("index.apply", json!([]));

    run.manifest["records"] = json!([]);
    run.manifest["schemas"] = json!({});
    assert_eq!(
        run.ok("index.apply", json!([])),
        json!({"records": 0, "changed": 0, "removed": 1})
    );
    assert_eq!(
        fixture.sql("select namespace, name from prio_index.schemas order by namespace, name"),
        "test.notes|Other\ntest.other|Note"
    );
}

// ----- capabilities and the boundary of what is read ---------------------------------

#[test]
fn a_scan_needs_its_capabilities_and_stays_inside_what_was_granted() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_capabilities");
    let tree = fixture.dir.join("tree");
    write(&tree, "inside.txt", "inside");
    let outside = fixture.dir.join("outside");
    write(&outside, "inner/secret.txt", "secret");
    std::os::unix::fs::symlink(&outside, tree.join("alias")).unwrap();
    let declarations = json!([
        declaration("tree", "tree", json!({})),
        declaration("outside", "../index_capabilities/outside", json!({})),
        declaration("through", "tree/alias/inner", json!({})),
        declaration(
            "remote",
            "tree",
            json!({"source": "github", "root": null, "owner": "example", "repos": ["*"]})
        ),
        declaration("patterns", "tree", json!({"include": ["[unclosed"]})),
    ]);
    let granted = |capabilities: &[&str]| -> Vec<String> {
        capabilities
            .iter()
            .map(|capability| capability.replace("<tree>", &tree.display().to_string()))
            .collect()
    };

    // Without index.write nothing is scanned or stored.
    let mut run = fixture.run(
        declarations.clone(),
        json!([]),
        &granted(&["index.read", "fs.read:<tree>"]),
    );
    for (function, args) in [
        ("index.scan", json!(["tree"])),
        ("index.apply", json!([])),
        ("index.rebuild", json!([])),
    ] {
        let error = run.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}");
        assert_eq!(error.detail["capability"], "index.write");
    }
    // Without index.read nothing is read.
    let mut run = fixture.run(
        declarations.clone(),
        json!([]),
        &granted(&["index.write", "fs.read:<tree>"]),
    );
    for (function, args) in [
        ("index.sources", json!([])),
        ("index.documents", json!([])),
        ("index.read", json!(["tree", "inside.txt"])),
        ("index.search", json!(["inside"])),
        ("index.extracts", json!([])),
        ("index.observations", json!([])),
        ("index.records", json!([])),
    ] {
        let error = run.error(function, args);
        assert_eq!(error.kind, "capability.denied", "{function}");
        assert_eq!(error.detail["capability"], "index.read");
    }
    // Without fs.read for the root, nothing is read and no scan is begun.
    let mut run = fixture.run(
        declarations.clone(),
        json!([]),
        &granted(&["index.write", "index.read"]),
    );
    let error = run.error("index.scan", json!(["tree"]));
    assert_eq!(error.kind, "capability.denied");
    assert_eq!(
        error.detail["capability"],
        format!("fs.read:{}", tree.display())
    );
    // Requested, and not granted; and the other way round.
    let mut run = fixture.run(
        declarations.clone(),
        json!([]),
        &granted(&["index.write", "index.read", "fs.read:<tree>"]),
    );
    run.authority.granted = Capabilities::parse(&["index.write", "index.read"]);
    assert_eq!(
        run.error("index.scan", json!(["tree"])).detail["missing"],
        "grant"
    );
    run.authority.granted = run.authority.requested.clone();
    run.authority.requested = Capabilities::parse(&["index.write", "index.read"]);
    assert_eq!(
        run.error("index.scan", json!(["tree"])).detail["missing"],
        "request"
    );

    let mut run = fixture.run(
        declarations.clone(),
        json!([]),
        &granted(&["index.write", "index.read", "fs.read:<tree>"]),
    );
    // A root outside the grant, however it is written.
    let error = run.error("index.scan", json!(["outside"]));
    assert_eq!(error.kind, "capability.denied");
    assert_eq!(
        error.detail["capability"],
        format!("fs.read:{}", outside.display())
    );
    // Nothing was begun for any of these.
    assert_eq!(run.ok("index.sources", json!([])), json!([]));

    // Inside the grant, a link is an entry that is not followed.
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(counts(&scan), [2, 1, 0, 0, 0, 1, 0]);
    let documents = run.ok("index.documents", json!([]));
    assert_eq!(paths(&documents), ["alias", "inside.txt"]);
    assert_eq!(
        at(&documents, "alias")["extraction"]["status"],
        "unsupported"
    );
    assert_eq!(run.ok("index.search", json!(["secret"])), json!([]));
    // A root that leads through a link below the grant is not read: the
    // scan fails, and says why.
    let error = run.error("index.scan", json!(["through"]));
    assert_eq!(error.kind, "index.scan_failed");
    assert!(
        error.message.contains("a symbolic link is not followed"),
        "{}",
        error.message
    );
    let sources = run.ok("index.sources", json!([]));
    let failed = &sources
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["source"] == "through")
        .expect("the source that failed to be scanned")["last_scan"];
    assert_eq!(failed["status"], "failed");
    assert!(failed["reason"].as_str().unwrap().contains("symbolic link"));
    assert_eq!(
        fixture.sql("select count(*) from prio_index.documents where text like '%secret%'"),
        "0"
    );

    // What cannot be scanned, and why.
    let error = run.error("index.scan", json!(["remote"]));
    assert_eq!(error.kind, "capability.denied");
    assert_eq!(error.detail["capability"], "github.read:example/*");
    let error = run.error("index.scan", json!(["patterns"]));
    assert_eq!(error.kind, "index.bad_declaration");
    assert!(
        error.message.contains("without a closing"),
        "{}",
        error.message
    );
    let mut run = fixture.run(
        declarations,
        json!([]),
        &granted(&["index.write", "index.read", "github.read:example/*"]),
    );
    let error = run.error("index.scan", json!(["remote"]));
    assert_eq!(error.kind, "host.unavailable");
    assert!(error.message.contains("GitHub"), "{}", error.message);
    let error = run.error("index.scan", json!(["undeclared"]));
    assert_eq!(error.kind, "index.unknown_declaration");
    assert_eq!(error.detail["name"], "undeclared");
    assert_eq!(
        run.error("index.scan", json!([3])).kind,
        "host.bad_argument"
    );
    // A host that does not know the program's document cannot place a root,
    // nor say where records were declared.
    run.document = None;
    assert_eq!(
        run.error("index.scan", json!(["tree"])).kind,
        "host.unavailable"
    );
    assert_eq!(run.error("index.apply", json!([])).kind, "host.unavailable");
}

#[test]
fn another_document_cannot_take_a_source_of_its_namespace() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_source_conflict");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.txt", "a");
    let grants = fixture.grants("tree");
    let declarations = json!([declaration("tree", "tree", json!({}))]);
    let mut run = fixture.run(declarations.clone(), json!([]), &grants);
    run.ok("index.scan", json!(["tree"]));
    let elsewhere = fixture.dir.join("elsewhere.prio");
    std::fs::write(&elsewhere, "# Elsewhere\n").unwrap();
    let mut other = fixture.run_of(
        &elsewhere,
        "test.notes",
        declarations.clone(),
        json!([]),
        &grants,
    );
    let error = other.error("index.scan", json!(["tree"]));
    assert_eq!(error.kind, "index.conflict");
    assert_eq!(
        error.detail["declared_in"],
        fixture.document.display().to_string()
    );
    assert_eq!(fixture.sql("select count(*) from prio_index.scans"), "1");
    // Another namespace has a source of that name of its own.
    let mut other = fixture.run_of(&elsewhere, "test.other", declarations, json!([]), &grants);
    assert_eq!(
        counts(&other.ok("index.scan", json!(["tree"]))),
        [1, 1, 0, 0, 0, 0, 0]
    );
    assert_eq!(paths(&other.ok("index.documents", json!([]))), ["a.txt"]);
    assert_eq!(
        fixture.sql("select count(*) from prio_index.documents"),
        "2"
    );
}

#[test]
fn one_scan_of_a_source_runs_at_a_time_and_an_abandoned_one_is_closed() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_busy");
    let tree = fixture.dir.join("tree");
    write(&tree, "a.txt", "alpha");
    let declarations = json!([declaration("tree", "tree", json!({}))]);
    let grants = fixture.grants("tree");
    let mut first = fixture.run(declarations.clone(), json!([]), &grants);
    let mut second = fixture.run(declarations.clone(), json!([]), &grants);
    assert_eq!(first.ok("index.sources", json!([])), json!([]));
    fixture.sql(
        "create function prio_index.slow() returns trigger language plpgsql as $$ \
         begin perform pg_sleep(2); return new; end $$",
    );
    fixture.sql(
        "create trigger slow before insert on prio_index.documents \
         for each row execute function prio_index.slow()",
    );
    let activity = format!(
        "select count(*) from pg_stat_activity where datname = '{}' and wait_event = 'PgSleep'",
        fixture.database
    );
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| {
            fixture
                .run(declarations, json!([]), &grants)
                .call("index.scan", json!(["tree"]))
        });
        wait_until("the first scan", || pg.psql("postgres", &activity) == "1");
        let busy = second.error("index.scan", json!(["tree"]));
        assert_eq!(busy.kind, "index.busy");
        assert!(busy.retryable);
        assert_eq!(
            counts(&slow.join().unwrap().unwrap()),
            [1, 1, 0, 0, 0, 0, 0]
        );
    });
    fixture.sql("drop trigger slow on prio_index.documents");
    // The busy scan began nothing.
    assert_eq!(fixture.sql("select count(*) from prio_index.scans"), "1");
    // Once the first is done, the second may.
    assert_eq!(
        counts(&second.ok("index.scan", json!(["tree"]))),
        [1, 0, 0, 1, 0, 0, 0]
    );

    // A scan that a host left running when it stopped is closed by the next
    // scan of its source.
    fixture.sql(
        "insert into prio_index.scans (source, run_id, status) select id, 'run-gone', 'running' from prio_index.sources",
    );
    second.ok("index.scan", json!(["tree"]));
    assert_eq!(
        fixture.sql("select status, reason like 'the scan did not finish%' from prio_index.scans where run_id = 'run-gone'"),
        "failed|t"
    );
}

#[test]
fn the_tables_are_made_by_their_migrations_and_a_newer_index_is_left_alone() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_migrations");
    let ready = Barrier::new(2);
    let open = |function| {
        let mut run = fixture.run(json!([]), json!([]), &fixture.grants("."));
        ready.wait();
        run.ok(function, json!([]))
    };
    std::thread::scope(|scope| {
        let sources = scope.spawn(|| open("index.sources"));
        let records = scope.spawn(|| open("index.records"));
        assert_eq!(sources.join().unwrap(), json!([]));
        assert_eq!(records.join().unwrap(), json!([]));
    });
    assert_eq!(
        fixture.sql("select set_name, version, name from prio_migrations order by version"),
        "prio_index|1|the tables of the index\nprio_index|2|retained index identities and evidence\nprio_index|3|publish and import retained evidence
prio_index|4|durable reconciliation requests\nprio_index|5|scoped projection publication\nprio_index|6|operator policy and durable worker queues\nprio_index|7|bounded staged reconciliation\nprio_index|8|retained projection and payload maintenance\nprio_index|9|revision-bound entities and references\nprio_index|10|durable catalogue observation publishers\nprio_index|11|operator-pinned local Git sources"
    );
    // A new session finds them made.
    let mut again = fixture.run(json!([]), json!([]), &fixture.grants("."));
    assert_eq!(again.ok("index.records", json!([])), json!([]));
    assert_eq!(fixture.sql("select count(*) from prio_migrations"), "11");
    // An index that a newer host set up may hold what this one does not
    // know.
    fixture.sql(
        "insert into prio_migrations (set_name, version, name, checksum) values ('prio_index', 12, 'later', 'x')",
    );
    let mut scoped = fixture.run(
        json!([]),
        json!([]),
        &["index.query:test.notes/notes".to_string()],
    );
    let error = scoped.error(
        "index.query",
        json!([{"scope":"test.notes/notes","mode":"structured"}]),
    );
    assert_eq!(error.kind, "index.unavailable");
    assert!(error.message.contains("newer host"), "{}", error.message);
    let mut newer = fixture.run(json!([]), json!([]), &fixture.grants("."));
    let error = newer.error("index.sources", json!([]));
    assert_eq!(error.kind, "index.unavailable");
    assert!(error.message.contains("newer host"), "{}", error.message);
    // A server that is not there.
    let mut nowhere = fixture.run(json!([]), json!([]), &fixture.grants("."));
    nowhere.index = Index::new(ConnectionConfig::new(format!("{}-nowhere", fixture.url)));
    let error = nowhere.error("index.sources", json!([]));
    assert_eq!(error.kind, "index.unavailable", "{error}");
}

#[test]
fn content_cannot_make_a_scan_fail() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_content");
    let tree = fixture.dir.join("tree");
    // Words that are all different, hyphenated into parts that are all
    // different too: of the texts tried, one of those that cost PostgreSQL's
    // search the most for their size, close to three times their bytes,
    // and one whose cost does not level off however long it is. A text of
    // them as long as the search covers whole must fit, and so must a
    // mebibyte of them, of which the search covers the beginning.
    //
    // Between a first and a last word, as many of them as fit in `bytes`.
    let text = |bytes: usize| {
        let (first, last) = ("firstword ", " lastword");
        let mut text = first.to_string();
        let mut n = 0u64;
        while text.len() < bytes - last.len() {
            text.push_str(&format!("w{n:x}-q{:x}-z{:x} ", n * 7 + 1, n * 13 + 3));
            n += 1;
        }
        text.truncate(bytes - last.len());
        text.push_str(last);
        assert_eq!(text.len(), bytes);
        text
    };
    let words = text(1 << 20);
    write(&tree, "words.txt", &words);
    write(
        &tree,
        "edge.txt",
        text(prio_host::index::schema::SEARCHED_BYTES),
    );
    // A zero character in the values a structured document holds.
    write(&tree, "zero.json", "{\"key\": \"a\\u0000b\"}");
    // A document with errors, and one nested too deeply.
    write(
        &tree,
        "broken.prio",
        "# T\n\nprio: 0.1\nnamespace: a.b\n\n## record r\nfree prose\n",
    );
    write(
        &tree,
        "deep.json",
        format!("{}{}", "[".repeat(10_000), "]".repeat(10_000)),
    );
    let mut run = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"extract": ["text", "structured", "prio"], "max_file_bytes": 2_000_000})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(counts(&scan), [5, 5, 0, 0, 0, 0, 0]);
    // A text the search covers whole is found by its last word; of a longer
    // one, the beginning is searched. All of either is stored.
    assert_eq!(
        paths(&run.ok("index.search", json!(["lastword"]))),
        ["edge.txt"]
    );
    let mut found = paths(&run.ok("index.search", json!(["firstword"])));
    found.sort();
    assert_eq!(found, ["edge.txt", "words.txt"]);
    assert_eq!(
        run.ok("index.read", json!(["tree", "words.txt"]))["text"]
            .as_str()
            .unwrap()
            .len(),
        words.len()
    );
    let mut extractors = |path: &str| {
        run.ok("index.read", json!(["tree", path]))["extraction"]["extractors"].clone()
    };
    let zero = extractors("zero.json");
    assert_eq!(zero["structured"]["status"], "failed");
    assert!(
        zero["structured"]["note"]
            .as_str()
            .unwrap()
            .contains("U+0000")
    );
    assert_eq!(extractors("broken.prio")["prio"]["status"], "failed");
    assert_eq!(extractors("deep.json")["structured"]["status"], "failed");
}

#[test]
fn unsupported_prio_formats_are_text_without_checked_structure() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_prio_formats");
    let tree = fixture.dir.join("tree");
    let native = include_str!("../../../tests/fixtures/pnbs/valid/inert-source.prio.fixture");
    let legacy = "# Indexed knowledge\n\nprio: 0.1\nnamespace: test.indexed\n\
                  \n## record note.one\ntitle: First\n\
                  \n## subagent worker\nversion: 0.1.0\npurpose: Apply a record\n\
                  entry: main\ncapabilities: [index.write]\n\
                  \n## script main\n```lua\nfunction main()\n  return index.apply()\nend\n```\n";
    let future = legacy.replace("prio: 0.1", "prio: 9.9.9");
    let current = legacy.replace("prio: 0.1", "prio: 0.0.3");
    let pnbs_version = legacy.replace("prio: 0.1", "prio: 0.0.2");
    let mixed = format!("@document \"Native envelope\"\n{legacy}@end document\n");
    let unsupported = [
        ("native.prio", native),
        ("future.prio", future.as_str()),
        ("reserved.prio", pnbs_version.as_str()),
        ("mixed.prio", mixed.as_str()),
    ];
    write(&tree, "legacy.prio", legacy);
    write(&tree, "current.prio", &current);
    for (path, text) in unsupported {
        write(&tree, path, text);
    }
    let mut run = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"extract": ["text", "prio"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    let scan = run.ok("index.scan", json!(["tree"]));
    assert_eq!(counts(&scan), [6, 6, 0, 0, 0, 0, 0]);
    for (path, text) in unsupported {
        let stored = run.ok("index.read", json!(["tree", path]));
        assert_eq!(stored["text"], text);
        assert_eq!(stored["extraction"]["status"], "read");
        assert_eq!(stored["extraction"]["extractors"]["text"]["status"], "ok");
        let prio = &stored["extraction"]["extractors"]["prio"];
        assert_eq!(prio["status"], "failed");
        let note = prio["note"].as_str().unwrap();
        assert!(!note.is_empty(), "{path}: {prio}");
        if matches!(path, "future.prio" | "reserved.prio") {
            assert!(note.contains("P0020"), "{note}");
        }
        assert_eq!(run.ok("index.extracts", json!([{"path": path}])), json!([]));
    }
    let records = run.ok("index.extracts", json!([{"kind": "prio.record"}]));
    assert_eq!(paths(&records), ["current.prio", "legacy.prio"]);
    assert_eq!(records[0]["name"], "note.one");
    assert_eq!(
        paths(&run.ok("index.extracts", json!([{"kind": "prio.script"}]))),
        ["current.prio", "legacy.prio"]
    );
    let documents = run.ok("index.extracts", json!([{"kind": "prio.document"}]));
    assert_eq!(paths(&documents), ["current.prio", "legacy.prio"]);
    assert_eq!(documents[0]["data"]["language"], "0.0.3");
    assert_eq!(documents[1]["data"]["language"], "0.1");

    // An older extractor stored these bytes without understanding the header.
    let old_outcome = "update prio_index.extracts x set version = 2, status = 'failed', \
                       note = 'P0020: unsupported language version', elements = '[]' \
                       from prio_index.documents d where x.document = d.id \
                       and d.path = 'current.prio' and x.extractor = 'prio'";
    let filter = json!([{"path": "current.prio", "kind": "prio.document"}]);
    let expected = json!([documents[0]]);
    fixture.sql(old_outcome);
    assert_eq!(run.ok("index.extracts", filter.clone()), json!([]));
    run.ok("index.scan", json!(["tree"]));
    assert_eq!(run.ok("index.extracts", filter.clone()), expected);

    fixture.sql(old_outcome);
    set_mode(&tree, 0o000);
    let rebuilt = run.call("index.rebuild", json!([]));
    set_mode(&tree, 0o755);
    assert_eq!(rebuilt.unwrap(), json!({"documents": 1, "rebuilt": 1}));
    assert_eq!(run.ok("index.extracts", filter), expected);
    assert_eq!(run.ok("index.records", json!([])), json!([]));
}

#[test]
fn retained_queries_bind_pages_and_evidence_to_the_authorized_source() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_scoped_queries");
    let root = fixture.dir.join("tree");
    write(&root, "a.txt", "first revision");
    write(&root, "b.txt", "second document");
    let mut writer = fixture.run(
        json!([
            declaration("notes", "tree", json!({})),
            declaration("hidden", "tree", json!({}))
        ]),
        json!([]),
        &fixture.grants("tree"),
    );
    writer.ok("index.scan", json!(["notes"]));
    writer.ok("index.scan", json!(["hidden"]));
    let scope = "test.notes/notes";
    let mut reader = fixture.run(
        json!([]),
        json!([]),
        &[
            format!("index.query:{scope}"),
            format!("index.history:{scope}"),
        ],
    );
    let spec = json!({"scope":scope,"mode":"structured"});
    let first = reader.ok("index.query", json!([spec, {"limit":1}]));
    assert_eq!(first["items"][0]["locator"], "a.txt");
    let reference = first["items"][0]["ref"].clone();
    let cursor = first["next"].as_str().expect("another page");
    assert_eq!(
        reader.error("index.search", json!(["first"])).kind,
        "capability.denied"
    );
    assert_eq!(
        reader
            .error(
                "index.query",
                json!([{"scope":"test.notes/hidden","mode":"structured"}])
            )
            .kind,
        "capability.denied"
    );
    let hidden = fixture.sql("select id from prio_index.resource where source_id = (select id from prio_index.source where binding = 'hidden') order by id limit 1");
    let forged = json!({"index_id":reference["index_id"],"resource_id":hidden.trim()});
    assert!(
        reader
            .ok("index.get", json!([forged, {"scope":scope,"payload":true}]))
            .is_null()
    );

    write(&root, "a.txt", "replacement text");
    writer.ok("index.scan", json!(["hidden"]));
    let second = reader.ok("index.query", json!([spec,{"limit":1,"cursor":cursor}]));
    assert_eq!(second["items"][0]["locator"], "b.txt");
    assert!(second["next"].is_null());
    writer.ok("index.scan", json!(["notes"]));
    assert_eq!(
        reader
            .error("index.query", json!([spec,{"limit":1,"cursor":cursor}]))
            .kind,
        "index.stale_cursor"
    );

    let evidence = json!({"scope":scope,"index_id":reference["index_id"],"resource_id":reference["resource_id"]});
    let history = reader.ok("index.history", json!([evidence,{"limit":1}]));
    assert_eq!(history["items"][0]["revision"], 2);
    let history = reader.ok(
        "index.history",
        json!([evidence,{"cursor":history["next"]}]),
    );
    assert_eq!(history["items"][0]["revision"], 1);
    let acquisition = reader.ok("index.provenance", json!([evidence,{"limit":1}]));
    assert_eq!(acquisition["items"][0]["revision"], 2);
    let acquisition = reader.ok(
        "index.provenance",
        json!([evidence,{"cursor":acquisition["next"]}]),
    );
    assert_eq!(acquisition["items"][0]["revision"], 1);

    std::fs::rename(&root, fixture.dir.join("offline")).unwrap();
    assert_eq!(
        writer.error("index.scan", json!(["notes"])).kind,
        "index.scan_failed"
    );
    let old = reader.ok(
        "index.get",
        json!([reference,{"scope":scope,"revision":1,"payload":true}]),
    );
    assert_eq!(old["payload"], "first revision");
    assert_eq!(old["stale"], true);

    reader.authority.granted = Capabilities::parse(&[format!("index.query:{scope}")]);
    assert_eq!(
        reader.error("index.history", json!([evidence])).kind,
        "capability.denied"
    );
    assert_eq!(
        reader
            .error(
                "index.get",
                json!([reference,{"scope":scope,"revision":1,"payload":true}])
            )
            .kind,
        "capability.denied"
    );
}

#[test]
fn scoped_relationship_pages_follow_only_verified_endpoints_in_the_same_source() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_scoped_graph");
    let root = fixture.dir.join("tree");
    write(
        &root,
        "a.md",
        "[b](sub/b.md)\n\n[missing](missing.md)\n\n[external](https://example.test/a)\n",
    );
    write(&root, "sub/b.md", "[a](../a.md)\n");
    let mut writer = fixture.run(
        json!([declaration(
            "notes",
            "tree",
            json!({"extract":["markdown"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    writer.ok("index.scan", json!(["notes"]));
    let scope = "test.notes/notes";
    let mut reader = fixture.run(json!([]), json!([]), &[format!("index.query:{scope}")]);
    let a = reader.ok(
        "index.query",
        json!([{"scope":scope,"mode":"exact","locator":"a.md"}]),
    );
    let reference = &a["items"][0]["ref"];
    let outgoing = json!({"scope":scope,"mode":"incident","direction":"outgoing"});
    let incident = reader.ok("index.related", json!([reference, outgoing]));
    let statuses: std::collections::BTreeSet<_> = incident["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| edge["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        std::collections::BTreeSet::from(["resolved", "unresolved", "external"])
    );
    let incoming = reader.ok(
        "index.related",
        json!([reference,{"scope":scope,"direction":"incoming"}]),
    );
    assert_eq!(incoming["items"].as_array().unwrap().len(), 1);
    assert_eq!(incoming["items"][0]["to"], *reference);
    let spec = json!({"scope":scope,"mode":"traverse","direction":"outgoing","depth":8});
    let first = reader.ok("index.related", json!([reference,spec,{"limit":1}]));
    assert_eq!(first["items"][0]["from"], *reference);
    let second = reader.ok(
        "index.related",
        json!([reference,spec,{"cursor":first["next"]}]),
    );
    assert_eq!(second["items"][0]["to"], *reference);
    assert!(second["next"].is_null());

    fixture.sql("delete from prio_index.active_extraction where resource_id = (select resource_id from prio_index.resource_current where locator = 'a.md')");
    std::fs::rename(&root, fixture.dir.join("offline")).unwrap();
    let rebuilt = writer.ok(
        "index.rebuild",
        json!([{"source":"notes","path":"a.md","extractor":"markdown"}]),
    );
    assert_eq!(rebuilt, json!({"documents":1,"rebuilt":0}));
    assert_eq!(
        reader
            .error(
                "index.related",
                json!([reference,spec,{"cursor":first["next"]}])
            )
            .kind,
        "index.stale_cursor"
    );
    let clean = reader.ok("index.related", json!([reference, spec]));
    assert_eq!(clean["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        fixture.sql("select count(*) from prio_index.acquisition"),
        "2"
    );
    std::fs::rename(fixture.dir.join("offline"), &root).unwrap();

    std::fs::remove_file(root.join("sub/b.md")).unwrap();
    writer.ok("index.scan", json!(["notes"]));
    let next = reader.ok("index.related", json!([reference, outgoing]));
    assert!(
        next["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|edge| edge["to"].is_null())
    );
}

#[test]
fn a_committed_reconciliation_request_replays_and_an_abandoned_claim_is_recovered() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_reconciliation_requests");
    let root = fixture.dir.join("tree");
    write(&root, "data.txt", "first");
    let declarations = json!([declaration("notes", "tree", json!({}))]);
    let mut writer = fixture.run(declarations.clone(), json!([]), &fixture.grants("tree"));
    let original = writer.ok("index.reconcile", json!(["notes", "one"]));
    assert_eq!(original["request"], "one");
    assert_eq!(original["added"], 1);
    // A caller can retry an uncertain acknowledgement on another session.
    std::fs::rename(&root, fixture.dir.join("offline")).unwrap();
    let mut retry = fixture.run(declarations.clone(), json!([]), &fixture.grants("tree"));
    assert_eq!(
        retry.ok("index.reconcile", json!(["notes", "one"])),
        original
    );
    assert_eq!(fixture.sql("select count(*) from prio_index.scans"), "1");
    assert_eq!(
        fixture.sql("select count(*) from prio_index.acquisition"),
        "1"
    );
    let mut conflicting = fixture.run(
        json!([declaration(
            "notes",
            "tree",
            json!({"extract":["text","markdown"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    assert_eq!(
        conflicting
            .error("index.reconcile", json!(["notes", "one"]))
            .kind,
        "index.request_conflict"
    );

    std::fs::rename(fixture.dir.join("offline"), &root).unwrap();
    write(&root, "data.txt", "after restart");
    fixture.sql("with attempt as (
        insert into prio_index.scans (source, run_id, status, configuration)
        select source, 'old-process', 'running', configuration from prio_index.scans order by id limit 1
        returning source, id, configuration
    ) insert into prio_index.reconciliation_request (source, request_key, configuration, state, attempts, attempt)
      select source, 'resume', configuration, 'claimed', 1, id from attempt");
    let resumed = retry.ok("index.reconcile", json!(["notes", "resume"]));
    assert_eq!(resumed["changed"], 1);
    assert_eq!(fixture.sql("select state || ':' || attempts from prio_index.reconciliation_request where request_key = 'resume'"), "complete:2");
    assert_eq!(
        fixture.sql("select status from prio_index.scans where run_id = 'old-process'"),
        "failed"
    );
    assert_eq!(
        fixture.sql("select count(*) from prio_index.acquisition"),
        "2"
    );
}

#[test]
fn scoped_full_text_search_paginates_ties_without_hidden_matches() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_scoped_search");
    for path in ["b.txt", "a.txt", "c.txt"] {
        write(&fixture.dir.join("tree"), path, "a lantern in a garden");
    }
    write(
        &fixture.dir.join("hidden"),
        "first.txt",
        "lantern lantern lantern lantern",
    );
    let grants = [fixture.grants("tree"), fixture.grants("hidden")].concat();
    let mut writer = fixture.run(
        json!([
            declaration("notes", "tree", json!({})),
            declaration("hidden", "hidden", json!({})),
        ]),
        json!([]),
        &grants,
    );
    writer.ok("index.scan", json!(["notes"]));
    writer.ok("index.scan", json!(["hidden"]));
    let mut reader = fixture.run(
        json!([]),
        json!([]),
        &["index.query:test.notes/notes".to_string()],
    );
    let spec = json!({"scope":"test.notes/notes","mode":"full-text","text":"lantern"});
    let first = reader.ok("index.query", json!([spec,{"limit":1}]));
    assert_eq!(first["items"][0]["locator"], "a.txt");
    assert_eq!(first["ranking_profile"], "simple-websearch-prefix-1");
    let second = reader.ok("index.query", json!([spec,{"cursor":first["next"]}]));
    let matches: Vec<_> = second["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["locator"].as_str().unwrap())
        .collect();
    assert_eq!(matches, ["b.txt", "c.txt"]);
    assert!(second["next"].is_null());
    let mut scoped_without_text = fixture.run(
        json!([declaration(
            "notes",
            "tree",
            json!({"extract":["markdown"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    scoped_without_text.ok("index.scan", json!(["notes"]));
    let no_matches = reader.ok("index.query", json!([spec]));
    assert_eq!(no_matches["items"], json!([]));
}

#[test]
#[ignore = "reports measurements on a synthetic corpus; run explicitly"]
fn measure_retained_index_scan_and_query_costs() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_measured_corpus");
    let root = fixture.dir.join("tree");
    let size = 2_000;
    let mut corpus_bytes = 0;
    for id in 0..size {
        let path = format!("section-{}/document-{id}.txt", id % 20);
        let body = format!(
            "reference item {id}: {}\n",
            "catalogue evidence ".repeat(12)
        );
        corpus_bytes += body.len();
        write(&root, &path, body);
    }
    let mut writer = fixture.run(
        json!([declaration("notes", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    let elapsed_scan = |writer: &mut Run, request: &str| {
        let start = Instant::now();
        let result = writer.ok("index.reconcile", json!(["notes", request]));
        (start.elapsed(), result)
    };
    let (fresh, first) = elapsed_scan(&mut writer, "first");
    let (repeat, second) = elapsed_scan(&mut writer, "repeat");
    write(
        &root,
        "section-0/document-0.txt",
        "updated catalogue evidence\n",
    );
    let (edit, third) = elapsed_scan(&mut writer, "changed");
    assert_eq!(first["added"], size);
    assert_eq!(second["unchanged"], size);
    assert_eq!(third["changed"], 1);
    let scope = "test.notes/notes";
    let mut reader = fixture.run(json!([]), json!([]), &[format!("index.query:{scope}")]);
    let exact = json!({"scope":scope,"mode":"exact","locator":"section-0/document-0.txt"});
    let search = json!({"scope":scope,"mode":"full-text","text":"catalogue evidence"});
    let _ = reader.ok("index.query", json!([exact]));
    let latency = |reader: &mut Run, spec: Json| {
        let mut results: Vec<_> = (0..30)
            .map(|_| {
                let start = Instant::now();
                let page = reader.ok("index.query", json!([spec]));
                assert!(!page["items"].as_array().unwrap().is_empty());
                start.elapsed().as_micros()
            })
            .collect();
        results.sort_unstable();
        (results[14], results[28])
    };
    let exact = latency(&mut reader, exact);
    let search = latency(&mut reader, search);
    let bytes = fixture.sql("select sum(pg_total_relation_size(c.oid)) from pg_class c join pg_namespace n on c.relnamespace = n.oid where n.nspname = 'prio_index' and c.relkind = 'r'");
    eprintln!(
        "{size} files / {corpus_bytes} input bytes, one worker; cold/repeated/one-edit reconciliation {} / {} / {} ms; exact p50/p95 {} / {} µs; full-text p50/p95 {} / {} µs; {bytes} PostgreSQL bytes",
        fresh.as_millis(),
        repeat.as_millis(),
        edit.as_millis(),
        exact.0,
        exact.1,
        search.0,
        search.1
    );
}

#[test]
fn a_database_restore_preserves_retained_identity_and_rotating_the_epoch_rejects_old_cursors() {
    let Some(pg) = support::server() else { return };
    let original = Fixture::new(pg, "index_backup_original");
    let tree = original.dir.join("tree");
    write(&tree, "one.txt", "stored one");
    write(&tree, "two.txt", "stored two");
    let mut writer = original.run(
        json!([declaration("notes", "tree", json!({}))]),
        json!([]),
        &original.grants("tree"),
    );
    writer.ok("index.reconcile", json!(["notes", "backup-fixture"]));
    let scope = "test.notes/notes";
    let capabilities = [
        format!("index.query:{scope}"),
        format!("index.history:{scope}"),
    ];
    let spec = json!({"scope":scope,"mode":"structured"});
    let mut reader = original.run(json!([]), json!([]), &capabilities);
    let before = reader.ok("index.query", json!([spec,{"limit":1}]));
    assert!(before["next"].is_string());

    let restored = Fixture::new(pg, "index_backup_restored");
    let dump = restored.dir.join("index.dump");
    let postgres_tool = |program: &str| {
        let mut command = std::process::Command::new(program);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PG") {
                command.env_remove(name);
            }
        }
        command
    };
    let result = postgres_tool("pg_dump")
        .args(["--format=custom", "--dbname", &original.url, "--file"])
        .arg(&dump)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = postgres_tool("pg_restore")
        .args(["--exit-on-error", "--dbname", &restored.url])
        .arg(&dump)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    restored.sql("update prio_index.instance set serving_epoch = gen_random_uuid()");
    std::fs::rename(&tree, original.dir.join("offline")).unwrap();

    let mut reader = restored.run_of(
        &original.document,
        "test.notes",
        json!([]),
        json!([]),
        &capabilities,
    );
    assert_eq!(
        reader
            .error("index.query", json!([spec,{"cursor":before["next"]}]))
            .kind,
        "index.stale_cursor"
    );
    let after = reader.ok("index.query", json!([spec,{"limit":1}]));
    assert_eq!(after["items"], before["items"]);
    let reference = &after["items"][0]["ref"];
    let retained = reader.ok(
        "index.get",
        json!([reference,{"scope":scope,"revision":1,"payload":true}]),
    );
    assert_eq!(retained["payload"], "stored one");
    assert_eq!(
        restored.sql("select state from prio_index.reconciliation_request"),
        "complete"
    );
}

#[test]
#[ignore = "indexes a public Git revision; run explicitly in a worktree with origin/main"]
fn self_index_retains_public_source_after_the_snapshot_goes_offline() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_public_self_index");
    let tree = fixture.dir.join("tree");
    std::fs::create_dir(&tree).unwrap();
    let archive = fixture.dir.join("public-source.tar");
    let result = std::process::Command::new("git")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["archive", "--format=tar", "--output"])
        .arg(&archive)
        .arg("origin/main")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = std::process::Command::new("tar")
        .args(["-xf"])
        .arg(&archive)
        .arg("-C")
        .arg(&tree)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let selection = json!({
        "include":["**/*.md","**/*.prio","**/*.rs","**/*.toml"],
        "extract":["text","markdown","prio","rust","structured"],
    });
    let mut writer = fixture.run(
        json!([declaration("notes", "tree", selection)]),
        json!([]),
        &fixture.grants("tree"),
    );
    let started = Instant::now();
    let result = writer.ok("index.reconcile", json!(["notes", "public-main"]));
    assert_eq!(result["complete"], true);
    assert!(result["seen"].as_i64().unwrap() >= 100);
    let scope = "test.notes/notes";
    let paths = [
        "README.md",
        "examples/greeting.prio",
        "crates/prio-lang/src/lib.rs",
        "Cargo.toml",
    ];
    let content = paths.map(|path| std::fs::read_to_string(tree.join(path)).unwrap());
    std::fs::rename(&tree, fixture.dir.join("offline")).unwrap();
    let mut reader = fixture.run(
        json!([]),
        json!([]),
        &[
            format!("index.query:{scope}"),
            format!("index.history:{scope}"),
        ],
    );
    for (path, expected) in paths.into_iter().zip(content) {
        let page = reader.ok(
            "index.query",
            json!([{"scope":scope,"mode":"exact","kind":"document","locator":path}]),
        );
        let reference = &page["items"][0]["ref"];
        let retained = reader.ok(
            "index.get",
            json!([reference,{"scope":scope,"revision":1,"payload":true}]),
        );
        assert_eq!(retained["payload"], expected);
        let evidence = reader.ok("index.provenance", json!([{"scope":scope,"index_id":reference["index_id"],"resource_id":reference["resource_id"]}]));
        assert_eq!(evidence["items"][0]["origin"], "connector");
        assert_eq!(evidence["items"][0]["locator"], path);
    }
    eprintln!(
        "{} selected public Prio files, scan and offline sample readback {} ms",
        result["seen"],
        started.elapsed().as_millis()
    );
}

#[test]
#[ignore = "qualifies independent sources and measures PostgreSQL backup and recovery at a stated synthetic scale"]
fn qualify_shared_reconciliation_and_recovery() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_shared_qualified");
    let sources = ["north", "east", "south", "west"];
    let per_source = 1_000;
    for name in sources {
        let root = fixture.dir.join(name);
        for number in 0..per_source {
            let path = format!("section-{}/document-{number}.txt", number % 20);
            let text = format!(
                "{name} item {number}: {}\n",
                "catalogue evidence ".repeat(12)
            );
            write(&root, &path, text);
        }
    }
    // Bootstrap before measuring convergence of four independent sources.
    let mut setup = fixture.run(json!([]), json!([]), &fixture.grants("."));
    assert_eq!(setup.ok("index.sources", json!([])), json!([]));
    let acquire = |retry: bool| {
        let gate = Barrier::new(sources.len());
        let started = Instant::now();
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for name in sources {
                let fixture = &fixture;
                let gate = &gate;
                workers.push(scope.spawn(move || {
                    let mut writer = fixture.run(
                        json!([declaration(name, name, json!({}))]),
                        json!([]),
                        &fixture.grants(name),
                    );
                    gate.wait();
                    let request = if retry { "again" } else { "first" };
                    let result = writer.ok("index.reconcile", json!([name, request]));
                    assert_eq!(result["status"], "complete");
                    assert_eq!(
                        result[if retry { "unchanged" } else { "added" }],
                        per_source
                    );
                    result
                }));
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        started.elapsed()
    };
    let first = acquire(false);
    let repeat = acquire(true);
    let scope = "test.notes/east";
    let spec = json!({"scope":scope,"mode":"full-text","text":"catalogue evidence"});
    let grants = [
        format!("index.query:{scope}"),
        format!("index.history:{scope}"),
    ];
    let mut reader = fixture.run(json!([]), json!([]), &grants);
    let proof = reader.ok("index.query", json!([spec,{"limit":1}]));
    let reference = &proof["items"][0]["ref"];
    let original = reader.ok(
        "index.get",
        json!([reference,{"scope":scope,"revision":1,"payload":true}]),
    );

    let restored = Fixture::new(pg, "index_shared_qualified_restored");
    let archive = restored.dir.join("index.dump");
    let pg_tool = |program: &str| {
        let mut command = std::process::Command::new(program);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PG") {
                command.env_remove(name);
            }
        }
        command
    };
    let started = Instant::now();
    let dump = pg_tool("pg_dump")
        .args(["--format=custom", "--dbname", &fixture.url, "--file"])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        dump.status.success(),
        "{}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let backup = started.elapsed();
    let started = Instant::now();
    let load = pg_tool("pg_restore")
        .args(["--exit-on-error", "--dbname", &restored.url])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        load.status.success(),
        "{}",
        String::from_utf8_lossy(&load.stderr)
    );
    restored.sql("update prio_index.instance set serving_epoch=gen_random_uuid()");
    let mut recovered = restored.run_of(
        &fixture.document,
        "test.notes",
        json!([]),
        json!([]),
        &grants,
    );
    let result = recovered.ok(
        "index.get",
        json!([reference,{"scope":scope,"revision":1,"payload":true}]),
    );
    assert_eq!(result, original);
    assert_ne!(
        recovered.ok("index.query", json!([spec,{"limit":1}]))["next"],
        proof["next"]
    );
    assert_eq!(
        restored.sql("select count(*) from prio_index.documents"),
        (sources.len() * per_source).to_string()
    );
    eprintln!(
        "PostgreSQL 17, {} parallel workers / {} files: cold {} ms, unchanged {} ms, dump {} ms / {} bytes, restore and verified readback {} ms",
        sources.len(),
        sources.len() * per_source,
        first.as_millis(),
        repeat.as_millis(),
        backup.as_millis(),
        std::fs::metadata(archive).unwrap().len(),
        started.elapsed().as_millis()
    );
}
