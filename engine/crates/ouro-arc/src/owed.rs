//! Messages the agent still owes an answer: inbound turns that failed and that nothing has
//! answered since.
//!
//! A message is owed when its turn failed (abandoned, or settled with an error), or any part of
//! its answer may not have arrived ([`REPLY_UNCONFIRMED`], read from the send journal), and
//! nothing answered it since: no answer of its own landed, no recovery turn settled it, and no
//! later turn in the same chat finished with an answer. A message that joined a running turn
//! ([`ArcStore::join_turn`]) shares that turn's answer. A later speaking turn counts as answering what came before,
//! because the sense host shows a chat's owed messages to every turn it runs there. It isn't shown one
//! that still waits for its own next try, so it doesn't answer that one
//! ([`ArcStore::note_unshown`]). Only turns received since a cut-off are read, so an old failure never haunts a chat forever. A message
//! that another machine took in is owed there ([`ArcStore::elsewhere`]), unless every copy hears
//! it ([`HEARD_BY_EVERY_COPY`]) or its sense has moved here ([`ArcStore::owed_anywhere`]).
//!
//! This is the one definition the sense host's replay, its recovery brief and the owner's turn
//! context all read.

use crate::backoff::set_flag;
use crate::error::Result;
use crate::store::{ArcStore, Tx};
use crate::util::to_i64;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

/// The key prefix of the turn the sense host runs to answer a chat's owed messages. Such a turn
/// is never itself owed; when it finishes cleanly it answers the message in its key
/// ([`answers`]) and the chat's earlier ones.
pub const OWED_REPLAY_PREFIX: &str = "owed:";

/// Why a message is owed though its turn answered: part of the answer may not have arrived.
pub const REPLY_UNCONFIRMED: &str = "the reply was sent and may not have arrived";

/// The same when its chat app said that nothing of the reply was sent
/// ([`ArcStore::never_went`]), so it can be said again.
pub const REPLY_NOT_SENT: &str = "the reply was refused and nothing of it was sent";

/// Senses whose account several machines can read at once, so every copy of the agent hears the
/// same message and the copies settle between them which one answers.
pub const HEARD_BY_EVERY_COPY: [&str; 2] = ["imessage", "mail"];

/// The flag that marks a failed turn as settled by an answer from its recovery turn.
pub(crate) fn settled_flag(inbound_key: &str) -> String {
    format!("owed-settled:{inbound_key}")
}

/// Starts the name of the flag that says an outage ended a turn after its last try.
const OUTAGE_FLAG: &str = "owed-outage:";

fn outage_flag(inbound_key: &str) -> String {
    format!("{OUTAGE_FLAG}{inbound_key}")
}

/// SQL that says whether the inbound turn whose key is `key` was answered though it may have
/// failed: its recovery turn settled it, another machine answered it, or an answer of its own has a
/// receipt.
pub fn answered_sql(key: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM control_flags f \
           WHERE f.name IN ('owed-settled:' || {key}, 'peer-answered:' || {key}) AND f.value = 1) \
         OR EXISTS (SELECT 1 FROM side_effect_journal j \
           WHERE j.idempotency_key > 'out:' || {key} || ':' \
           AND j.idempotency_key < 'out:' || {key} || ';' \
           AND j.receipt IS NOT NULL))"
    )
}

/// The flag that says `inbound_key` joined the running turn `turn_key`. No key holds a newline.
pub(crate) fn joined_flag(turn_key: &str, inbound_key: &str) -> String {
    format!("joined:{inbound_key}\n{turn_key}")
}

/// A restart group shares a reader for the life of its journal entries. Unlike
/// `joined:` (a sense's answer tracking), `waited:` survives debt cleanup.
pub(crate) fn waited_flag(reader: &str, member: &str) -> String {
    format!("waited:{member}\n{reader}")
}

/// The flag that says the turn `turn_key` ran without being shown `inbound_key`, an unanswered
/// message of its chat, so its answer is none to that one. Off, it says the turn was shown it.
pub(crate) fn unshown_flag(turn_key: &str, inbound_key: &str) -> String {
    format!("unshown:{inbound_key}\n{turn_key}")
}

fn answer_read_prefix(key: &str) -> String {
    // A failed final stream edit can be delivered as a whole message instead.
    let answer = key.strip_suffix(":whole").unwrap_or(key);
    format!("owed-read:{answer}")
}

/// An approval may already have an answer. Only its new recovery answer can cover
/// questions that arrived since. Keep that link with the attempt until its receipt.
pub(crate) fn bind_answer(
    tx: &Tx<'_>,
    answer: &str,
    turn: &str,
    owed: &[OwedMessage],
    shown_ms: u64,
) -> Result<()> {
    let prefix = answer_read_prefix(answer);
    for message in owed {
        let flag = unshown_flag(turn, &message.inbound_key);
        set_flag(tx, &format!("{prefix}\n{flag}"), true, shown_ms)?;
    }
    Ok(())
}

pub(crate) fn confirm_answer(tx: &Tx<'_>, key: &str, now_ms: u64) -> Result<()> {
    if !key.starts_with("out:") {
        return Ok(());
    }
    let prefix = answer_read_prefix(key);
    let changed = tx.conn().execute(
        "UPDATE control_flags SET value = 0, changed_at_ms = ?2 WHERE name IN (
           SELECT substr(name, length(?1) + 2) FROM control_flags
           WHERE name > ?1 || char(10) AND name < ?1 || char(11))",
        params![prefix, to_i64(now_ms, "now_ms")?],
    )?;
    if changed > 0 {
        tx.conn().execute(
            "DELETE FROM control_flags WHERE name > ?1 || char(10) AND name < ?1 || char(11)",
            [prefix],
        )?;
    }
    Ok(())
}

/// Records which messages the turn `turn_key` hasn't read as it reads `inbound_key`, which came
/// after them: its answer to that one is none to those.
pub(crate) fn pass_over(tx: &Tx<'_>, turn_key: &str, inbound_key: &str, now_ms: u64) -> Result<()> {
    tx.conn().execute(
        "UPDATE control_flags SET value = 0 WHERE name = ?1",
        [unshown_flag(turn_key, inbound_key)],
    )?;
    let passed: Vec<String> = tx
        .conn()
        .prepare(PASSED_OVER_SQL)?
        .query_map([turn_key, inbound_key], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for key in passed {
        set_flag(tx, &unshown_flag(turn_key, &key), true, now_ms)?;
    }
    Ok(())
}

/// The flag an older version left to say that its side turn `side_turn` answers `inbound_key`. Apart
/// from `joined:`, since the busy turn may have had the message as well, and its end decides
/// whether it is owed.
fn beside_flag(side_turn: &str, inbound_key: &str) -> String {
    format!("beside:{inbound_key}\n{side_turn}")
}

/// One owed message.
#[derive(Debug, Clone, PartialEq)]
pub struct OwedMessage {
    pub inbound_key: String,
    /// The inbound journal payload, as the sense host stored it (`sense_id`, `params`, ...).
    pub payload: Value,
    pub received_at_ms: u64,
    /// Why its turn failed, as recorded.
    pub last_error: Option<String>,
    /// The other machine whose message it is.
    pub machine: Option<String>,
}

/// The message a turn answers: a turn that answers an owed message has a key of its own.
pub fn answers(key: &str) -> &str {
    key.strip_prefix(OWED_REPLAY_PREFIX)
        .and_then(|k| k.split_once(':'))
        .map_or(key, |(_build, inbound)| inbound)
}

/// A chat's owed messages, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct OwedChat {
    pub transport: String,
    pub conversation_id: String,
    pub messages: Vec<OwedMessage>,
}

impl OwedChat {
    /// The newest owed message.
    pub fn newest(&self) -> Option<&OwedMessage> {
        self.messages.last()
    }

    /// When the oldest owed message arrived.
    pub fn oldest_ms(&self) -> Option<u64> {
        self.messages.first().map(|m| m.received_at_ms)
    }
}

/// Starts the key of a side turn. Older versions ran those, to answer one person while the chat's
/// own turn was busy.
pub const SIDE_TURN_PREFIX: &str = "side:";

/// The messages since `?3` in the chat of message `?1`, and whether turn `?2`, which answers it,
/// had each. A side turn (`?4`) had only what it was given. On a confirmed delivery, `?5`
/// identifies that answer's read set even if SQLite couldn't save its receipt yet.
const READ_BY_SQL: &str = "\
SELECT trim(json_extract(i.payload, '$.params.transport_meta.message_id')) AS id,
       i.seq = m.seq OR (i.seq < m.seq AND NOT ?4 AND NOT EXISTS (
           SELECT 1 FROM control_flags f
           WHERE f.name = 'unshown:' || i.idempotency_key || char(10) || ?2 AND f.value = 1))
       OR EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name IN ('joined:' || i.idempotency_key || char(10) || ?2,
                                   'waited:' || i.idempotency_key || char(10) || ?2,
                                   'beside:' || i.idempotency_key || char(10) || ?2,
                                   ?5 || char(10) || 'unshown:' || i.idempotency_key || char(10) || ?2)) AS had
FROM inbound_journal m JOIN inbound_journal i ON i.transport = m.transport
  AND json_extract(i.payload, '$.params.conversation_id')
      = json_extract(m.payload, '$.params.conversation_id')
WHERE m.idempotency_key = ?1 AND i.received_at_ms >= ?3 AND id <> ''
ORDER BY i.seq";

