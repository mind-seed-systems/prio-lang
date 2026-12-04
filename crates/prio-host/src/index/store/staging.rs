//! Bounded, session-private preparation for one reconciliation attempt.
//!
//! Batches commit before the final publisher opens its transaction. No
//! persistent read uses this schema. Losing the pinned session discards the
//! stage and releases its locks without making any observations visible.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use postgres::{Client, Row, Statement};
use serde_json::{Value as Json, json};

use super::{ScanPlan, extract, outcome_columns, sha256_hex, without_nul};
use crate::error::HostError;
use crate::index::extract::Body;
use crate::index::scan_fs::{Entry, Unread};
use crate::modules::db::Failure;
use crate::modules::github::IndexObservation;

const ITEM_LIMIT: usize = 100_000;
const BYTE_LIMIT: usize = 256 << 20;
const TIME_LIMIT: u64 = 120;
pub(super) const FILE_BYTES: u64 = 16 << 20;
const BATCH_ITEMS: usize = 128;
const BATCH_BYTES: usize = 4 << 20;

const TABLES: &str = include_str!("staging.sql");
pub(super) const DISCARD: &str =
    "drop table if exists pg_temp.prio_scan_documents, pg_temp.prio_scan_observations";
const KNOWN: &str = "select d.id, d.path, d.state = 'present', d.sha256, d.scope, \
     coalesce((select jsonb_object_agg(x.extractor, x.version) from prio_index.extracts x \
     where x.document = d.id), '{}'::jsonb) \
     from prio_index.documents d where d.source = $1 and d.path = any($2)";
const STORE_DOCUMENTS: &str = "insert into pg_temp.prio_scan_documents \
     select $1, ordinal, path, scope, revision, retrieved_us, previous, present, comparable, unchanged, \
         status, reason, bytes, hash, body, extracts \
     from jsonb_to_recordset($2) as d(ordinal integer, path text, scope text, revision text, retrieved_us bigint, \
         previous bigint, present boolean, comparable boolean, unchanged boolean, status text, reason text, \
         bytes bigint, hash text, body text, extracts jsonb)";
const LOAD_DOCUMENTS: &str = "select path, scope, revision, to_timestamp(retrieved_us / 1000000.0), \
     previous, present, comparable, unchanged, status, reason, bytes, hash, body, extracts \
     from pg_temp.prio_scan_documents where batch = $1 order by ordinal";
const STORE_OBSERVATION: &str = "insert into pg_temp.prio_scan_observations \
     (ordinal, repository, kind, remote_key, key, state, revision, retrieved_at, data) \
     values ($1,$2,$3,$4,$5,$6,$7,$8,$9)";
pub(super) const PUBLISH_OBSERVATIONS: &str = "insert into prio_index.observations \
     (source, repository_id, kind, remote_key, key, state, remote_version, retrieved_at, scan, data) \
     select $1, repository, kind, remote_key, key, state, revision, retrieved_at, $2, data \
     from pg_temp.prio_scan_observations order by ordinal \
     on conflict (source, repository_id, kind, remote_key) do update set \
     key = excluded.key, state = excluded.state, remote_version = excluded.remote_version, \
     retrieved_at = excluded.retrieved_at, scan = excluded.scan, data = excluded.data";

fn budget(what: &str) -> Failure {
    HostError::new(
        "index.budget",
        format!("the reconciliation exceeded its {what} budget"),
    )
    .into()
}

pub(super) struct Budget {
    start: Instant,
    duration: Duration,
    item_limit: usize,
    byte_limit: usize,
    items: usize,
    input_bytes: usize,
    persisted_bytes: usize,
}

