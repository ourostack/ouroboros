//! Where saved material came from. A source is evidence, never permission. Keep it out of
//! searchable text and tool results; the ordinary Arc snapshot carries it beside its record.

use crate::util::sha256_hex;
use crate::{ArcStore, KIND_SCHEDULED_TASKS, Result, ScheduledTask, Tx, UNIFIED_THREAD_TRANSPORTS};
use ouro_core::ToolContext;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub(crate) const SOURCES: &str = "record_sources";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    Chat(String),
    Repository(String),
    /// Work known to have started outside a chat.
    Outside,
    /// No reliable evidence, including a missing handoff.
    #[default]
    Unknown,
}

/// The first source survives a copy, even if the copy was made somewhere else.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub place: Place,
    pub tenant: Option<String>,
    pub said_by: Option<String>,
    pub at_ms: Option<u64>,
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

impl Source {
    /// A direct session, before any forwarding. A scheduled session needs its saved parent.
    pub fn session(session: &str, at_ms: Option<u64>) -> Self {
        let place = match session.split_once(':') {
            Some(("scheduled", _)) => Place::Unknown,
            Some(("habit" | "inner" | "heartbeat" | "scheduler", _)) => Place::Outside,
            Some((sense, chat)) if !sense.trim().is_empty() && !chat.trim().is_empty() => {
                Place::Chat(session.into())
            }
            None if !session.trim().is_empty() => Place::Outside,
            _ => Place::Unknown,
        };
        Self {
            place,
            at_ms,
            ..Self::default()
        }
    }

    /// The journal entry that supplied quoted words. Never infer a speaker from the chat's
    /// latest participant or from the person a promise is owed to.
    pub fn inbound(payload: &Value, at_ms: u64, confirmed: Option<&str>) -> Self {
        let p = &payload["params"];
        let meta = &p["transport_meta"];
        let mut source = match (text(&p["transport"]), text(&p["conversation_id"])) {
            (Some(transport), Some(chat)) => {
                let mut session = format!("{transport}:{chat}");
                if let Some(thread) = text(&p["thread_id"])
                    && !UNIFIED_THREAD_TRANSPORTS.contains(&transport)
                {
                    session.push('#');
                    session.push_str(thread);
                }
                Self::session(&session, Some(at_ms))
            }
            _ => Self::session(text(&payload["session"]).unwrap_or_default(), Some(at_ms)),
        };
        source.tenant = text(&meta["tenant_id"])
            .or_else(|| text(&meta["tenantId"]))
            .map(str::to_owned);
        source.said_by = confirmed.map(str::to_owned);
        source
    }

    /// Read older records in place. `track_promise` used `origin.friendId` for the beneficiary.
    pub fn legacy(body: &Value) -> Self {
        if body["source"] == "github"
            && let Some(repo) = text(&body["payload"]["repository"]["full_name"])
        {
            return Self {
                place: Place::Repository(repo.into()),
                at_ms: body["received_at_ms"].as_u64(),
                ..Self::default()
            };
        }
        let origin = &body["origin"];
        let provenance = &body["sourceProvenance"];
        let request = &body["ask"]["decisions"][0]["source"];
        let tracked = provenance["source"] == "track_promise";
        let original = match (text(&origin["channel"]), text(&origin["key"])) {
            (Some(channel), Some(key)) if !tracked && !key.starts_with(&format!("{channel}:")) => {
                Some(format!("{channel}:{key}"))
            }
            (_, key) => key.map(str::to_owned),
        };
        let session = text(&request["session"])
            .or_else(|| text(&body["place"]))
            .or(original.as_deref())
            .or_else(|| text(&body["created_by_session"]))
            .or_else(|| text(&body["parent_session"]))
            .or_else(|| text(&body["session"]))
            .or_else(|| text(&provenance["ref"]).filter(|_| tracked));
        let at = request["at_ms"]
            .as_u64()
            .or_else(|| body["at_ms"].as_u64())
            .or_else(|| body["created_at_ms"].as_u64())
            .or_else(|| text(&body["createdAt"]).and_then(|s| crate::parse_iso8601_utc_ms(s).ok()));
        let mut source = Self::session(session.unwrap_or_default(), at);
        source.tenant = text(&body["tenant"]).map(str::to_owned);
        source.said_by = text(&request["who"])
            .or_else(|| text(&body["said_by"]))
            .or_else(|| text(&body["applies"]["person"][0]))
            .or_else(|| text(&origin["friendId"]).filter(|_| !tracked))
            .map(str::to_owned);
        source
    }
}

// Both a kind (obligations/inner) and an id may contain slashes.
fn record_key(kind: &str, id: &str) -> String {
    format!("{}-{kind}/{id}", kind.len())
}

