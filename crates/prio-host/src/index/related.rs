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
         select c.* from prio_index.resource_current c
         join prio_index.source s on s.id = c.source_id
         left join prio_index.acquisition a on a.id = c.last_verified_acquisition
         where c.source_id = $1 and c.presence = 'present' and c.fresh
             and (s.connector = 'checked-document' or a.publication = s.last_publication)
     )
     select rel.id, rel.from_resource, rel.predicate, rel.target_kind, rel.original_token,
         rel.target_spec ? 'locator', cardinality(matches.ids), matches.ids[1], rel.asserting_resource,
         evidence.acquisition_id, evidence.line
     from visible seed
     join prio_index.relationship rel on (
         ($3 and rel.from_resource = seed.resource_id)
         or ($4 and (rel.to_resource = seed.resource_id or (
             rel.target_kind = 'selector' and rel.target_spec ->> 'root_id' = seed.root_id::text
             and rel.target_spec ->> 'locator' = seed.locator collate \"C\"))))
     join visible endpoint on endpoint.resource_id = rel.from_resource
     join visible assertion on assertion.resource_id = rel.asserting_resource
         and assertion.revision_sequence = rel.asserting_sequence
     left join lateral (
         select array(select target.resource_id from visible target
             where (rel.target_kind = 'exact' and target.resource_id = rel.to_resource)
             or (rel.target_kind = 'selector' and target.root_id::text = rel.target_spec ->> 'root_id'
                 and target.locator = rel.target_spec ->> 'locator' collate \"C\")
             order by target.resource_id limit 2) as ids
     ) matches on true
     left join lateral (
         select proof.acquisition_id, proof.line from prio_index.relationship_evidence proof
         where proof.relationship_id = rel.id and proof.resource_id = rel.asserting_resource
         order by proof.acquisition_id limit 1
     ) evidence on true
     where seed.resource_id = $2 and ($5::text[] is null or rel.predicate = any($5))
         and (rel.extraction_id is null or exists (
             select from prio_index.active_extraction a
             where a.resource_id = rel.asserting_resource and a.extraction_id = rel.extraction_id))
         and (($3 and rel.from_resource = $2) or ($4 and cardinality(matches.ids) = 1 and matches.ids[1] = $2))
     limit $6";

struct Edge {
    id: Uuid,
    from: Uuid,
    predicate: String,
    status: &'static str,
    token: Option<String>,
    to: Option<Uuid>,
    asserting: Uuid,
    evidence: Option<Uuid>,
    line: Option<i32>,
}

impl Edge {
    fn value(&self, index: Uuid, direction: Direction, depth: u8) -> Json {
        let reference = |resource| Reference { index, resource }.value();
        json!({
            "assertion_id":self.id.to_string(), "asserting_ref":reference(self.asserting),
            "from":reference(self.from), "to":self.to.map(reference), "predicate":self.predicate,
            "status":self.status, "token":self.token, "direction":direction.name(), "depth":depth,
            "evidence_id":self.evidence.map(|id| id.to_string()), "line":self.line,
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
    view: &View,
    resource: Uuid,
    spec: &Spec<'_>,
    remaining: usize,
) -> Result<Vec<Edge>, Failure> {
    let rows = db.query(
        EDGES,
        &[
            &view.source,
            &resource,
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
                from: row.try_get(1)?,
                predicate: row.try_get(2)?,
                status,
                token: row.try_get(4)?,
                to: if matches == 1 { row.try_get(7)? } else { None },
                asserting: row.try_get(8)?,
                evidence: row.try_get(9)?,
                line: row.try_get(10)?,
            })
        })
        .collect::<Result<Vec<_>, postgres::Error>>()
        .map_err(Into::into)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    depth: u8,
    seed: Uuid,
    incident_direction: Option<Direction>,
    predicate: String,
    other: Option<Uuid>,
    direction: Direction,
    id: Uuid,
}

pub(super) fn related(
    db: &mut impl GenericClient,
    view: &View,
    reference: Reference,
    spec: &Spec<'_>,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    if reference.index != view.index {
        return super::query::empty_page(page.cursor);
    }
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let mut total_work = 0;
    let mut entries = Vec::new();
    let mut visited = BTreeSet::from([reference.resource]);
    let mut emitted = BTreeSet::new();
    let mut todo = BTreeSet::from([(0, reference.resource)]);
    while let Some((depth, seed)) = todo.pop_first() {
        let mut incident = Vec::new();
        for edge in edges(db, view, seed, spec, MAX_EDGE_WORK - total_work)? {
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
