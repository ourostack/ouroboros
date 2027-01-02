//! What every session needs to see of the others: the turns in flight and what each session was
//! sent, received and rested on. Read straight from the journals the turns and sends already
//! write, so nothing has to be copied anywhere for a session to know what another one just did.

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::to_i64;
use rusqlite::{Connection, OptionalExtension, Row, ToSql, params};
use serde_json::Value;

/// What a wake can say about an unknown send without reading out its contents.
pub struct UnconfirmedSend {
    pub recipient: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MomentKind {
    /// A message delivered to the session's chat.
    Sent,
    /// A send the caller was told may already have reached this chat.
    Unconfirmed,
    /// A send first reported as unconfirmed that turned out to have reached nobody.
    NotSent,
    /// A message that arrived in the session.
    Received,
    /// A message another of the agent's sessions handed to the turn running here, for it to say.
    /// Saying it is a send of its own.
    Handed,
    /// The turn's answer, given back to the terminal or developer tool that asked. No sense sent
    /// it, so nothing else lists it.
    Answered,
    /// The session's turn ended on a decision to say nothing.
    Rested,
    /// Guidance another of the agent's sessions left for this one.
    Steered,
}

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub kind: MomentKind,
    /// The journal key it was recorded under. A send's or a steer's names the session it came from.
    pub key: String,
    /// The transport's id for the message, where it gave one.
    pub message_id: Option<String>,
    pub session: String,
    /// The sender's id on the transport, for a received message; for a handed one, the session it
    /// came from.
    pub sender: Option<String>,
    /// What was said, or the reason for a rest. A message that is only files says how many.
    pub text: String,
    pub at_ms: u64,
}

impl Moment {
    /// Whether these words stand in for ones a model refused.
    /// [`ArcStore::open_moments`] gives the words themselves.
    pub fn is_hidden(&self) -> bool {
        matches!(
            self.text.as_str(),
            "[model refused this turn]" | "[guidance for a refused turn]"
        )
    }
}

/// A point in the timeline: a time, or one moment in it. Two moments in the same millisecond
/// stay apart, so paging from one never skips or repeats the other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mark {
    pub at_ms: u64,
    /// The moment's journal key; empty for a plain time.
    pub key: String,
}

impl Mark {
    pub fn at(at_ms: u64) -> Self {
        Self {
            at_ms,
            key: String::new(),
        }
    }
}

/// Which part of the timeline to read; the default is all of it.
#[derive(Debug, Clone, Default)]
pub struct Span<'a> {
    /// One session's moments, or every session's.
    pub session: Option<&'a str>,
    /// From this mark on, itself included.
    pub since: Option<Mark>,
    /// Up to this mark, itself left out.
    pub until: Option<Mark>,
    /// Leaves out what the session was sent or told, and answers to a terminal or developer tool:
    /// only what the agent sent or decided.
    pub own: bool,
    /// The newest this many; all of them when `None`.
    pub limit: Option<u64>,
}

/// An inbound message whose turn is marked running, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningInbound {
    pub transport: String,
    /// The journal payload as stored.
    pub payload: Value,
    pub started_ms: u64,
}

/// A reply or reaction to one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub at_ms: u64,
    /// Their id on the transport.
    pub sender: String,
    /// The reaction's name; `None` for a reply.
    pub reaction: Option<String>,
}

/// Transports where a reply in a thread stays in the chat's one session. Everywhere else a thread
/// is its own session, `<transport>:<conversation>#<thread>`.
pub const UNIFIED_THREAD_TRANSPORTS: &[&str] = &["imessage"];

