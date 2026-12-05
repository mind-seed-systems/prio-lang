mod common;
#[path = "../../prio-host/tests/support/mod.rs"]
mod postgres_server;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, atomic::AtomicBool};

use prio_host::ConnectionConfig;
use prio_host::modules::core::sha256_hex;
use prio_host::modules::db::{self, Session};
use serde_json::{Value as Json, json};

use common::git;

const SCOPE: &str = "example.localgit/knowledge";

struct Fixture {
    home: PathBuf,
    checkout: PathBuf,
    config: PathBuf,
    definition: PathBuf,
    reader: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = common::scratch("index-local-git");
        Self {
            checkout: home.join("checkout"),
            config: home.join("host.toml"),
            definition: home.join("worker.prio"),
            reader: home.join("reader.prio"),
            home,
        }
    }

    fn git(&self, arguments: &[&str]) -> String {
        git(&self.checkout, arguments)
    }

    fn commit(&self, message: &str) -> String {
        self.git(&[
            "-c",
            "user.name=Fictional Operator",
            "-c",
            "user.email=operator@example.invalid",
            "commit",
            "-m",
            message,
        ]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn configure(&self, url: &str, commit: &str, paths: &[&str]) -> String {
        fs::write(
            &self.config,
            format!(
                "[connections.store]\nurl = {url:?}\n[index]\nconnection = \"store\"\n{}\n\
                 [git.content.publication]\ncheckout = \"fixture\"\ncommit = {commit:?}\npaths = {paths:?}\n",
                common::git_host_config(&self.checkout),
            ),
        )
        .unwrap();
        let fingerprint = Command::new(env!("CARGO_BIN_EXE_prio"))
            .arg("index-worker")
            .arg("--config")
            .arg(&self.config)
            .args(["--git-content-binding-sha256", "publication"])
            .output()
            .unwrap();
        assert!(fingerprint.status.success(), "{fingerprint:?}");
        let pin = String::from_utf8(fingerprint.stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(pin.len(), 64);
        pin
    }

    fn define(&self, pin: &str) -> String {
        let text = format!(
            "# Local Git worker\nprio: 0.0.3\nnamespace: example.localgit\n\n\
             ## index knowledge\nsource: local-git\nbinding: publication\n\
             binding-sha256: {pin:?}\nextract: [text]\n"
        );
        fs::write(&self.definition, &text).unwrap();
        sha256_hex(text.as_bytes())
    }

    fn worker(&self, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_prio"))
            .arg("index-worker")
            .arg(&self.definition)
            .arg("--config")
            .arg(&self.config)
            .args(["--worker", "synthetic-worker", "--source", "knowledge"])
            .args(extra)
            .output()
            .unwrap()
    }

    fn acquire(&self) -> Output {
        let hint = self.worker(&["--hint"]);
        assert!(hint.status.success(), "{hint:?}");
        self.worker(&[])
    }

    fn read(&self, scope: &str) -> Json {
        let report = self.home.join("reader.json");
        if report.exists() {
            fs::remove_file(&report).unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_prio"))
            .arg("run")
            .arg(&self.reader)
            .arg("--config")
            .arg(&self.config)
            .arg("--out-dir")
            .arg(self.home.join("build"))
            .arg("--report")
            .arg(&report)
            .arg("--input")
            .arg(json!(scope).to_string())
            .args([
                "--grant",
                "index.query:example.localgit/knowledge",
                "--grant",
                "index.history:example.localgit/knowledge",
                "--grant",
                "index.query:example.localgit/other",
            ])
            .output()
            .unwrap();
        let result: Json = serde_json::from_slice(
            &fs::read(report).unwrap_or_else(|_| panic!("missing reader report: {output:?}")),
        )
        .unwrap();
        assert_eq!(output.status.success(), result["status"] == "completed");
        result
    }
}

fn rejected(output: &Output, kind: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(kind),
        "{output:?}"
    );
}

#[test]
fn a_pinned_local_git_worker_publishes_scoped_history_and_keeps_the_prior_view_on_failure() {
    let Some(pg) = postgres_server::server() else {
        return;
    };
    let fixture = Fixture::new();
    fs::create_dir(&fixture.checkout).unwrap();
    fixture.git(&["init", "--initial-branch=main", "--template="]);
    fs::create_dir(fixture.checkout.join("hidden")).unwrap();
    fs::create_dir(fixture.checkout.join("visible")).unwrap();
    let hidden = fixture.checkout.join("hidden/material.txt");
    fs::write(&hidden, "first synthetic note\n").unwrap();
    fs::write(
        fixture.checkout.join("visible/context.txt"),
        "synthetic context\n",
    )
    .unwrap();
    fixture.git(&["add", "--", "hidden", "visible"]);
    let first = fixture.commit("Add synthetic material");
    fs::write(&hidden, "second synthetic note\n").unwrap();
    fixture.git(&["add", "--", "hidden/material.txt"]);
    let second = fixture.commit("Update synthetic material");
    fixture.git(&["rm", "--", "hidden/material.txt"]);
    let missing = fixture.commit("Remove the synthetic note");
    fixture.git(&["checkout", "--detach", &second]);
    fixture.git(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "visible",
    ]);
    assert!(!hidden.exists());

    let connection = ConnectionConfig::new(pg.database("cli_index_local_git"));
    let paths = ["hidden/material.txt", "visible/context.txt"];
    let pin = fixture.configure(&connection.url, &first, &paths);
    let digest = fixture.define(&pin);
    let reader = concat!(
        "# Read retained evidence\nprio: 0.0.3\nnamespace: example.consumer\n\n",
        "## subagent read_evidence\nversion: 0.1.0\npurpose: Read authorized evidence\n",
        "entry: main\ncapabilities:\n- index.query:example.localgit/knowledge\n",
        "- index.history:example.localgit/knowledge\n- index.query:example.localgit/other\n",
        "\n## script main\n\x60\x60\x60lua\nfunction main(scope)\n",
        "  local item = index.query({scope = scope, mode = \"exact\", locator = \"hidden/material.txt\", stale = true}).items[1]\n",
        "  local ref = {index_id = item.ref.index_id, resource_id = item.ref.resource_id, scope = scope}\n",
        "  return {current = index.get(item.ref, {scope = scope, payload = true}), ",
        "history = index.history(ref), provenance = index.provenance(ref)}\n",
        "end\n\x60\x60\x60\n"
    );
    fs::write(&fixture.reader, reader).unwrap();

    let mut setup = Session::open(&connection).unwrap();
    prio_host::index::store::migrate(&mut setup, &Arc::new(AtomicBool::new(false))).unwrap();
    let mut sql = db::open_client(&connection).unwrap();
    sql.execute(
        "update prio_index.policy_mode set require_scoped = true",
        &[],
    )
    .unwrap();
    let worker_path = fixture.definition.to_str().unwrap();
    let reader_path = fixture.reader.to_str().unwrap();
    let initial_grants = vec!["git.read:fixture"];
    sql.execute(
        "insert into prio_index.worker_grant
         (principal,database_role,role_oid,namespace,binding,owner_document,document_sha256,
             acquisition_capabilities,max_items,max_bytes,max_seconds,interval_seconds)
         select 'synthetic-worker',session_user,oid,'example.localgit','knowledge',$1,$2,$3,30,1048576,10,1
         from pg_roles where rolname=session_user",
        &[&worker_path, &digest, &initial_grants],
    )
    .unwrap();
    sql.execute(
        "insert into prio_index.reader_grant
         (database_role,role_oid,namespace,binding,owner_document,document_sha256,read_history)
         select session_user,oid,'example.localgit','knowledge',$1,$2,true
         from pg_roles where rolname=session_user",
        &[&reader_path, &sha256_hex(reader.as_bytes())],
    )
    .unwrap();

    rejected(&fixture.acquire(), "index.policy_denied");
    sql.execute(
        "update prio_index.worker_grant set acquisition_capabilities = array['git.content:publication'], role_oid = 0",
        &[],
    )
    .unwrap();
    rejected(&fixture.worker(&[]), "index.policy_denied");
    sql.execute(
        "update prio_index.worker_grant set role_oid = (select oid from pg_roles where rolname=session_user)",
        &[],
    )
    .unwrap();
    fixture.configure(&connection.url, &second, &paths);
    rejected(&fixture.acquire(), "index.policy_denied");
    let empty: i64 = sql
        .query_one("select count(*) from prio_index.documents", &[])
        .unwrap()
        .get(0);
    assert_eq!(empty, 0);

    fixture.configure(&connection.url, &first, &paths);
    let published = fixture.acquire();
    assert!(published.status.success(), "{published:?}");
    let outcome: Json = serde_json::from_slice(&published.stdout).unwrap();
    assert_eq!(outcome["complete"], true);
    assert_eq!(outcome["seen"], 2);
    let denied = fixture.read("example.localgit/other");
    assert_eq!(
        denied["detail"]["error"]["kind"], "index.policy_denied",
        "{denied}"
    );
    let first_view = fixture.read(SCOPE);
    let first_view = &first_view["detail"]["values"][0];
    assert_eq!(
        first_view["current"]["payload"], "first synthetic note\n",
        "{first_view}"
    );
    assert_eq!(
        first_view["provenance"]["items"][0]["provider_revision"],
        first
    );

    let mut install_revision = |commit: &str, selected: &[&str]| {
        let pin = fixture.configure(&connection.url, commit, selected);
        let digest = fixture.define(&pin);
        sql.execute(
            "update prio_index.worker_grant set document_sha256 = $1",
            &[&digest],
        )
        .unwrap();
    };
    install_revision(&second, &paths);
    let published = fixture.acquire();
    assert!(published.status.success(), "{published:?}");
    let second_view = fixture.read(SCOPE);
    let second_view = &second_view["detail"]["values"][0];
    assert_eq!(
        second_view["current"]["payload"], "second synthetic note\n",
        "{second_view}"
    );
    assert_eq!(second_view["current"]["ref"], first_view["current"]["ref"]);
    assert_eq!(second_view["history"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        second_view["provenance"]["items"][0]["provider_revision"],
        second
    );

    install_revision(&missing, &paths);
    rejected(&fixture.acquire(), "git.content_unavailable");
    let committed_blob = fixture.git(&["rev-parse", &format!("{second}:hidden/material.txt")]);
    let object = fixture
        .checkout
        .join(".git/objects")
        .join(&committed_blob[..2])
        .join(&committed_blob[2..]);
    let object_bytes = fs::read(&object).unwrap();
    fs::remove_file(&object).unwrap();
    install_revision(&second, &paths);
    rejected(&fixture.acquire(), "git.content_unavailable");
    fs::write(object, object_bytes).unwrap();
    install_revision(&second, &["visible/context.txt"]);
    rejected(&fixture.acquire(), "index.conflict");
    let retained = fixture.read(SCOPE);
    let retained = &retained["detail"]["values"][0];
    assert_eq!(
        retained["current"]["payload"], "second synthetic note\n",
        "{retained}"
    );
    assert_eq!(
        retained["history"]["items"],
        second_view["history"]["items"]
    );
    assert_eq!(
        retained["provenance"]["items"][0]["provider_revision"],
        second
    );
    let deleted: i64 = sql
        .query_one(
            "select count(*) from prio_index.documents where state = 'deleted'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(deleted, 0);
}