impl Tx<'_> {
    pub fn put_record_from(
        &self,
        kind: &str,
        id: &str,
        body: &Value,
        source: &Source,
    ) -> Result<u64> {
        let generation = self.put_record(kind, id, body)?;
        self.put_record(
            SOURCES,
            &record_key(kind, id),
            &serde_json::to_value(source)?,
        )?;
        Ok(generation)
    }

    pub(crate) fn forget_record_source(&self, kind: &str, id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM arc_records WHERE kind = ?1 AND id = ?2",
            rusqlite::params![SOURCES, record_key(kind, id)],
        )?;
        Ok(())
    }

    fn saved_source(&self, kind: &str, id: &str) -> Result<Option<Source>> {
        self.get_record(SOURCES, &record_key(kind, id))?
            .map(|r| serde_json::from_value(r.body).map_err(Into::into))
            .transpose()
    }

    pub fn session_source(&self, session: &str, at_ms: Option<u64>) -> Result<Source> {
        let mut seen = HashSet::new();
        let mut session = session.to_owned();
        let mut at = at_ms;
        while let Some(id) = session.strip_prefix("scheduled:") {
            if !seen.insert(id.to_owned()) {
                return Ok(Source::default());
            }
            if let Some(saved) = self.saved_source(KIND_SCHEDULED_TASKS, id)? {
                return Ok(saved);
            }
            let Some(record) = self.get_record(KIND_SCHEDULED_TASKS, id)? else {
                return Ok(Source::default());
            };
            let Some(creator) = text(&record.body["created_by_session"]) else {
                return Ok(Source::default());
            };
            at = record.body["created_at_ms"].as_u64();
            session = creator.to_owned();
        }
        Ok(Source::session(&session, at))
    }
}

impl ArcStore {
    pub fn source_for_session(&self, session: &str, at_ms: Option<u64>) -> Result<Source> {
        if !session.starts_with("scheduled:") {
            return Ok(Source::session(session, at_ms));
        }
        self.read_transaction(|tx| tx.session_source(session, at_ms))
    }

    pub fn tool_source(&self, ctx: &ToolContext, at_ms: u64) -> Result<Source> {
        self.source_for_session(ctx.starting_session(), Some(at_ms))
    }

    pub fn record_source(&self, kind: &str, id: &str) -> Result<Source> {
        self.read_transaction(|tx| {
            if let Some(source) = tx.saved_source(kind, id)? {
                return Ok(source);
            }
            let Some(record) = tx.get_record(kind, id)? else {
                return Ok(Source::default());
            };
            let source = Source::legacy(&record.body);
            if let Some(parent) = text(&record.body["created_by_session"])
                .or_else(|| text(&record.body["parent_session"]))
                .or_else(|| text(&record.body["origin"]["key"]))
                && parent.starts_with("scheduled:")
                && source.place == Place::Unknown
            {
                return tx.session_source(parent, source.at_ms);
            }
            Ok(source)
        })
    }

    /// Bind an append to its byte position and contents. Identical lines from different
    /// sessions must not collapse, and edited text must not inherit the old attribution.
    pub fn keep_note_source(
        &self,
        file: &str,
        start: u64,
        data: &str,
        source: &Source,
    ) -> Result<()> {
        self.put_record(
            SOURCES,
            &note_id(file, start, data),
            &serde_json::to_value(source)?,
        )?;
        Ok(())
    }

    pub fn note_source(&self, file: &str, start: u64, data: &str) -> Result<Source> {
        match self.get_record(SOURCES, &note_id(file, start, data))? {
            Some(record) => Ok(serde_json::from_value(record.body)?),
            None => Ok(Source::default()),
        }
    }

    /// An old peer's task may arrive before the note with its source. Do not rewrite the
    /// schedule, or attach a different task's source when an id has been reused.
    pub fn learn_task_source(&self, task: &ScheduledTask, source: &Source) -> Result<()> {
        let key = record_key(KIND_SCHEDULED_TASKS, &task.id);
        if self.get_record(SOURCES, &key)?.is_some() {
            return Ok(());
        }
        self.transaction(|tx| {
            let Some(local) = tx.get_record(KIND_SCHEDULED_TASKS, &task.id)? else {
                return Ok(());
            };
            if local.body["created_at_ms"].as_u64() == task.created_at_ms
                && local.body["created_by_session"].as_str() == task.created_by_session.as_deref()
                && tx.get_record(SOURCES, &key)?.is_none()
            {
                tx.put_record(SOURCES, &key, &serde_json::to_value(source)?)?;
            }
            Ok(())
        })
    }

