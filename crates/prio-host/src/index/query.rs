//! Bounded reads of the retained ledger. Every statement takes an already
//! authorized source ID, including statements that address an opaque object ID.

use hmac::{Hmac, KeyInit, Mac};
use postgres::{GenericClient, IsolationLevel, Row};
use serde_json::{Value as Json, json};
use sha2_current::Sha256;
use uuid::Uuid;

use super::related;
use crate::error::{HostError, arg_record};
use crate::modules::Context;
use crate::modules::db::{Failure, Session};

mod payload;

const MAX_PAGE: i64 = 100;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_LOCATOR_BYTES: usize = 4096;

pub(super) fn argument(problem: &str) -> HostError {
    HostError::new("host.bad_argument", problem)
}

pub(super) fn stale_cursor() -> HostError {
    HostError::new(
        "index.stale_cursor",
        "the authorized Index view has changed; restart the query",
    )
    .retryable()
}

fn record<'a>(
    args: &'a [Json],
    position: usize,
    call: &str,
    allowed: &[&str],
) -> Result<Option<&'a serde_json::Map<String, Json>>, HostError> {
    let fields = arg_record(args, position, call)?;
    if fields.is_some_and(|fields| fields.keys().any(|name| !allowed.contains(&name.as_str()))) {
        return Err(argument("the Index operation received an unknown field"));
    }
    Ok(fields)
}

pub(super) type Fields<'a> = Option<&'a serde_json::Map<String, Json>>;

pub(super) fn field<'a>(fields: Fields<'a>, name: &str) -> Option<&'a Json> {
    fields
        .and_then(|fields| fields.get(name))
        .filter(|value| !value.is_null())
}

pub(super) fn string<'a>(
    fields: Fields<'a>,
    name: &str,
    max: usize,
) -> Result<Option<&'a str>, HostError> {
    field(fields, name)
        .map(|value| {
            value
                .as_str()
                .filter(|text| !text.is_empty() && text.len() <= max && !text.contains('\0'))
                .ok_or_else(|| {
                    argument(&format!(
                        "'{name}' must be a nonempty string of at most {max} bytes"
                    ))
                })
        })
        .transpose()
}

fn flag(fields: Fields<'_>, name: &str) -> Result<bool, HostError> {
    match field(fields, name) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| argument(&format!("'{name}' must be a boolean"))),
    }
}

pub(super) fn number(fields: Fields<'_>, name: &str, max: i64) -> Result<Option<i64>, HostError> {
    field(fields, name)
        .map(|value| {
            value
                .as_i64()
                .filter(|n| (1..=max).contains(n))
                .ok_or_else(|| argument(&format!("'{name}' must be an integer from 1 to {max}")))
        })
        .transpose()
}

fn id(fields: Fields<'_>, name: &str) -> Result<Option<Uuid>, HostError> {
    string(fields, name, 36)?
        .map(|text| {
            Uuid::parse_str(text)
                .ok()
                .filter(|id| id.to_string() == text)
                .ok_or_else(|| argument(&format!("'{name}' must be a canonical UUID")))
        })
        .transpose()
}

#[derive(Clone, Copy)]
pub(super) struct Reference {
    pub(super) index: Uuid,
    pub(super) resource: Uuid,
}

impl Reference {
    fn parse(fields: Fields<'_>) -> Result<Self, HostError> {
        Ok(Self {
            index: id(fields, "index_id")?.ok_or_else(|| argument("'index_id' is required"))?,
            resource: id(fields, "resource_id")?
                .ok_or_else(|| argument("'resource_id' is required"))?,
        })
    }

    pub(super) fn value(self) -> Json {
        json!({"index_id": self.index.to_string(), "resource_id": self.resource.to_string()})
    }
}

struct Scope<'a> {
    requested: &'a str,
    namespace: &'a str,
    binding: &'a str,
}

impl<'a> Scope<'a> {
    fn authorize(
        fields: Fields<'a>,
        class: &str,
        context: &Context<'_>,
    ) -> Result<Self, HostError> {
        let requested =
            string(fields, "scope", 512)?.ok_or_else(|| argument("'scope' is required"))?;
        Self::authorize_name(requested, class, context)
    }

    fn authorize_name(
        requested: &'a str,
        class: &str,
        context: &Context<'_>,
    ) -> Result<Self, HostError> {
        let (namespace, binding) = requested
            .split_once('/')
            .filter(|(namespace, binding)| {
                requested.len() <= 512
                    && prio_lang::doc::is_name(namespace)
                    && !binding.is_empty()
                    && binding
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-@:".contains(&byte))
            })
            .ok_or_else(|| {
                argument("'scope' must name a namespace and a source separated by '/'")
            })?;
        context.authority.require(class, Some(requested))?;
        Ok(Self {
            requested,
            namespace,
            binding,
        })
    }
}

pub(super) struct View {
    pub(super) index: Uuid,
    epoch: Uuid,
    pub(super) source: Uuid,
    generation: Option<i64>,
    key: Vec<u8>,
    policy_mode: Uuid,
    reader_policy: Option<Uuid>,
}

