//! Bounded reads of the text retained for one exact resource revision.

use postgres::GenericClient;
use serde_json::{Value as Json, json};
use uuid::Uuid;

use super::{
    Cursor, Fields, MAX_PAYLOAD_BYTES, Reference, Scope, View, argument, number, stale_cursor,
    string,
};
use crate::error::HostError;
use crate::modules::Context;
use crate::modules::db::Failure;

const MIN_PART_BYTES: i64 = 4;
pub(super) const CALL: &str = "index.payload";

const REVISION: &str = "select v.content_state, v.bytes, p.id, p.bytes, encode(p.sha256, 'hex'),
        p.encoding, p.disclosure_domain, s.classification, c.classification,
        session_user::text, (select oid::text from pg_catalog.pg_roles where rolname = session_user)
     from prio_index.resource r
     join prio_index.source s on s.id = r.source_id
     join prio_index.resource_current c on c.resource_id = r.id
     join prio_index.revision v on v.resource_id = r.id and v.sequence = $3
     left join prio_index.payload p on p.id = v.payload_id
     where r.source_id = $1 and r.id = $2";

// A character window preserves UTF-8 boundaries and keeps PostgreSQL's
// result bounded even before the host enforces the strictly smaller byte
// limit on the UTF-8 bytes that reach the program.
const WINDOW: &str =
    "select substring(body from $2 + 1 for $3) from prio_index.payload where id = $1";

pub(super) struct Request<'a> {
    reference: Reference,
    revision: i64,
    limit: i32,
    token: Option<&'a str>,
}

impl<'a> Request<'a> {
    pub(super) fn parse(reference: Reference, fields: Fields<'a>) -> Result<Self, HostError> {
        let revision = number(fields, "revision", i64::MAX)?
            .ok_or_else(|| argument("'revision' is required for a payload part"))?;
        let max = MAX_PAYLOAD_BYTES as i64;
        let limit = number(fields, "limit", max)?.unwrap_or(max);
        if limit < MIN_PART_BYTES {
            return Err(argument("the Index payload byte limit must be at least 4"));
        }
        Ok(Self {
            reference,
            revision,
            limit: limit as i32,
            token: string(fields, "cursor", 256)?,
        })
    }

    pub(super) fn absent(&self) -> Result<Json, Failure> {
        if self.token.is_some() {
            Err(stale_cursor().into())
        } else {
            Ok(Json::Null)
        }
    }

    pub(super) fn read(
        self,
        db: &mut impl GenericClient,
        view: &View,
        scope: &Scope<'_>,
        context: &Context<'_>,
    ) -> Result<Json, Failure> {
        if self.reference.index != view.index {
            return self.absent();
        }
        let Some(row) = db.query_opt(
            REVISION,
            &[&view.source, &self.reference.resource, &self.revision],
        )?
        else {
            return self.absent();
        };
        let state: &str = row.try_get(0)?;
        let Some(id) = row
            .try_get::<_, Option<Uuid>>(2)?
            .filter(|_| state == "retained")
        else {
            if self.token.is_some() {
                return Err(stale_cursor().into());
            }
            return Ok(json!({
                "ref": self.reference.value(), "revision": self.revision,
                "content_state": state, "bytes": row.try_get::<_, Option<i64>>(1)?,
                "offset": 0, "text": null, "next": null,
            }));
        };
        let total: i64 = row.try_get(3)?;
        let binding = json!([
            self.reference.value(),
            self.revision,
            self.limit,
            id.to_string(),
            total,
            row.try_get::<_, String>(4)?,
            row.try_get::<_, String>(5)?,
            row.try_get::<_, String>(6)?,
            row.try_get::<_, String>(7)?,
            row.try_get::<_, String>(8)?,
            row.try_get::<_, String>(9)?,
            row.try_get::<_, Option<String>>(10)?,
        ]);
        let cursor = Cursor::bind_at(view, scope, CALL, &binding, context, None)?;
        let (offset, start_character) = match self.token {
            Some(token) => position(&cursor.decode(token)?, total)?,
            None => (0, 0),
        };
        let sample: String = db
            .query_one(WINDOW, &[&id, &start_character, &self.limit])?
            .try_get(0)?;
        let mut end = sample.len().min(self.limit as usize);
        while !sample.is_char_boundary(end) {
            end -= 1;
        }
        let text = &sample[..end];
        let next_offset = offset + end as i64;
        if next_offset > total || (text.is_empty() && offset < total) {
            return Err(HostError::new(
                "index.error",
                "the retained payload has inconsistent length",
            )
            .into());
        }
        let next = if next_offset < total {
            let next_character = start_character
                .checked_add(text.chars().count() as i32)
                .ok_or_else(|| {
                    HostError::new(
                        "index.error",
                        "the retained payload position is out of range",
                    )
                })?;
            Some(cursor.encode(&json!([next_offset, next_character])))
        } else {
            None
        };
        Ok(json!({
            "ref": self.reference.value(), "revision": self.revision, "content_state": state,
            "bytes": total, "offset": offset, "text": text, "next": next,
        }))
    }
}

fn position(value: &Json, total_bytes: i64) -> Result<(i64, i32), HostError> {
    if let Some([bytes, characters]) = value.as_array().map(Vec::as_slice)
        && let Some(bytes) = bytes
            .as_i64()
            .filter(|bytes| *bytes > 0 && *bytes < total_bytes)
        && let Some(characters) = characters
            .as_i64()
            .filter(|chars| *chars > 0 && *chars <= bytes)
        && let Ok(characters) = i32::try_from(characters)
        && characters < i32::MAX
    {
        return Ok((bytes, characters));
    }
    Err(argument("the Index payload cursor has an invalid position"))
}