/// Every moment in the span `?1` (session) `?2`-`?5` (since, until) `?6` (own); `?8` is
/// [`UNIFIED_THREAD_TRANSPORTS`] as JSON, and `?9` shows the words a model refused too. A `cleared`
/// send reached nobody only if its target refused it: older builds cleared one that may have
/// arrived, once it was a day old.
///
/// The later of a send's two times is never earlier than `at`, so the bound on it drops nothing. It
/// lets SQLite use the index `side_effect_at`.
const MOMENTS_SQL: &str = "\
WITH moments AS (
  SELECT CASE WHEN j.status = 'cleared' AND refused.name IS NOT NULL THEN 'not_sent'
              WHEN j.status IN ('unknown', 'cleared') THEN 'unconfirmed' ELSE j.action END AS kind, j.idempotency_key AS key,
         CAST(json_extract(j.receipt, '$.external_message_id') AS TEXT) AS message_id,
         json_extract(j.receipt, '$.session') AS named,
         json_extract(p.payload, '$.transport') AS transport,
         json_extract(p.payload, '$.conversation_id') AS conv,
         json_extract(p.payload, '$.thread_id') AS thread,
         NULL AS sender,
         CASE WHEN check_note.key IS NOT NULL THEN
              iif(j.status = 'unknown' OR j.status = 'cleared' AND refused.name IS NULL, json_extract(check_note.body, '$.detail') || char(10), '') ||
              CASE WHEN json_extract(j.receipt, '$.external_message_id') LIKE 'a2a-text-only:%'
                   THEN '[Only the text arrived; files were not delivered]' || char(10)
                   ELSE coalesce((SELECT group_concat('[' || json_extract(a.value, '$.name') || ']', char(10))
                                  FROM json_each(p.payload, '$.attachments') a) || char(10), '') END ||
              coalesce($SAID$, '')
              WHEN j.action = 'steer' AND NOT ?9 AND EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name = 'steer-read:' || j.idempotency_key)
              THEN '[guidance for a refused turn]'
              ELSE coalesce($SAID$, json_extract(j.receipt, '$.reason'),
                  json_extract(j.receipt, '$.text')) END AS text,
         json_array_length(p.payload, '$.attachments') AS files,
         iif(check_note.key IS NULL, coalesce(j.resolved_at_ms, j.attempted_at_ms), j.attempted_at_ms) AS at
  FROM side_effect_journal j LEFT JOIN side_effect_payloads p USING (idempotency_key)
  LEFT JOIN runtime_blobs check_note ON check_note.key = 'send-check:' || j.idempotency_key
  LEFT JOIN control_flags refused ON refused.name = 'refused:' || j.idempotency_key AND refused.value = 1
  WHERE (j.action IN ('sense.outbound', 'rest') OR j.action = 'steer' AND NOT ?6)
    -- Why a second look at the chat found nothing more is no news of it.
    AND NOT (j.action = 'rest' AND j.idempotency_key LIKE '%#look')
    AND (j.status = 'receipt' OR (NOT ?6 AND j.status IN ('unknown', 'cleared') AND check_note.key IS NOT NULL))
    AND at BETWEEN ?2 AND ?4
    AND max(coalesce(j.resolved_at_ms, j.attempted_at_ms), j.attempted_at_ms) >= ?2
  UNION ALL
  SELECT iif(json_type(payload, '$.params.transport_meta.relay') IS NULL, 'received', 'handed'),
         idempotency_key,
         CAST(json_extract(payload, '$.params.transport_meta.message_id') AS TEXT),
         json_extract(payload, '$.session'),
         coalesce(json_extract(payload, '$.params.transport'), transport),
         json_extract(payload, '$.params.conversation_id'),
         json_extract(payload, '$.params.thread_id'),
         coalesce(json_extract(payload, '$.params.transport_meta.relay.from'),
                  json_extract(payload, '$.params.sender_external_id')),
         CASE WHEN NOT ?9 AND EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name IN ('turn-refused:' || inbound_journal.idempotency_key,
                                 'peer-refused:' || inbound_journal.idempotency_key) AND f.value = 1)
              THEN '[model refused this turn]'
              ELSE coalesce((SELECT group_concat(json_extract(b.value, '$.text'), char(10))
                   FROM json_each(payload, '$.params.content_blocks') b
                   WHERE json_extract(b.value, '$.kind') = 'text'),
                  json_extract(payload, '$.message')) END,
         json_array_length(payload, '$.params.attachments'), received_at_ms
  FROM inbound_journal
  WHERE NOT ?6 AND idempotency_key NOT LIKE 'owed:%' AND received_at_ms BETWEEN ?2 AND ?4
    AND json_type(payload, '$.params.transport_meta.relay.look') IS NULL
  UNION ALL
  SELECT 'answer', substr(answer.key, length('answer:') + 1) || ':answer', NULL,
         json_extract(answer.body, '$.session'), NULL, NULL, NULL, NULL,
         json_extract(answer.body, '$.text'), 0, json_extract(answer.body, '$.at')
  FROM runtime_blobs answer
  WHERE NOT ?6 AND answer.key GLOB 'answer:*'
    AND json_extract(answer.body, '$.at') BETWEEN ?2 AND ?4
    AND NOT EXISTS (SELECT 1 FROM control_flags f
        WHERE f.name = 'turn-refused:' || substr(answer.key, length('answer:') + 1) AND f.value = 1)
), placed AS (
  SELECT *, coalesce(named, transport || ':' || conv || CASE
    WHEN thread IS NULL OR transport IN (SELECT value FROM json_each(?8)) THEN ''
    ELSE '#' || thread END) AS session
  FROM moments
), spanned AS (
  SELECT kind, key, message_id, session, sender,
         iif(trim(text) <> '', text, '[' || files || ' attached]') AS said, at
  FROM placed
  WHERE session IS NOT NULL AND (?1 IS NULL OR session = ?1)
    AND (nullif(trim(text), '') IS NOT NULL OR files > 0)
    AND (at, key) >= (?2, ?3) AND (at, key) < (?4, ?5)
)
";

/// What the message in the `side_effect_payloads` row `p` said, as the agent may read it. A request
/// for a yes ends with the number that answers it. That number shows whoever sends it has seen the
/// request, so the agent isn't told it.
pub const SAID_SQL: &str = "\
CASE WHEN p.approval_digest IS NOT NULL
     THEN '**Approval needed** ' || json_extract(p.payload, '$.composed_ui.body')
     WHEN p.idempotency_key GLOB 'ask:*'
     THEN substr(json_extract(p.payload, '$.text'), 1,
                 instr(json_extract(p.payload, '$.text') || char(10, 10) || 'Send \"approve ',
                       char(10, 10) || 'Send \"approve ') - 1)
     ELSE substr(json_extract(p.payload, '$.text'), 1,
                 instr(json_extract(p.payload, '$.text') || 'so I did nothing. Still waiting:',
                       'so I did nothing. Still waiting:') - 1) END";

/// [`SAID_SQL`] for a job's request that is not sent yet.
pub fn without_number(request: &str) -> &str {
    request
        .split("\n\nSend \"approve ")
        .next()
        .unwrap_or(request)
}

/// `text` without the numbers that answer a request for a yes, where it has the host's own words for
/// one: a quote of it, or what an app kept of it. See [`SAID_SQL`].
pub fn hide_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
        let end = rest[at..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(rest.len(), |n| at + n);
        out.push_str(&rest[..at]);
        let asks = ["\"approve ", "\"deny "].iter().any(|w| out.ends_with(w))
            || [" to approve", " to deny"].iter().any(|w| {
                let next = rest[end..].get(..w.len());
                next.is_some_and(|next| next.eq_ignore_ascii_case(w))
            });
        out.push_str(if asks { "\u{2026}" } else { &rest[at..end] });
        rest = &rest[end..];
    }
    out + rest
}

fn moments_sql() -> String {
    MOMENTS_SQL.replace("$SAID$", SAID_SQL)
}

const RUNNING_SQL: &str = "\
SELECT i.transport, i.payload, t.last_started_ms
FROM turn_attempts t JOIN inbound_journal i ON i.idempotency_key = t.inbound_key
WHERE t.status = 'running' AND t.last_started_ms >= ?1
ORDER BY t.last_started_ms DESC";

