//! Messages the agent still owes an answer: inbound turns that failed and that nothing has
//! answered since.
//!
//! A message is owed when its turn failed (abandoned, or settled with an error), or any part of
//! its answer may not have arrived ([`REPLY_UNCONFIRMED`], read from the send journal), and
//! nothing answered it since: no answer of its own landed, no recovery turn settled it, and no
//! later turn in the same chat finished with an answer. A message that joined a running turn
//! ([`ArcStore::join_turn`]) shares that turn's answer. A later speaking turn counts as answering what came before,
//! because the sense host shows a chat's owed messages to every turn it runs there. Only turns
//! received since a cut-off are read, so an old failure never haunts a chat forever. A message
//! that another machine took in is owed there ([`ArcStore::elsewhere`]), unless every copy hears
//! it ([`HEARD_BY_EVERY_COPY`]) or its sense has moved here ([`ArcStore::owed_anywhere`]).
//!
//! This is the one definition the sense host's replay, its recovery brief and the owner's turn
//! context all read.

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::to_i64;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

/// The key prefix of the turn the sense host runs to answer a chat's owed messages. Such a turn
/// is never itself owed; when it finishes cleanly it answers the chat's owed messages.
pub const OWED_REPLAY_PREFIX: &str = "owed:";

/// The key prefix of the messages friends still has as owed in a room.
const FRIENDS_UNSETTLED: &str = "friends_unsettled:";

/// Why a message is owed though its turn answered: part of the answer may not have arrived.
pub const REPLY_UNCONFIRMED: &str = "the reply was sent and may not have arrived";

/// Senses whose account several machines can read at once, so every copy of the agent hears the
/// same message and the copies settle between them which one answers.
pub const HEARD_BY_EVERY_COPY: [&str; 2] = ["imessage", "mail"];

/// The flag that marks a failed turn as settled by an answer from its recovery turn.
pub(crate) fn settled_flag(inbound_key: &str) -> String {
    format!("owed-settled:{inbound_key}")
}

/// SQL that says whether the inbound turn whose key is `key` was answered though it may have
/// failed: its recovery turn settled it, or an answer of its own has a receipt.
pub fn answered_sql(key: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM control_flags f \
           WHERE f.name = 'owed-settled:' || {key} AND f.value = 1) \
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

/// The ids of what turn `?1`, which answers message `?2`, had read before `?3`. A message without a
/// platform id goes by its key.
const READ_BY_SQL: &str = "\
SELECT coalesce(nullif(trim(json_extract(i.payload, '$.params.transport_meta.message_id')), ''),
                i.idempotency_key)
FROM inbound_journal i
WHERE i.idempotency_key = ?2 OR i.idempotency_key IN (
  SELECT substr(name, 8, length(name) - 8 - length(?1)) FROM control_flags
  WHERE ((name >= 'waited:' AND name < 'waited;')
         OR (name >= 'joined:' AND name < 'joined;' AND changed_at_ms < ?3))
  AND substr(name, -length(?1) - 1) = char(10) || ?1)
ORDER BY i.seq";

/// The ids of the newest `?3` messages in chat `?2` of transport `?1` that are over and that a turn
/// here read: their own, or the one they joined or waited with. A turn read them once it saved a
/// step, or finished without failing. None read a stranger's held message, and one a side turn
/// handed back is read by its `back:` turn, which has the same id. Without a platform id, one goes
/// by its key.
const OVER_SQL: &str = "\
SELECT coalesce(nullif(trim(json_extract(i.payload, '$.params.transport_meta.message_id')), ''),
                i.idempotency_key)
FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
WHERE i.transport = ?1 AND json_extract(i.payload, '$.params.conversation_id') = ?2
AND t.status IN ('completed', 'abandoned')
AND NOT EXISTS (SELECT 1 FROM side_effect_journal
                WHERE idempotency_key = 'stranger:' || i.idempotency_key)
AND NOT EXISTS (SELECT 1 FROM turn_attempts WHERE inbound_key = 'back:' || i.idempotency_key)
AND EXISTS (
  SELECT 1 FROM turn_attempts r JOIN inbound_journal ri ON ri.idempotency_key = r.inbound_key
  WHERE (r.inbound_key = i.idempotency_key OR r.inbound_key IN (
    -- `joined:` and `waited:` are as long as each other.
    SELECT substr(name, length('joined:' || i.idempotency_key) + 2) FROM control_flags
    WHERE (name > 'joined:' || i.idempotency_key || char(10)
           AND name < 'joined:' || i.idempotency_key || char(11))
    OR (name > 'waited:' || i.idempotency_key || char(10)
        AND name < 'waited:' || i.idempotency_key || char(11))))
  AND r.attempts > 0
  AND (json_extract(ri.payload, '$.stepped') IS NOT NULL
       OR (r.status = 'completed' AND r.last_error IS NULL
           AND NOT EXISTS (SELECT 1 FROM control_flags
                           WHERE name = 'turn-refused:' || r.inbound_key AND value = 1))))