    /// Only sources for tasks actually going into this copy's note, in one indexed lookup.
    pub fn task_sources(&self, tasks: &[ScheduledTask]) -> Result<BTreeMap<String, Source>> {
        let ids: Vec<_> = tasks.iter().map(|t| &t.id).collect();
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.value, s.body FROM json_each(?1) t CROSS JOIN arc_records s
                 WHERE s.kind = ?2 AND s.id = ?3 || t.value",
            )?;
            let mut rows = stmt.query(rusqlite::params![
                serde_json::to_string(&ids)?,
                SOURCES,
                record_key(KIND_SCHEDULED_TASKS, "")
            ])?;
            let mut sources = BTreeMap::new();
            while let Some(row) = rows.next()? {
                sources.insert(
                    row.get(0)?,
                    serde_json::from_str(&row.get::<_, String>(1)?)?,
                );
            }
            Ok(sources)
        })
    }
}

fn note_id(file: &str, start: u64, data: &str) -> String {
    format!(
        "desk/{}/{start}/{}",
        sha256_hex(file.as_bytes()),
        sha256_hex(data.as_bytes())
    )
}

/// Accounts as reported by the place, never inferred friend identities. A join date is
/// present only when the place supplied it.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Who {
    These(BTreeMap<String, Option<u64>>),
    Everyone,
    #[default]
    Unknown,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct People {
    pub who: Who,
    pub age_ms: Option<u64>,
}

impl People {
    /// The source's observation expires even if another copy just received it.
    pub fn observed(event: &Value, observed_ms: u64, now_ms: u64) -> Self {
        // The requester in ourostack/ouroboros#3808 requires a one-minute maximum so an
        // old roster is never treated as current (2026-12-27, explicit requirement).
        const FRESH_MS: u64 = 60_000;
        let age_ms = now_ms.checked_sub(observed_ms);
        let who = if age_ms.is_none_or(|age| age > FRESH_MS) {
            Who::Unknown
        } else if event["source"] == "github" {
            let repo = &event["payload"]["repository"];
            if text(&repo["full_name"]).is_some()
                && repo["visibility"] == "public"
                && repo["private"] != true
            {
                Who::Everyone
            } else {
                Who::Unknown
            }
        } else {
            participants(&event["params"]["transport_meta"]["participants"])
                .map_or(Who::Unknown, Who::These)
        };
        Self { who, age_ms }
    }
}

fn participants(list: &Value) -> Option<BTreeMap<String, Option<u64>>> {
    let mut accounts = BTreeMap::new();
    for member in list.as_array()? {
        let handle = text(member).or_else(|| text(&member["handle"]))?;
        let joined = match member.get("joined_at_ms") {
            None | Some(Value::Null) => None,
            Some(at) => Some(at.as_u64()?),
        };
        if accounts
            .insert(handle.into(), joined)
            .is_some_and(|previous| previous != joined)
        {
            return None;
        }
    }
    (!accounts.is_empty()).then_some(accounts)
}

/// Only evidence the destination had supplied when the send was attempted. A relay copies
/// an old roster, so its arrival is never a fresh observation.
const SEND_PEOPLE: &str = "SELECT i.received_at_ms,
           json_object('params',json_object('transport_meta',json_object('participants',
               i.payload -> '$.params.transport_meta.participants')))
    FROM side_effect_journal j JOIN side_effect_payloads p USING (idempotency_key)
    JOIN inbound_journal i ON i.transport = json_extract(p.payload, '$.transport')
      AND json_extract(i.payload, '$.params.conversation_id') = json_extract(p.payload, '$.conversation_id')
    WHERE j.idempotency_key = ?1 AND j.action = 'sense.outbound' AND j.status = 'receipt'
      AND i.received_at_ms <= j.attempted_at_ms
      AND json_type(i.payload, '$.params.transport_meta.relay') IS NULL
      AND i.idempotency_key NOT LIKE 'owed:%'
      AND json_extract(i.payload, '$.params.thread_id') IS json_extract(p.payload, '$.thread_id')
      AND coalesce(json_extract(i.payload, '$.params.transport_meta.tenant_id'),
                   json_extract(i.payload, '$.params.transport_meta.tenantId')) IS json_extract(p.payload, '$.tenant_id')
    ORDER BY i.seq DESC LIMIT 1";

impl ArcStore {
    /// Private evidence for a send's receipt. Does not change what the sender or recipient sees.
    pub fn send_people(&self, key: &str, now_ms: u64) -> Result<People> {
        let saved = self
            .lock_conn()
            .query_row(SEND_PEOPLE, [key], |r| {
                Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?;
        let Some((at, roster)) = saved else {
            return Ok(People::default());
        };
        Ok(People::observed(
            &serde_json::from_str(&roster)?,
            at,
            now_ms,
        ))
    }
}