/// What counts as a group is `group_chat`'s rule in ouro-sense-host.
const CHAT_SQL: &str = "\
SELECT json_extract(payload, '$.params.transport_meta.chat_name'),
       CASE WHEN coalesce(json_extract(payload, '$.params.transport_meta.is_group'),
                CASE transport
                WHEN 'telegram' THEN json_extract(payload, '$.params.transport_meta.chat_type')
                     IN ('group', 'supergroup')
                WHEN 'teams' THEN json_extract(payload, '$.params.transport_meta.conversation_type')
                     IN ('groupChat', 'channel') END) THEN NULL
            ELSE json_extract(payload, '$.params.sender_external_id') END,
       coalesce(json_extract(payload, '$.params.transport_meta.tenant_id'),
                json_extract(payload, '$.params.transport_meta.tenantId'))
FROM inbound_journal
WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') IN (?2, ?3)
ORDER BY seq DESC LIMIT 1";

/// Whether each message kept from a chat says it is a group, where it says either way. Mail, A2A
/// and the like have no groups, so nothing said there is a one-to-one chat.
const GROUP_SQL: &str = "\
SELECT max(coalesce(said, 0)), max(said IS NOT NULL OR transport NOT IN ('telegram', 'teams'))
FROM (SELECT transport, coalesce(json_extract(payload, '$.params.transport_meta.is_group'),
        CASE transport
        WHEN 'telegram' THEN json_extract(payload, '$.params.transport_meta.chat_type')
             <> 'private'
        WHEN 'teams' THEN json_extract(payload, '$.params.transport_meta.conversation_type')
             <> 'personal' END) AS said
      FROM inbound_journal
      WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2)";

const ANSWER_SQL: &str = "\
WITH ids AS (
  SELECT CAST(json_extract(receipt, '$.external_message_id') AS TEXT) AS id
  FROM side_effect_journal WHERE idempotency_key = ?3
  UNION
  SELECT CAST(i.value AS TEXT)
  FROM side_effect_journal j, json_each(j.receipt, '$.other_message_ids') i
  WHERE j.idempotency_key = ?3
)
SELECT received_at_ms, json_extract(payload, '$.params.sender_external_id') AS sender,
       (SELECT json_extract(b.value, '$.name') FROM json_each(payload, '$.params.content_blocks') b
        WHERE json_extract(b.value, '$.target_external_id') IN ids) AS reaction
FROM inbound_journal
WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2
  AND sender IS NOT NULL AND (reaction IS NOT NULL
    OR CAST(json_extract(payload, '$.params.transport_meta.reply_to.message_id') AS TEXT) IN ids)
ORDER BY seq DESC LIMIT 1";

const NAMED: &str =
    "SELECT * FROM spanned WHERE key = ?7 OR message_id = ?7 ORDER BY at DESC, key DESC";

fn moment(r: &Row<'_>) -> rusqlite::Result<Moment> {
    let kind = match r.get::<_, String>(0)?.as_str() {
        "received" => MomentKind::Received,
        "handed" => MomentKind::Handed,
        "answer" => MomentKind::Answered,
        "rest" => MomentKind::Rested,
        "steer" => MomentKind::Steered,
        "unconfirmed" => MomentKind::Unconfirmed,
        "not_sent" => MomentKind::NotSent,
        _ => MomentKind::Sent,
    };
    let mut text: String = r.get(5)?;
    // Its first line tells the turn it was handed to what to do with it.
    if kind == MomentKind::Handed
        && let Some((_, said)) = text.split_once('\n')
    {
        text = said.to_string();
    }
    Ok(Moment {
        kind,
        key: r.get(1)?,
        message_id: r.get(2)?,
        session: r.get(3)?,
        sender: r.get(4)?,
        text,
        at_ms: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
    })
}

pub(crate) fn list_answer_in(
    conn: &Connection,
    inbound_key: &str,
    session: &str,
    text: &str,
    now_ms: u64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO runtime_blobs (key, body)
         VALUES ('answer:' || ?1, json_object('session', ?2, 'text', ?3, 'at', max(?4,
             coalesce((SELECT received_at_ms FROM inbound_journal
                       WHERE idempotency_key = ?1), 0))))
         ON CONFLICT (key) DO UPDATE SET body = excluded.body
         WHERE substr(json_extract(runtime_blobs.body, '$.text'), 1, length(?3)) <> ?3",
        params![inbound_key, session, text, to_i64(now_ms, "now_ms")?],
    )?;
    Ok(())
}

impl ArcStore {
    /// Whole outgoing words and attachment references since `since_ms`, with reply numbers hidden.
    pub fn sent_messages_since(
        &self,
        transport: &str,
        conversation: &str,
        since_ms: u64,
    ) -> Result<Vec<(String, Option<String>, String, Vec<Value>)>> {
        self.read_transaction(|tx| {
            let sql = format!(
                "SELECT j.idempotency_key, json_extract(p.payload, '$.thread_id'),
                        coalesce({SAID_SQL}, ''),
                        coalesce(json_extract(p.payload, '$.attachments'), '[]')
                 FROM side_effect_journal j
                 JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                 WHERE j.action = 'sense.outbound' AND j.attempted_at_ms >= ?3
                   AND json_extract(p.payload, '$.transport') = ?1
                   AND json_extract(p.payload, '$.conversation_id') = ?2
                   AND json_extract(p.payload, '$.kind') IN ('message', 'stream_final')
                   AND (trim(coalesce({SAID_SQL}, '')) <> ''
                        OR json_array_length(p.payload, '$.attachments') > 0)
                 ORDER BY j.attempted_at_ms, j.idempotency_key"
            );
            let mut statement = tx.conn().prepare(&sql)?;
            let rows = statement.query_map(
                params![transport, conversation, to_i64(since_ms, "since_ms")?],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )?;
            rows.map(|row| {
                let (key, thread, words, files) = row?;
                Ok((key, thread, words, serde_json::from_str(&files)?))
            })
            .collect()
        })
    }