ORDER BY i.seq DESC LIMIT ?3";

/// Every turn received since `?1`, with what decides whether it is owed or answers what is.
const OWED_SQL: &str = "\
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
  -- What another of the agent's sessions handed the chat is neither owed nor an answer.
  AND json_type(i.payload, '$.params.transport_meta.relay') IS NULL
),
answered AS (
  SELECT tr, conv, max(seq) AS s FROM chat
  WHERE settled OR (NOT lost AND (replied
     OR (status = 'completed' AND last_error IS NULL AND attempts > 0
         AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || k AND f.value = 1)
         AND (words OR substr(k, 1, 5) = 'owed:'))))
  GROUP BY tr, conv
)
SELECT c.k, c.tr, c.conv, c.payload, c.at, CASE WHEN c.lost THEN ?2 ELSE c.last_error END, c.machine_id
FROM chat c
LEFT JOIN answered a ON a.tr = c.tr AND a.conv IS c.conv
WHERE substr(c.k, 1, 5) <> 'owed:' AND c.words AND c.conv IS NOT NULL
  AND (c.status = 'abandoned' OR (c.status = 'completed' AND (c.lost OR c.last_error IS NOT NULL)))
  AND NOT c.settled AND (c.lost OR NOT c.replied)
  AND c.seq > coalesce(a.s, 0)
