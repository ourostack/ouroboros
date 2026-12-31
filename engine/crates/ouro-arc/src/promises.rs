//! A promise has one identity across copies. SQLite generations only order changes here.

use crate::util::validate_id;
use crate::{
    ArcError, ArcStore, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, Lane, Result, Tx, lifecycle_open,
    parse_iso8601_utc_ms, record_time_ms,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CarriedPromise {
    pub lane: Lane,
    pub id: String,
    pub body: Value,
    #[serde(default)]
    pub retired: bool,
}

/// Older writers sometimes changed only the closure time, or left the old millisecond field.
pub fn promise_changed_ms(body: &Value) -> Option<u64> {
    [
        "closedAt",
        "fulfilledAt",
        "cancelledAt",
        "returnedAt",
        "updatedAt",
        "updatedAtMs",
    ]
    .into_iter()
    .filter_map(|key| match &body[key] {
        Value::String(s) => parse_iso8601_utc_ms(s).ok(),
        v => v.as_u64(),
    })
    .chain(record_time_ms(body))
    .max()
}

impl CarriedPromise {
    pub fn from_snapshot(path: &str, body: Value) -> Option<Self> {
        let rel = path
            .strip_prefix("arc/obligations/")?
            .strip_suffix(".json")?;
        let (lane, id) = rel
            .strip_prefix("inner/")
            .map_or((Lane::Outward, rel), |id| (Lane::Inner, id));
        if !body.is_object()
            || validate_id("promise id", id).is_err()
            || body
                .get("id")
                .is_some_and(|v| v.as_str() != id.rsplit('/').next())
        {
            return None;
        }
        let retired = body["prunedPromise"] == true && body["closed"] == true;
        Some(Self {
            lane,
            id: id.to_string(),
            body,
            retired,
        })
    }

    pub fn supersedes(&self, other: &Self) -> bool {
        self != other && self.order() > other.order()
    }

    /// The one record two copies of this promise agree on, whichever reads the other's first: the
    /// one that supersedes the other. Copies can finish different steps of an open promise before
    /// they hear of each other, and no operation reopens a step, so each step finished in either
    /// stays finished. A step's `wait` is what this machine last saw it wait for, so each side
    /// keeps its own.
    pub fn joined(&self, other: &Self) -> Self {
        let theirs = other.supersedes(self);
        let (won, lost) = if theirs { (other, self) } else { (self, other) };
        let mut joined = won.clone();
        if won.closed() {
            return joined;
        }
        let mut finished: Vec<&Value> = (lost.body["steps"].as_array().into_iter().flatten())
            .filter(|s| !s["step"].is_null())
            .collect();
        let steps = joined.body.get_mut("steps").and_then(Value::as_array_mut);
        for step in steps.into_iter().flatten().filter(|s| s.is_object()) {
            // Two steps can have the same words: the first there is the first here.
            let Some(at) = finished.iter().position(|s| s["step"] == step["step"]) else {
                continue;
            };
            let there = finished.remove(at);
            if step["done"].is_null() && !there["done"].is_null() {
                step["done"] = there["done"].clone();
            }
            let Some(step) = step.as_object_mut() else {
                continue;
            };
            if theirs {
                step.remove("wait");
                step.extend(there.get("wait").map(|wait| ("wait".into(), wait.clone())));
            }
            if step.get("done").is_some_and(|done| !done.is_null()) {
                step.remove("wait");
            }
        }
        joined
    }

    fn closed(&self) -> bool {
        lifecycle_open(self.lane.kind(), &self.body) == Some(false)
    }

    fn order(&self) -> (bool, Option<u64>, bool, usize, String) {
        let done = self.body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| !s["done"].is_null())
            .count();
        let mut body = self.body.clone();
        let steps = body.get_mut("steps").and_then(Value::as_array_mut);
        for step in (steps.into_iter().flatten()).filter_map(Value::as_object_mut) {
            step.remove("wait");
        }
        // No operation reopens a promise. Two corrections to its outcome still have an order.
        // Break exact ties the same way on both machines, never by arrival order.
        (
            self.closed(),
            promise_changed_ms(&self.body),
            self.retired,
            done,
            body.to_string(),
        )
    }

    fn ending(&self) -> Self {
        let status = self.body["status"].as_str().unwrap_or("closed");
        Self {
            lane: self.lane,
            id: self.id.clone(),
            body: json!({"closed":true, "prunedPromise":true, "status":status, "updatedAtMs":promise_changed_ms(&self.body)}),
            retired: true,
        }
    }
}