    /// Sends originally reported as uncertain, including any later verdict.
    /// The same journal key, chat and time survive that change of verdict.
    pub fn checked_sends(&self, session: &str) -> Result<Vec<Moment>> {
        self.moments(
            &Span { session: Some(session), ..Span::default() },
            "SELECT * FROM spanned WHERE key IN
             (SELECT substr(key, length('send-check:') + 1) FROM runtime_blobs WHERE key GLOB 'send-check:*')
             ORDER BY at DESC, key DESC LIMIT ?7",
            &-1,
        )
    }

    /// Lists `text`, everything turn `inbound_key` has said so far, as its answer in `session`: words
    /// that went back to the terminal or developer tool that asked, so that no send shows them. A
    /// turn has one, however often it is listed. Its key sorts right after the message it answers,
    /// and it is never earlier, so the two read in order.
    pub fn list_answer(
        &self,
        inbound_key: &str,
        session: &str,
        text: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.transaction(|tx| list_answer_in(tx.conn(), inbound_key, session, text, now_ms))
    }

    /// What `span` covers, newest first.
    pub fn timeline(&self, span: &Span<'_>) -> Result<Vec<Moment>> {
        // SQLite reads a negative limit as none.
        let limit = span
            .limit
            .map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        self.moments(
            span,
            "SELECT * FROM spanned ORDER BY at DESC, key DESC LIMIT ?7",
            &limit,
        )
    }

    /// The moments with message id or journal key `id`, in `session` or in any, newest first. Some transports
    /// number each chat's messages from one, so an id alone can name several.
    pub fn moments_named(&self, id: &str, session: Option<&str>) -> Result<Vec<Moment>> {
        let span = Span {
            session,
            ..Span::default()
        };
        self.moments(&span, NAMED, &id)
    }

    /// [`Self::moments_named`] with the words of a message or note a model refused, and whether it
    /// did. Everything else leaves those words out, because a model that meets them by chance
    /// refuses that turn too.
    pub fn open_moments(&self, id: &str, session: Option<&str>) -> Result<Vec<(Moment, bool)>> {
        let span = Span {
            session,
            ..Span::default()
        };
        let opened = self.spanned(&span, true, NAMED, &id, moment)?;
        // Read second: a refusal that lands between the two still shows.
        let hidden = self.moments_named(id, session)?;
        let refused = |m: &Moment| hidden.iter().any(|h| h.key == m.key && h.is_hidden());
        Ok(opened
            .into_iter()
            .map(|m| {
                let refused = refused(&m);
                (m, refused)
            })
            .collect())
    }

