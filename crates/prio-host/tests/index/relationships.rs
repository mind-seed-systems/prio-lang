//! Revision-bound sections and checked references use only authorized scope.

use super::super::*;

#[test]
fn a_prio_containment_endpoint_can_follow_a_reference_only_into_an_authorized_source() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_prio_relationships");
    let a = fixture.dir.join("a");
    let b = fixture.dir.join("b");
    write(
        &a,
        "input.prio",
        "# Input\n\nprio: 0.0.3\nnamespace: links.fixtures\n\n## record input\nrefs: [@links.fixtures/target, @links.fixtures/absent]\ntext: \"@links.fixtures/not-a-reference\"\n",
    );
    write(
        &b,
        "target.prio",
        "# Target\n\nprio: 0.0.3\nnamespace: links.fixtures\n\n## record target\nname: Fixture\n",
    );
    let declarations = json!([
        declaration("left", "a", json!({"extract":["prio"]})),
        declaration("right", "b", json!({"extract":["prio"]})),
    ]);
    let mut writer = fixture.run(declarations, json!([]), &fixture.grants("."));
    writer.ok("index.scan", json!(["left"]));
    writer.ok("index.scan", json!(["right"]));
    let left = "test.notes/left";
    let right = "test.notes/right";
    let left_grant = format!("index.query:{left}");
    let right_grant = format!("index.query:{right}");
    let mut local = fixture.run(json!([]), json!([]), std::slice::from_ref(&left_grant));
    let page = local.ok(
        "index.query",
        json!([{"scope":left,"mode":"exact","locator":"input.prio"}]),
    );
    let document = &page["items"][0]["ref"];
    let contains = local.ok(
        "index.related",
        json!([document,{"scope":left,"direction":"outgoing","predicates":["contains"]}]),
    );
    let record = &contains["items"][0]["to"];
    assert_eq!(record["resource_id"], document["resource_id"]);
    assert!(record["entity_id"].is_string());
    let refs = json!({"scope":left,"direction":"outgoing","predicates":["prio.reference"]});
    let hidden = local.ok("index.related", json!([record, refs]));
    assert_eq!(hidden["items"].as_array().unwrap().len(), 2);
    assert!(
        hidden["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|edge| edge["status"] == "unresolved" && edge["to"].is_null())
    );
    assert_eq!(
        local
            .error(
                "index.related",
                json!([record,{"scope":left,"scopes":[right]}])
            )
            .kind,
        "capability.denied"
    );

    let entity = local.ok("index.get", json!([record, {"scope":left}]));
    assert_eq!(entity["ref"], *record);
    assert_eq!(entity["kind"], "prio.record");
    assert_eq!(entity["namespace"], "links.fixtures");
    assert_eq!(entity["name"], "input");
    assert_eq!(entity["line"], 6);
    assert_eq!(entity["data"]["fields"], 2);
    assert_eq!(entity["origin"], "source-derived");
    assert_eq!(
        local
            .error("index.get", json!([record, {"scope":left,"revision":1}]))
            .kind,
        "capability.denied"
    );
    let mut shared = fixture.run(
        json!([]),
        json!([]),
        &[left_grant, right_grant, format!("index.history:{left}")],
    );
    let hop = shared.ok("index.related", json!([record,{"scope":left,"scopes":[right],"direction":"outgoing","predicates":["prio.reference"]}]));
    let edges = hop["items"].as_array().unwrap();
    let resolved = edges
        .iter()
        .find(|edge| edge["status"] == "resolved")
        .unwrap();
    let unresolved = edges
        .iter()
        .find(|edge| edge["status"] == "unresolved")
        .unwrap();
    assert_eq!(resolved["token"], "@links.fixtures/target");
    assert_eq!(resolved["line"], 7);
    assert_eq!(unresolved["token"], "@links.fixtures/absent");
    assert!(resolved["to"]["entity_id"].is_string());
    let mut wrong_owner = record.clone();
    wrong_owner["resource_id"] = resolved["to"]["resource_id"].clone();
    assert_eq!(
        shared.ok("index.get", json!([wrong_owner,{"scope":right}])),
        Json::Null
    );
    assert_eq!(
        shared.ok("index.get", json!([record,{"scope":right}])),
        Json::Null
    );
    let back = shared.ok("index.related", json!([resolved["to"],{"scope":right,"scopes":[left],"direction":"incoming","predicates":["prio.reference"]}]));
    assert_eq!(back["items"][0]["from"], *record);

    write(
        &a,
        "input.prio",
        "# Edited\n\nprio: 0.0.3\nnamespace: links.fixtures\n\n## record input\nrefs: @links.fixtures/target\n",
    );
    writer.ok("index.scan", json!(["left"]));
    let current = shared.ok(
        "index.related",
        json!([document,{"scope":left,"direction":"outgoing","predicates":["contains"]}]),
    );
    assert_eq!(
        current["items"][0]["to"], *record,
        "a section keeps its stable ID across revisions"
    );
    assert_eq!(
        shared.ok("index.get", json!([record,{"scope":left,"revision":3}])),
        Json::Null
    );
    assert_eq!(
        shared.ok("index.get", json!([record,{"scope":left}]))["data"]["fields"],
        1
    );
    write(
        &a,
        "input.prio",
        "# Edited\n\nprio: 0.0.3\nnamespace: links.fixtures\n\n## record replacement\nname: Fixture\n",
    );
    writer.ok("index.scan", json!(["left"]));
    assert_eq!(
        shared.ok("index.get", json!([record,{"scope":left}])),
        Json::Null
    );
    let past = shared.ok(
        "index.get",
        json!([record,{"scope":left,"revision":1,"payload":true}]),
    );
    assert_eq!(past["ref"], *record);
    assert_eq!(past["revision"], 1);
    assert_eq!(past["data"]["fields"], 2);
    assert!(
        past["payload"]
            .as_str()
            .unwrap()
            .contains("## record input")
    );
}

#[test]
fn checked_apply_retains_typed_references_without_inventing_a_source_span() {
    let Some(pg) = support::server() else { return };
    let fixture = Fixture::new(pg, "index_applied_relationships");
    let mut writer = fixture.run(
        json!([]),
        json!([
            {"id":"first","data":{"ref":[{"$ref":"test.notes/second"}],"text":"@second"}},
            {"id":"second","data":{"value":42}}
        ]),
        &fixture.grants("."),
    );
    writer.ok("index.apply", json!([]));
    let binding =
        fixture.sql("select binding from prio_index.source where connector = 'checked-document'");
    let scope = format!("test.notes/{binding}");
    let mut reader = fixture.run(json!([]), json!([]), &[format!("index.query:{scope}")]);
    let applied = reader.ok(
        "index.resolve",
        json!([{"scope":scope,"kind":"record","name":"first"}]),
    );
    let reference = &applied["items"][0]["ref"];
    let edge = reader.ok(
        "index.related",
        json!([reference,{"scope":scope,"direction":"outgoing"}]),
    );
    let edges = edge["items"].as_array().unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0]["status"], "resolved");
    assert!(edges[0]["evidence_id"].is_string());
    assert!(edges[0]["line"].is_null());
    assert!(edges[0]["token"].is_null());
}
