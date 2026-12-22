//! Messages the agent still owes an answer: inbound turns that failed and that nothing has
//! answered since.
//!
//! A message is owed when its turn failed (abandoned, or settled with an error, which includes
//! an answer that may not have arrived, [`REPLY_UNCONFIRMED`]) and no answer
//! reached its chat: no answer of its own landed, no recovery turn settled it, and no later turn
//! in the same chat finished with an answer. A later speaking turn counts as answering what came before,
//! because the sense host shows a chat's owed messages to every turn it runs there. Only turns
//! received since a cut-off are read, so an old failure never haunts a chat forever.
//!
//! This is the one definition the sense host's replay, its recovery brief and the owner's turn
//! context all read.

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::to_i64;
use rusqlite::params;
use serde_json::Value;

/// The key prefix of the turn the sense host runs to answer a chat's owed messages. Such a turn
/// is never itself owed; when it finishes cleanly it answers the chat's owed messages.
pub const OWED_REPLAY_PREFIX: &str = "owed:";

/// The error of a turn that answered, when its answer may not have arrived.
pub const REPLY_UNCONFIRMED: &str = "the reply was sent and may not have arrived";

/// The flag that marks a failed turn as settled by an answer from its recovery turn.
pub(crate) fn settled_flag(inbound_key: &str) -> String {
    format!("owed-settled:{inbound_key}")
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

/// Every turn received since `?1`, with what decides whether it is owed or answers what is.
const OWED_SQL: &str = "\
WITH chat AS (
  SELECT i.seq, i.idempotency_key AS k, i.transport AS tr,
         json_extract(i.payload, '$.params.conversation_id') AS conv,
         i.payload, i.received_at_ms AS at, t.status, t.last_error, t.attempts,
         EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'owed-settled:' || i.idempotency_key AND f.value = 1) AS settled,
         EXISTS (SELECT 1 FROM side_effect_journal j
                 WHERE j.idempotency_key > 'out:' || i.idempotency_key || ':'
                 AND j.idempotency_key < 'out:' || i.idempotency_key || ';'
                 AND j.receipt IS NOT NULL) AS replied,
         (EXISTS (SELECT 1 FROM json_each(i.payload, '$.params.content_blocks') b
                  WHERE json_extract(b.value, '$.kind') = 'text')
          OR coalesce(json_array_length(i.payload, '$.params.attachments'), 0) > 0) AS words
  FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
  WHERE i.received_at_ms >= ?1
),
answered AS (
  SELECT tr, conv, max(seq) AS s FROM chat
  WHERE settled OR replied
     OR (status = 'completed' AND last_error IS NULL AND attempts > 0
         AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.name = 'unanswered:' || k AND f.value = 1)
         AND (words OR substr(k, 1, 5) = 'owed:'))
  GROUP BY tr, conv
)
SELECT c.k, c.tr, c.conv, c.payload, c.at, c.last_error FROM chat c
LEFT JOIN answered a ON a.tr = c.tr AND a.conv IS c.conv
WHERE substr(c.k, 1, 5) <> 'owed:' AND c.words AND c.conv IS NOT NULL
  AND (c.status = 'abandoned' OR (c.status = 'completed' AND c.last_error IS NOT NULL))
  AND NOT c.settled AND NOT c.replied
  AND c.seq > coalesce(a.s, 0)
ORDER BY c.seq";

impl ArcStore {
    /// The chats with owed messages among turns received since `since_ms`, in the order their
    /// oldest owed message arrived.
    pub fn owed_inbound(&self, since_ms: u64) -> Result<Vec<OwedChat>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(OWED_SQL)?;
            let rows = stmt
                .query_map(params![since], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut chats: Vec<OwedChat> = Vec::new();
            for (key, transport, conversation_id, payload, at, last_error) in rows {
                let message = OwedMessage {
                    inbound_key: key,
                    // A payload SQLite holds as valid JSON parses; an odd one is kept as null.
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                    received_at_ms: u64::try_from(at).unwrap_or(0),
                    last_error,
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

    /// The owed messages of one chat since `since_ms`, oldest first.
    pub fn owed_in_chat(
        &self,
        transport: &str,
        conversation_id: &str,
        since_ms: u64,
    ) -> Result<Vec<OwedMessage>> {
        Ok(self
            .owed_inbound(since_ms)?
            .into_iter()
            .find(|c| c.transport == transport && c.conversation_id == conversation_id)
            .map(|c| c.messages)
            .unwrap_or_default())
    }

    /// A silent turn completed successfully, but did not answer earlier messages.
    pub fn mark_unanswered(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("unanswered:{inbound_key}"), true, now_ms)
    }

    /// Marks the failed turn `inbound_key` as settled by its recovery turn's answer.
    pub fn settle_owed(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&settled_flag(inbound_key), true, now_ms)
    }

    /// Whether [`Self::settle_owed`] marked `inbound_key`.
    pub fn owed_settled(&self, inbound_key: &str) -> Result<bool> {
        self.flag(&settled_flag(inbound_key))
    }
}
