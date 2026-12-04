//! Incident inspection and bounded breadth-first traversal in one authorized
//! source and one read snapshot. No endpoint outside that source participates.

use std::collections::BTreeSet;

use postgres::GenericClient;
use serde_json::{Value as Json, json};
use uuid::Uuid;

use super::query::{
    Cursor, Fields, Page, Reference, View, argument, field, finish_page, number, string,
};
use crate::error::HostError;
use crate::modules::db::Failure;

const MAX_HOPS: i64 = 8;
const MAX_EDGE_WORK: usize = 1_000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Direction {
    Incoming,
    Outgoing,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Outgoing => "outgoing",
        }
    }
}

pub(super) struct Spec<'a> {
    depth: Option<i64>,
    incoming: bool,
    outgoing: bool,
    predicates: Option<Vec<&'a str>>,
}

impl<'a> Spec<'a> {
    pub(super) fn parse(fields: Fields<'a>) -> Result<Self, HostError> {
        let mode = string(fields, "mode", 16)?.unwrap_or("incident");
        let depth = number(fields, "depth", MAX_HOPS)?;
        let depth = match mode {
            "incident" if depth.is_none() => None,
            "traverse" => Some(depth.unwrap_or(2)),
            _ => {
                return Err(argument(
                    "choose incident without depth or traverse with an optional depth",
                ));
            }
        };
        let (incoming, outgoing) = match string(fields, "direction", 16)?.unwrap_or("both") {
            "both" => (true, true),
            "incoming" => (true, false),
            "outgoing" => (false, true),
            _ => return Err(argument("'direction' must be incoming, outgoing or both")),
        };
        let mut predicates = field(fields, "predicates")
            .map(|list| {
                list.as_array()
                    .filter(|items| items.len() <= 16)
                    .and_then(|items| {
                        items
                            .iter()
                            .map(|value| {
                                value.as_str().filter(|name| {
                                    prio_lang::doc::is_name(name) && name.len() <= 128
                                })
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| {
                        argument("'predicates' must be a list of up to 16 predicate names")
                    })
            })
            .transpose()?;
        if let Some(predicates) = &mut predicates {
            predicates.sort_unstable();
            predicates.dedup();
        }
        Ok(Self {
            depth,
            incoming,
            outgoing,
            predicates,
        })
    }

    pub(super) fn criteria(&self) -> Json {
        json!([self.depth, self.incoming, self.outgoing, self.predicates])
    }
}

const EDGES: &str = "with visible as not materialized (
         select c.*, r.kind, s.namespace
         from prio_index.resource_current c
         join prio_index.resource r on r.id = c.resource_id
         join prio_index.source s on s.id = c.source_id
         left join prio_index.acquisition a on a.id = c.last_verified_acquisition
         where c.source_id = any($1) and c.presence = 'present' and c.fresh
             and (s.connector = 'checked-document' or a.publication = s.last_publication)
     ), nodes as not materialized (
         select v.resource_id, null::uuid as entity_id, v.root_id, v.locator,
             case when v.kind = 'record' then namespace end as record_namespace,
             case when v.kind = 'record' then substring(locator from 8) end as record_name
         from visible v
         union all
         select v.resource_id, e.entity_id, null::uuid, null::text,
             case when e.kind = 'prio.record' then e.namespace end,
             case when e.kind = 'prio.record' then e.name end
         from visible v join prio_index.active_extraction a on a.resource_id = v.resource_id
             and a.extractor = 'prio'
         join prio_index.entity_version e on e.extraction_id = a.extraction_id
     ), seed as (
         select * from nodes where resource_id = $2 and entity_id is not distinct from $3::uuid
     )
     select rel.id, rel.from_resource, rel.predicate, rel.target_kind, rel.original_token,
         rel.target_spec ?| array['locator','record_name'], matches.count, matches.resources[1],
         rel.asserting_resource, evidence.acquisition_id, evidence.line, rel.from_entity, matches.entities[1],
         case when rel.extraction_id is null then 'manually-authored' else 'source-derived' end
     from seed
     join prio_index.relationship rel on (
         ($4 and rel.from_resource = seed.resource_id and rel.from_entity is not distinct from seed.entity_id)
         or ($5 and ((rel.to_resource = seed.resource_id and rel.to_entity is not distinct from seed.entity_id)
             or (rel.target_kind = 'selector' and (
                 (rel.target_spec ->> 'root_id' = seed.root_id::text
                     and rel.target_spec ->> 'locator' = seed.locator collate \"C\")
                 or (rel.target_spec ->> 'record_namespace' = seed.record_namespace collate \"C\"
                     and rel.target_spec ->> 'record_name' = seed.record_name collate \"C\"))))))
     join nodes endpoint on endpoint.resource_id = rel.from_resource
         and endpoint.entity_id is not distinct from rel.from_entity
     join visible assertion on assertion.resource_id = rel.asserting_resource
         and assertion.revision_sequence = rel.asserting_sequence
     cross join lateral (
         select count(*)::integer as count, array_agg(target.resource_id) as resources,
             array_agg(target.entity_id) as entities
         from (
             select n.resource_id, n.entity_id from nodes n
             where (rel.target_kind = 'exact' and n.resource_id = rel.to_resource
                     and n.entity_id is not distinct from rel.to_entity)
                 or (rel.target_kind = 'selector' and (
                     (n.root_id::text = rel.target_spec ->> 'root_id'
                         and n.locator = rel.target_spec ->> 'locator' collate \"C\")
                     or (n.record_namespace = rel.target_spec ->> 'record_namespace' collate \"C\"
                         and n.record_name = rel.target_spec ->> 'record_name' collate \"C\")))
             order by n.resource_id, n.entity_id limit 2
         ) target
     ) matches
     left join lateral (
         select proof.acquisition_id, proof.line from prio_index.relationship_evidence proof
         where proof.relationship_id = rel.id and proof.resource_id = rel.asserting_resource
         order by proof.acquisition_id limit 1
     ) evidence on true
     where ($6::text[] is null or rel.predicate = any($6))
         and (rel.extraction_id is null or exists (
             select from prio_index.active_extraction a
             where a.resource_id = rel.asserting_resource and a.extraction_id = rel.extraction_id))
         and (($4 and rel.from_resource = $2 and rel.from_entity is not distinct from $3)
             or ($5 and matches.count = 1 and matches.resources[1] = $2
                 and matches.entities[1] is not distinct from $3))
     limit $7";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Node {
    resource: Uuid,
    entity: Option<Uuid>,
}

impl Node {
    fn value(self, index: Uuid) -> Json {
        let mut reference = Reference {
            index,
            resource: self.resource,
        }
        .value();
        if let Some(entity) = self.entity {
            reference["entity_id"] = json!(entity.to_string());
        }
        reference
    }
}

pub(super) struct Root {
    pub(super) reference: Reference,
    pub(super) entity: Option<Uuid>,
}

impl Root {
    fn node(&self) -> Node {
        Node {
            resource: self.reference.resource,
            entity: self.entity,
        }
    }

    pub(super) fn value(&self) -> Json {
        self.node().value(self.reference.index)
    }
}

struct Edge {
    id: Uuid,
    from: Node,
    predicate: String,
    status: &'static str,
    token: Option<String>,
    to: Option<Node>,
    asserting: Uuid,
    evidence: Option<Uuid>,
    line: Option<i32>,
    origin: String,
}

impl Edge {
    fn value(&self, index: Uuid, direction: Direction, depth: u8) -> Json {
        json!({
            "assertion_id":self.id.to_string(), "asserting_ref":Reference {index, resource:self.asserting}.value(),
            "from":self.from.value(index), "to":self.to.map(|to| to.value(index)), "predicate":self.predicate,
            "status":self.status, "token":self.token, "direction":direction.name(), "depth":depth,
            "evidence_id":self.evidence.map(|id| id.to_string()), "line":self.line, "origin":self.origin,
        })
    }
}

fn budget() -> Failure {
    HostError::new(
        "index.work_limit",
        "relationship work budget exceeded; narrow the predicates or depth",
    )
    .into()
}

fn edges(
    db: &mut impl GenericClient,
    sources: &[Uuid],
    seed: Node,
    spec: &Spec<'_>,
    remaining: usize,
) -> Result<Vec<Edge>, Failure> {
    let rows = db.query(
        EDGES,
        &[
            &sources,
            &seed.resource,
            &seed.entity,
            &spec.outgoing,
            &spec.incoming,
            &spec.predicates,
            &((remaining + 1) as i64),
        ],
    )?;
    if rows.len() > remaining {
        return Err(budget());
    }
    rows.into_iter()
        .map(|row| {
            let target_kind: String = row.try_get(3)?;
            let locator: Option<bool> = row.try_get(5)?;
            let matches: i32 = row.try_get(6)?;
            let status = match (target_kind.as_str(), locator, matches) {
                ("external", _, _) => "external",
                ("selector", Some(false), _) => "unsupported",
                (_, _, 0) => "unresolved",
                (_, _, 1) => "resolved",
                _ => "ambiguous",
            };
            Ok(Edge {
                id: row.try_get(0)?,
                from: Node {
                    resource: row.try_get(1)?,
                    entity: row.try_get(11)?,
                },
                predicate: row.try_get(2)?,
                status,
                token: row.try_get(4)?,
                to: if matches == 1 {
                    Some(Node {
                        resource: row.try_get(7)?,
                        entity: row.try_get(12)?,
                    })
                } else {
                    None
                },
                asserting: row.try_get(8)?,
                evidence: row.try_get(9)?,
                line: row.try_get(10)?,
                origin: row.try_get(13)?,
            })
        })
        .collect::<Result<Vec<_>, postgres::Error>>()
        .map_err(Into::into)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    depth: u8,
    seed: Node,
    incident_direction: Option<Direction>,
    predicate: String,
    other: Option<Node>,
    direction: Direction,
    id: Uuid,
}

pub(super) fn related(
    db: &mut impl GenericClient,
    view: &View,
    root: Root,
    sources: &[Uuid],
    spec: &Spec<'_>,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    if root.reference.index != view.index
        || !db
            .query_one(
                "select exists (select from prio_index.resource where id = $1 and source_id = $2)",
                &[&root.reference.resource, &view.source],
            )?
            .try_get::<_, bool>(0)?
    {
        return super::query::empty_page(page.cursor);
    }
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let mut total_work = 0;
    let mut entries = Vec::new();
    let mut visited = BTreeSet::from([root.node()]);
    let mut emitted = BTreeSet::new();
    let mut todo = BTreeSet::from([(0, root.node())]);
    while let Some((depth, seed)) = todo.pop_first() {
        let mut incident = Vec::new();
        for edge in edges(db, sources, seed, spec, MAX_EDGE_WORK - total_work)? {
            total_work += 1;
            for (enabled, direction, applies, other) in [
                (
                    spec.outgoing,
                    Direction::Outgoing,
                    edge.from == seed,
                    edge.to,
                ),
                (
                    spec.incoming,
                    Direction::Incoming,
                    edge.to == Some(seed),
                    Some(edge.from),
                ),
            ] {
                if !enabled
                    || !applies
                    || (spec.depth.is_some() && other.is_none())
                    || !emitted.insert((direction, edge.id))
                {
                    continue;
                }
                incident.push((
                    Order {
                        depth,
                        seed,
                        incident_direction: spec.depth.is_none().then_some(direction),
                        direction,
                        predicate: edge.predicate.clone(),
                        other: if spec.depth.is_some() { other } else { None },
                        id: edge.id,
                    },
                    edge.value(view.index, direction, depth + 1),
                ));
            }
        }
        if spec.depth.is_some_and(|max| i64::from(depth) + 1 < max) {
            for (key, _) in &incident {
                if let Some(other) = key.other
                    && visited.insert(other)
                {
                    todo.insert((depth + 1, other));
                }
            }
        }
        entries.extend(incident);
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let key = |order: &Order| json!([order.direction.name(), order.id.to_string()]);
    if let Some(position) = position {
        let offset = entries
            .iter()
            .position(|(order, _)| key(order) == position)
            .ok_or_else(super::query::stale_cursor)?;
        entries.drain(..=offset);
    }
    Ok(finish_page(
        entries,
        page.limit,
        cursor,
        |entry| key(&entry.0),
        |entry| entry.1,
    ))
}