impl Budget {
    fn new(plan: &ScanPlan<'_>) -> Self {
        let (items, bytes, seconds) = plan
            .worker
            .map_or((ITEM_LIMIT, BYTE_LIMIT, TIME_LIMIT), |ticket| {
                (ticket.max_items, ticket.max_bytes, ticket.max_seconds)
            });
        Self {
            start: Instant::now(),
            duration: Duration::from_secs(seconds),
            item_limit: items,
            byte_limit: bytes,
            items: 0,
            input_bytes: 0,
            persisted_bytes: 0,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.start.checked_add(self.duration).unwrap_or(self.start)
    }

    fn record(&mut self, bytes: usize) -> Result<(), Failure> {
        self.items = self.items.saturating_add(1);
        self.input_bytes = self.input_bytes.saturating_add(bytes);
        if self.items > self.item_limit {
            return Err(budget("item"));
        }
        if self.input_bytes > self.byte_limit {
            return Err(budget("input byte"));
        }
        Ok(())
    }

    fn stage(&mut self, bytes: usize) -> Result<(), Failure> {
        self.persisted_bytes = self.persisted_bytes.saturating_add(bytes);
        if self.persisted_bytes > self.byte_limit {
            return Err(budget("staged byte"));
        }
        Ok(())
    }

    pub(super) fn check(&self, cancel: &AtomicBool) -> Result<(), Failure> {
        if cancel.load(Ordering::SeqCst) {
            return Err(super::cancelled().into());
        }
        if Instant::now() >= self.deadline() {
            return Err(budget("time"));
        }
        Ok(())
    }
}

struct Pending {
    entry: Entry,
    scope: String,
    revision: Option<String>,
    retrieved_us: i64,
}

struct Previous {
    id: i64,
    present: bool,
    hash: Option<String>,
    scope: String,
    extractors: Json,
}

pub(super) struct Stage<'c, 'p> {
    pub(super) client: &'c mut Client,
    plan: &'c ScanPlan<'p>,
    source: i64,
    pub(super) budget: Budget,
    pending: Vec<Pending>,
    pending_bytes: usize,
    batches: i64,
    observations: i64,
    previous: Statement,
    store: Statement,
    observe: Statement,
    expected: Json,
}

impl<'c, 'p> Stage<'c, 'p> {
    pub(super) fn open(
        client: &'c mut Client,
        plan: &'c ScanPlan<'p>,
        source: i64,
    ) -> Result<Self, Failure> {
        client.batch_execute(DISCARD)?;
        client.batch_execute(TABLES)?;
        let previous = client.prepare(KNOWN)?;
        let store = client.prepare(STORE_DOCUMENTS)?;
        let observe = client.prepare(STORE_OBSERVATION)?;
        let expected = Json::Object(
            plan.extractors
                .iter()
                .map(|(name, version)| (name.to_string(), Json::from(*version)))
                .collect(),
        );
        Ok(Self {
            client,
            plan,
            source,
            budget: Budget::new(plan),
            pending: Vec::new(),
            pending_bytes: 0,
            batches: 0,
            observations: 0,
            previous,
            store,
            observe,
            expected,
        })
    }

    pub(super) fn record(
        &mut self,
        entry: Entry,
        scope: &str,
        revision: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        self.budget.check(cancel)?;
        let raw = entry.content.as_ref().map_or_else(|_| 0, Vec::len);
        let bytes = raw
            .saturating_add(entry.path.len())
            .saturating_add(scope.len());
        self.budget.record(bytes)?;
        if self.pending_bytes.saturating_add(bytes) > BATCH_BYTES
            || self.pending.len() >= BATCH_ITEMS
        {
            self.flush(cancel)?;
        }
        self.pending.push(Pending {
            entry,
            scope: scope.to_string(),
            revision: revision.map(str::to_string),
            retrieved_us: i64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_micros(),
            )
            .unwrap_or(i64::MAX),
        });
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
        Ok(())
    }

    pub(super) fn observation(
        &mut self,
        repository: &str,
        kind: &str,
        remote_key: &str,
        item: &IndexObservation,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        self.budget.check(cancel)?;
        let bytes = item
            .data
            .to_string()
            .len()
            .saturating_add(item.key.len())
            .saturating_add(item.remote_version.len())
            .saturating_add(item.state.as_ref().map_or(0, String::len));
        self.budget.record(bytes)?;
        self.budget.stage(bytes)?;
        self.observations += 1;
        self.client.execute(
            &self.observe,
            &[
                &self.observations,
                &repository,
                &kind,
                &remote_key,
                &item.key,
                &item.state,
                &item.remote_version,
                &item.retrieved_at,
                &item.data,
            ],
        )?;
        Ok(())
    }

    fn previous(&mut self) -> Result<HashMap<String, Previous>, Failure> {
        let paths: Vec<_> = self.pending.iter().map(|p| p.entry.path.as_str()).collect();
        Ok(self
            .client
            .query(&self.previous, &[&self.source, &paths])?
            .into_iter()
            .map(|row| {
                Ok((
                    row.try_get(1)?,
                    Previous {
                        id: row.try_get(0)?,
                        present: row.try_get(2)?,
                        hash: row.try_get(3)?,
                        scope: row.try_get(4)?,
                        extractors: row.try_get(5)?,
                    },
                ))
            })
            .collect::<Result<_, postgres::Error>>()?)
    }