    /// Steers the waiting board can still count, newest first.
    pub fn steers(&self) -> Result<Vec<Moment>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT idempotency_key, json_extract(receipt, '$.session'),
                        json_extract(receipt, '$.text'), coalesce(resolved_at_ms, attempted_at_ms) AS at
                 FROM side_effect_journal WHERE action = 'steer' AND status = 'receipt'
                 AND NOT EXISTS (SELECT 1 FROM control_flags f
                                 WHERE f.name = 'steer-read:' || side_effect_journal.idempotency_key)
                 ORDER BY at DESC, idempotency_key DESC",
            )?;
            let steers = stmt.query_map([], |r| {
                Ok(Moment {
                    kind: MomentKind::Steered,
                    key: r.get(0)?,
                    message_id: None,
                    session: r.get(1)?,
                    sender: None,
                    text: r.get(2)?,
                    at_ms: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
                })
            })?;
            Ok(steers.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Every session that has a moment or a history, the one with the newest moment first.
    pub fn sessions(&self) -> Result<Vec<String>> {
        self.spanned(
            &Span::default(),
            false,
            "SELECT session FROM (
               SELECT session, at FROM spanned
               UNION ALL
               SELECT substr(key, length('session_history:') + 1), 0 FROM runtime_blobs
               WHERE key GLOB 'session_history:*')
             GROUP BY session ORDER BY max(at) DESC, session",
            &"",
            |r| r.get(0),
        )
    }

    /// Only sessions with a saved history. Its last journal entry survives a database-only
    /// restore; the mirror's modification time does not. Zero means no known time.
    pub fn saved_history_times(&self) -> Result<Vec<(String, u64)>> {
        self.spanned(
            &Span::default(),
            false,
            "SELECT substr(b.key, length('session_history:') + 1), coalesce(latest.at, 0)
             FROM runtime_blobs b
             LEFT JOIN (SELECT session, max(at) AS at FROM spanned GROUP BY session) latest
               ON latest.session = substr(b.key, length('session_history:') + 1)
             WHERE b.key GLOB 'session_history:*'",
            &"",
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    fn moments(&self, span: &Span<'_>, tail: &str, arg: &dyn ToSql) -> Result<Vec<Moment>> {
        self.spanned(span, false, tail, arg, moment)
    }

    fn spanned<T>(
        &self,
        span: &Span<'_>,
        open: bool,
        tail: &str,
        arg: &dyn ToSql,
        read: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let since = span.since.clone().unwrap_or_else(|| Mark::at(0));
        let until = span
            .until
            .clone()
            .unwrap_or_else(|| Mark::at(i64::MAX as u64));
        let unified = serde_json::json!(UNIFIED_THREAD_TRANSPORTS).to_string();
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(&format!("{}{tail}", moments_sql()))?;
            let rows = stmt.query_map(
                params![
                    span.session,
                    to_i64(since.at_ms, "since")?,
                    since.key,
                    to_i64(until.at_ms, "until")?,
                    until.key,
                    span.own,
                    arg,
                    unified,
                    open
                ],
                &read,
            )?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// How many turns started since `since_ms` were abandoned, and how many sends became
    /// unknown since then.
    pub fn failing_counts(&self, since_ms: u64) -> Result<(u64, u64)> {
        let (abandoned, sends) = self.failures_since(since_ms)?;
        Ok((abandoned, sends.len() as u64))
    }

    /// Read the count and the sends that explain it from the same snapshot.
    pub fn failures_since(&self, since_ms: u64) -> Result<(u64, Vec<UnconfirmedSend>)> {
        let since = to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
            let c = tx.conn();
            let abandoned: i64 = c.query_row(
                "SELECT count(*) FROM turn_attempts WHERE status = 'abandoned' AND last_started_ms >= ?1",
                params![since],
                |r| r.get(0),
            )?;
            let mut stmt = c.prepare(
                "SELECT json_extract(p.payload, '$.transport') || ':' ||
                        json_extract(p.payload, '$.conversation_id') ||
                        CASE WHEN json_extract(p.payload, '$.transport') IN (SELECT value FROM json_each(?2))
                             THEN '' ELSE coalesce('#' || json_extract(p.payload, '$.thread_id'), '') END,
                        json_extract(note.body, '$.detail')
                 FROM side_effect_journal j
                 LEFT JOIN side_effect_payloads p USING (idempotency_key)
                 LEFT JOIN runtime_blobs note ON note.key = 'send-check:' || j.idempotency_key
                 WHERE j.status = 'unknown' AND j.resolved_at_ms >= ?1 AND j.action IN ('sense.outbound', 'send_message')
                   AND NOT EXISTS (SELECT 1 FROM control_flags WHERE name = 'refused:' || j.idempotency_key AND value = 1)
                 ORDER BY j.resolved_at_ms DESC, j.idempotency_key",
            )?;
            let unified = serde_json::json!(UNIFIED_THREAD_TRANSPORTS).to_string();
            let sends = stmt
                .query_map(params![since, unified], |r| {
                    Ok(UnconfirmedSend {
                        recipient: r.get(0)?,
                        reason: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((u64::try_from(abandoned).unwrap_or(0), sends))
        })
    }

    /// The newest reply or reaction in a chat to the send journaled as `key`, or to any file or
    /// part of it; someone who answered it saw it.
    pub fn answer_to(
        &self,
        transport: &str,
        conversation_id: &str,
        key: &str,
    ) -> Result<Option<Answer>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(ANSWER_SQL)?;
            let mut rows = stmt.query_map(params![transport, conversation_id, key], |r| {
                Ok(Answer {
                    at_ms: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    sender: r.get(1)?,
                    reaction: r.get(2)?,
                })
            })?;
            Ok(rows.next().transpose()?)
        })
    }

    /// What `found` makes of the newest message from this person, in any chat, that it makes
    /// anything of. Only those before `before_key` (the inbound being answered) count, by journal
    /// order, so one queued behind this turn doesn't, and only those with text or attachments, so
    /// a reaction doesn't. `matches(transport, sender, tenant)` says whether a sender is them.
    /// A refused turn still establishes when and where they wrote, but cannot be quoted.
    pub fn find_message<T>(
        &self,
        friend_id: &str,
        before_key: Option<&str>,
        matches: impl Fn(&str, &str, Option<&str>) -> bool,
        mut found: impl FnMut(u64, &Value) -> Option<T>,
    ) -> Result<Option<T>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(PREVIOUS_MESSAGE_SQL)?;
            let mut rows = stmt.query(params![before_key, friend_id])?;
            while let Some(row) = rows.next()? {
                let tagged = row.get::<_, Option<String>>(2)?.is_some();
                let sender = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                let tenant = row.get::<_, Option<String>>(4)?;
                if tagged || matches(&row.get::<_, String>(1)?, &sender, tenant.as_deref()) {
                    let payload = serde_json::from_str(&row.get::<_, String>(5)?);
                    let at = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
                    if let Some(found) = found(at, &payload.unwrap_or(Value::Null)) {
                        return Ok(Some(found));
                    }
                }
            }
            Ok(None)
        })
    }

    /// Inbound messages whose turns are marked running and started since `since_ms`.
    pub fn running_inbound(&self, since_ms: u64) -> Result<Vec<RunningInbound>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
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

    /// Named lanes a task could refer to. Read only the key index, not the turn journal or
    /// the history bodies.
    pub fn named_history_ids(&self) -> Result<Vec<String>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT substr(key, length('session_history:') + 1) AS session
                 FROM runtime_blobs WHERE key GLOB 'session_history:?*' AND session NOT LIKE '%:%'",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The newest board each A2A peer sent with a message.
    pub fn peer_boards(&self) -> Result<Vec<PeerBoard>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(PEER_BOARDS_SQL)?;
            let rows = stmt.query_map([], |r| {
                let board = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null);
                Ok(PeerBoard {
                    peer: r.get(0)?,
                    at_ms: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    heard_ms: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
                    board,
                })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Whether a chat has one person in it, going by every message kept from it: a reaction may not
    /// say what kind of chat it came from. `false` when any says it's a group, or when none says.
    pub fn is_one_to_one(&self, transport: &str, conversation_id: &str) -> Result<bool> {
        self.read_transaction(|tx| {
            let row = tx
                .conn()
                .query_row(GROUP_SQL, [transport, conversation_id], |r| {
                    Ok((r.get::<_, Option<bool>>(0)?, r.get::<_, Option<bool>>(1)?))
                })?;
            Ok(row == (Some(false), Some(true)))
        })
    }

    /// The sense that last brought a message in from the chat a session is named after, and that
    /// chat's own id, without the thread a session may add. Either may hold a `#`, so the longest
    /// name a message came from is the chat. `None` when no sense ever brought one.
    pub fn sense_and_chat(&self, transport: &str, named: &str) -> Result<Option<(String, String)>> {
        let shorter = named.rmatch_indices('#').map(|(at, _)| &named[..at]);
        self.read_transaction(|tx| {
            for chat in std::iter::once(named).chain(shorter) {
                let sense = tx.conn().query_row(
                    "SELECT json_extract(payload, '$.sense_id') FROM inbound_journal
                     WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2
                         AND json_type(payload, '$.sense_id') = 'text'
                     ORDER BY seq DESC LIMIT 1",
                    [transport, chat],
                    |r| r.get(0),
                );
                if let Some(sense) = sense.optional()? {
                    return Ok(Some((sense, chat.to_string())));
                }
            }
            Ok(None)
        })
    }

    /// What the chat's newest inbound message says of it: a group's name, in a 1:1 chat the
    /// sender's id on the transport, and the tenant it came from. The first two are `None` for a
    /// group without a name, and when nothing has arrived there.
    pub fn chat_identity(
        &self,
        transport: &str,
        conversation_id: &str,
    ) -> Result<(Option<String>, Option<String>, Option<String>)> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(CHAT_SQL)?;
            // A thread is its own session, in the chat it is part of.
            let chat = conversation_id
                .rsplit_once('#')
                .map_or(conversation_id, |(chat, _)| chat);
            let mut rows = stmt.query(params![transport, conversation_id, chat])?;
            Ok(match rows.next()? {
                Some(row) => (row.get(0)?, row.get(1)?, row.get(2)?),
                None => (None, None, None),
            })
        })
    }
}

