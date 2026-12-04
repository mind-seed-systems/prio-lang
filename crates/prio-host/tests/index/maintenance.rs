//! Operator authority, retained evidence, and offline projection replay.
use prio_host::index::maintenance::execute;

use super::*;

const SCOPE: &str = "test.notes/tree";
const PIN: &str = "00000000-0000-0000-0000-000000000001";
const FIRST_RUN: &str = "00000000-0000-0000-0000-000000000002";
const NEXT_RUN: &str = "00000000-0000-0000-0000-000000000003";

#[test]
fn operator_maintenance_preserves_evidence_and_recovers_derived_views_offline() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_operator_maintenance");
    let source = fixture.dir.join("tree");
    write(&source, "a.txt", "same shared payload");
    write(&source, "b.txt", "same shared payload");
    write(&source, "departed.txt", "earlier tombstone evidence");
    write(&source, "guide.md", "historical [this](a.txt)");
    let mut writer = fixture.run(
        json!([declaration(
            "tree",
            "tree",
            json!({"extract":["text","markdown"]})
        )]),
        json!([]),
        &fixture.grants("tree"),
    );
    writer.ok("index.scan", json!(["tree"]));
    write(&source, "a.txt", "lantern bronze");
    write(&source, "b.txt", "lantern glass");
    write(&source, "departed.txt", "last verified before removal");
    write(&source, "guide.md", "current [changed](b.txt)");
    writer.ok("index.scan", json!(["tree"]));
    std::fs::remove_file(source.join("departed.txt")).unwrap();
    writer.ok("index.scan", json!(["tree"]));

    fixture.sql(
        "create role fixture_index_operator login; create role fixture_index_reader login;
         grant usage on schema prio_index to fixture_index_operator, fixture_index_reader;
         grant execute on function prio_index.maintain(text,text,jsonb) to fixture_index_operator, fixture_index_reader;
         insert into prio_index.maintenance_operator (role_id, role_name)
         select oid, rolname from pg_roles where rolname = 'fixture_index_operator'",
    );
    let connection = |role: &str| {
        ConnectionConfig::new(fixture.url.replace("&user=prio", &format!("&user={role}")))
    };
    let operator = connection("fixture_index_operator");
    let reader = connection("fixture_index_reader");
    let cancel = Arc::new(AtomicBool::new(false));
    let admin = |operation, input: Json| {
        execute(&operator, &cancel, SCOPE, operation, &input)
            .unwrap_or_else(|error| panic!("{operation}: {error} {:?}", error.detail))
    };
    let denied = execute(&reader, &cancel, SCOPE, "replay", &json!({})).unwrap_err();
    assert_eq!(denied.detail["sqlstate"], "42501");
    let denied = prio_host::modules::db::open_client(&operator)
        .unwrap()
        .query_one("select count(*) from prio_index.payload", &[])
        .unwrap_err();
    assert_eq!(denied.code().unwrap().code(), "42501");

    admin(
        "policy",
        json!({"version":1,"min_age_seconds":3600,"keep_revisions":1,"reason":"one hour"}),
    );
    assert_eq!(
        admin("preview", json!({"version":1}))["candidates"],
        json!([])
    );
    admin(
        "policy",
        json!({"version":2,"min_age_seconds":0,"keep_revisions":1,"reason":"synthetic age exercise"}),
    );
    assert!(execute(&operator, &cancel, SCOPE, "preview", &json!({"version":1})).is_err());

    let a =
        fixture.sql("select resource_id from prio_index.resource_current where locator = 'a.txt'");
    admin(
        "pin",
        json!({"request_id":PIN,"resource_id":a,"revision":1,"reason":"hold a"}),
    );
    let acquisition_ids = fixture.sql("select id from prio_index.acquisition order by id");
    let preview = admin("preview", json!({"version":2}));
    assert_eq!(preview["candidates"].as_array().unwrap().len(), 2);
    let first = json!({"version":2,"request_id":FIRST_RUN,"reason":"prune eligible payloads"});
    let result = admin("expire", first.clone());
    assert_eq!(result["expired"], 2);
    assert_eq!(result["released_payloads"], 1);
    assert_eq!(admin("expire", first), result);
    assert_eq!(
        fixture.sql("select bytes from prio_index.payload where body = 'same shared payload'"),
        "19"
    );
    assert_eq!(
        fixture.sql(
            "select c.locator, c.presence, string_agg(v.content_state, ',' order by v.sequence)
             from prio_index.resource_current c join prio_index.revision v on v.resource_id = c.resource_id
             group by c.locator, c.presence order by c.locator"
        ),
        "a.txt|present|retained,retained\nb.txt|present|expired,retained\ndeparted.txt|deleted|expired,retained\nguide.md|present|retained,retained"
    );
    assert_eq!(
        fixture.sql("select id from prio_index.acquisition order by id"),
        acquisition_ids
    );

    admin("unpin", json!({"request_id":PIN,"reason":"hold released"}));
    let result = admin(
        "expire",
        json!({"version":2,"request_id":NEXT_RUN,"reason":"prune released payload"}),
    );
    assert_eq!(result["expired"], 1);
    assert_eq!(result["released_payloads"], 1);
    assert_eq!(
        fixture.sql("select count(*) from prio_index.retention_event"),
        "3"
    );
    assert_eq!(
        fixture.sql("select count(*) from prio_index.payload where body = 'same shared payload'"),
        "0"
    );
    assert_eq!(
        fixture.sql(
            "select count(*) from prio_index.retention_run where author = 'fixture_index_operator'"
        ),
        "2"
    );

    let mut reader = fixture.run(
        json!([]),
        json!([]),
        &[
            format!("index.query:{SCOPE}"),
            format!("index.history:{SCOPE}"),
        ],
    );
    let index = fixture.sql("select id from prio_index.instance");
    let a_ref = json!({"index_id":index,"resource_id":a});
    assert_eq!(
        reader.ok("index.get", json!([a_ref, {"scope":SCOPE,"payload":true}]))["payload"],
        "lantern bronze"
    );
    let retired = reader.ok(
        "index.get",
        json!([a_ref, {"scope":SCOPE,"payload":true,"revision":1}]),
    );
    assert_eq!(retired["content_state"], "expired");
    assert!(retired["payload"].is_null());
    assert!(!retired["sha256"].is_null());

    let guide = fixture
        .sql("select resource_id from prio_index.resource_current where locator = 'guide.md'");
    let guide_ref = json!({"index_id":index,"resource_id":guide});
    let search = json!([{"scope":SCOPE,"mode":"full-text","text":"lantern"}]);
    let graph = json!([guide_ref,{"scope":SCOPE,"direction":"outgoing"}]);
    let expected_search = reader.ok("index.query", search.clone());
    assert_eq!(expected_search["items"].as_array().unwrap().len(), 2);
    let expected_graph = reader.ok("index.related", graph.clone());
    assert_eq!(expected_graph["items"].as_array().unwrap().len(), 1);

    // Operator recovery has the ledger, not the filesystem. Discard only
    // the derived pointers and search vectors in this disposable database.
    std::fs::rename(&source, fixture.dir.join("offline")).unwrap();
    let selected = fixture.sql("select count(*) from prio_index.extraction_selection");
    fixture.sql(
        "truncate prio_index.active_extraction; update prio_index.documents set search = null",
    );
    assert_eq!(reader.ok("index.query", search.clone())["items"], json!([]));
    assert_eq!(
        reader.ok("index.related", graph.clone())["items"],
        json!([])
    );
    assert!(execute(&operator, &cancel, SCOPE, "replay", &json!({"limit":1})).is_err());
    let replayed = admin("replay", json!({}));
    assert!(replayed["restored_pointers"].as_i64().unwrap() > 0);
    assert!(replayed["restored_search"].as_i64().unwrap() > 0);
    assert_eq!(
        fixture.sql("select count(*) from prio_index.extraction_selection"),
        selected
    );
    assert_eq!(reader.ok("index.query", search), expected_search);
    assert_eq!(reader.ok("index.related", graph), expected_graph);
    let repeated = admin("replay", json!({}));
    assert_eq!(repeated["restored_pointers"], 0);
    assert_eq!(repeated["restored_search"], 0);
}