/// The messages received since `?1` that are owed. Only a failed turn's message and those of its
/// chat are opened: this runs before every turn, over all the agent heard in that time.
const OWED_SQL: &str = "\
WITH turns AS NOT MATERIALIZED (
  -- The flag is sought by its name (see `joined_flag`): a join would walk every one for each turn.
  SELECT t.*, CASE WHEN t.attempts = 0 THEN coalesce(
      (SELECT substr(f.name, length('joined:' || t.inbound_key) + 2) FROM control_flags f
       WHERE f.name > 'joined:' || t.inbound_key || char(10)
       AND f.name < 'joined:' || t.inbound_key || char(11)),
      t.inbound_key) ELSE t.inbound_key END AS answerer
  FROM turn_attempts t
),
sent AS NOT MATERIALIZED (
  SELECT t.*,
         EXISTS (SELECT 1 FROM side_effect_journal j
                 WHERE j.idempotency_key > 'out:' || t.answerer || ':'
                 AND j.idempotency_key < 'out:' || t.answerer || ';'
                 AND j.status = 'unknown'
                 -- A stream that could not be finished is sent again whole, under its own key.
                 AND NOT EXISTS (SELECT 1 FROM side_effect_journal w
                                 WHERE w.idempotency_key = j.idempotency_key || ':whole'
                                 AND (w.receipt IS NOT NULL OR w.status = 'attempted'))) AS lost
  FROM turns t
),
-- Found without opening a message: nearly every turn went well, and messages are long.
failed AS MATERIALIZED (
  SELECT i.seq FROM inbound_journal i CROSS JOIN sent t ON t.inbound_key = i.idempotency_key
  WHERE i.received_at_ms >= ?1 AND substr(i.idempotency_key, 1, 5) <> 'owed:'
  AND (t.status = 'abandoned' OR (t.status = 'completed' AND (t.last_error IS NOT NULL OR t.lost)))
),
chat AS NOT MATERIALIZED (
  SELECT i.seq, i.idempotency_key AS k, i.transport AS tr,
         json_extract(i.payload, '$.params.conversation_id') AS conv,
         i.payload, i.received_at_ms AS at, t.status, t.last_error, t.attempts, t.machine_id,
         t.answerer,
         EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'unshown:' || i.idempotency_key || char(10) || t.answerer
                 AND f.value = 1) AS unshown_by_answerer,
         EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'owed-settled:' || i.idempotency_key AND f.value = 1) AS settled,
         t.lost,
         EXISTS (SELECT 1 FROM side_effect_journal j
                 WHERE j.idempotency_key > 'out:' || t.answerer || ':'
                 AND j.idempotency_key < 'out:' || t.answerer || ';'
                 AND (j.receipt IS NOT NULL OR j.status = 'attempted')) AS replied,
         (EXISTS (SELECT 1 FROM json_each(i.payload, '$.params.content_blocks') b
                  WHERE json_extract(b.value, '$.kind') = 'text')
          -- A button carries no text. Only a recorded approval with an original
          -- question can leave work to answer, not a stale or rejected click.
          OR EXISTS (SELECT 1 FROM side_effect_payloads p
                     WHERE p.idempotency_key = 'decisions:turn:' || i.idempotency_key
                     AND json_extract(p.payload, '$.kind') = 'approval'
                     AND json_type(p.payload, '$.origin.key') = 'text')
          OR coalesce(json_array_length(i.payload, '$.params.attachments'), 0) > 0) AS words
  FROM inbound_journal i JOIN sent t ON t.inbound_key = i.idempotency_key
  WHERE i.received_at_ms >= ?1
  AND NOT EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name = 'turn-refused:' || i.idempotency_key AND f.value = 1)
  -- A stopped approval answer is neither owed nor an answer to earlier debt.
  -- The stop belongs to this inbound, not to every message sharing its answerer.
  AND NOT EXISTS (SELECT 1 FROM side_effect_payloads p
                  WHERE p.idempotency_key = 'decisions:refusal_stop:' || i.idempotency_key)
  -- What another of the agent's sessions handed a turn to say as written, as older versions did,
  -- is neither owed nor an answer. What one brought to the chat is owed like anything else there.
  AND (json_type(i.payload, '$.params.transport_meta.relay') IS NULL
       OR coalesce(json_extract(i.payload, '$.params.idempotency_key'), 'relay:') NOT LIKE 'relay:%')
),
owed AS MATERIALIZED (
  SELECT c.seq, c.k, c.tr, c.conv, c.at, c.lost, c.last_error, c.machine_id, c.answerer
  FROM failed CROSS JOIN chat c ON c.seq = failed.seq
  WHERE c.words AND c.conv IS NOT NULL AND NOT c.settled
  AND (c.lost OR NOT c.replied OR c.unshown_by_answerer)
  -- A second look that came to nothing (`Host::look_again`) is nobody's message.
  AND (c.lost OR c.k NOT LIKE '%#look')
  -- One journaled again to be read alone is owed there, whole, even if the host stopped before it
  -- recorded the refusal that led to it.
  AND NOT EXISTS (SELECT 1 FROM inbound_journal a WHERE a.idempotency_key = c.k || '#alone')
  -- Another of the agent's machines was refused it, or answered it. This one's answer to it still
  -- counts below; that machine's doesn't, as it may never have heard of older ones.
  AND NOT EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name IN ('peer-refused:' || c.k, 'peer-answered:' || c.k) AND f.value = 1)
),
-- The newest message answered in each chat that has one of those. One before all of them settles
-- none, so the search ends there: the chat may be long.
answered AS MATERIALIZED (
  SELECT o.tr, o.conv, max(
    coalesce((
      SELECT c.seq FROM chat c WHERE c.tr = o.tr AND c.conv = o.conv AND c.seq > o.oldest
      AND substr(c.k, 1, 5) <> 'owed:'
      -- One that another turn read settles only itself: somebody else's before it can still wait.
      AND ((c.settled AND c.attempts > 0) OR (NOT c.lost AND (c.replied
         OR (c.status = 'completed' AND c.last_error IS NULL AND c.attempts > 0
             AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || c.k AND f.value = 1)
             AND c.words))))
      ORDER BY c.seq DESC LIMIT 1), 0),
    -- A replay answers its own message and those before it, whatever came in before it ran. There
    -- are few, so each `+` has them found by their key and not by walking the chat.
    coalesce((
      SELECT max((SELECT m.seq FROM inbound_journal m
                  WHERE m.idempotency_key = substr(c.k, 6 + instr(substr(c.k, 6), ':'))))
      FROM chat c WHERE c.k > 'owed:' AND c.k < 'owed;' AND +c.tr = o.tr AND +c.conv = o.conv
      AND +c.seq > o.oldest
      AND (c.settled OR (NOT c.lost AND (c.replied
         OR (c.status = 'completed' AND c.last_error IS NULL AND c.attempts > 0
             AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || c.k AND f.value = 1)))))
      ), 0)) AS s
  FROM (SELECT tr, conv, min(seq) AS oldest FROM owed GROUP BY tr, conv) o
),
-- The owed messages some turn wasn't shown (see `unshown_flag`): the newest answer may not be
-- theirs, so for these few each later one is looked at.
unshown AS MATERIALIZED (
  SELECT o.seq, o.k, o.tr, o.conv FROM owed o
  WHERE EXISTS (SELECT 1 FROM control_flags f WHERE f.name > 'unshown:' || o.k || char(10)
                AND f.name < 'unshown:' || o.k || char(11) AND f.value = 1)
),
unanswered AS MATERIALIZED (
  SELECT o.seq FROM unshown o
  WHERE NOT EXISTS (
    SELECT 1 FROM chat c WHERE c.tr = o.tr AND c.conv = o.conv AND c.seq > o.seq
    AND substr(c.k, 1, 5) <> 'owed:'
    AND NOT EXISTS (SELECT 1 FROM control_flags f
                    WHERE f.name = 'unshown:' || o.k || char(10) || c.answerer AND f.value = 1)
    AND ((c.settled AND c.attempts > 0) OR (NOT c.lost AND (c.replied
       OR (c.status = 'completed' AND c.last_error IS NULL AND c.attempts > 0
           AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || c.k AND f.value = 1)
           AND c.words)))))
  AND NOT EXISTS (
    SELECT 1 FROM chat c WHERE c.k > 'owed:' AND c.k < 'owed;' AND +c.tr = o.tr AND +c.conv = o.conv
    AND (SELECT m.seq FROM inbound_journal m
         WHERE m.idempotency_key = substr(c.k, 6 + instr(substr(c.k, 6), ':'))) >= o.seq
    AND NOT EXISTS (SELECT 1 FROM control_flags f
                    WHERE f.name = 'unshown:' || o.k || char(10) || c.k AND f.value = 1)
    AND (c.settled OR (NOT c.lost AND (c.replied
       OR (c.status = 'completed' AND c.last_error IS NULL AND c.attempts > 0
           AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || c.k AND f.value = 1))))))
)
SELECT o.k, o.tr, o.conv, i.payload, o.at,
       -- What became of every reply to it: its own turn's, and each later try's. One its own turn
       -- was still writing when it failed says no more than that it failed.
       (SELECT CASE WHEN NOT coalesce(max(j.status = 'unknown'
                     AND (o.lost OR j.idempotency_key < 'out:' || o.answerer || ':'
                          OR j.idempotency_key > 'out:' || o.answerer || ';')), 0) THEN o.last_error
          WHEN max(j.receipt IS NOT NULL OR j.status = 'attempted'
                   OR (j.status = 'unknown' AND NOT EXISTS (SELECT 1 FROM control_flags f
                       WHERE f.name = 'never-went:' || j.idempotency_key AND f.value = 1)))
          THEN ?2 ELSE ?3 END
        FROM side_effect_journal j
        WHERE ((j.idempotency_key > 'out:' || o.answerer || ':'
                AND j.idempotency_key < 'out:' || o.answerer || ';')
          OR (j.idempotency_key > 'out:owed:' AND j.idempotency_key < 'out:owed;'
              AND instr(j.idempotency_key, ':' || o.k || ':') > 0))
        AND (j.status <> 'unknown' OR NOT EXISTS (SELECT 1 FROM side_effect_journal w
             WHERE w.idempotency_key = j.idempotency_key || ':whole'
             AND (w.receipt IS NOT NULL OR w.status = 'attempted')))), o.machine_id