impl View {
    fn open(
        db: &mut impl GenericClient,
        scope: &Scope<'_>,
        context: &Context<'_>,
        current: bool,
        history: bool,
    ) -> Result<Option<Self>, Failure> {
        let owner = context
            .document
            .and_then(std::path::Path::to_str)
            .unwrap_or_default();
        let digest = context
            .manifest
            .pointer("/source/sha256")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let row = db.query_one("select allowed, mode_revision, grant_revision from prio_index.read_policy($1,$2,$3,$4,$5,$6)",
            &[&scope.namespace, &scope.binding, &owner, &digest, &current, &history])?;
        if !row.try_get::<_, bool>(0)? {
            return Err(HostError::new(
                "index.policy_denied",
                "the Index policy did not authorize this operation",
            )
            .into());
        }
        let policy_mode = row.try_get(1)?;
        let reader_policy = row.try_get(2)?;
        let row = db.query_one(
            "select i.id, i.serving_epoch, s.id, greatest(s.last_publication, s.last_projection), i.cursor_key, (b.phase = 5 and g.phase = 2)
                , (select array(select checksum from prio_migrations where set_name = $3 order by version))
             from prio_index.instance i cross join prio_index.legacy_backfill b
             cross join prio_index.relationship_backfill g
             left join prio_index.source s on s.namespace = $1 and s.binding = $2
             where i.singleton and b.singleton and g.singleton",
            &[&scope.namespace, &scope.binding, &super::schema::SET],
        )?;
        if !row.try_get::<_, bool>(5)? {
            return Err(HostError::new(
                "index.unavailable",
                "retained Index migration is incomplete",
            )
            .retryable()
            .into());
        }
        let checked: Vec<String> = row.try_get(6)?;
        let supported = super::schema::checksums();
        if checked.as_slice() != supported {
            let reason = if checked.len() > supported.len() {
                "the Index was set up by a newer host"
            } else {
                "the retained Index migration ledger does not match this host"
            };
            return Err(HostError::new("index.unavailable", reason).into());
        }
        let Some(source) = row.try_get(2)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            index: row.try_get(0)?,
            epoch: row.try_get(1)?,
            source,
            generation: row.try_get(3)?,
            key: row.try_get(4)?,
            policy_mode,
            reader_policy,
        }))
    }
}

pub(super) struct Page<'a> {
    pub(super) limit: i64,
    pub(super) cursor: Option<&'a str>,
}

impl<'a> Page<'a> {
    fn parse(args: &'a [Json], position: usize, call: &str) -> Result<Self, HostError> {
        let fields = record(args, position, call, &["limit", "cursor"])?;
        Ok(Self {
            limit: number(fields, "limit", MAX_PAGE)?.unwrap_or(20),
            cursor: string(fields, "cursor", 256)?,
        })
    }
}

pub(super) struct Cursor<'a> {
    key: &'a [u8],
    binding: Vec<u8>,
}

type Signature = Hmac<Sha256>;

impl<'a> Cursor<'a> {
    fn bind(
        view: &'a View,
        scope: &Scope<'_>,
        operation: &str,
        criteria: &Json,
        context: &Context<'_>,
    ) -> Result<Self, HostError> {
        Self::bind_at(view, scope, operation, criteria, context, view.generation)
    }

    fn bind_at(
        view: &'a View,
        scope: &Scope<'_>,
        operation: &str,
        criteria: &Json,
        context: &Context<'_>,
        generation: Option<i64>,
    ) -> Result<Self, HostError> {
        let document = context
            .document
            .and_then(std::path::Path::to_str)
            .ok_or_else(|| {
                HostError::new(
                    "host.unavailable",
                    "paged Index reads need a host-identified source document",
                )
            })?;
        let binding = json!([
            1,
            view.index.to_string(),
            view.epoch.to_string(),
            view.source.to_string(),
            generation,
            view.policy_mode.to_string(),
            view.reader_policy.map(|revision| revision.to_string()),
            scope.requested,
            operation,
            criteria,
            document,
            context.manifest.pointer("/source/sha256"),
            context.manifest.get("build_key"),
            context.manifest.pointer("/program/subagent/name"),
        ])
        .to_string()
        .into_bytes();
        Ok(Self {
            key: &view.key,
            binding,
        })
    }

    fn signature(&self, position: &[u8]) -> Signature {
        let mut mac =
            <Signature as KeyInit>::new_from_slice(self.key).expect("HMAC accepts any key length");
        mac.update(&self.binding);
        mac.update(&[0]);
        mac.update(position);
        mac
    }

    fn encode(&self, position: &Json) -> String {
        use std::fmt::Write as _;
        let bytes = position.to_string().into_bytes();
        let mac = self.signature(&bytes).finalize().into_bytes();
        let mut cursor = String::with_capacity((mac.len() + bytes.len()) * 2);
        for byte in mac.iter().chain(&bytes) {
            write!(&mut cursor, "{byte:02x}").expect("writing to a string succeeds");
        }
        cursor
    }

