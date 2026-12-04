//! PostgreSQL qualification of the retained evidence and migration contract.

use prio_host::index::schema;
use prio_host::modules::db::{Session, read_steps};

use super::*;

#[test]
fn verified_acquisitions_and_revisions_survive_loss_and_reuse_of_a_locator() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_evidence_acquisitions");
    let root = fixture.dir.join("tree");
    let file = root.join("a.txt");
    let mut run = fixture.run(
        json!([declaration("tree", "tree", json!({}))]),
        json!([]),
        &fixture.grants("tree"),
    );
    for content in ["A", "B", "A", "A"] {
        write(&root, "a.txt", content);
        run.ok("index.scan", json!(["tree"]));
    }
    let first = fixture.sql("select resource_id from prio_index.resource_current");
    assert_eq!(
        fixture.sql(
            "select string_agg(p.body, ',' order by r.sequence) \
             from prio_index.revision r join prio_index.payload p on p.id = r.payload_id"
        ),
        "A,B,A"
    );
    assert_eq!(fixture.sql("select count(*) from prio_index.payload"), "2");
    assert_eq!(
        fixture.sql(
            "select string_agg(revision_sequence::text, ',' order by publication) \
             from prio_index.acquisition where retrieved_at is not null"
        ),
        "1,2,3,3"
    );

    let offline = fixture.dir.join("offline");
    std::fs::rename(&root, &offline).unwrap();
    run.error("index.scan", json!(["tree"]));
    assert_eq!(
        fixture.sql(
            "select p.operation, c.presence, c.updated_at < s.last_publication \
             from prio_index.resource_current c join prio_index.source s on s.id = c.source_id \
             join prio_index.publication p on p.version = s.last_publication"
        ),
        "scan-failed|present|t"
    );
    std::fs::rename(&offline, &root).unwrap();
    std::fs::remove_file(&file).unwrap();
    run.ok("index.scan", json!(["tree"]));
    write(&root, "a.txt", "A");
    run.ok("index.scan", json!(["tree"]));
    let current = fixture
        .sql("select resource_id from prio_index.resource_current where presence = 'present'");
    assert_ne!(
        first, current,
        "a path reused after confirmed deletion has a new occupant"
    );
    assert_eq!(
        fixture.sql(
            "select c.presence, count(*), max(r.sequence) \
             from prio_index.resource_current c join prio_index.revision r on r.resource_id = c.resource_id \
             group by c.presence order by c.presence"
        ),
        "deleted|3|3\npresent|1|1"
    );
    assert_eq!(
        fixture.sql("select count(*) from prio_index.location where closed_at is not null"),
        "1"
    );
}

#[test]
fn a_frozen_legacy_store_resumes_without_inventing_history_or_readmitting_an_old_writer() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_evidence_upgrade");
    let connection = ConnectionConfig::new(&fixture.url);
    let cancel = Arc::new(AtomicBool::new(false));
    let raw = schema::steps();
    let steps = read_steps(&raw).unwrap();
    let mut old = Session::open(&connection).unwrap();
    old.migrate(&cancel, schema::SET, &steps[..1]).unwrap();
    fixture.sql(
        "insert into prio_index.sources (namespace,name,kind,location,visibility,declared_in,declaration) \
         values ('test.notes','tree','fs','/example','private','example.prio','{}'); \
         insert into prio_index.scans (source,run_id,status,complete,ended_at) \
         values (1,'legacy','complete',true,'2026-01-30T00:00:00Z'); \
         insert into prio_index.documents (source,path,state,status,bytes,sha256,\"binary\",text,scope,visibility, \
              retrieved_at,first_seen,last_seen,verified_by,deleted_by) \
         values (1,'retained.txt','present','read',1,encode(sha256('A'),'hex'),false,'A', \
              'fs:/example:1:1','private','2026-01-29T23:59:59Z',1,1,1,null), \
             (1,'removed.txt','deleted','read',1,encode(sha256('B'),'hex'),false,null, \
              'fs:/example:1:1','private','2026-01-29T23:59:59Z',1,1,1,1)"
    );
    let checksum = fixture.sql("select checksum from prio_migrations where version = 1");
    let mut installer = Session::open(&connection).unwrap();
    installer.migrate(&cancel, schema::SET, &steps).unwrap();
    assert_eq!(fixture.sql("select prio_index.backfill_evidence(1)"), "f");
    let source = fixture.sql("select id from prio_index.source");
    assert!(!source.is_empty());
    drop(installer);
    let late_write = old.client().execute(
        "update prio_index.documents set text = 'C' where id = 1",
        &[],
    );
    assert_eq!(late_write.unwrap_err().code().unwrap().code(), "55000");

    let mut restarted = fixture.run(json!([]), json!([]), &fixture.grants("."));
    assert_eq!(
        restarted.ok("index.read", json!(["tree", "retained.txt"]))["text"],
        "A"
    );
    assert_eq!(
        fixture.sql("select phase from prio_index.legacy_backfill"),
        "5"
    );
    assert_eq!(fixture.sql("select id from prio_index.source"), source);
    assert_eq!(
        fixture.sql("select checksum from prio_migrations where version = 1"),
        checksum
    );
    assert_eq!(
        fixture.sql(
            "select c.locator, c.presence, r.sequence, r.content_state, coalesce(p.body, '-') \
             from prio_index.resource_current c join prio_index.revision r on r.resource_id = c.resource_id \
             left join prio_index.payload p on p.id = r.payload_id order by c.locator"
        ),
        "removed.txt|deleted|1|metadata-only|-\nretained.txt|present|1|retained|A"
    );
    assert_eq!(
        fixture.sql("select origin, count(*) from prio_index.acquisition group by origin"),
        "legacy-import|3"
    );
    let ids = fixture.sql(
        "select document_id, resource_id from prio_index.legacy_resource_map order by document_id",
    );
    assert_eq!(fixture.sql("select prio_index.backfill_evidence(1)"), "t");
    assert_eq!(
        fixture.sql("select document_id, resource_id from prio_index.legacy_resource_map order by document_id"),
        ids
    );
}