FROM owed o JOIN inbound_journal i ON i.seq = o.seq
JOIN answered a ON a.tr = o.tr AND a.conv = o.conv
WHERE o.seq > a.s OR o.seq IN (SELECT seq FROM unanswered)
ORDER BY o.seq";

/// Every message still being tried that came to a chat since `?2`, but the turn `?1`, the message
/// `?3` it answers, and what it read.
const STILL_TRIED_SQL: &str = "\
WITH open AS MATERIALIZED (
  SELECT i.seq FROM inbound_journal i CROSS JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
  WHERE i.received_at_ms >= ?2 AND t.status IN ('pending', 'running')
  AND i.idempotency_key NOT IN (?1, ?3) AND substr(i.idempotency_key, 1, 5) <> 'owed:'
)
SELECT i.idempotency_key FROM open CROSS JOIN inbound_journal i ON i.seq = open.seq
JOIN inbound_journal own ON own.idempotency_key = ?1
WHERE i.transport = own.transport
AND json_extract(i.payload, '$.params.conversation_id')
    = json_extract(own.payload, '$.params.conversation_id')
AND NOT EXISTS (SELECT 1 FROM control_flags f
                WHERE f.name IN ('joined:' || i.idempotency_key || char(10) || ?1,
                                 'waited:' || i.idempotency_key || char(10) || ?1))";

/// Those that came between the turn `?1` and the message `?2`, which it read after them.
const PASSED_OVER_SQL: &str = "\
SELECT i.idempotency_key FROM inbound_journal own
JOIN inbound_journal read ON read.idempotency_key = ?2
JOIN inbound_journal i ON i.seq > own.seq AND i.seq < read.seq
JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
WHERE own.idempotency_key = ?1 AND t.status IN ('pending', 'running')
AND i.transport = own.transport AND substr(i.idempotency_key, 1, 5) <> 'owed:'
AND json_extract(i.payload, '$.params.conversation_id')
    = json_extract(own.payload, '$.params.conversation_id')
AND NOT EXISTS (SELECT 1 FROM control_flags f
                WHERE f.name IN ('joined:' || i.idempotency_key || char(10) || ?1,
                                 'waited:' || i.idempotency_key || char(10) || ?1))";

impl ArcStore {
    /// The chats with owed messages among turns received since `since_ms`, in the order their
    /// oldest owed message arrived.
    pub fn owed_inbound(&self, since_ms: u64) -> Result<Vec<OwedChat>> {
        let mut chats = self.owed_anywhere(since_ms)?;
        for chat in &mut chats {
            chat.messages.retain(|m| m.machine.is_none());
        }
        chats.retain(|chat| !chat.messages.is_empty());
        Ok(chats)
    }

