//! Exact payload continuations through the host boundary and real PostgreSQL.

use prio_host::index::maintenance;
use prio_host::modules::db::open_client;

use super::*;

const SCOPE: &str = "test.notes/tree";

fn fixture_blob(fixture: &Fixture, body: &str) -> (Run, Run, Json) {
    write(&fixture.dir.join("tree"), "doc.txt", body);
    let mut writer = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    writer.ok("index.scan", json!(["tree"]));
    let mut reader = fixture.run(
        json!([]),
        json!([]),
        &[
            format!("index.query:{SCOPE}"),
            format!("index.history:{SCOPE}"),
        ],
    );
    let found = reader.ok(
        "index.query",
        json!([{"scope":SCOPE,"mode":"exact","locator":"doc.txt"}]),
    );
    (writer, reader, found["items"][0]["ref"].clone())
}

#[test]
fn a_payload_cursor_preserves_exact_utf8_bytes_after_the_source_changes() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_payload_utf8");
    let original = "aaa🙂é水z\n🪶end";
    let (mut writer, mut reader, reference) = fixture_blob(&fixture, original);
    let options = json!({"scope":SCOPE,"revision":1,"limit":4});
    let first = reader.ok("index.payload", json!([reference, options]));
    assert_eq!(first["offset"], 0);
    // The fourth byte belongs to a four-byte scalar that must start
    // the next part; consuming that byte here would corrupt the cursor.
    assert_eq!(first["text"], "aaa");
    assert_eq!(first["bytes"], original.len());
    assert!(first["next"].is_string());
    let mut continuation = options.clone();
    continuation["cursor"] = first["next"].clone();

    let mut wrong_limit = continuation.clone();
    wrong_limit["limit"] = json!(5);
    assert_eq!(
        reader
            .error("index.payload", json!([reference, wrong_limit]))
            .kind,
        "index.stale_cursor"
    );
    let mut altered = continuation.clone();
    let token = altered["cursor"].as_str().unwrap();
    let substitute = if token.starts_with('0') { '1' } else { '0' };
    altered["cursor"] = json!(format!("{substitute}{}", &token[1..]));
    assert_eq!(
        reader
            .error("index.payload", json!([reference, altered]))
            .kind,
        "index.stale_cursor"
    );
    let mut query_only = fixture.run(json!([]), json!([]), &[format!("index.query:{SCOPE}")]);
    assert_eq!(
        query_only
            .error("index.payload", json!([reference, continuation]))
            .kind,
        "capability.denied"
    );

    write(
        &fixture.dir.join("tree"),
        "doc.txt",
        "the current bytes changed",
    );
    writer.ok("index.scan", json!(["tree"]));
    std::fs::rename(fixture.dir.join("tree"), fixture.dir.join("offline")).unwrap();
    let mut wrong_revision = continuation.clone();
    wrong_revision["revision"] = json!(2);
    assert_eq!(
        reader
            .error("index.payload", json!([reference, wrong_revision]))
            .kind,
        "index.stale_cursor"
    );
    let second = reader.ok("index.payload", json!([reference, continuation]));
    assert_eq!(second["revision"], 1);
    assert_eq!(second["offset"], 3);
    assert_eq!(second["text"], "🙂");
    assert_eq!(
        reader.ok("index.payload", json!([reference, continuation])),
        second
    );
    let mut joined = String::from("aaa🙂");
    let mut next = second["next"].clone();
    while next.is_string() {
        continuation["cursor"] = next;
        let part = reader.ok("index.payload", json!([reference, continuation]));
        assert_eq!(part["offset"], joined.len());
        let text = part["text"].as_str().unwrap();
        assert!((1..=4).contains(&text.len()));
        joined.push_str(text);
        assert!(joined.len() <= original.len());
        next = part["next"].clone();
    }
    assert_eq!(joined, original);
    let mut absent = reference.clone();
    absent["resource_id"] = json!("00000000-0000-0000-0000-000000000001");
    assert_eq!(
        reader.ok("index.payload", json!([absent, options])),
        Json::Null
    );
}

#[test]
fn a_payload_cursor_rechecks_policy_epoch_and_retention_on_every_part() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_payload_authority");
    let original = "a retained old revision";
    let (mut writer, mut reader, reference) = fixture_blob(&fixture, original);
    write(
        &fixture.dir.join("tree"),
        "doc.txt",
        "the newly verified content",
    );
    writer.ok("index.scan", json!(["tree"]));
    let options = json!({"scope":SCOPE,"revision":1,"limit":4});
    let first = reader.ok("index.payload", json!([reference, options]));
    let mut continued = options.clone();
    continued["cursor"] = first["next"].clone();
    let digest = "a".repeat(64);
    reader.manifest["source"]["sha256"] = json!(digest);
    let config = ConnectionConfig::new(&fixture.url);
    open_client(&config).unwrap().execute(
        "insert into prio_index.reader_grant (database_role,role_oid,owner_document,document_sha256,namespace,binding,read_history)
         select rolname,oid,$1,$2,'test.notes','tree',true from pg_roles where rolname=session_user",
        &[&fixture.document.to_str().unwrap(), &digest],
    ).unwrap();
    fixture.sql("update prio_index.policy_mode set require_scoped = true where singleton");
    assert_eq!(
        reader
            .error("index.payload", json!([reference, continued]))
            .kind,
        "index.stale_cursor"
    );
    continued["cursor"] = reader.ok("index.payload", json!([reference, options]))["next"].clone();
    fixture.sql("update prio_index.reader_grant set read_history = false");
    assert_eq!(
        reader
            .error("index.payload", json!([reference, continued]))
            .kind,
        "index.policy_denied"
    );
    fixture.sql("update prio_index.reader_grant set read_history = true");
    assert_eq!(
        reader
            .error("index.payload", json!([reference, continued]))
            .kind,
        "index.stale_cursor"
    );
    continued["cursor"] = reader.ok("index.payload", json!([reference, options]))["next"].clone();
    fixture.sql("update prio_index.instance set serving_epoch = gen_random_uuid()");
    assert_eq!(
        reader
            .error("index.payload", json!([reference, continued]))
            .kind,
        "index.stale_cursor"
    );
    continued["cursor"] = reader.ok("index.payload", json!([reference, options]))["next"].clone();
    fixture.sql(
        "insert into prio_index.maintenance_operator (role_id,role_name)
         select oid,rolname from pg_roles where rolname=session_user",
    );
    let cancel = Arc::new(AtomicBool::new(false));
    maintenance::execute(
        &config,
        &cancel,
        SCOPE,
        "policy",
        &json!({"version":1,"min_age_seconds":0,"keep_revisions":1,"reason":"synthetic expiry"}),
    )
    .unwrap();
    let expired = maintenance::execute(&config, &cancel, SCOPE, "expire", &json!({"version":1,"request_id":"00000000-0000-0000-0000-000000000001","reason":"synthetic expiry"})).unwrap();
    assert_eq!(expired["expired"], 1);
    assert_eq!(
        reader
            .error("index.payload", json!([reference, continued]))
            .kind,
        "index.stale_cursor"
    );
    let state = reader.ok("index.payload", json!([reference, options]));
    assert_eq!(state["content_state"], "expired");
    assert_eq!(state["bytes"], original.len());
    assert!(state["text"].is_null());
    assert!(state["next"].is_null());
}