#[test]
fn migrating_a_long_root_and_locator_respects_the_legacy_path_limit() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_evidence_long_locator");
    let connection = ConnectionConfig::new(&fixture.url);
    let cancel = Arc::new(AtomicBool::new(false));
    let raw = schema::steps();
    let steps = read_steps(&raw).unwrap();
    let mut legacy = Session::open(&connection).unwrap();
    legacy.migrate(&cancel, schema::SET, &steps[..1]).unwrap();
    fixture.sql(
        "insert into prio_index.sources (namespace,name,kind,location,visibility,declared_in,declaration) \
         values ('test.notes','tree','fs','/long','private','manifest.prio','{}'); \
         insert into prio_index.scans (source,run_id,status,complete,ended_at) \
         values (1,'legacy','complete',true,'2026-01-30T00:00:00Z'); \
         with names as ( \
             select root_parts, \
                 string_agg(md5(n::text), '/' order by n) filter(where n > root_parts) as locator, \
                 string_agg(md5(n::text), '/' order by n) filter(where n <= root_parts) as root \
             from (values (45,100), (92,100), (1,82)) sizes(root_parts,total), \
                 lateral generate_series(1,total) n group by root_parts) \
         insert into prio_index.documents (source,path,state,status,bytes,sha256,\"binary\",text, \
             scope,visibility,retrieved_at,first_seen,last_seen,verified_by) \
         select 1,locator,'present','read',1,encode(sha256('Q'),'hex'),false,'Q','fs:/' || root || ':1:1', \
             'private','2026-01-29T23:59:59Z',1,1,1 from names; \
         insert into prio_index.extracts (document,extractor,version,status,scan,run_id) \
         select id,'text',1,'ok',1,'legacy' from prio_index.documents"
    );
    let mut migrated = fixture.run(json!([]), json!([]), &fixture.grants("."));
    for locator in fixture.sql("select path from prio_index.documents").lines() {
        assert_eq!(
            migrated.ok("index.read", json!(["tree", locator]))["text"],
            "Q"
        );
    }
    assert_eq!(
        fixture.sql(
            "select count(*), max(length(c.locator)), max(length(k.locator)) \
             from prio_index.legacy_resource_map m join prio_index.documents d on d.id = m.document_id \
             join prio_index.resource_current c on c.resource_id = m.resource_id and c.locator = d.path \
             join prio_index.root k on k.id = c.root_id \
             join prio_index.revision r on r.resource_id = c.resource_id and r.sequence = c.revision_sequence \
             join prio_index.payload p on p.id = r.payload_id and p.body = 'Q' \
             join prio_index.extraction e on e.resource_id = c.resource_id and e.context = c.locator"
        ),
        "3|2672|3036"
    );
}

#[test]
fn a_checked_removal_cites_the_new_manifest_not_the_previous_record() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_evidence_checked_removal");
    let mut run = fixture.run(
        json!([]),
        json!([{"id": "record", "data": {"name": "first"}}]),
        &fixture.grants("."),
    );
    run.manifest["source"]["sha256"] = json!("manifest-1");
    run.ok("index.apply", json!([]));
    run.manifest["records"] = json!([]);
    run.manifest["source"]["sha256"] = json!("manifest-2");
    run.ok("index.apply", json!([]));
    assert_eq!(
        fixture.sql(
            "select outcome, provider_revision from prio_index.acquisition \
             where origin = 'checked-apply' order by publication"
        ),
        "read|manifest-1\ndeleted|manifest-2"
    );
}

#[path = "relationships.rs"]
mod relationships;