/// A board an A2A peer sent with a message.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerBoard {
    /// The id the peer signs as.
    pub peer: String,
    pub at_ms: u64,
    /// When its last message came, with a board or without.
    pub heard_ms: u64,
    pub board: Value,
}

/// Goes through the index `inbound_peer_board` and opens one message a peer: a board is tens of
/// kilobytes, a peer sends one with nearly every message, and every turn reads this as it starts.
/// The `+` keeps SQLite off `inbound_chat`, which would open them all.
/// `peer` is a `max` though it's the same in the whole group: as a bare column, SQLite reads it from
/// the message again each time another `max` rises, which is nearly every time.
///
/// `peer` marks a sender in the agent's own peers file.
/// `relay` marks a line somebody else handed to the peer's chat, so it isn't the peer's own.
const PEER_BOARDS_SQL: &str = "WITH heard AS (
        SELECT max(json_extract(payload, '$.params.sender_external_id')) AS peer,
               max(received_at_ms) AS heard_ms,
               max(CASE WHEN json_type(payload, '$.params.transport_meta.board') = 'object'
                        THEN seq END) AS newest
        FROM inbound_journal
        WHERE +transport = 'a2a' AND json_extract(payload, '$.params.transport_meta.peer') = 1
           AND json_type(payload, '$.params.transport_meta.relay') IS NULL
          AND json_extract(payload, '$.params.sender_external_id') IS NOT NULL
        GROUP BY json_extract(payload, '$.params.sender_external_id'))
    SELECT h.peer, i.received_at_ms, json_extract(i.payload, '$.params.transport_meta.board'),
           h.newest, h.heard_ms
    FROM heard h JOIN inbound_journal i ON i.seq = h.newest";