    /// [`Self::owed_inbound`] with the messages another machine took in and never answered. One
    /// whose answer may have arrived stays that machine's to judge.
    pub fn owed_anywhere(&self, since_ms: u64) -> Result<Vec<OwedChat>> {
        let since = to_i64(since_ms, "since_ms")?;
        let elsewhere = self.elsewhere();
        let (mut chats, pending) = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(OWED_SQL)?;
            let rows = stmt
                .query_map(params![since, REPLY_UNCONFIRMED, REPLY_NOT_SENT], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut chats: Vec<OwedChat> = Vec::new();
            for (key, transport, conversation_id, payload, at, last_error, machine) in rows {
                // A payload SQLite holds as valid JSON parses; an odd one is kept as null.
                let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
                let heard_here = payload["sense_id"]
                    .as_str()
                    .is_some_and(|sense| HEARD_BY_EVERY_COPY.contains(&sense));
                let machine = machine.filter(|m| !heard_here && elsewhere(Some(m)));
                if machine.is_some() && last_error.as_deref() == Some(REPLY_UNCONFIRMED) {
                    continue;
                }
                let message = OwedMessage {
                    inbound_key: key,
                    payload,
                    received_at_ms: u64::try_from(at).unwrap_or(0),
                    last_error,
                    machine,
                };
                match chats
                    .iter_mut()
                    .find(|c| c.transport == transport && c.conversation_id == conversation_id)
                {
                    Some(chat) => chat.messages.push(message),
                    None => chats.push(OwedChat {
                        transport,
                        conversation_id,
                        messages: vec![message],
                    }),
                }
            }
            // A reply that may have arrived may have answered the messages before its own too.
            for chat in &mut chats {
                let error = |m: &OwedMessage, why| m.last_error.as_deref() == Some(why);
                let last = (chat.messages.iter()).rposition(|m| error(m, REPLY_UNCONFIRMED));
                for m in &mut chat.messages[..last.unwrap_or(0)] {
                    if error(m, REPLY_NOT_SENT) {
                        m.last_error = Some(REPLY_UNCONFIRMED.into());
                    }
                }
            }
            let pending = if chats.is_empty() {
                Vec::new()
            } else {
                tx.conn()
                    .prepare(
                        "SELECT substr(name, length('owed-read:') + 1) FROM control_flags
                     WHERE name > 'owed-read:' AND name < 'owed-read;' AND changed_at_ms >= ?1",
                    )?
                    .query_map([since], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            Ok((chats, pending))
        })?;
        // The sweep may see a successful delivery before SQLite can save its receipt.
        // Check the bound evidence outside the read transaction, in receipt-lock order.
        for binding in pending {
            let Some((answer, rest)) = binding.split_once("\nunshown:") else {
                continue;
            };
            let Some((question, _)) = rest.split_once('\n') else {
                continue;
            };
            if !chats
                .iter()
                .flat_map(|c| &c.messages)
                .any(|m| m.inbound_key == question)
            {
                continue;
            }
            for key in [answer.to_string(), format!("{answer}:whole")] {
                if let Some(row) = self.get_side_effect(&key)?
                    && self.returned_receipt(&row)?.is_some()
                {
                    for chat in &mut chats {
                        chat.messages.retain(|m| m.inbound_key != question);
                    }
                    break;
                }
            }
        }
        chats.retain(|chat| !chat.messages.is_empty());
        Ok(chats)
    }

    /// The owed messages of one chat since `since_ms`, oldest first, whichever machine took them
    /// in: the chat's sense is here now.
    pub fn owed_in_chat(
        &self,
        transport: &str,
        conversation_id: &str,
        since_ms: u64,
    ) -> Result<Vec<OwedMessage>> {
        Ok(self
            .owed_anywhere(since_ms)?
            .into_iter()
            .find(|c| c.transport == transport && c.conversation_id == conversation_id)
            .map(|c| c.messages)
            .unwrap_or_default())
    }

    /// Records that a message joined a running turn, before that turn's answer is sent: whatever
    /// becomes of the answer is then true of the message too, across a crash. Joining it again
    /// keeps when it first did ([`Self::joined_at`]).
    pub fn join_turn(&self, turn_key: &str, inbound_key: &str, now_ms: u64) -> Result<()> {
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO control_flags (name, value, changed_at_ms) VALUES (?1, 1, ?2) \
                 ON CONFLICT(name) DO NOTHING",
                params![joined_flag(turn_key, inbound_key), now],
            )?;
            Ok(())
        })
    }

    /// When a message joined turn `turn_key`, if it did.
    pub fn joined_at(&self, turn_key: &str, inbound_key: &str) -> Result<Option<u64>> {
        self.read_transaction(|tx| {
            let at: Option<i64> = (tx.conn())
                .query_row(
                    "SELECT changed_at_ms FROM control_flags WHERE name = ?1",
                    [joined_flag(turn_key, inbound_key)],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(at.and_then(|at| u64::try_from(at).ok()))
        })
    }

    /// Records that the side turn `side_turn` answers `inbound_key`, for [`Self::read_by_answer`].
    /// Only older versions ran those, so this is for the tests of reading what they left.
    pub fn answer_beside(&self, side_turn: &str, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&beside_flag(side_turn, inbound_key), true, now_ms)
    }

    /// The side turns that answered `inbound_key`, by key, as [`Self::answer_beside`] recorded.
    pub fn answered_beside(&self, inbound_key: &str) -> Result<Vec<String>> {
        let prefix = beside_flag("", inbound_key);
        let end = prefix.replace('\n', "\u{b}");
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT substr(name, length(?1) + 1) FROM control_flags \
                 WHERE name >= ?1 AND name < ?2 AND value = 1 ORDER BY name",
            )?;
            let sides = stmt.query_map([&prefix, &end], |r| r.get(0))?;
            Ok(sides.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// The later sends of the side turn `side_turn`, by key: each has its own time after an `@`.
    pub fn side_follow_ups(&self, side_turn: &str) -> Result<Vec<String>> {
        // 'A' is the character after '@'.
        let (from, end) = (format!("{side_turn}@"), format!("{side_turn}A"));
        let mut keys: Vec<String> = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT idempotency_key FROM side_effect_journal \
                 WHERE idempotency_key >= ?1 AND idempotency_key < ?2 ORDER BY idempotency_key",
            )?;
            let keys = stmt.query_map([&from, &end], |r| r.get(0))?;
            Ok(keys.collect::<std::result::Result<_, _>>()?)
        })?;
        keys.retain(|key| {
            let at = &key[from.len()..];
            !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit())
        });
        Ok(keys)
    }

    /// Notes that this machine finishes the message `inbound_key` for another that went quiet.
    pub fn note_taken_over(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("taken-over:{inbound_key}"), true, now_ms)
    }

    pub fn is_taken_over(&self, inbound_key: &str) -> Result<bool> {
        self.flag(&format!("taken-over:{inbound_key}"))
    }

    /// Notes whether the turn `turn_key` leaves its answer to another machine. However it then
    /// ends, its next try asks the model again. A rest it was told to take goes with the change, so
    /// that the try that answers after all can rest too.
    pub fn note_gave_way(&self, turn_key: &str, gave_way: bool, now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            let sql = "DELETE FROM side_effect_journal WHERE idempotency_key = 'rest:' || ?1";
            tx.conn().execute(sql, [turn_key])?;
            crate::backoff::set_flag(tx, &format!("gave-way:{turn_key}"), gave_way, now_ms)
        })
    }

    pub fn gave_way(&self, turn_key: &str) -> Result<bool> {
        self.flag(&format!("gave-way:{turn_key}"))
    }

    /// Notes that another machine answered the message `inbound_key`, which settles no other.
    pub fn note_peer_answered(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("peer-answered:{inbound_key}"), true, now_ms)
    }

    pub fn is_peer_answered(&self, inbound_key: &str) -> Result<bool> {
        self.flag(&format!("peer-answered:{inbound_key}"))
    }

    /// The messages taken over since `since_ms` whose turns are over and that aren't owed: each was
    /// answered, be it by a later try or with another message of its chat, or needs no answer.
    /// One whose later try is sending its answer isn't, until that is over.
    pub fn finished_for_others(&self, since_ms: u64) -> Result<Vec<String>> {
        let since = to_i64(since_ms, "since_ms")?;
        let (mut keys, tried): (Vec<String>, Vec<String>) = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.inbound_key FROM control_flags f
                 JOIN turn_attempts t ON t.inbound_key = substr(f.name, length('taken-over:') + 1)
                 WHERE f.name > 'taken-over:' AND f.name < 'taken-over;'
                   AND f.changed_at_ms >= ?1 AND t.status IN ('completed', 'abandoned')",
            )?;
            let keys = stmt.query_map([since], |r| r.get(0))?;
            let keys = keys.collect::<std::result::Result<_, _>>()?;
            let mut stmt = tx.conn().prepare(
                "SELECT t.inbound_key FROM turn_attempts t WHERE t.inbound_key > 'owed:'
                   AND t.inbound_key < 'owed;' AND t.status IN ('pending', 'running')
                   AND EXISTS (SELECT 1 FROM side_effect_journal j
                               WHERE j.idempotency_key > 'out:' || t.inbound_key || ':'
                                 AND j.idempotency_key < 'out:' || t.inbound_key || ';'
                                 AND j.status = 'attempted')",
            )?;
            let tried = stmt.query_map([], |r| r.get(0))?;
            Ok((keys, tried.collect::<std::result::Result<_, _>>()?))
        })?;
        keys.retain(|key| !tried.iter().any(|on| answers(on) == key));
        if !keys.is_empty() {
            // It came in a moment before it was noted as taken over.
            let owed = self.owed_anywhere(since_ms.saturating_sub(60_000))?;
            let owed: std::collections::HashSet<String> = (owed.into_iter())
                .flat_map(|chat| chat.messages)
                .map(|m| m.inbound_key)
                .collect();
            keys.retain(|key| !owed.contains(key));
        }
        Ok(keys)
    }

    /// Takes back [`Self::join_turn`]: the turn ended without an answer for it.
    pub fn leave_turn(&self, turn_key: &str, inbound_key: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "DELETE FROM control_flags WHERE name = ?1",
                [joined_flag(turn_key, inbound_key)],
            )?;
            Ok(())
        })
    }

    /// The turn a message joined.
    pub fn joined_turn(&self, inbound_key: &str) -> Result<Option<String>> {
        self.read_transaction(|tx| Self::joined_turn_in(tx, inbound_key))
    }

    pub(crate) fn joined_turn_in(
        tx: &crate::store::Tx<'_>,
        inbound_key: &str,
    ) -> Result<Option<String>> {
        let mut stmt = tx.conn().prepare(
            "SELECT substr(name, length(?1) + 1) FROM control_flags \
             WHERE name >= ?1 AND name < ?2 ORDER BY name LIMIT 1",
        )?;
        for prefix in [waited_flag("", inbound_key), joined_flag("", inbound_key)] {
            let end = prefix.replace('\n', "\u{b}");
            if let Some(reader) = stmt.query_row([&prefix, &end], |r| r.get(0)).optional()? {
                return Ok(Some(reader));
            }
        }
        Ok(None)
    }

    /// The messages that joined turn `turn_key`.
    pub fn joined_to(&self, turn_key: &str) -> Result<Vec<String>> {
        self.read_transaction(|tx| Self::joined_to_in(tx, turn_key))
    }

    pub(crate) fn joined_to_in(tx: &crate::store::Tx<'_>, turn_key: &str) -> Result<Vec<String>> {
        let mut stmt = tx.conn().prepare(
            "SELECT substr(name, 8, length(name) - 8 - length(?1)) FROM control_flags \
             WHERE ((name >= 'waited:' AND name < 'waited;') OR (name >= 'joined:' AND name < 'joined;')) \
             AND substr(name, -length(?1) - 1) = char(10) || ?1 ORDER BY rowid",
        )?;
        let keys = stmt.query_map([turn_key], |r| r.get(0))?;
        Ok(keys.collect::<std::result::Result<_, _>>()?)
    }

    /// The platform ids of the messages the answer of turn `turn_key` had read since `since_ms`,
    /// oldest first: `inbound_key`, the message it answers, with those before it and those that
    /// joined, or for a side turn only those it was given.
    /// `None` when its chat has had no other message since, so the answer covers them all.
    pub fn read_by_answer(
        &self,
        turn_key: &str,
        inbound_key: &str,
        since_ms: u64,
    ) -> Result<Option<Vec<String>>> {
        self.read_by_delivery(turn_key, inbound_key, since_ms, None)
    }

    /// A transport confirmation can precede the receipt commit. Use only the read set
    /// journaled with that exact outbound, without consuming pending delivery evidence.
    pub fn read_by_delivery(
        &self,
        turn_key: &str,
        inbound_key: &str,
        since_ms: u64,
        confirmed: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let since = to_i64(since_ms, "since_ms")?;
        let read = confirmed.map(answer_read_prefix);
        let found: Vec<(String, bool)> = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(READ_BY_SQL)?;
            let beside = turn_key.starts_with(SIDE_TURN_PREFIX);
            let rows = stmt
                .query_map(params![inbound_key, turn_key, since, beside, read], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })?;
        let mut read: Vec<String> = Vec::new();
        for (id, _) in found.iter().filter(|(_, had)| *had) {
            if !read.contains(id) {
                read.push(id.clone());
            }
        }
        let more = found.iter().any(|(id, _)| !read.contains(id));
        Ok(more.then_some(read))
    }

    /// Records, as the turn `turn_key` starts, which unanswered messages of its chat it hasn't been
    /// shown: those still being tried since `since_ms`, and those in `owed`, until
    /// [`Self::note_shown`] says otherwise. `afresh` when it starts from its message again;
    /// otherwise it goes on from saved steps, and what it was shown before still holds.
    pub fn note_unshown(
        &self,
        turn_key: &str,
        owed: &[OwedMessage],
        afresh: bool,
        since_ms: u64,
        now_ms: u64,
    ) -> Result<()> {
        let own = answers(turn_key);
        let since = to_i64(since_ms, "since_ms")?;
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            let conn = tx.conn();
            if afresh {
                conn.execute(
                    "DELETE FROM control_flags WHERE name > 'unshown:' AND name < 'unshown;' \
                     AND substr(name, -length(?1) - 1) = char(10) || ?1",
                    [turn_key],
                )?;
            }
            let tried: Vec<String> = conn
                .prepare(STILL_TRIED_SQL)?
                .query_map(params![turn_key, since, own], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for key in tried {
                set_flag(tx, &unshown_flag(turn_key, &key), true, now_ms)?;
            }
            for m in owed.iter().filter(|m| m.inbound_key != own) {
                conn.execute(
                    "INSERT OR IGNORE INTO control_flags (name, value, changed_at_ms) \
                     VALUES (?1, 1, ?2)",
                    params![unshown_flag(turn_key, &m.inbound_key), now],
                )?;
            }
            Ok(())
        })
    }

    /// Records that the turn `turn_key` is shown `owed`, so its answer is one to them too.
    pub fn note_shown(&self, turn_key: &str, owed: &[OwedMessage], now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            for m in owed {
                set_flag(tx, &unshown_flag(turn_key, &m.inbound_key), false, now_ms)?;
            }
            Ok(())
        })
    }

    /// Records that the turn `turn_key` is shown only the start of the messages `keys`, which can be
    /// its own or one that joined it: its answer isn't taken for one to them.
    pub fn note_cut(&self, turn_key: &str, keys: &[String], now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            for key in keys {
                set_flag(tx, &unshown_flag(turn_key, key), true, now_ms)?;
            }
            Ok(())
        })
    }

    /// Whether the turn `turn_key` is known to have run without being shown `inbound_key`.
    pub fn unshown(&self, turn_key: &str, inbound_key: &str) -> Result<bool> {
        self.flag(&unshown_flag(turn_key, inbound_key))
    }

    /// Records which messages the running turn `turn_key` hasn't read as it reads `inbound_key`,
    /// which came after them. Goes with [`Self::join_turn`].
    pub fn pass_over(&self, turn_key: &str, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.transaction(|tx| pass_over(tx, turn_key, inbound_key, now_ms))
    }

    /// A silent turn completed successfully, but did not answer earlier messages.
    pub fn mark_unanswered(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("unanswered:{inbound_key}"), true, now_ms)
    }

    /// Marks the failed turn `inbound_key` as settled by its recovery turn's answer.
    pub fn settle_owed(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&settled_flag(inbound_key), true, now_ms)
    }

    /// Records whether an outage is what stops the turn `replay_key`, before its try is given up:
    /// however the turn then ends without an answer, a crash or a long absence included,
    /// [`Self::reopen_after_outage`] may run it again.
    pub fn note_outage(&self, replay_key: &str, outage: bool, now_ms: u64) -> Result<()> {
        self.set_flag(&outage_flag(replay_key), outage, now_ms)
    }

    /// Puts the turn `replay_key` back to `pending` with all its tries, as if it arrived now, if
    /// an outage ended it ([`Self::note_outage`]). Each outage allows this once, so a turn that
    /// then ends another way stays ended. Its attempts count on, since what it sent is named by
    /// them. Returns the attempts it has had, or `None` when it stays as it was.
    pub fn reopen_after_outage(&self, replay_key: &str, now_ms: u64) -> Result<Option<u32>> {
        let ended = format!(
            "status = 'abandoned' AND EXISTS (SELECT 1 FROM control_flags \
             WHERE name = '{OUTAGE_FLAG}' || turn_attempts.inbound_key AND value = 1)"
        );
        self.reopen(replay_key, &ended, |attempts| attempts, now_ms)
    }

    /// Puts the turn `replay_key` back to `pending` for another try after it failed, whatever
    /// ended it: abandoned, or settled with an error. After `max_attempts` in all it has one try,
    /// so a turn that always crashes does so once each time. A turn that was refused stays ended.
    /// Its attempts count on. Returns the attempts it has had, or `None` when it stays as it was.
    pub fn reopen_failed(
        &self,
        replay_key: &str,
        max_attempts: u32,
        now_ms: u64,
    ) -> Result<Option<u32>> {
        let ended = "(status = 'abandoned' OR (status = 'completed' AND last_error IS NOT NULL)) \
             AND NOT EXISTS (SELECT 1 FROM control_flags \
             WHERE name = 'turn-refused:' || turn_attempts.inbound_key AND value = 1)";
        let stepped = |attempts: u32| (attempts + 1).saturating_sub(max_attempts);
        self.reopen(replay_key, ended, stepped, now_ms)
    }

    /// Puts the turn `replay_key` back to `pending` as if it arrived now, if the SQL condition
    /// `ended` holds. The attempts up to `stepped` no longer count towards its bound.
    fn reopen(
        &self,
        replay_key: &str,
        ended: &str,
        stepped: impl Fn(u32) -> u32,
        now_ms: u64,
    ) -> Result<Option<u32>> {
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            let c = tx.conn();
            let attempts: Option<u32> = c
                .query_row(
                    &format!(
                        "UPDATE turn_attempts SET status = 'pending', last_started_ms = NULL, \
                         generation = generation + 1 \
                         WHERE inbound_key = ?1 AND {ended} RETURNING attempts"
                    ),
                    [replay_key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(attempts) = attempts {
                c.execute(
                    "DELETE FROM control_flags WHERE name = ?1",
                    [outage_flag(replay_key)],
                )?;
                // What of it never went is no answer, and its next try says it under the same key.
                for table in ["side_effect_payloads", "side_effect_journal"] {
                    c.execute(
                        &format!(
                            "DELETE FROM {table} WHERE idempotency_key > 'out:' || ?1 || ':' \
                             AND idempotency_key < 'out:' || ?1 || ';' \
                             AND EXISTS (SELECT 1 FROM control_flags \
                             WHERE name = 'never-went:' || idempotency_key AND value = 1)"
                        ),
                        [replay_key],
                    )?;
                }
                c.execute(
                    "DELETE FROM control_flags WHERE name > 'never-went:out:' || ?1 || ':' \
                     AND name < 'never-went:out:' || ?1 || ';'",
                    [replay_key],
                )?;
                // The bound counts the attempts since the last step.
                let ran_on = crate::journals::ran_on_kept("?2");
                c.execute(
                    &format!(
                        "UPDATE inbound_journal SET received_at_ms = ?1, payload = \
                         json_set(json_remove(payload, '$.alive_ms'), '$.stepped', ?2, {ran_on}) \
                         WHERE idempotency_key = ?3"
                    ),
                    params![now, stepped(attempts), replay_key],
                )?;
            }
            Ok(attempts)
        })
    }

    /// The flag that says a try at the turn `key` on `build` was given up, and when. It is set
    /// (true) when no outage ended the try.
    fn tried_flag(build: &str, key: &str) -> String {
        format!("owed-failed-on:{build}:{key}")
    }

    /// Records that a try at the turn `key` on `build` was given up now.
    pub fn note_tried(&self, build: &str, key: &str, outage: bool, now_ms: u64) -> Result<()> {
        self.set_flag(&Self::tried_flag(build, key), !outage, now_ms)
    }

    /// Whether a try at the turn `key` was given up on `build`, and if so whether something other
    /// than an outage ended the last one.
    pub fn tried(&self, build: &str, key: &str) -> Result<Option<bool>> {
        self.read_transaction(|tx| {
            Ok(tx
                .conn()
                .query_row(
                    "SELECT value FROM control_flags WHERE name = ?1",
                    [Self::tried_flag(build, key)],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    /// When a try at the turn `key` last started or was given up on `build`, whichever is later.
    pub fn last_try_ms(&self, build: &str, key: &str) -> Result<Option<u64>> {
        let at: Option<i64> = self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT max(at) FROM ( \
                   SELECT changed_at_ms AS at FROM control_flags WHERE name = ?1 \
                   UNION ALL SELECT last_started_ms FROM turn_attempts WHERE inbound_key = ?2)",
                params![Self::tried_flag(build, key), key],
                |r| r.get(0),
            )?)
        })?;
        Ok(at.and_then(|at| u64::try_from(at).ok()))
    }

    /// Records that the agent, asked on `build` about the failed message `inbound_key`, chose not
    /// to answer it, so it isn't asked again there.
    pub fn note_left_unanswered(&self, build: &str, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("owed-left:{build}:{inbound_key}"), true, now_ms)
    }

    /// Whether [`Self::note_left_unanswered`] was called for `inbound_key` on `build`.
    pub fn left_unanswered(&self, build: &str, inbound_key: &str) -> Result<bool> {
        self.flag(&format!("owed-left:{build}:{inbound_key}"))
    }

    /// Forgets answer tracking older than the debt window, not restart-group identities.
    /// Returns how many records it dropped.
    pub fn forget_answers(&self, before_ms: u64) -> Result<usize> {
        let before = to_i64(before_ms, "before_ms")?;
        self.transaction(|tx| {
            // Older builds wrote both kinds as `joined:`. Preserve a still-known
            // group before expiring its links; never infer membership from words.
            tx.conn().execute(
                "UPDATE control_flags SET name = 'waited:' || substr(name, 8) \
                 WHERE changed_at_ms < ?1 AND name > 'joined:' AND name < 'joined;' \
                 AND EXISTS (SELECT 1 FROM inbound_journal i \
                     WHERE i.idempotency_key = substr(name, instr(name, char(10)) + 1) \
                     AND json_type(i.payload, '$.waited') = 'array')",
                params![before],
            )?;
            Ok(tx.conn().execute(
                "DELETE FROM control_flags WHERE changed_at_ms < ?1 AND (\
                 (name > 'joined:' AND name < 'joined;') \
                 OR (name > 'beside:' AND name < 'beside;') \
                 OR (name > 'unshown:' AND name < 'unshown;') \
                 OR (name > 'owed-read:' AND name < 'owed-read;') \
                 OR (name > 'owed-settled:' AND name < 'owed-settled;') \
                 OR (name > 'owed-outage:' AND name < 'owed-outage;') \
                 OR (name > 'owed-failed-on:' AND name < 'owed-failed-on;') \
                 OR (name > 'owed-left:' AND name < 'owed-left;') \
                 OR (name > 'unanswered:' AND name < 'unanswered;') \
                 OR (name > 'peer-answered:' AND name < 'peer-answered;') \
                 OR (name > 'gave-way:' AND name < 'gave-way;') \
                 OR (name > 'never-went:' AND name < 'never-went;') \
                 OR (name > 'unsent:' AND name < 'unsent;') \
                 OR (name > 'wrote:' AND name < 'wrote;'))",
                params![before],
            )?)
        })
    }

    /// Whether [`Self::settle_owed`] marked `inbound_key`.
    pub fn owed_settled(&self, inbound_key: &str) -> Result<bool> {
        self.flag(&settled_flag(inbound_key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journals::{InboundEvent, TurnStatus};
    use rusqlite::StatementStatus;
    use serde_json::json;

    fn came_in(store: &ArcStore, key: &str) {
        came_in_to(store, key, answers(key));
    }

    fn came_in_to(store: &ArcStore, key: &str, chat: &str) {
        let payload = json!({"params": {"conversation_id": chat,
            "content_blocks": [{"kind": "text", "text": "hello"}]}});
        let ev = InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&ev, 1_000).unwrap();
    }

    #[test]
    fn a_message_taken_over_is_finished_only_once_its_turn_did_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["answered", "failed", "open", "own"] {
            came_in(&store, key);
            if key != "own" {
                store.note_taken_over(key, 2_000).unwrap();
            }
            if key != "open" {
                store.complete_turn(key).unwrap();
            }
        }
        store.note_turn_error("failed", "no model").unwrap();
        assert_eq!(store.finished_for_others(0).unwrap(), ["answered"]);
        assert!(store.finished_for_others(2_001).unwrap().is_empty());
        // Its recovery told them after all.
        store.settle_owed("failed", 3_000).unwrap();
        assert_eq!(store.finished_for_others(0).unwrap().len(), 2);
        // One given up, as in an outage, until a later try answers it.
        came_in(&store, "given up");
        store.note_taken_over("given up", 2_000).unwrap();
        let (now, later) = (4_000, "owed:v2-1:given up");
        store.begin_turn("given up", 1, now).unwrap();
        store.fail_turn("given up", "no model", 1).unwrap();
        assert_eq!(store.finished_for_others(0).unwrap().len(), 2);
        came_in(&store, later);
        store.begin_turn(later, 1, now).unwrap();
        store.complete_turn(later).unwrap();
        assert_eq!(store.finished_for_others(0).unwrap().len(), 3);
        // Another machine's answer to the newest of a chat leaves an older one owed.
        for key in ["older", "answered there"] {
            came_in_to(&store, key, "two machines");
            store.begin_turn(key, 1, now).unwrap();
            store.fail_turn(key, "no model", 1).unwrap();
        }
        store.note_peer_answered("answered there", now).unwrap();
        let owed = store.owed_inbound(0).unwrap();
        let owed = owed.iter().find(|c| c.conversation_id == "two machines");
        let owed = owed.unwrap().messages.iter().map(|m| &m.inbound_key);
        assert_eq!(owed.collect::<Vec<_>>(), ["older"]);
        // Two of one chat that both failed: the later try is for the newest, and answers both.
        for key in ["earlier", "newest"] {
            came_in_to(&store, key, "burst");
            store.note_taken_over(key, 2_000).unwrap();
            store.begin_turn(key, 1, now).unwrap();
            store.fail_turn(key, "no model", 1).unwrap();
        }
        assert_eq!(store.finished_for_others(0).unwrap().len(), 3);
        let later = "owed:v2-1:newest";
        came_in_to(&store, later, "burst");
        store.begin_turn(later, 1, now).unwrap();
        store.complete_turn(later).unwrap();
        assert_eq!(store.finished_for_others(0).unwrap().len(), 5);
    }

    #[test]
    fn a_message_that_joined_a_turn_is_open_while_that_turns_answer_is_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["first", "joined", "before"] {
            came_in(&store, key);
        }
        store.join_turn("first", "joined", 1_500).unwrap();
        for key in ["first", "joined", "before"] {
            store.complete_turn(key).unwrap();
        }
        let open = || {
            let open = store.open_messages(0, 9).unwrap().into_iter();
            open.map(|(key, _, sending)| (key, sending))
                .collect::<Vec<_>>()
        };
        assert!(open().is_empty());
        let send = crate::SideEffectAttempt {
            idempotency_key: "out:first:1",
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        store.begin_side_effect(&send, 2_000).unwrap();
        assert_eq!(open(), [("first".into(), true), ("joined".into(), true)]);
    }

    #[test]
    fn a_message_that_joins_its_turn_again_keeps_when_it_first_did() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(store.joined_at("turn", "m1").unwrap(), None);
        store.join_turn("turn", "m1", 5).unwrap();
        store.join_turn("turn", "m1", 9).unwrap();
        assert_eq!(store.joined_at("turn", "m1").unwrap(), Some(5));
        store.leave_turn("turn", "m1").unwrap();
        store.join_turn("turn", "m1", 9).unwrap();
        assert_eq!(store.joined_at("turn", "m1").unwrap(), Some(9));
    }

    #[test]
    fn a_second_look_given_up_after_crashes_is_owed_to_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let payload = json!({"params": {"conversation_id": "c",
            "content_blocks": [{"kind": "text", "text": "hello"}]}});
        for idempotency_key in ["chat:m1", "chat:m0#look"] {
            let ev = InboundEvent {
                transport: "chat",
                idempotency_key,
                payload: &payload,
            };
            store.record_inbound(&ev, 1_000).unwrap();
            store.begin_turn(idempotency_key, 1, 1_000).unwrap();
        }
        assert_eq!(store.recover_incomplete(1).unwrap().abandoned.len(), 2);
        let owed = store.owed_in_chat("chat", "c", 0).unwrap();
        let keys: Vec<_> = owed.iter().map(|m| m.inbound_key.as_str()).collect();
        assert_eq!(keys, ["chat:m1"]);
    }

    /// SQLite's steps for looking over 40 turns, each its own chat's message, when `joined` of the
    /// agent's messages were read by another turn.
    fn steps(joined: usize) -> i32 {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        for n in 0..40 {
            let key = format!("chat:{n}");
            let payload = json!({"params": {"conversation_id": format!("c{n}"),
                "content_blocks": [{"kind": "text", "text": "hello"}]}});
            let ev = InboundEvent {
                transport: "chat",
                idempotency_key: &key,
                payload: &payload,
            };
            store.record_inbound(&ev, 1_000).unwrap();
        }
        for n in 0..joined {
            let flag = joined_flag("chat:0", &format!("old:{n}"));
            store.set_flag(&flag, true, 1_000).unwrap();
        }
        let conn = store.lock_conn();
        let mut stmt = conn.prepare(OWED_SQL).unwrap();
        let mut rows = stmt
            .query(params![0, REPLY_UNCONFIRMED, REPLY_NOT_SENT])
            .unwrap();
        assert!(rows.next().unwrap().is_none(), "nothing failed");
        drop(rows);
        stmt.get_status(StatementStatus::VmStep)
    }

    /// An answer had read what came before its message and what joined its turn, and a side turn's
    /// only what it was given, whatever kind of id the platform gives. Another chat's messages
    /// don't count.
    #[test]
    fn an_answer_had_read_its_message_and_those_that_joined_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let write = |key: &str, chat: &str, id: serde_json::Value| {
            let payload = json!({"params": {"conversation_id": chat,
                "transport_meta": {"message_id": id}}});
            let ev = InboundEvent {
                transport: "chat",
                idempotency_key: key,
                payload: &payload,
            };
            store.record_inbound(&ev, 1_000).unwrap();
        };
        let read = || store.read_by_answer("t1", "asked", 0).unwrap();
        write("before", "c1", json!(41));
        write("asked", "c1", json!("m42"));
        write("elsewhere", "c2", json!("m43"));
        assert_eq!(read(), None);

        write("joined", "c1", json!("m44"));
        assert_eq!(read().unwrap(), ["41", "m42"]);
        store
            .set_flag(&joined_flag("t1", "joined"), true, 1_000)
            .unwrap();
        write("no id", "c1", serde_json::Value::Null);
        assert_eq!(read(), None);

        write("taken", "c1", json!("m45"));
        store.answer_beside("side:asked", "taken", 1_000).unwrap();
        assert_eq!(read().unwrap(), ["41", "m42", "m44"]);
        let side = store.read_by_answer("side:asked", "asked", 0).unwrap();
        assert_eq!(side.unwrap(), ["m42", "m45"]);

        // An earlier one that still waited for its own next try wasn't put to the turn.
        let unshown = unshown_flag("t1", "before");
        store.set_flag(&unshown, true, 1_000).unwrap();
        assert_eq!(read().unwrap(), ["m42", "m44"]);
    }

    /// The second message comes once the first's turn runs, and waits for a turn of its own. The
    /// first's turn then reads the third and answers. Only the note of what it passed over keeps
    /// the second owed.
    #[test]
    fn a_turn_that_reads_a_later_message_leaves_the_one_it_passed_over_owed() {
        for noted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let arrives = |key: &str, at: u64| {
                let payload = json!({"params": {"conversation_id": "c", "content_blocks": [
                    {"kind": "text", "text": key}]}});
                let event = InboundEvent {
                    transport: "slack",
                    idempotency_key: key,
                    payload: &payload,
                };
                store.record_inbound(&event, at).unwrap();
            };
            arrives("first", 1);
            store.begin_turn("first", 3, 2).unwrap();
            store.note_unshown("first", &[], true, 0, 2).unwrap();
            arrives("second", 3);
            arrives("third", 4);
            if noted {
                store.pass_over("first", "third", 5).unwrap();
            }
            store.join_turn("first", "third", 5).unwrap();
            store
                .record_sent_elsewhere("out:first:1", &json!({"id": "m"}), 5)
                .unwrap();
            store.complete_turn("first").unwrap();
            store.complete_turn("third").unwrap();
            store.begin_turn("second", 1, 6).unwrap();
            store.fail_turn("second", "no", 1).unwrap();
            let owed = store.owed_in_chat("slack", "c", 0).unwrap();
            let owed: Vec<&str> = owed.iter().map(|m| m.inbound_key.as_str()).collect();
            let left: &[&str] = if noted { &["second"] } else { &[] };
            assert_eq!(owed, left);
        }
    }

    /// Alice's turn had read what she wrote after Bob did. Settling that says nothing of his.
    #[test]
    fn settling_what_a_turn_had_read_leaves_an_earlier_message_of_somebody_else_owed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        for key in ["alice", "bob", "alice again"] {
            let payload = json!({"params": {"conversation_id": "group",
                "content_blocks": [{"kind": "text", "text": "hello"}]}});
            let ev = InboundEvent {
                transport: "chat",
                idempotency_key: key,
                payload: &payload,
            };
            store.record_inbound(&ev, 1_000).unwrap();
            if key != "alice again" {
                store.begin_turn(key, 1, 2_000).unwrap();
            }
            store.fail_turn(key, "it stopped", 0).unwrap();
        }
        let owed = || {
            let chats = store.owed_inbound(0).unwrap();
            let messages = chats.into_iter().flat_map(|chat| chat.messages);
            messages.map(|m| m.inbound_key).collect::<Vec<_>>()
        };
        assert_eq!(owed(), ["alice", "bob", "alice again"]);
        store.settle_owed("alice", 3_000).unwrap();
        store.settle_owed("alice again", 3_000).unwrap();
        assert_eq!(owed(), ["bob"]);
        // An answer of its own still covers what came before it.
        store.reopen_failed("alice again", 1, 4_000).unwrap();
        store.begin_turn("alice again", 1, 4_000).unwrap();
        store.fail_turn("alice again", "it stopped", 0).unwrap();
        assert_eq!(owed(), [""; 0]);
    }

    #[test]
    fn only_a_turn_an_outage_ended_is_reopened_and_once_for_each_outage() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let key = "owed:v1:chat:1";
        let ev = InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &json!({}),
        };
        store.record_inbound(&ev, 1_000).unwrap();
        let give_up = || {
            store.begin_turn(key, 1, 2_000).unwrap();
            store.fail_turn(key, "it stopped", 1).unwrap()
        };
        assert_eq!(give_up(), TurnStatus::Abandoned);
        assert_eq!(store.reopen_after_outage(key, 3_000).unwrap(), None);
        store.note_outage(key, true, 3_000).unwrap();
        assert_eq!(store.reopen_after_outage(key, 3_000).unwrap(), Some(1));
        assert_eq!(store.reopen_after_outage(key, 3_000).unwrap(), None);
        // It has its tries again, and another ending is final.
        assert_eq!(give_up(), TurnStatus::Abandoned);
        assert_eq!(store.turn_attempt(key).unwrap().unwrap().attempts, 2);
        assert_eq!(store.reopen_after_outage(key, 4_000).unwrap(), None);
        // What stopped it last counts.
        store.note_outage(key, true, 5_000).unwrap();
        store.note_outage(key, false, 5_000).unwrap();
        assert_eq!(store.reopen_after_outage(key, 5_000).unwrap(), None);
    }

    #[test]
    fn a_failed_turn_is_reopened_for_one_more_try_and_an_answered_one_never() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let write = |key: &str| {
            let ev = InboundEvent {
                transport: "chat",
                idempotency_key: key,
                payload: &json!({}),
            };
            store.record_inbound(&ev, 1_000).unwrap();
        };
        let fail = |key: &str, at: u64| {
            store.begin_turn(key, 3, at).unwrap();
            store.fail_turn(key, "it stood still", 3).unwrap()
        };
        let key = "owed:v1:chat:1";
        write(key);
        assert_eq!(store.last_try_ms("v1", key).unwrap(), None);
        assert_eq!(fail(key, 2_000), TurnStatus::Pending);
        assert_eq!(
            store.reopen_failed(key, 3, 2_500).unwrap(),
            None,
            "not over"
        );
        fail(key, 3_000);
        assert_eq!(fail(key, 4_000), TurnStatus::Abandoned);
        assert_eq!(store.last_try_ms("v1", key).unwrap(), Some(4_000));

        store.note_tried("v1", key, true, 5_000).unwrap();
        assert_eq!(store.last_try_ms("v1", key).unwrap(), Some(5_000));
        assert_eq!(store.tried("v1", key).unwrap(), Some(false));
        assert_eq!(store.tried("v2", key).unwrap(), None);

        for attempts in 3..6 {
            assert_eq!(store.reopen_failed(key, 3, 6_000).unwrap(), Some(attempts));
            assert_eq!(store.reopen_failed(key, 3, 6_000).unwrap(), None);
            assert_eq!(fail(key, 7_000), TurnStatus::Abandoned, "one try each time");
        }

        // Settled with an error counts as failed; settled without one is over.
        write("owed:v1:chat:2");
        store.begin_turn("owed:v1:chat:2", 3, 2_000).unwrap();
        store.note_turn_error("owed:v1:chat:2", "refused").unwrap();
        store.complete_turn("owed:v1:chat:2").unwrap();
        assert_eq!(
            store.reopen_failed("owed:v1:chat:2", 3, 3_000).unwrap(),
            Some(1)
        );
        store.begin_turn("owed:v1:chat:2", 3, 4_000).unwrap();
        store.complete_turn("owed:v1:chat:2").unwrap();
        assert_eq!(
            store.reopen_failed("owed:v1:chat:2", 3, 5_000).unwrap(),
            None
        );
    }

    /// Each held message asks this again every two seconds, and it once took seconds, all of them
    /// spent on flags of other messages (ouroboros#3530).
    #[test]
    fn looking_for_owed_messages_costs_no_more_when_many_messages_joined_turns() {
        assert_eq!(steps(0), steps(500));
    }

    /// The query before it stopped opening every message, which says who is owed. It has changed
    /// since only where what is owed did.
    const EVERY_MESSAGE_SQL: &str = "\
WITH turns AS (
  -- The flag is sought by its name (see `joined_flag`): a join would walk every one for each turn.
  SELECT t.*, CASE WHEN t.attempts = 0 THEN coalesce(
      (SELECT substr(f.name, length('joined:' || t.inbound_key) + 2) FROM control_flags f
       WHERE f.name > 'joined:' || t.inbound_key || char(10)
       AND f.name < 'joined:' || t.inbound_key || char(11)),
      t.inbound_key) ELSE t.inbound_key END AS answerer
  FROM turn_attempts t
),
chat AS (
  SELECT i.seq, i.idempotency_key AS k, i.transport AS tr,
         json_extract(i.payload, '$.params.conversation_id') AS conv,
         i.payload, i.received_at_ms AS at, t.status, t.last_error, t.attempts, t.machine_id,
         t.answerer,
         EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'unshown:' || i.idempotency_key || char(10) || t.answerer
                 AND f.value = 1) AS unshown_by_answerer,
         EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'owed-settled:' || i.idempotency_key AND f.value = 1) AS settled,
         EXISTS (SELECT 1 FROM side_effect_journal j
                 WHERE j.idempotency_key > 'out:' || t.answerer || ':'
                 AND j.idempotency_key < 'out:' || t.answerer || ';'
                 AND j.status = 'unknown'
                 -- A stream that could not be finished is sent again whole, under its own key.
                 AND NOT EXISTS (SELECT 1 FROM side_effect_journal w
                                 WHERE w.idempotency_key = j.idempotency_key || ':whole'
                                 AND (w.receipt IS NOT NULL OR w.status = 'attempted'))) AS lost,
         EXISTS (SELECT 1 FROM side_effect_journal j
                 WHERE j.idempotency_key > 'out:' || t.answerer || ':'
                 AND j.idempotency_key < 'out:' || t.answerer || ';'
                 AND (j.receipt IS NOT NULL OR j.status = 'attempted')) AS replied,
         (EXISTS (SELECT 1 FROM json_each(i.payload, '$.params.content_blocks') b
                  WHERE json_extract(b.value, '$.kind') = 'text')
          OR coalesce(json_array_length(i.payload, '$.params.attachments'), 0) > 0) AS words
  FROM inbound_journal i JOIN turns t ON t.inbound_key = i.idempotency_key
  WHERE i.received_at_ms >= ?1
  AND NOT EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name = 'turn-refused:' || i.idempotency_key AND f.value = 1)
  -- A stopped approval answer is neither owed nor an answer to earlier debt.
  -- The stop belongs to this inbound, not to every message sharing its answerer.
  AND NOT EXISTS (SELECT 1 FROM side_effect_payloads p
                  WHERE p.idempotency_key = 'decisions:refusal_stop:' || i.idempotency_key)
  -- What another of the agent's sessions handed a turn to say as written, as older versions did,
  -- is neither owed nor an answer. What one brought to the chat is owed like anything else there.
  AND (json_type(i.payload, '$.params.transport_meta.relay') IS NULL
       OR coalesce(json_extract(i.payload, '$.params.idempotency_key'), 'relay:') NOT LIKE 'relay:%')
),
answered AS (
  SELECT tr, conv, answerer, CASE WHEN substr(k, 1, 5) = 'owed:' THEN (
      SELECT m.seq FROM inbound_journal m
      WHERE m.idempotency_key = substr(k, 6 + instr(substr(k, 6), ':'))) ELSE seq END AS s
  FROM chat
  WHERE (settled AND (attempts > 0 OR substr(k, 1, 5) = 'owed:')) OR (NOT lost AND (replied
     OR (status = 'completed' AND last_error IS NULL AND attempts > 0
         AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || k AND f.value = 1)
         AND (words OR substr(k, 1, 5) = 'owed:'))))
)
SELECT c.k, c.tr, c.conv, c.payload, c.at, CASE WHEN c.lost
    OR EXISTS (SELECT 1 FROM side_effect_journal j
               WHERE j.idempotency_key LIKE 'out:owed:%:' || c.k || ':%' AND j.status = 'unknown'
               AND NOT EXISTS (SELECT 1 FROM side_effect_journal w
                               WHERE w.idempotency_key = j.idempotency_key || ':whole'
                               AND (w.receipt IS NOT NULL OR w.status = 'attempted')))
  THEN ?2 ELSE c.last_error END, c.machine_id
