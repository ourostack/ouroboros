//! What every session needs to see of the others: the turns in flight and the last thing sent to
//! each chat. Read straight from the journals the turns and sends already write, so nothing has
//! to be copied anywhere for a session to know what another one just did.

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::to_i64;
use rusqlite::params;
use serde_json::Value;

/// The last delivered message in one chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastSend {
    pub transport: String,
    pub conversation_id: String,
    /// The side-effect key it was sent under: it names the session that sent it.
    pub key: String,
    pub text: String,
    pub at_ms: u64,
}

/// An inbound message whose turn is marked running, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningInbound {
    pub transport: String,
    /// The journal payload as stored.
    pub payload: Value,
    pub started_ms: u64,
}

const LAST_SENDS_SQL: &str = "\
SELECT j.idempotency_key, json_extract(p.payload, '$.transport'),
       json_extract(p.payload, '$.conversation_id'), json_extract(p.payload, '$.text'),
       coalesce(j.resolved_at_ms, j.attempted_at_ms)
FROM side_effect_journal j JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
WHERE j.action = 'sense.outbound' AND j.status = 'receipt' AND j.attempted_at_ms >= ?1
  AND json_extract(p.payload, '$.conversation_id') IS NOT NULL
  AND trim(coalesce(json_extract(p.payload, '$.text'), '')) <> ''
ORDER BY j.attempted_at_ms DESC";

const CHAT_SENDS_SQL: &str = "\
SELECT j.idempotency_key, json_extract(p.payload, '$.transport'),
       json_extract(p.payload, '$.conversation_id'), json_extract(p.payload, '$.text'),
       coalesce(j.resolved_at_ms, j.attempted_at_ms)
FROM side_effect_journal j JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
WHERE j.action = 'sense.outbound' AND j.status = 'receipt' AND j.attempted_at_ms >= ?1
  AND json_extract(p.payload, '$.conversation_id') = ?2
  AND trim(coalesce(json_extract(p.payload, '$.text'), '')) <> ''
ORDER BY j.attempted_at_ms DESC LIMIT ?3";

const RUNNING_SQL: &str = "\
SELECT i.transport, i.payload, t.last_started_ms
FROM turn_attempts t JOIN inbound_journal i ON i.idempotency_key = t.inbound_key
WHERE t.status = 'running' AND t.last_started_ms >= ?1
ORDER BY t.last_started_ms DESC";

const CHAT_SQL: &str = "\
SELECT json_extract(payload, '$.params.transport_meta.chat_name'),
       json_extract(payload, '$.params.sender_external_id') FROM inbound_journal
WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2
ORDER BY seq DESC LIMIT 1";

impl ArcStore {
    /// The newest delivered message in each chat sent to since `since_ms`, newest first.
    pub fn last_sends(&self, since_ms: u64) -> Result<Vec<LastSend>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(LAST_SENDS_SQL)?;
            let rows = stmt
                .query_map(params![since], send_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut seen = std::collections::HashSet::new();
            Ok(rows
                .into_iter()
                .filter(|s| seen.insert((s.transport.clone(), s.conversation_id.clone())))
                .collect())
        })
    }

    /// The newest `limit` messages delivered to `conversation_id` since `since_ms`, newest
    /// first.
    pub fn sends_to(
        &self,
        conversation_id: &str,
        since_ms: u64,
        limit: u32,
    ) -> Result<Vec<LastSend>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(CHAT_SENDS_SQL)?;
            let rows = stmt
                .query_map(params![since, conversation_id, limit], send_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// How many turns started since `since_ms` were abandoned, and how many sends' outcomes are
    /// still unknown.
    pub fn failing_counts(&self, since_ms: u64) -> Result<(u64, u64)> {
        let since = to_i64(since_ms, "since_ms")?;
        self.transaction(|tx| {
            let c = tx.conn();
            let abandoned: i64 = c.query_row(
                "SELECT count(*) FROM turn_attempts WHERE status = 'abandoned' AND last_started_ms >= ?1",
                params![since],
                |r| r.get(0),
            )?;
            let unknown: i64 = c.query_row(
                "SELECT count(*) FROM side_effect_journal WHERE status = 'unknown'",
                [],
                |r| r.get(0),
            )?;
            Ok((
                u64::try_from(abandoned).unwrap_or(0),
                u64::try_from(unknown).unwrap_or(0),
            ))
        })
    }

    /// When any of `sender_ids` last messaged the agent, leaving out the inbound `except_key`
    /// (the message the current turn answers).
    pub fn last_inbound_from(
        &self,
        sender_ids: &[String],
        except_key: Option<&str>,
    ) -> Result<Option<u64>> {
        self.transaction(|tx| {
            let mut latest: Option<i64> = None;
            for id in sender_ids {
                let at: Option<i64> = tx.conn().query_row(
                    "SELECT max(received_at_ms) FROM inbound_journal \
                     WHERE json_extract(payload, '$.params.sender_external_id') = ?1 \
                     AND idempotency_key != ?2",
                    params![id, except_key.unwrap_or("")],
                    |r| r.get(0),
                )?;
                latest = latest.max(at);
            }
            Ok(latest.and_then(|v| u64::try_from(v).ok()))
        })
    }

    /// Inbound messages whose turns are marked running and started since `since_ms`.
    pub fn running_inbound(&self, since_ms: u64) -> Result<Vec<RunningInbound>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(RUNNING_SQL)?;
            let rows = stmt
                .query_map(params![since], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows
                .into_iter()
                .map(|(transport, payload, at)| RunningInbound {
                    transport,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                    started_ms: u64::try_from(at).unwrap_or(0),
                })
                .collect())
        })
    }

    /// What the chat's newest inbound message says of it: the chat's name (a group's), and the
    /// sender's id on the transport. Both `None` when nothing has arrived there.
    pub fn chat_identity(
        &self,
        transport: &str,
        conversation_id: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(CHAT_SQL)?;
            let mut rows = stmt.query(params![transport, conversation_id])?;
            Ok(match rows.next()? {
                Some(row) => (row.get(0)?, row.get(1)?),
                None => (None, None),
            })
        })
    }
}

fn send_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LastSend> {
    Ok(LastSend {
        key: r.get(0)?,
        transport: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        conversation_id: r.get(2)?,
        text: r.get(3)?,
        at_ms: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
    })
}