    fn flush(&mut self, cancel: &AtomicBool) -> Result<(), Failure> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let previous = self.previous()?;
        let mut batch = Vec::new();
        let mut staged_bytes = 0usize;
        for pending in std::mem::take(&mut self.pending) {
            self.budget.check(cancel)?;
            let known = previous.get(&pending.entry.path);
            let mut item = prepare(pending, known, self.plan.extractors, &self.expected);
            let bytes = item.to_string().len();
            self.budget.stage(bytes)?;
            if !batch.is_empty() && staged_bytes.saturating_add(bytes) > BATCH_BYTES {
                self.write_batch(&mut batch)?;
                staged_bytes = 0;
            }
            item["ordinal"] = json!(batch.len());
            batch.push(item);
            staged_bytes = staged_bytes.saturating_add(bytes);
        }
        self.write_batch(&mut batch)?;
        self.pending_bytes = 0;
        Ok(())
    }

    fn write_batch(&mut self, batch: &mut Vec<Json>) -> Result<(), Failure> {
        self.client.execute(
            &self.store,
            &[&self.batches, &Json::Array(std::mem::take(batch))],
        )?;
        self.batches += 1;
        Ok(())
    }

    pub(super) fn finish(mut self, cancel: &AtomicBool) -> Result<(i64, Budget), Failure> {
        self.flush(cancel)?;
        self.budget.check(cancel)?;
        Ok((self.batches, self.budget))
    }
}

fn prepare(
    pending: Pending,
    previous: Option<&Previous>,
    requested: &[(&str, u32)],
    expected: &Json,
) -> Json {
    let Pending {
        entry,
        scope,
        revision,
        retrieved_us,
    } = pending;
    let comparable = previous.is_some_and(|known| known.present && known.scope == scope);
    let (unchanged, status, reason, bytes, hash, body, extracts) = match entry.content {
        Ok(bytes) => {
            let size = bytes.len() as i64;
            let sha256 = sha256_hex(&bytes);
            let body = match extract::body(bytes) {
                Body::Text(text) => Some(text),
                Body::Binary => None,
            };
            let unchanged =
                comparable && previous.is_some_and(|known| known.hash.as_deref() == Some(&sha256));
            let empty = json!({});
            let versions = if body.is_some() { expected } else { &empty };
            let replace_extracts =
                !unchanged || previous.is_some_and(|known| &known.extractors != versions);
            let outputs =
                replace_extracts.then(|| extract_body(body.as_deref(), &entry.path, requested));
            (
                unchanged,
                "read",
                None,
                Some(size),
                Some(sha256),
                body.filter(|_| !unchanged),
                outputs,
            )
        }
        Err(unread) => (
            false,
            unread.status(),
            Some(without_nul(&unread.detail()).into_owned()),
            matches!(unread, Unread::TooLarge).then_some(entry.bytes as i64),
            None,
            None,
            None,
        ),
    };
    json!({
        "path": entry.path, "scope": scope, "revision": revision, "retrieved_us": retrieved_us,
        "previous": previous.map(|known| known.id), "present": previous.is_some_and(|known| known.present),
        "comparable": comparable, "unchanged": unchanged, "status": status, "reason": reason,
        "bytes": bytes, "hash": hash, "body": body, "extracts": extracts,
    })
}

fn extract_body(body: Option<&str>, path: &str, requested: &[(&str, u32)]) -> Vec<Json> {
    body.into_iter().flat_map(|text| requested.iter().filter_map(|(name, _)| extract::extract(name, path, text)))
        .map(|extract| {
            let (status, note, elements) = outcome_columns(&extract.outcome);
            json!({"extractor": extract.extractor, "version": extract.version, "status": status, "note": note, "elements": elements})
        }).collect()
}

pub(super) fn rows(
    client: &mut Client,
    statement: &Statement,
    batch: i64,
) -> Result<Vec<Row>, postgres::Error> {
    client.query(statement, &[&batch])
}

pub(super) fn prepare_rows(client: &mut Client) -> Result<Statement, postgres::Error> {
    client.prepare(LOAD_DOCUMENTS)
}