fn lane(kind: &str) -> Option<Lane> {
    match kind {
        KIND_OBLIGATIONS => Some(Lane::Outward),
        KIND_OBLIGATIONS_INNER => Some(Lane::Inner),
        _ => None,
    }
}

fn ending_key(lane: Lane, id: &str) -> String {
    format!("promise-end:{}:{id}", lane.as_str())
}

impl Tx<'_> {
    pub(crate) fn closing_record(&self, kind: &str, id: &str) -> Result<Option<CarriedPromise>> {
        let Some(lane) = lane(kind) else {
            return Ok(None);
        };
        let record = self.get_record(kind, id)?.map(|r| CarriedPromise {
            lane,
            id: r.id,
            body: r.body,
            retired: false,
        });
        Ok(record.filter(CarriedPromise::closed))
    }

    // Keep only the outcome, never the pruned words. Runtime blobs don't become generic
    // arc/ records, so an old importer or a memory search cannot mistake one for live work.
    pub(crate) fn keep_ending(&self, record: &CarriedPromise) -> Result<()> {
        self.conn().execute(
            "INSERT INTO runtime_blobs(key,body) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET body=excluded.body",
            params![ending_key(record.lane, &record.id), serde_json::to_string(&record.ending())?],
        )?;
        Ok(())
    }

    pub(crate) fn retired_promise(&self, kind: &str, id: &str) -> Result<Option<CarriedPromise>> {
        let Some(lane) = lane(kind) else {
            return Ok(None);
        };
        let row: Option<String> = self
            .conn()
            .query_row(
                "SELECT body FROM runtime_blobs WHERE key=?1",
                [ending_key(lane, id)],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(|body| serde_json::from_str(&body)).transpose()?)
    }

    pub(crate) fn endings(&self) -> Result<Vec<CarriedPromise>> {
        let mut stmt = self.conn().prepare(
            "SELECT body FROM runtime_blobs WHERE key GLOB 'promise-end:*' ORDER BY key",
        )?;
        let mut ended = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            ended.push(serde_json::from_str(&row?)?);
        }
        Ok(ended)
    }

    pub(crate) fn take_promise(&self, incoming: &CarriedPromise) -> Result<bool> {
        let (kind, id) = (incoming.lane.kind(), incoming.id.as_str());
        validate_id("promise id", id)?;
        if incoming.retired && !incoming.closed() {
            return Err(ArcError::Invalid {
                what: "retired promise",
                detail: "missing outcome".into(),
            });
        }
        let known = self.get_record(kind, id)?;
        let current = match &known {
            Some(r) => Some(CarriedPromise {
                lane: incoming.lane,
                id: r.id.clone(),
                body: r.body.clone(),
                retired: false,
            }),
            None => self.retired_promise(kind, id)?,
        };
        let joined = match &current {
            Some(old) => old.joined(incoming),
            None => incoming.clone(),
        };
        if current.is_some_and(|old| old == joined) {
            return Ok(false);
        }
        if joined.retired {
            if let Some(r) = known {
                self.delete_record(kind, id, r.generation)?;
            }
            self.keep_ending(&joined)?;
        } else if let Some(r) = known {
            self.cas_update(kind, id, r.generation, &joined.body)?;
        } else {
            self.conn().execute(
                "DELETE FROM runtime_blobs WHERE key=?1",
                [ending_key(joined.lane, id)],
            )?;
            self.put_record(kind, id, &joined.body)?;
        }
        Ok(true)
    }
}

impl ArcStore {
    pub fn promises_to_carry(&self) -> Result<Vec<CarriedPromise>> {
        self.read_transaction(|tx| {
            let mut all = Vec::new();
            for lane in [Lane::Outward, Lane::Inner] {
                all.extend(
                    tx.list_records(lane.kind())?
                        .into_iter()
                        .map(|r| CarriedPromise {
                            lane,
                            id: r.id,
                            body: r.body,
                            retired: false,
                        }),
                );
            }
            all.extend(tx.endings()?);
            Ok(all)
        })
    }

    /// Apply an entire read or none of it. A newer local edit between beats participates too.
    pub fn take_promises(&self, records: &[CarriedPromise]) -> Result<bool> {
        if records.is_empty() {
            return Ok(false);
        }
        self.transaction(|tx| {
            let mut changed = false;
            for record in records {
                changed |= tx.take_promise(record)?;
            }
            Ok(changed)
        })
    }
}