FROM chat c
WHERE substr(c.k, 1, 5) <> 'owed:' AND c.words AND c.conv IS NOT NULL
  AND (c.status = 'abandoned' OR (c.status = 'completed' AND (c.lost OR c.last_error IS NOT NULL)))
  AND NOT c.settled AND (c.lost OR NOT c.replied OR c.unshown_by_answerer)
  AND NOT EXISTS (SELECT 1 FROM control_flags f
                  WHERE f.name IN ('peer-refused:' || c.k, 'peer-answered:' || c.k) AND f.value = 1)
  AND NOT EXISTS (SELECT 1 FROM answered a WHERE a.tr = c.tr AND a.conv = c.conv AND a.s >= c.seq
                  AND NOT EXISTS (SELECT 1 FROM control_flags f
                                  WHERE f.name = 'unshown:' || c.k || char(10) || a.answerer
                                  AND f.value = 1))
ORDER BY c.seq";

    /// Fills `store` with `n` messages in a few chats, whose turns, replies and flags are in every
    /// state, chosen by `seed`.
    fn fill_at_random(store: &ArcStore, n: u64, seed: u64) {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut roll = |sides: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) % sides
        };
        let conn = store.lock_conn();
        let flag = |name: String, value: bool| {
            conn.execute(
                "INSERT OR IGNORE INTO control_flags (name, value, changed_at_ms) VALUES (?1, ?2, 0)",
                params![name, value],
            )
            .unwrap();
        };
        let effect = |key: &str, status: &str, receipt: Option<&str>| {
            conn.execute(
                "INSERT INTO side_effect_journal (idempotency_key, action, digest, \
                 supports_idempotency, can_reconcile, status, attempts, receipt, \
                 attempted_at_ms, generation) VALUES (?1, 'send', '', 1, 1, ?2, 1, ?3, 0, 1)",
                params![key, status, receipt],
            )
            .unwrap();
        };
        let key = |n: u64| {
            if n % 5 == 4 {
                // It answers one with others after it.
                format!("owed:b:m{}", n - 4)
            } else {
                format!("m{n}")
            }
        };
        for x in 0..n {
            let k = key(x);
            let mut payload =
                json!({"params": {"content_blocks": [{"kind": "text", "text": "hi"}]}});
            match roll(8) {
                0 => {}
                chat => payload["params"]["conversation_id"] = json!(format!("c{}", chat % 3)),
            }
            match roll(8) {
                0 => payload["params"]["content_blocks"] = json!([]),
                1 => payload["params"]["content_blocks"] = json!([{"kind": "image"}]),
                _ => {}
            }
            if roll(10) == 0 {
                payload["params"]["attachments"] = json!([1]);
            }
            if roll(15) == 0 {
                payload["params"]["transport_meta"] = json!({"relay": 1});
            }
            conn.execute(
                "INSERT INTO inbound_journal (idempotency_key, transport, payload, received_at_ms) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    k,
                    ["a", "b"][roll(2) as usize],
                    payload.to_string(),
                    (x + roll(6)) as i64
                ],
            )
            .unwrap();
            if roll(20) > 0 {
                let status = ["abandoned", "completed", "completed", "running", "pending"];
                let error = (roll(2) == 0).then_some("failed");
                let machine = (roll(2) == 0).then_some("m");
                conn.execute(
                    "INSERT INTO turn_attempts (inbound_key, attempts, status, last_error, \
                     generation, machine_id) VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                    params![k, roll(3) as i64, status[roll(5) as usize], error, machine],
                )
                .unwrap();
            }
            let names = [
                "owed-settled:",
                "turn-refused:",
                "peer-refused:",
                "peer-answered:",
                "unanswered:",
            ];
            for name in names {
                if roll(10) == 0 {
                    flag(format!("{name}{k}"), roll(3) > 0);
                }
            }
            if roll(5) == 0 {
                flag(joined_flag(&key(roll(x + 1)), &k), true);
            }
            for _ in 0..roll(4) {
                flag(unshown_flag(&key(x + roll(n - x)), &k), roll(5) > 0);
            }
            if roll(20) == 0 {
                conn.execute(
                    "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, '{}')",
                    [format!("decisions:refusal_stop:{k}")],
                )
                .unwrap();
            }
            for part in 0..roll(3) {
                let out = format!("out:{k}:{part}");
                match roll(8) {
                    0 | 1 => effect(&out, "unknown", None),
                    2 => {
                        effect(&out, "unknown", None);
                        let whole = ["attempted", "unknown"][roll(2) as usize];
                        effect(&format!("{out}:whole"), whole, None);
                    }
                    3 => effect(&out, "attempted", None),
                    4 => effect(&out, "cleared", None),
                    5 | 6 => effect(&out, "receipt", Some("{}")),
                    _ => {}
                }
            }
        }
    }

    /// Opening only the failed messages and their chats finds what opening every message did.
    #[test]
    fn the_same_messages_are_owed_as_when_every_message_was_opened() {
        let mut owed = 0;
        for seed in 1..=60 {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
            fill_at_random(&store, 40, seed);
            let conn = store.lock_conn();
            let read = |sql: &str, since: i64| -> Vec<Vec<rusqlite::types::Value>> {
                let mut stmt = conn.prepare(sql).unwrap();
                let given: [&dyn rusqlite::ToSql; 3] =
                    [&since, &REPLY_UNCONFIRMED, &REPLY_NOT_SENT];
                let rows = stmt.query_map(&given[..stmt.parameter_count()], |r| {
                    (0..7).map(|column| r.get(column)).collect()
                });
                rows.unwrap().collect::<rusqlite::Result<_>>().unwrap()
            };
            for since in [0, 15] {
                let found = read(OWED_SQL, since);
                assert_eq!(
                    found,
                    read(EVERY_MESSAGE_SQL, since),
                    "seed {seed}, since {since}"
                );
                owed += found.len();
            }
        }
        assert!(owed > 100, "only {owed} were owed, too few to compare");
    }

    /// Writes a chat message received at `at`, whose turn completed with `error`.
    fn heard(store: &ArcStore, key: &str, chat: &str, at: i64, error: Option<&str>) {
        let payload = json!({"params": {"conversation_id": chat,
            "content_blocks": [{"kind": "text", "text": "hello"}]}});
        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO inbound_journal (idempotency_key, transport, payload, received_at_ms) \
             VALUES (?1, 'chat', ?2, ?3)",
            params![key, payload.to_string(), at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_attempts (inbound_key, attempts, status, last_error, generation) \
             VALUES (?1, 1, 'completed', ?2, 1)",
            params![key, error],
        )
        .unwrap();
    }

    #[test]
    fn a_message_refused_elsewhere_is_not_owed_and_its_answer_here_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let refused = |key: &str| {
            let chat = "chat:c".into();
            let (key, ids) = (key.into(), vec![]);
            store
                .learn_refusals(&[crate::Refusal {
                    key,
                    chat,
                    ids,
                    at_ms: 1_000,
                }])
                .unwrap();
            store.owed_anywhere(0).unwrap().len()
        };
        heard(&store, "failed", "c", 1_000, Some("broke"));
        heard(&store, "answered", "c", 1_001, None);
        assert_eq!(
            refused("answered"),
            0,
            "the answer covers the one before it"
        );
        heard(&store, "failed later", "c", 1_002, Some("broke"));
        assert_eq!(store.owed_anywhere(0).unwrap().len(), 1);
        assert_eq!(refused("failed later"), 0);
    }

    /// SQLite's steps for finding the one message owed since 1,000, in chat `c`, after `earlier`
    /// messages in the chat `chat` received at `at` whose turns went well.
    fn steps_after(earlier: usize, chat: &str, at: i64) -> i32 {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        for n in 0..earlier {
            heard(&store, &format!("earlier:{n}"), chat, at, None);
        }
        heard(&store, "failed", "c", 1_000, Some("broke"));
        let conn = store.lock_conn();
        let mut stmt = conn.prepare(OWED_SQL).unwrap();
        let mut rows = stmt
            .query(params![1_000, REPLY_UNCONFIRMED, REPLY_NOT_SENT])
            .unwrap();
        assert!(rows.next().unwrap().is_some(), "one failed");
        assert!(rows.next().unwrap().is_none(), "only one failed");
        drop(rows);
        stmt.get_status(StatementStatus::VmStep)
    }

    /// Every turn asks this before the model is asked, and on a long history reading every message
    /// of a week kept people waiting (ouroboros#5206).
    #[test]
    fn looking_for_owed_messages_costs_no_more_after_a_long_history() {
        let none = steps_after(0, "c", 1);
        assert_eq!(none, steps_after(500, "another", 1), "in another chat");
        assert_eq!(none, steps_after(500, "c", 1), "in the same chat");
    }

    /// SQLite counts reading a message as one step however long it is, so here reading one fails.
    #[test]
    fn looking_for_owed_messages_opens_none_whose_turn_went_well() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        for n in 0..5 {
            heard(&store, &format!("went well:{n}"), "c", 1_000, None);
        }
        // These indexes read each message as it is written.
        store
            .lock_conn()
            .execute_batch(
                "PRAGMA ignore_check_constraints = ON; \
                 DROP INDEX inbound_chat; DROP INDEX inbound_activity; \
                 DROP INDEX inbound_peer_board; DROP INDEX inbound_handoff; \
                 UPDATE inbound_journal SET payload = 'unreadable'; \
                 PRAGMA ignore_check_constraints = OFF;",
            )
            .unwrap();
        heard(&store, "failed", "c", 1_000, Some("broke"));
        let owed = store.owed_anywhere(1_000).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].messages[0].inbound_key, "failed");
    }

    /// A chat can be long, and the search for what a replay answered has no newest one to end at.
    #[test]
    fn replays_are_found_by_their_key_and_not_by_walking_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let conn = store.lock_conn();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {OWED_SQL}"))
            .unwrap();
        let steps = stmt.query_map(params![1_000, REPLY_UNCONFIRMED, REPLY_NOT_SENT], |r| {
            r.get(3)
        });
        let steps: Vec<String> = steps.unwrap().collect::<rusqlite::Result<_>>().unwrap();
        let by_key = "SEARCH i USING INDEX sqlite_autoindex_inbound_journal_1 \
                      (idempotency_key>? AND idempotency_key<?)";
        assert!(steps.iter().any(|step| step == by_key), "{steps:#?}");
    }

    /// A database an older build made has no such index until it is opened.
    #[test]
    fn an_older_database_gets_the_index_when_it_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        let indexed = |store: &ArcStore| {
            let sql = "SELECT count(*) FROM sqlite_master WHERE name = 'inbound_received'";
            let conn = store.lock_conn();
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
        };
        let store = ArcStore::open(&path).unwrap();
        store
            .lock_conn()
            .execute_batch("DROP INDEX inbound_received")
            .unwrap();
        assert_eq!(indexed(&store), 0);
        drop(store);
        assert_eq!(indexed(&ArcStore::open(&path).unwrap()), 1);
    }
}