const PREVIOUS_MESSAGE_SQL: &str = "SELECT received_at_ms, transport,
        json_extract(payload, '$.friend_id'), json_extract(payload, '$.params.sender_external_id'),
        coalesce(json_extract(payload, '$.params.transport_meta.tenant_id'),
                 json_extract(payload, '$.params.transport_meta.tenantId')),
        CASE WHEN EXISTS (SELECT 1 FROM control_flags f
                          WHERE f.name IN ('turn-refused:' || inbound_journal.idempotency_key,
                                 'peer-refused:' || inbound_journal.idempotency_key) AND f.value = 1)
             THEN json_object('transport', transport, 'refused', json('true'), 'params', json_object(
                 'sent_at', json_extract(payload, '$.params.sent_at'),
                 'conversation_id', json_extract(payload, '$.params.conversation_id')))
             ELSE payload END
    FROM inbound_journal
    WHERE seq < coalesce((SELECT seq FROM inbound_journal WHERE idempotency_key = ?1),
                         9223372036854775807)
      AND idempotency_key NOT LIKE 'owed:%'
      AND (json_extract(payload, '$.friend_id') = ?2 OR (
          json_extract(payload, '$.friend_id') IS NULL
          AND json_type(payload, '$.params.sender_external_id') = 'text'
          AND json_type(payload, '$.params.transport_meta.relay') IS NULL
          AND (json_array_length(payload, '$.params.attachments') > 0
               OR EXISTS (SELECT 1 FROM json_each(payload, '$.params.content_blocks') b
                          WHERE json_extract(b.value, '$.kind') = 'text'))))
    ORDER BY seq DESC";

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_numbers_that_answer_a_request_are_hidden() {
        for (text, read) in [
            (
                "Send \"approve 4821\" or \"deny 4821\" within 15 min.",
                "Send \"approve \u{2026}\" or \"deny \u{2026}\" within 15 min.",
            ),
            (
                "Reply 4821 to Approve\nReply 4822 to Deny",
                "Reply \u{2026} to Approve\nReply \u{2026} to Deny",
            ),
            (
                "é 4821 to é, room 12 at 19:30",
                "é 4821 to é, room 12 at 19:30",
            ),
        ] {
            assert_eq!(hide_numbers(text), read);
        }
    }

    #[test]
    fn a_chats_newest_message_is_found_by_an_index_that_an_older_database_gets_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let drop_index = |tx: &crate::store::Tx<'_>| {
            tx.conn().execute_batch("DROP INDEX inbound_chat")?;
            Ok(())
        };
        store.transaction(drop_index).unwrap();
        drop(store);
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let plan: Vec<String> = store
            .read_transaction(|tx| {
                let mut stmt = tx
                    .conn()
                    .prepare(&format!("EXPLAIN QUERY PLAN {CHAT_SQL}"))?;
                let steps = stmt.query_map(params!["imessage", "chat#1", "chat"], |r| r.get(3))?;
                Ok(steps.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        assert!(plan[0].contains("USING INDEX inbound_chat"), "{plan:?}");
    }

    /// Old rows here can't be read, and the plan shows that the index finds the recent ones.
    #[test]
    fn recent_moments_are_found_without_opening_the_older_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let rest = |n: u64| {
            let why = serde_json::json!({"session": "habit:tidy", "reason": format!("rest {n}")});
            store.record_rest(&format!("tidy:{n}"), &why, n).unwrap();
        };
        (1..=5).for_each(rest);
        let drop_index = |tx: &crate::store::Tx<'_>| {
            tx.conn().execute_batch("DROP INDEX side_effect_at")?;
            Ok(())
        };
        store.transaction(drop_index).unwrap();
        let since = |store: &ArcStore, at| {
            let span = Span {
                since: Some(Mark::at(at)),
                own: true,
                ..Span::default()
            };
            let said = store.timeline(&span);
            said.map(|said| said.into_iter().map(|m| m.text).collect::<Vec<_>>())
        };
        assert_eq!(
            since(&store, 4).unwrap(),
            ["rest 5", "rest 4"],
            "without it"
        );
        drop(store);
        // An older database gets it when it is opened.
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        store
            .lock_conn()
            .execute_batch(
                "PRAGMA ignore_check_constraints = ON; \
                 UPDATE side_effect_journal SET receipt = 'unreadable' WHERE resolved_at_ms < 4; \
                 PRAGMA ignore_check_constraints = OFF;",
            )
            .unwrap();
        assert_eq!(since(&store, 4).unwrap(), ["rest 5", "rest 4"]);
        assert!(since(&store, 1).is_err(), "an old one can't be opened");
        let plan: Vec<String> = store
            .read_transaction(|tx| {
                let sql = format!("EXPLAIN QUERY PLAN {}SELECT * FROM spanned ORDER BY at DESC, key DESC LIMIT ?7", moments_sql());
                let mut stmt = tx.conn().prepare(&sql)?;
                let steps = stmt
                    .query_map(params![None::<&str>, 4, "", 9, "", true, -1, "[]", false], |r| {
                        r.get(3)
                    })?;
                Ok(steps.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH j USING INDEX side_effect_at")),
            "{plan:#?}"
        );
    }

    /// A send that was once uncertain goes by when it was tried, any other by when it was settled. The
    /// clock can step back between the two.
    #[test]
    fn a_checked_send_goes_by_when_it_was_tried_even_if_its_verdict_is_dated_earlier() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (key, tried, settled, checked) in [
            ("before", 3, 9, true),
            ("both", 6, 7, true),
            ("stepped back", 8, 2, true),
            ("never in doubt", 3, 9, false),
        ] {
            let add = |tx: &crate::store::Tx<'_>| {
                tx.conn().execute(
                    "INSERT INTO side_effect_journal (idempotency_key, action, digest, \
                     supports_idempotency, can_reconcile, status, attempts, receipt, \
                     attempted_at_ms, resolved_at_ms, generation) \
                     VALUES (?1, 'sense.outbound', '', 1, 1, 'receipt', 1, '{}', ?2, ?3, 1)",
                    params![key, tried, settled],
                )?;
                tx.conn().execute(
                    "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, \
                     json_object('text', 'hi', 'transport', 'imessage', 'conversation_id', 'c'))",
                    params![key],
                )?;
                tx.conn().execute(
                    "INSERT INTO runtime_blobs (key, body) \
                     SELECT 'send-check:' || ?1, json_object('detail', ?1) WHERE ?2",
                    params![key, checked],
                )?;
                Ok(())
            };
            store.transaction(add).unwrap();
        }
        let span = Span {
            since: Some(Mark::at(5)),
            own: true,
            ..Span::default()
        };
        let keys = store.timeline(&span).unwrap().into_iter().map(|m| m.key);
        assert_eq!(
            keys.collect::<Vec<_>>(),
            ["never in doubt", "stepped back", "both"]
        );
    }

    #[test]
    fn a_line_handed_to_a_peers_chat_is_not_its_last_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let board = serde_json::json!({"peer": true, "board": {"n": 1}});
        let relay = serde_json::json!({"from": "cli", "trust": "family"});
        let handed = serde_json::json!({"peer": true, "board": {"n": 2}, "relay": relay});
        for (key, at_ms, meta) in [("a2a:p:1", 1_000, board), ("a2a:p:2", 9_000, handed)] {
            let payload = serde_json::json!({"params": {"transport": "a2a",
                "conversation_id": "p", "sender_external_id": "p", "transport_meta": meta}});
            let event = crate::InboundEvent {
                idempotency_key: key,
                transport: "a2a",
                payload: &payload,
            };
            store.record_inbound(&event, at_ms).unwrap();
        }
        let boards = store.peer_boards().unwrap();
        assert_eq!(boards.len(), 1);
        assert_eq!((boards[0].at_ms, boards[0].heard_ms), (1_000, 1_000));
    }

    /// Two peers, one that sends its board as often as an agent does, a stranger, and rows with
    /// no board, or one that isn't an object.
    #[test]
    fn each_peers_newest_board_is_read_from_an_index_that_an_older_database_gets_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let hear = |n: u64, transport: &str, from: &str, meta: Value| {
            let payload = serde_json::json!({"params": {
                "sender_external_id": from, "conversation_id": from, "transport_meta": meta,
            }});
            let event = crate::InboundEvent {
                transport,
                idempotency_key: &format!("k{n}"),
                payload: &payload,
            };
            store.record_inbound(&event, n).unwrap();
        };
        let board = |n: u64| serde_json::json!({"peer": true, "board": {"cards": [n]}});
        for n in 1..=40 {
            hear(n, "a2a", "did:often", board(n));
        }
        hear(41, "a2a", "did:often", serde_json::json!({"peer": true}));
        hear(
            42,
            "a2a",
            "did:often",
            serde_json::json!({"peer": true, "board": "none"}),
        );
        hear(43, "a2a", "did:once", board(43));
        hear(
            44,
            "a2a",
            "did:stranger",
            serde_json::json!({"board": {"cards": []}}),
        );
        hear(45, "a2a", "did:quiet", serde_json::json!({"peer": true}));
        hear(46, "chat", "did:often", board(46));
        let read = |store: &ArcStore| {
            let boards = store.peer_boards().unwrap().into_iter();
            boards
                .map(|b| (b.peer, b.at_ms, b.heard_ms, b.board["cards"][0].as_u64()))
                .collect::<Vec<_>>()
        };
        let expected = [
            ("did:often".to_string(), 40, 42, Some(40)),
            ("did:once".to_string(), 43, 43, Some(43)),
        ];
        let sorted = |mut boards: Vec<_>| {
            boards.sort();
            boards
        };
        assert_eq!(sorted(read(&store)), sorted(expected.to_vec()));

        let drop_index = |tx: &crate::store::Tx<'_>| {
            tx.conn().execute_batch("DROP INDEX inbound_peer_board")?;
            Ok(())
        };
        store.transaction(drop_index).unwrap();
        assert_eq!(
            sorted(read(&store)),
            sorted(expected.to_vec()),
            "without the index"
        );
        drop(store);
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let plan: Vec<String> = store
            .read_transaction(|tx| {
                let mut stmt = tx
                    .conn()
                    .prepare(&format!("EXPLAIN QUERY PLAN {PEER_BOARDS_SQL}"))?;
                let steps = stmt.query_map([], |r| r.get(3))?;
                Ok(steps.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("USING INDEX inbound_peer_board")
                    || step.contains("USING COVERING INDEX inbound_peer_board")),
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:#?}"
        );
        // The plan reads the same when the loop opens every message, so look at its steps: a
        // `DeferredSeek` names the table (`p3`) that a later `Column` would open a message in.
        let steps: Vec<(String, i64, i64)> = store
            .read_transaction(|tx| {
                let mut stmt = tx.conn().prepare(&format!("EXPLAIN {PEER_BOARDS_SQL}"))?;
                let steps = stmt.query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(4)?)))?;
                Ok(steps.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        let mut seeks = steps.iter().filter(|(op, ..)| op == "DeferredSeek");
        assert!(
            !seeks.any(|(_, _, table)| steps
                .iter()
                .any(|(op, p1, _)| op == "Column" && p1 == table)),
            "it opens a message for each row of the index: {steps:#?}"
        );
    }

    #[test]
    fn an_answer_follows_its_question_even_when_the_clock_was_set_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let payload = serde_json::json!({"session": "sam", "message": "what now?"});
        let event = crate::InboundEvent {
            idempotency_key: "cli:sam:1",
            transport: "cli",
            payload: &payload,
        };
        store.record_inbound(&event, 5_000).unwrap();
        let list = |text, at_ms| store.list_answer("cli:sam:1", "sam", text, at_ms).unwrap();
        let listed = || -> Vec<(MomentKind, String, u64)> {
            let moments = store.timeline(&Span::default()).unwrap().into_iter();
            moments.map(|m| (m.kind, m.text, m.at_ms)).collect()
        };
        let answered = |text: &str, at_ms| {
            let asked = (MomentKind::Received, "what now?".to_string(), 5_000);
            [(MomentKind::Answered, text.to_string(), at_ms), asked]
        };
        list("May I?", 1_000);
        assert_eq!(listed(), answered("May I?", 5_000));
        list("May I? Done.", 7_000);
        assert_eq!(listed(), answered("May I? Done.", 7_000));
        // Neither saying it again nor knowing less of it changes what is there.
        list("May I? Done.", 8_000);
        list("May I?", 9_000);
        assert_eq!(listed(), answered("May I? Done.", 7_000));
        let own = Span {
            own: true,
            ..Span::default()
        };
        assert!(store.timeline(&own).unwrap().is_empty());
    }

    #[test]
    fn a_query_reads_the_answer_beside_every_message_it_answered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let write = |key, text| {
            let event = crate::InboundEvent {
                idempotency_key: key,
                transport: "cli",
                payload: &serde_json::json!({"session": "sam", "message": text}),
            };
            store.record_inbound(&event, 5_000).unwrap();
        };
        write("first", "Can you book it?");
        write("second", "For four people");
        write("again", "Can you book it?");
        write("old", "Are you there?");
        assert_eq!(
            store.wait_together("first", &["second"], 6_000).unwrap(),
            ["second"]
        );
        store.join_turn("first", "again", 6_000).unwrap();
        let read =
            |sql: &str| crate::query_readonly_sql(store.path(), sql, Default::default()).unwrap();
        let answers = || -> Vec<serde_json::Value> {
            let read = read("SELECT i.answer FROM inbound_journal i ORDER BY i.seq");
            let note = &read.read_as["inbound_journal.answer"];
            assert!(note.contains("not that you never replied"), "{note}");
            let rows = read.rows.into_iter();
            rows.map(|row| row["answer"].clone()).collect()
        };
        let none = serde_json::Value::Null;
        assert_eq!(answers(), vec![none.clone(); 4]);
        store.begin_turn("first", 1, 6_000).unwrap();
        store.list_answer("first", "sam", "Booked.", 7_000).unwrap();
        assert_eq!(
            answers(),
            [
                "Booked.".into(),
                "Booked.".into(),
                "Booked.".into(),
                none.clone()
            ]
        );
        // The ways an agent looks for what it has and hasn't answered.
        let count = |matching: &str| {
            let sql = format!("SELECT count(*) AS n FROM inbound_journal WHERE {matching}");
            read(&sql).rows[0]["n"].clone()
        };
        assert_eq!(count("answer IS NULL"), 1);
        assert_eq!(count("answer IS NOT NULL"), 3);
        assert_eq!(count("answer LIKE '%recorded%'"), 0);
        let counted = read("SELECT count(answer) AS n FROM inbound_journal");
        assert_eq!(counted.rows[0]["n"], 3);
        store
            .refuse_turn("first", "safety", None, &[], &Default::default(), 8_000)
            .unwrap();
        assert_eq!(answers(), vec![none; 4]);
    }
}