    pub(super) fn decode(&self, token: &str) -> Result<Json, HostError> {
        if token.len() <= 64
            || !token.len().is_multiple_of(2)
            || !token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(argument("the Index cursor has an invalid encoding"));
        }
        let bytes: Vec<u8> = (0..token.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&token[at..at + 2], 16).expect("validated hexadecimal"))
            .collect();
        let (signature, position) = bytes.split_at(32);
        self.signature(position)
            .verify_slice(signature)
            .map_err(|_| stale_cursor())?;
        serde_json::from_slice(position)
            .map_err(|_| argument("the Index cursor has an invalid position"))
    }
}

fn cursor_id(value: Option<&Json>) -> Result<Option<Uuid>, HostError> {
    value
        .map(|item| {
            item.as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| argument("the Index cursor has an invalid position"))
        })
        .transpose()
}

pub(super) fn finish_page<T>(
    mut rows: Vec<T>,
    limit: i64,
    cursor: &Cursor<'_>,
    position: impl Fn(&T) -> Json,
    item: impl Fn(T) -> Json,
) -> Json {
    let next = if rows.len() > limit as usize {
        rows.pop();
        rows.last().map(|row| cursor.encode(&position(row)))
    } else {
        None
    };
    let items = rows.into_iter().map(item).collect::<Vec<_>>();
    json!({"items":items, "next":next})
}

pub(super) fn empty_page(previous: Option<&str>) -> Result<Json, Failure> {
    if previous.is_some() {
        return Err(stale_cursor().into());
    }
    Ok(json!({"items":[], "next":null}))
}

const GET: &str = "select r.kind, c.locator, c.presence, c.outcome, c.classification,
        c.revision_sequence, v.sequence, encode(v.sha256, 'hex'), v.bytes, v.content_state,
        ($5 is true and octet_length(p.body) > $6) as payload_limited,
        case when $5 and octet_length(p.body) <= $6 then p.body end,
        not c.fresh or (s.connector <> 'checked-document' and a.publication is distinct from s.last_publication),
        floor(extract(epoch from case when $4 is null then a.retrieved_at else (
            select verified.retrieved_at from prio_index.acquisition verified
            where verified.resource_id = r.id and verified.revision_sequence = $4
                and verified.outcome = 'read' and verified.retrieved_at is not null
            order by verified.publication, verified.id limit 1
        ) end))::bigint,
        entity.kind, entity.namespace, entity.name, entity.line, entity.properties, entity.version
     from prio_index.resource r
     join prio_index.source s on s.id = r.source_id
     join prio_index.resource_current c on c.resource_id = r.id
     left join prio_index.acquisition a on a.id = c.last_verified_acquisition
     left join prio_index.revision v on v.resource_id = r.id and v.sequence = coalesce($4, c.revision_sequence)
     left join prio_index.payload p on p.id = v.payload_id
     left join lateral (
         select e.entity_id, e.kind, e.namespace, e.name, e.line, e.properties, x.version
         from prio_index.entity_version e
         join prio_index.extraction x on x.id = e.extraction_id and x.resource_id = r.id
         where e.resource_id = r.id and e.entity_id = $7::uuid
             and x.revision_sequence = v.sequence and v.content_state <> 'expired'
             and ($4 is not null or exists (
                 select from prio_index.active_extraction a
                 where a.resource_id = r.id and a.extraction_id = x.id))
         order by x.version desc, x.recorded_at desc, x.id limit 1
     ) entity on true
     where r.source_id = $1 and r.id = $2 and ($3 or c.presence <> 'deleted')
       and ($4::bigint is null or v.sequence is not null)
       and ($7 is null or entity.entity_id is not null)";

fn get(
    db: &mut impl GenericClient,
    view: &View,
    target: related::Root,
    revision: Option<i64>,
    payload: bool,
) -> Result<Json, Failure> {
    let reference = target.reference;
    if reference.index != view.index {
        return Ok(Json::Null);
    }
    let Some(row) = db.query_opt(
        GET,
        &[
            &view.source,
            &reference.resource,
            &revision.is_some(),
            &revision,
            &payload,
            &(MAX_PAYLOAD_BYTES as i32),
            &target.entity,
        ],
    )?
    else {
        return Ok(Json::Null);
    };
    let mut result = json!({
        "ref": target.value(), "kind": row.try_get::<_, String>(0)?,
        "locator":row.try_get::<_, String>(1)?, "presence":row.try_get::<_, String>(2)?,
        "outcome":row.try_get::<_, String>(3)?, "classification":row.try_get::<_, String>(4)?,
        "current_revision":row.try_get::<_, Option<i64>>(5)?, "revision":row.try_get::<_, Option<i64>>(6)?,
        "sha256":row.try_get::<_, Option<String>>(7)?, "bytes":row.try_get::<_, Option<i64>>(8)?,
        "content_state":row.try_get::<_, Option<String>>(9)?, "payload_limited":row.try_get::<_, Option<bool>>(10)?.unwrap_or(false),
        "payload":row.try_get::<_, Option<String>>(11)?, "stale":row.try_get::<_, bool>(12)?, "acquired_at":row.try_get::<_, Option<i64>>(13)?,
    });
    if target.entity.is_some() {
        result["kind"] = json!(row.try_get::<_, String>(14)?);
        result["namespace"] = json!(row.try_get::<_, String>(15)?);
        result["name"] = json!(row.try_get::<_, String>(16)?);
        result["line"] = json!(row.try_get::<_, Option<i32>>(17)?);
        result["data"] = row.try_get(18)?;
        result["extractor_version"] = json!(row.try_get::<_, i32>(19)?);
        result["origin"] = json!("source-derived");
    }
    Ok(result)
}