ORDER BY c.seq";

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
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(OWED_SQL)?;
            let rows = stmt
                .query_map(params![since, REPLY_UNCONFIRMED], |r| {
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
            Ok(chats)
        })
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

    /// The ids of the messages turn `turn_key` had read before `before_ms`, oldest first: the one it
    /// answers and those that joined it by then.
    pub fn read_by_turn(&self, turn_key: &str, before_ms: u64) -> Result<Vec<String>> {
        let before = to_i64(before_ms, "before_ms")?;
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(READ_BY_SQL)?;
            let ids = stmt.query_map(params![turn_key, answers(turn_key), before], |r| r.get(0))?;
            Ok(ids.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// The ids of a chat's messages that are over and that a turn here read, oldest first, the
    /// newest `most` of them.
    pub fn read_in_chat(
        &self,
        transport: &str,
        conversation_id: &str,
        most: usize,
    ) -> Result<Vec<String>> {
        let most = i64::try_from(most).unwrap_or(i64::MAX);
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(OVER_SQL)?;
            let ids = stmt.query_map(params![transport, conversation_id, most], |r| r.get(0))?;
            let mut ids = ids.collect::<std::result::Result<Vec<String>, _>>()?;
            ids.reverse();
            Ok(ids)
        })
    }

    /// The ids of the messages friends was told of in `room` that nothing it took from the agent
    /// since says it has read, each with whether the agent has. `None` before
    /// [`Self::keep_friends_unsettled`] first ran for it.
    pub fn friends_unsettled(&self, room: &str) -> Result<Option<Vec<(String, bool)>>> {
        self.read_transaction(|tx| {
            let sql = "SELECT body FROM runtime_blobs WHERE key = ?1";
            let key = [format!("{FRIENDS_UNSETTLED}{room}")];
            let kept: Option<String> = tx.conn().query_row(sql, key, |r| r.get(0)).optional()?;
            Ok(kept.as_deref().map(serde_json::from_str).transpose()?)
        })
    }

    /// Keeps `ids` as what [`Self::friends_unsettled`] gives for `room`.
    pub fn keep_friends_unsettled(&self, room: &str, ids: &[(String, bool)]) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1",
                params![
                    format!("{FRIENDS_UNSETTLED}{room}"),
                    serde_json::to_string(ids)?
                ],
            )?;
            Ok(())
        })
    }

    /// A silent turn completed successfully, but did not answer earlier messages.
    pub fn mark_unanswered(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("unanswered:{inbound_key}"), true, now_ms)
    }

    /// Marks the failed turn `inbound_key` as settled by its recovery turn's answer.
    pub fn settle_owed(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&settled_flag(inbound_key), true, now_ms)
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
                 OR (name > 'owed-settled:' AND name < 'owed-settled;') \
                 OR (name > 'unanswered:' AND name < 'unanswered;') \
                 OR (name > 'unsent:' AND name < 'unsent;'))",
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

    #[test]
    fn a_turn_had_read_its_message_and_those_that_joined_it_by_then() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        hear(&store, "k1", "c1", json!(41));
        hear(&store, "k2", "c1", json!(null));
        hear(&store, "k3", "c1", json!("m3"));
        hear(&store, "k4", "c1", json!("m4"));
        store.join_turn("k1", "k2", 5).unwrap();
        store.join_turn("k1", "k3", 9).unwrap();
        store.join_turn("other", "k4", 5).unwrap();
        assert_eq!(store.read_by_turn("k1", 9).unwrap(), ["41", "k2"]);
        assert_eq!(store.read_by_turn("k1", 10).unwrap(), ["41", "k2", "m3"]);
        assert_eq!(store.read_by_turn("owed:7:k1", 10).unwrap(), ["41"]);
    }

    #[test]
    fn what_a_chat_read_is_what_a_turn_that_finished_or_saved_a_step_took() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (key, chat) in [
            ("waited", "c1"),
            ("answered", "c1"),
            ("joined", "c1"),
            ("failed-late", "c1"),
            ("failed-at-once", "c1"),
            ("invalid-at-once", "c1"),
            ("stranger", "c1"),
            ("answered-elsewhere", "c1"),
            ("handed-back", "c1"),
            ("back:handed-back", "c1"),
            ("never-ran", "c1"),
            ("other-chat", "c2"),
            ("waits", "c1"),
        ] {
            let id = key.strip_prefix("back:").unwrap_or(key);
            hear(&store, key, chat, json!(format!("id-{id}")));
        }
        let waited = store.wait_together("answered", &["waited"], 1).unwrap();
        assert_eq!(waited, ["waited"]);
        store.join_turn("answered", "joined", 1).unwrap();
        for key in [
            "answered",
            "failed-late",
            "failed-at-once",
            "invalid-at-once",
            "stranger",
            "handed-back",
            "other-chat",
        ] {
            store.begin_turn(key, 1, 1).unwrap();
        }
        store.note_turn_step("failed-late").unwrap();
        for key in ["failed-late", "failed-at-once"] {
            let over = store.fail_turn(key, "it broke", 0).unwrap();
            assert_eq!(over, crate::TurnStatus::Abandoned);
        }
        store.note_turn_error("invalid-at-once", "no").unwrap();
        store.hold_stranger("stranger", &json!({}), 1).unwrap();
        for key in [
            "answered",
            "joined",
            "invalid-at-once",
            "stranger",
            "answered-elsewhere",
            "handed-back",
            "other-chat",
        ] {
            store.complete_turn(key).unwrap();
        }
        store.begin_turn("never-ran", 0, 1).unwrap();
        let read = |most| store.read_in_chat("chat", "c1", most).unwrap();
        let mut over = vec!["id-waited", "id-answered", "id-joined", "id-failed-late"];
        assert_eq!(read(99), over);
        assert_eq!(read(1), ["id-failed-late"]);
        store.begin_turn("back:handed-back", 1, 1).unwrap();
        assert_eq!(read(99), over);
        store.complete_turn("back:handed-back").unwrap();
        over.push("id-handed-back");
        assert_eq!(read(99), over);
    }

    #[test]
    fn what_friends_has_unsettled_is_kept_for_each_room() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(store.friends_unsettled("sam").unwrap(), None);
        let one = |id: &str| vec![(id.to_string(), true)];
        store.keep_friends_unsettled("sam", &one("m1")).unwrap();
        store.keep_friends_unsettled("sam", &[]).unwrap();
        store.keep_friends_unsettled("jo", &one("m2")).unwrap();
        assert_eq!(store.friends_unsettled("sam").unwrap(), Some(vec![]));
        let jo = store.friends_unsettled("jo").unwrap();
        assert_eq!(jo, Some(one("m2")));
    }

    fn hear(store: &ArcStore, key: &str, chat: &str, id: serde_json::Value) {
        let payload = json!({"message": "hi", "params": {"conversation_id": chat,
            "transport_meta": {"message_id": id}}});
        let event = InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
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
    use crate::journals::InboundEvent;
    use rusqlite::StatementStatus;
    use serde_json::json;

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
        let mut rows = stmt.query(params![0, REPLY_UNCONFIRMED]).unwrap();
        assert!(rows.next().unwrap().is_none(), "nothing failed");
        drop(rows);
        stmt.get_status(StatementStatus::VmStep)
    }

    /// Each held message asks this again every two seconds, and it once took seconds, all of them
    /// spent on flags of other messages (ouroboros#3530).
    #[test]
    fn looking_for_owed_messages_costs_no_more_when_many_messages_joined_turns() {
        assert_eq!(steps(0), steps(500));
    }
}