const QUERY: &str = "select r.id, r.kind, c.locator, c.presence, c.outcome, c.classification,
        c.revision_sequence, not c.fresh or (s.connector <> 'checked-document' and a.publication is distinct from s.last_publication) as stale
     from prio_index.resource r
     join prio_index.source s on s.id = r.source_id
     join prio_index.resource_current c on c.resource_id = r.id
     left join prio_index.acquisition a on a.id = c.last_verified_acquisition
     where r.source_id = $1 and ($2::text is null or r.kind = $2)
       and ($3::text is null or c.locator_fingerprint = sha256(convert_to($3, 'UTF8')) and c.locator collate \"C\" = $3)
       and ($4::uuid is null or r.id = $4)
       and ($5 or (c.presence = 'present' and c.fresh and
           (s.connector = 'checked-document' or a.publication = s.last_publication)))
       and c.presence <> 'deleted'
       and ($6::uuid is null or (c.locator collate \"C\", r.id) > (
           select position.locator collate \"C\", prior.id
           from prio_index.resource prior
           join prio_index.resource_current position on position.resource_id = prior.id
           where prior.source_id = $1 and prior.id = $6))
     order by c.locator collate \"C\", r.id limit $7";

struct Filter<'a> {
    kind: Option<&'a str>,
    locator: Option<&'a str>,
    resource: Option<Uuid>,
    stale: bool,
}

impl<'a> Filter<'a> {
    fn criteria(&self) -> Json {
        json!([
            self.kind,
            self.locator,
            self.resource.map(|id| id.to_string()),
            self.stale
        ])
    }

    fn parse(fields: Fields<'a>) -> Result<Self, HostError> {
        let mode = string(fields, "mode", 16)?.ok_or_else(|| argument("'mode' is required"))?;
        let kind = string(fields, "kind", 16)?;
        if kind
            .is_some_and(|kind| !matches!(kind, "document" | "record" | "schema" | "observation"))
        {
            return Err(argument("unknown Index resource kind"));
        }
        let locator = string(fields, "locator", MAX_LOCATOR_BYTES)?;
        let resource = id(fields, "resource_id")?;
        match mode {
            "structured" | "full-text" => (),
            "exact" if locator.is_some() || resource.is_some() => (),
            "exact" => return Err(argument("an exact query needs a locator or resource ID")),
            _ => {
                return Err(argument(
                    "'mode' must be 'exact', 'structured' or 'full-text'",
                ));
            }
        }
        Ok(Self {
            kind,
            locator,
            resource,
            stale: flag(fields, "stale")?,
        })
    }
}

fn query(
    db: &mut impl GenericClient,
    view: &View,
    filter: Filter<'_>,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let resource = cursor_id(position.as_ref())?;
    let rows = db.query(
        QUERY,
        &[
            &view.source,
            &filter.kind,
            &filter.locator,
            &filter.resource,
            &filter.stale,
            &resource,
            &(page.limit + 1),
        ],
    )?;
    let entries = rows.iter().map(|row| {
        let id = row.try_get::<_, Uuid>(0)?;
        let locator = row.try_get::<_, String>(2)?;
        let item = json!({
            "ref":Reference {index:view.index, resource:id}.value(), "kind":row.try_get::<_, String>(1)?,
            "locator":locator, "presence":row.try_get::<_, String>(3)?, "outcome":row.try_get::<_, String>(4)?,
            "classification":row.try_get::<_, String>(5)?, "revision":row.try_get::<_, Option<i64>>(6)?,
            "stale":row.try_get::<_, bool>(7)?,
        });
        Ok((json!(id.to_string()), item))
    }).collect::<Result<Vec<_>, postgres::Error>>()?;
    Ok(finish_page(
        entries,
        page.limit,
        cursor,
        |entry| entry.0.clone(),
        |entry| entry.1,
    ))
}

// Search uses the existing bounded vector as a projection of the retained
// document. Bind the eligible resource to its exact verified acquisition,
// root and legacy locator before applying ranking. Keep the compatibility
// locator probe parameterized by both keys of the original unique index.
// That lookup uses the original column's default collation.
const SEARCH: &str = "with terms as (select websearch_to_tsquery('simple'::regconfig, $2) as query),
     visible as materialized (
         select c.resource_id, c.locator, c.classification, c.revision_sequence,
             s.legacy_id, root.scope_key, a.locator as observed_locator, a.legacy_scan_id
         from prio_index.resource_current c
         join prio_index.source s on s.id = c.source_id
         join prio_index.root root on root.id = c.root_id
         join prio_index.acquisition a on a.id = c.last_verified_acquisition
         join prio_index.active_extraction active on active.resource_id = c.resource_id and active.extractor = 'text'
         join prio_index.extraction extraction on extraction.id = active.extraction_id
             and extraction.revision_sequence = c.revision_sequence and extraction.version = $7 and extraction.status = 'ok'
         where c.source_id = $1 and c.presence = 'present' and c.fresh and a.publication = s.last_publication
             and ($3::text is null or c.locator_fingerprint = sha256(convert_to($3, 'UTF8')) and c.locator collate \"C\" = $3)
             and ($4::uuid is null or c.resource_id = $4)
     ), matched as materialized (
         select v.resource_id, v.locator, v.classification, v.revision_sequence,
             ts_rank(d.search, terms.query) as rank, d.truncated
         from terms, visible v
         join lateral (
             select d.search, octet_length(d.text) > 196608 as truncated
             from prio_index.documents d
             where d.source = v.legacy_id and d.path = v.observed_locator collate \"default\" and d.scope = v.scope_key
                 and d.verified_by = v.legacy_scan_id and d.state = 'present'
             limit 1
         ) d on true
         where numnode(terms.query) > 0 and d.search @@ terms.query
     )
     select item.resource_id, item.locator, item.classification, item.revision_sequence, item.rank, item.truncated
     from matched item left join matched previous on previous.resource_id = $5
     where $5::uuid is null or (-item.rank, item.locator collate \"C\", item.resource_id)
         > (-previous.rank, previous.locator collate \"C\", previous.resource_id)
     order by item.rank desc, item.locator collate \"C\", item.resource_id limit $6";

fn search(
    db: &mut impl GenericClient,
    view: &View,
    filter: Filter<'_>,
    terms: &str,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let resource = cursor_id(position.as_ref())?;
    let version = super::extract::version_of("text")
        .expect("the text extractor is registered")
        .1 as i32;
    let entries = db.query(SEARCH, &[&view.source, &terms, &filter.locator, &filter.resource, &resource, &(page.limit + 1), &version])?
        .into_iter().map(|row| {
            let id = row.try_get::<_, Uuid>(0)?;
            Ok((json!(id.to_string()), json!({
                "ref": Reference { index: view.index, resource: id }.value(),
                "kind": "document", "locator":row.try_get::<_, String>(1)?,
                "classification":row.try_get::<_, String>(2)?, "revision":row.try_get::<_, i64>(3)?,
                "rank":row.try_get::<_, f32>(4)?, "truncated":row.try_get::<_, bool>(5)?,
            })))
        }).collect::<Result<Vec<_>, postgres::Error>>()?;
    let mut result = finish_page(
        entries,
        page.limit,
        cursor,
        |entry| entry.0.clone(),
        |entry| entry.1,
    );
    result["ranking_profile"] = json!("simple-websearch-prefix-1");
    Ok(result)
}

fn resolve(
    db: &mut impl GenericClient,
    view: &View,
    kind: &str,
    locator: &str,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    let selector = Filter {
        kind: Some(kind),
        locator: Some(locator),
        resource: None,
        stale: false,
    };
    let mut page_value = query(db, view, selector, page, cursor)?;
    // Candidate status is an attribute of the authorized selector, not of
    // the requested page. Count only up to the point needed to distinguish it.
    let first = Page {
        limit: 2,
        cursor: None,
    };
    let selector = Filter {
        kind: Some(kind),
        locator: Some(locator),
        resource: None,
        stale: false,
    };
    let candidates = query(db, view, selector, &first, cursor)?;
    let status = match candidates["items"].as_array().map(Vec::len) {
        None | Some(0) => "missing",
        Some(1) => "unique",
        _ => "ambiguous",
    };
    page_value["status"] = json!(status);
    Ok(page_value)
}

const HISTORY: &str = "select v.sequence, encode(v.sha256, 'hex'), v.bytes, v.content_state
     from prio_index.resource r join prio_index.revision v on v.resource_id = r.id
     where r.source_id = $1 and r.id = $2 and ($3::bigint is null or v.sequence < $3)
     order by v.sequence desc limit $4";

const PROVENANCE: &str =
    "select a.id, a.publication, a.revision_sequence, a.locator, a.provider_revision,
        a.retrieved_at::text, a.outcome, a.classification, a.origin
     from prio_index.resource r join prio_index.acquisition a on a.resource_id = r.id
     where r.source_id = $1 and r.id = $2 and ($3::uuid is null or (a.publication, a.id) < (
           select prior.publication, prior.id from prio_index.acquisition prior
           where prior.resource_id = r.id and prior.id = $3))
     order by a.publication desc, a.id desc limit $4";

fn history_row(row: &Row) -> Result<(Json, Json), postgres::Error> {
    let sequence = row.try_get::<_, i64>(0)?;
    Ok((
        json!(sequence),
        json!({"revision":sequence,
            "sha256":row.try_get::<_, Option<String>>(1)?, "bytes":row.try_get::<_, Option<i64>>(2)?,
            "content_state":row.try_get::<_, String>(3)?,
        }),
    ))
}

fn provenance_row(row: &Row) -> Result<(Json, Json), postgres::Error> {
    let id = row.try_get::<_, Uuid>(0)?.to_string();
    Ok((
        json!(id),
        json!({"evidence_id":id,
            "revision":row.try_get::<_, Option<i64>>(2)?, "locator":row.try_get::<_, String>(3)?,
            "provider_revision":row.try_get::<_, Option<String>>(4)?, "retrieved_at":row.try_get::<_, Option<String>>(5)?,
            "outcome":row.try_get::<_, String>(6)?, "classification":row.try_get::<_, String>(7)?,
            "origin":row.try_get::<_, String>(8)?,
        }),
    ))
}

fn evidence(
    db: &mut impl GenericClient,
    view: &View,
    reference: Reference,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
    provenance: bool,
) -> Result<Json, Failure> {
    if reference.index != view.index {
        return empty_page(page.cursor);
    }
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let limit = page.limit + 1;
    let entries = if provenance {
        let acquisition = cursor_id(position.as_ref())?;
        db.query(
            PROVENANCE,
            &[&view.source, &reference.resource, &acquisition, &limit],
        )?
        .iter()
        .map(provenance_row)
        .collect::<Result<Vec<_>, _>>()?
    } else {
        let sequence = position.as_ref().and_then(Json::as_i64);
        db.query(
            HISTORY,
            &[&view.source, &reference.resource, &sequence, &limit],
        )?
        .iter()
        .map(history_row)
        .collect::<Result<Vec<_>, _>>()?
    };
    Ok(finish_page(
        entries,
        page.limit,
        cursor,
        |entry| entry.0.clone(),
        |entry| entry.1,
    ))
}

const STATUS: &str = "select a.public_ref, a.status,
        floor(extract(epoch from a.started_at))::bigint,
        floor(extract(epoch from a.ended_at))::bigint,
        a.complete, a.seen, a.added, a.changed, a.unchanged, a.deleted, a.unreadable, a.unconfirmed
     from prio_index.source s
     join prio_index.scans a on a.source = s.legacy_id
     join prio_index.publication p on p.legacy_scan_id = a.id
     where s.id = $1 and a.status <> 'running' and ($2::text is null or a.status = $2)
       and ($3::uuid is null or a.id < (select prior.id from prio_index.scans prior
         where prior.source = s.legacy_id and prior.public_ref = $3))
     order by a.id desc limit $4";

fn status(
    db: &mut impl GenericClient,
    view: &View,
    state: Option<&str>,
    page: &Page<'_>,
    cursor: &Cursor<'_>,
) -> Result<Json, Failure> {
    let position = page.cursor.map(|token| cursor.decode(token)).transpose()?;
    let attempt = cursor_id(position.as_ref())?;
    let entries = db.query(STATUS, &[&view.source, &state, &attempt, &(page.limit + 1)])?
        .into_iter().map(|row| {
            let id = row.try_get::<_, Uuid>(0)?.to_string();
            Ok((json!(id), json!({
                "attempt_id":id, "status":row.try_get::<_, String>(1)?,
                "started_at":row.try_get::<_, i64>(2)?, "ended_at":row.try_get::<_, i64>(3)?,
                "complete":row.try_get::<_, Option<bool>>(4)?, "seen":row.try_get::<_, i64>(5)?,
                "added":row.try_get::<_, i64>(6)?, "changed":row.try_get::<_, i64>(7)?,
                "unchanged":row.try_get::<_, i64>(8)?, "deleted":row.try_get::<_, i64>(9)?,
                "unreadable":row.try_get::<_, i64>(10)?, "unconfirmed":row.try_get::<_, i64>(11)?,
            })))
        }).collect::<Result<Vec<_>, postgres::Error>>()?;
    Ok(finish_page(
        entries,
        page.limit,
        cursor,
        |entry| entry.0.clone(),
        |entry| entry.1,
    ))
}

pub(crate) struct Request<'a> {
    scope: Scope<'a>,
    operation: Operation<'a>,
}

enum Operation<'a> {
    Get(related::Root, Option<i64>, bool),
    Payload(payload::Request<'a>),
    Query(Filter<'a>, Page<'a>),
    Search(Filter<'a>, &'a str, Page<'a>),
    Resolve(&'a str, String, Page<'a>),
    Evidence(Reference, Page<'a>, bool),
    Related(related::Root, related::Spec<'a>, Vec<Scope<'a>>, Page<'a>),
    Status(Option<&'a str>, Page<'a>),
}

impl<'a> Request<'a> {
    pub(crate) fn parse(
        call: &str,
        args: &'a [Json],
        context: &Context<'_>,
    ) -> Result<Self, HostError> {
        let (scope, operation) = match call {
            "index.query" => {
                let spec = record(
                    args,
                    0,
                    call,
                    &[
                        "scope",
                        "mode",
                        "kind",
                        "locator",
                        "resource_id",
                        "stale",
                        "text",
                    ],
                )?;
                let scope = Scope::authorize(spec, "index.query", context)?;
                let filter = Filter::parse(spec)?;
                let page = Page::parse(args, 1, call)?;
                let terms = string(spec, "text", 1024)?;
                let operation = if string(spec, "mode", 16)? == Some("full-text") {
                    if filter.stale || filter.kind.is_some_and(|kind| kind != "document") {
                        return Err(argument("full-text matches eligible documents"));
                    }
                    let terms = terms.ok_or_else(|| argument("full-text mode requires 'text'"))?;
                    Operation::Search(filter, terms, page)
                } else {
                    if terms.is_some() {
                        return Err(argument("'text' requires full-text mode"));
                    }
                    Operation::Query(filter, page)
                };
                (scope, operation)
            }
            "index.resolve" => {
                let selector = record(args, 0, call, &["scope", "kind", "name"])?;
                let scope = Scope::authorize(selector, "index.query", context)?;
                let kind = string(selector, "kind", 8)?
                    .filter(|kind| matches!(*kind, "record" | "schema"))
                    .ok_or_else(|| argument("'kind' must be 'record' or 'schema'"))?;
                let name = string(selector, "name", 256)?
                    .filter(|name| prio_lang::doc::is_name(name))
                    .ok_or_else(|| argument("'name' must be a checked declaration name"))?;
                (
                    scope,
                    Operation::Resolve(kind, format!("{kind}:{name}"), Page::parse(args, 1, call)?),
                )
            }
            "index.status" => {
                let options = record(args, 0, call, &["scope", "status"])?;
                let scope = Scope::authorize(options, "index.query", context)?;
                let state = string(options, "status", 16)?;
                if state.is_some_and(|state| !matches!(state, "complete" | "partial" | "failed")) {
                    return Err(argument("'status' must be complete, partial or failed"));
                }
                (scope, Operation::Status(state, Page::parse(args, 1, call)?))
            }
            "index.get" => {
                let reference = record(args, 0, call, &["index_id", "resource_id", "entity_id"])?;
                let target = related::Root {
                    reference: Reference::parse(reference)?,
                    entity: id(reference, "entity_id")?,
                };
                let options = record(args, 1, call, &["scope", "revision", "payload"])?;
                let revision = number(options, "revision", i64::MAX)?;
                let scope = Scope::authorize(options, "index.query", context)?;
                if revision.is_some() {
                    context
                        .authority
                        .require("index.history", Some(scope.requested))?;
                }
                (
                    scope,
                    Operation::Get(target, revision, flag(options, "payload")?),
                )
            }
            payload::CALL => {
                let reference =
                    Reference::parse(record(args, 0, call, &["index_id", "resource_id"])?)?;
                let options = record(args, 1, call, &["scope", "revision", "limit", "cursor"])?;
                let scope = Scope::authorize(options, "index.query", context)?;
                context
                    .authority
                    .require("index.history", Some(scope.requested))?;
                (
                    scope,
                    Operation::Payload(payload::Request::parse(reference, options)?),
                )
            }
            "index.related" => {
                let root = record(args, 0, call, &["index_id", "resource_id", "entity_id"])?;
                let root = related::Root {
                    reference: Reference::parse(root)?,
                    entity: id(root, "entity_id")?,
                };
                let fields = record(
                    args,
                    1,
                    call,
                    &[
                        "scope",
                        "scopes",
                        "mode",
                        "direction",
                        "depth",
                        "predicates",
                    ],
                )?;
                let scope = Scope::authorize(fields, "index.query", context)?;
                let additional = field(fields, "scopes")
                    .map(|extra| {
                        let extra = extra
                            .as_array()
                            .filter(|items| items.len() <= 7)
                            .ok_or_else(|| {
                                argument("'scopes' must hold at most seven additional scope names")
                            })?;
                        let mut granted = Vec::new();
                        for entry in extra {
                            let name = entry
                                .as_str()
                                .ok_or_else(|| argument("each additional scope must be a name"))?;
                            let checked = Scope::authorize_name(name, "index.query", context)?;
                            if name != scope.requested {
                                granted.push(checked);
                            }
                        }
                        granted.sort_unstable_by_key(|scope| scope.requested);
                        granted.dedup_by_key(|scope| scope.requested);
                        Ok::<_, HostError>(granted)
                    })
                    .transpose()?
                    .unwrap_or_default();
                (
                    scope,
                    Operation::Related(
                        root,
                        related::Spec::parse(fields)?,
                        additional,
                        Page::parse(args, 2, call)?,
                    ),
                )
            }
            "index.history" | "index.provenance" => {
                let fields = record(args, 0, call, &["index_id", "resource_id", "scope"])?;
                let scope = Scope::authorize(fields, "index.history", context)?;
                let reference = Reference::parse(fields)?;
                (
                    scope,
                    Operation::Evidence(
                        reference,
                        Page::parse(args, 1, call)?,
                        call == "index.provenance",
                    ),
                )
            }
            _ => return Err(argument("unknown retained Index operation")),
        };
        Ok(Self { scope, operation })
    }

    pub(crate) fn execute(
        self,
        call: &str,
        context: &Context<'_>,
        session: &mut Session,
    ) -> Result<Json, HostError> {
        session
            .run(context.cancel, |client| {
                let mut db = client
                    .build_transaction()
                    .read_only(true)
                    .isolation_level(IsolationLevel::RepeatableRead)
                    .start()?;
                let history_only = matches!(&self.operation, Operation::Evidence(..));
                let requested_history = history_only
                    || matches!(
                        &self.operation,
                        Operation::Get(_, Some(_), _) | Operation::Payload(_)
                    );
                let view = View::open(
                    &mut db,
                    &self.scope,
                    context,
                    !history_only,
                    requested_history,
                )?;
                let result = match (self.operation, view) {
                    (Operation::Get(reference, revision, payload), Some(view)) => {
                        get(&mut db, &view, reference, revision, payload)?
                    }
                    (Operation::Get(..), None) => Json::Null,
                    (Operation::Payload(request), Some(view)) => {
                        request.read(&mut db, &view, &self.scope, context)?
                    }
                    (Operation::Payload(request), None) => request.absent()?,
                    (Operation::Query(filter, page), Some(view)) => {
                        let cursor =
                            Cursor::bind(&view, &self.scope, call, &filter.criteria(), context)?;
                        query(&mut db, &view, filter, &page, &cursor)?
                    }
                    (Operation::Search(filter, terms, page), Some(view)) => {
                        let criteria = json!(["full-text", filter.criteria(), terms]);
                        let cursor = Cursor::bind(&view, &self.scope, call, &criteria, context)?;
                        search(&mut db, &view, filter, terms, &page, &cursor)?
                    }
                    (Operation::Search(_, _, page), None) => {
                        let mut empty = empty_page(page.cursor)?;
                        empty["ranking_profile"] = json!("simple-websearch-prefix-1");
                        empty
                    }
                    (Operation::Status(state, page), Some(view)) => {
                        let cursor =
                            Cursor::bind(&view, &self.scope, call, &json!(state), context)?;
                        status(&mut db, &view, state, &page, &cursor)?
                    }
                    (Operation::Status(_, page), None) => empty_page(page.cursor)?,
                    (Operation::Resolve(kind, locator, page), Some(view)) => {
                        let cursor = Cursor::bind(
                            &view,
                            &self.scope,
                            call,
                            &json!([kind, locator]),
                            context,
                        )?;
                        resolve(&mut db, &view, kind, &locator, &page, &cursor)?
                    }
                    (Operation::Resolve(_, _, page), None) => {
                        let mut empty = empty_page(page.cursor)?;
                        empty["status"] = json!("missing");
                        empty
                    }
                    (Operation::Evidence(reference, page, which), Some(view)) => {
                        let cursor =
                            Cursor::bind(&view, &self.scope, call, &reference.value(), context)?;
                        evidence(&mut db, &view, reference, &page, &cursor, which)?
                    }
                    (Operation::Related(root, spec, additional, page), Some(view)) => {
                        let mut sources = vec![view.source];
                        let mut authorities = Vec::new();
                        for scope in additional {
                            let scoped = View::open(&mut db, &scope, context, true, false)?;
                            if let Some(extra_view) = scoped {
                                sources.push(extra_view.source);
                                authorities.push(json!([
                                    scope.requested,
                                    extra_view.source.to_string(),
                                    extra_view.generation,
                                    extra_view
                                        .reader_policy
                                        .map(|revision| revision.to_string())
                                ]));
                            } else {
                                authorities.push(json!([scope.requested, null]));
                            }
                        }
                        let criteria = json!([root.value(), spec.criteria(), authorities]);
                        let cursor = Cursor::bind(&view, &self.scope, call, &criteria, context)?;
                        related::related(&mut db, &view, root, &sources, &spec, &page, &cursor)?
                    }
                    (
                        Operation::Query(_, page)
                        | Operation::Evidence(_, page, _)
                        | Operation::Related(_, _, _, page),
                        None,
                    ) => empty_page(page.cursor)?,
                };
                db.commit()?;
                Ok(result)
            })
            .map_err(|error| match error.kind.as_str() {
                "db.unavailable" => {
                    HostError::new("index.unavailable", "the Index could not be reached")
                        .retryable()
                }
                kind if kind.starts_with("db.") => {
                    HostError::new("index.error", "the Index could not read the retained view")
                }
                _ => error,
            })
    }
}
