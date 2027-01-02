//! Inbound journal, bounded turn attempts, and the side-effect (`attempted` -> receipt) journal.
//!
//! Exactly-once delivery across a crash is impossible, so this promises at-least-once with
//! detection: an `attempted` record without a receipt is never blindly retried.

use crate::backoff::{
    StoredSideEffectPayload, insert_side_effect_payload_with_approval,
    load_side_effect_payload_with_approval, payload_kind_matches, set_flag,
    validate_approval_identity,
};
use crate::error::{ArcError, Result};
use crate::machine::remembered;
use crate::owed::{joined_flag, waited_flag};
use crate::store::{ArcStore, Tx};
use crate::util::{day_from_ms, from_i64, to_i64};
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::PoisonError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Pending,
    Running,
    Completed,
    Abandoned,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnStatus::Pending => "pending",
            TurnStatus::Running => "running",
            TurnStatus::Completed => "completed",
            TurnStatus::Abandoned => "abandoned",
        }
    }

    fn parse(s: &str, key: &str) -> Result<Self> {
        Ok(match s {
            "pending" => TurnStatus::Pending,
            "running" => TurnStatus::Running,
            "completed" => TurnStatus::Completed,
            "abandoned" => TurnStatus::Abandoned,
            other => {
                return Err(corrupt(
                    "turn_attempts",
                    key,
                    format!("unknown status `{other}`"),
                ));
            }
        })
    }
}

fn corrupt(table: &str, id: &str, detail: String) -> ArcError {
    ArcError::CorruptRow {
        table: table.into(),
        id: id.into(),
        detail,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct InboundEvent<'a> {
    pub transport: &'a str,
    /// Transport idempotency key; include the transport in it (for example `teams:<message id>`).
    pub idempotency_key: &'a str,
    pub payload: &'a Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundOutcome {
    Fresh { seq: u64 },
    Duplicate { turn_status: TurnStatus },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReminderRelay {
    Waiting,
    Delivered,
    Unconfirmed,
    Submitted,
}

impl ReminderRelay {
    /// What an outbound journal receipt proves about a reminder.
    pub fn from_receipt(receipt: &Value) -> Self {
        match receipt["external_message_id"].as_str() {
            Some(id)
                if id
                    .strip_prefix("a2a-text-only:")
                    .unwrap_or(id)
                    .starts_with("relay:") =>
            {
                Self::Submitted
            }
            _ => Self::Delivered,
        }
    }
}

/// Holding machine, send key and, for an unanswered call, its admission deadline.
pub type ForwardedReminder = (String, String, Option<u64>);

/// All the lines sent to the target in one occurrence, including any held on another
/// machine. Waiting takes precedence: an early send cannot speak for a later one.
#[derive(Default)]
pub struct ReminderHandoffs {
    pub outcome: Option<ReminderRelay>,
    pub forwarded: Vec<ForwardedReminder>,
    /// A line wasn't confirmed, and its chat here never settled it, so nobody was woken about it
    /// here. Whether another machine woke the agent about a forwarded one isn't known.
    pub untold: bool,
}

impl ReminderHandoffs {
    fn include(&mut self, next: ReminderRelay) {
        use ReminderRelay::*;
        self.outcome = Some(match (self.outcome, next) {
            (Some(Waiting), _) | (_, Waiting) => Waiting,
            (Some(Unconfirmed), _) | (_, Unconfirmed) => Unconfirmed,
            (Some(Submitted), _) | (_, Submitted) => Submitted,
            _ => Delivered,
        });
    }
}

fn bind_relay(tx: &Tx<'_>, run: &str, binding: &Value) -> Result<()> {
    tx.conn().execute(
        "INSERT INTO runtime_blobs (key, body) VALUES ('reminder-relay:' || ?1, json_array(json(?2))) \
         ON CONFLICT(key) DO UPDATE SET body = json_insert(body, '$[#]', json(?2)), generation = generation + 1 \
         WHERE NOT EXISTS (SELECT 1 FROM json_each(body) WHERE value = json(?2))",
        params![run, serde_json::to_string(binding)?],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStart {
    Started { attempt: u32 },
    AlreadyRunning,
    AlreadyCompleted,
    Exhausted { attempts: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStop {
    Recorded,
    Deferred,
    Superseded,
}

/// That a model refused a turn on a chat's message, without its words.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Refusal {
    /// The message, by its inbound key.
    pub key: String,
    /// `<transport>:<conversation id>`.
    pub chat: String,
    /// What the sense calls the message, which is what a reply to it names.
    #[serde(default)]
    pub ids: Vec<String>,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplayTurn {
    pub inbound_key: String,
    pub transport: String,
    pub payload: Value,
    pub attempts: u32,
    /// When the turn's last attempt started, if it ever did. Lets a caller tell a message
    /// that was never answered from one that already ran and is only now being recovered.
    pub last_started_ms: Option<u64>,
    /// Why its last attempt failed. A turn that never failed was cut off, or never started.
    pub last_error: Option<String>,
    /// The machine it last ran on, or came in on if it never ran ([`ArcStore::machine`]).
    pub machine_id: Option<String>,
}

impl ReplayTurn {
    /// [`TurnAttempt::fruitless`].
    pub fn fruitless(&self) -> u32 {
        let stepped = self.payload["stepped"].as_u64().unwrap_or(0);
        self.attempts
            .saturating_sub(u32::try_from(stepped).unwrap_or(u32::MAX))
    }

    /// [`TurnAttempt::has_stepped`].
    pub fn has_stepped(&self) -> bool {
        self.payload["stepped"].as_u64().unwrap_or(0) > 0 && self.payload["unstepped"] != 1
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TurnRecovery {
    /// Incomplete turns still under the attempt bound, in arrival order.
    pub replay: Vec<ReplayTurn>,
    /// Turns that hit the bound; they stay `abandoned` and visible, never silently dropped.
    pub abandoned: Vec<String>,
}

/// Whether the turn of an `inbound_journal` row ever finished a step, in SQL. `stepped` alone
/// doesn't say: a start that doesn't count moves it too.
pub const HAS_STEPPED: &str = "(coalesce(json_extract(payload, '$.stepped'), 0) > 0 \
     AND coalesce(json_extract(payload, '$.unstepped'), 0) = 0)";

#[derive(Debug, Clone, PartialEq)]
pub struct TurnAttempt {
    pub inbound_key: String,
    pub status: TurnStatus,
    pub attempts: u32,
    /// Its starts since it last finished a step ([`ArcStore::note_turn_step`]), which are what
    /// `max_attempts` bounds. Leaves out those on a build that was on trial
    /// ([`ArcStore::with_trial`]) and those an update cut off.
    pub fruitless: u32,
    /// Whether it ever finished a step ([`HAS_STEPPED`]).
    pub has_stepped: bool,
    pub last_error: Option<String>,
}

impl TurnAttempt {
    /// Whether a caller waiting for the result should keep waiting.
    pub fn is_in_progress(&self) -> bool {
        self.status == TurnStatus::Running
            || (self.status == TurnStatus::Pending && self.last_error.is_none())
    }
}

/// A turn as the agent's other copies see it ([`ArcStore::recent_turns`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecentTurn {
    pub key: String,
    /// `{transport}:{conversation_id}`, or the session of a turn no chat started.
    pub chat: String,
    pub started_ms: Option<u64>,
    /// `done` (answered, or rightly left without an answer), `running`, `queued` (never started)
    /// or `open` (it failed and may be tried again).
    pub state: String,
    /// How far it has come: it grows with each saved step and whenever a tool or the model gets
    /// on, so a turn that hangs is one whose trail stands still. Here, only the saved steps of a
    /// turn no chat started; the daemon adds the rest.
    #[serde(default)]
    pub trail: u64,
    /// The number of the tool call it is in that may be silent for long, 0 with none.
    #[serde(default)]
    pub call: u64,
    /// That call's own limit, from its start.
    #[serde(default)]
    pub limit_ms: u64,
    /// Whether an answer of its, or of the turn it joined, may have reached the chat: `false` when
    /// each certainly never left ([`ArcStore::mark_unsent`]), waits for a busy peer, or is still to
    /// come after a refusal. `None` when there was none or its build doesn't say. One written with
    /// `send_message` counts ([`ArcStore::mark_wrote`], [`ArcStore::note_answer`]). For a line
    /// handed to the chat, `true` once the person has it ([`ArcStore::confirm_relay`]).
    #[serde(default)]
    pub went_out: Option<bool>,
    /// The machine whose turn gave the answer, which for a turn in a copied database is the one it
    /// was copied from. `None` when that isn't known or its build doesn't say.
    #[serde(default)]
    pub machine: Option<String>,
    /// Whether it is done here only because another machine answered.
    #[serde(default)]
    pub elsewhere: bool,
}

/// SQL that is 0 when all that the turn of the inbound row `row` sent its peer certainly hasn't
/// arrived: each waits until the peer is free, or was given up. NULL otherwise.
fn kept_from_peer_sql(row: &str) -> String {
    let kept = kept_back_sql();
    format!(
        "(SELECT CASE WHEN count(*) > 0 AND min(
              j.status = 'cleared' OR {kept})
            THEN 0 END
          FROM json_each({row}.payload, '$.peer_sends') s
          JOIN side_effect_journal j ON j.idempotency_key = s.value
          JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
          WHERE json_extract(p.payload, '$.conversation_id')
            = json_extract({row}.payload, '$.params.conversation_id'))"
    )
}

/// SQL that says whether the send `j` was refused for good, or waits for a busy peer that has turned
/// away each try so far.
fn kept_back_sql() -> String {
    format!(
        "(EXISTS (SELECT 1 FROM control_flags f
                 WHERE f.name = 'refused:' || j.idempotency_key AND f.value = 1)
          OR (j.status = 'attempted'
            AND EXISTS (SELECT 1 FROM arc_records w
                        WHERE w.kind = '{PEER_WAITS}' AND w.id = j.digest
                        AND json_extract(w.body, '$.key') = j.idempotency_key
                        AND json_extract(w.body, '$.may_have_arrived') IS NOT 1)))"
    )
}

/// SQL that says whether a message sent with a tool as an answer to the inbound row `row` arrived,
/// or may have ([`ArcStore::note_answer`]). NULL when none was. One that another machine was asked
/// to post has no row here before its receipt, and may be out for as long as that is open.
fn answered_with_tool_sql(row: &str) -> String {
    let kept = kept_back_sql();
    format!(
        "(SELECT max(CASE WHEN j.idempotency_key IS NULL
              THEN EXISTS (SELECT 1 FROM arc_records w WHERE w.kind = '{CALLS_TO_COPIES}'
                           AND json_extract(w.body, '$.key') = s.value)
              ELSE NOT (j.receipt IS NULL AND ({kept} OR (j.attempts = 1
                AND (j.status = 'cleared'
                  OR EXISTS (SELECT 1 FROM control_flags u
                             WHERE u.name = 'unsent:' || j.idempotency_key AND u.value = 1))))) END)
          FROM json_each({row}.payload, '$.tool_answers') s
          LEFT JOIN side_effect_journal j ON j.idempotency_key = s.value)"
    )
}

/// SQL for the key that what follows a refusal of the inbound row `row` starts with: the message's
/// own, also when the row is a later try at it.
fn refused_key_sql(row: &str) -> String {
    format!(
        "coalesce(json_extract({row}.payload, '$.sense_id') || ':'
            || json_extract({row}.payload, '$.params.transport') || ':'
            || json_extract({row}.payload, '$.params.idempotency_key'), {row}.idempotency_key)"
    )
}

/// How the keys end of the turns that follow a refused one: to tell the chat, or to read the
/// message again by itself, which may be refused too. The one with the last word comes first.
const AFTER_REFUSAL: [&str; 3] = ["#refused", "#alone#refused", "#alone"];

/// What a turn's row says of refusals, beside [`RecentTurn`].
struct Told {
    /// For a refused message, the key its following turns start with ([`refused_key_sql`]).
    own: Option<String>,
    /// The same of the turn that read it.
    reader: Option<String>,
    /// For a turn that tells of a refusal, the messages it is about. After an approval its key is
    /// the yes's, and so says nothing of what was asked.
    about: Vec<String>,
    /// Whether an answer to it that was sent with a tool may have arrived
    /// ([`answered_with_tool_sql`]).
    sent: bool,
}

/// Has each refused turn say whether the word on it went out. Until the turn that follows it has
/// said something nobody has heard, unless an answer had gone out before the refusal, and this
/// machine may stop before that. `told` has one for each of `turns`.
fn follow_refusals(turns: &mut [RecentTurn], told: &[Told]) {
    if told.iter().all(|told| told.own.is_none()) {
        return;
    }
    let known: std::collections::HashMap<&str, (&RecentTurn, &Told)> = (turns.iter().zip(told))
        .map(|(turn, told)| (turn.key.as_str(), (turn, told)))
        .collect();
    let mut tellers: std::collections::HashMap<&str, &str> = Default::default();
    for (turn, told) in turns.iter().zip(told) {
        for message in &told.about {
            tellers.insert(message, &turn.key);
        }
    }
    let word = |(turn, told): (&RecentTurn, &Told)| -> Option<Option<bool>> {
        // What the turn had read before it asked for the approval was done by then, not refused.
        let teller = (tellers.get(crate::answers(&turn.key)).copied())
            .filter(|_| told.own.is_some() || turn.state == "done");
        if turn.went_out == Some(true) || (told.own.is_none() && teller.is_none()) {
            return None;
        }
        let own = (told.own.iter()).flat_map(|own| AFTER_REFUSAL.map(|end| format!("{own}{end}")));
        // What the reader left to be read again alone is another message.
        let reader = (told.reader.iter()).map(|key| format!("{key}{}", AFTER_REFUSAL[0]));
        let keys: Vec<String> = own.chain(reader).chain(teller.map(String::from)).collect();
        let after: Vec<&(&RecentTurn, &Told)> =
            (keys.iter().filter_map(|key| known.get(key.as_str()))).collect();
        if told.sent || after.iter().any(|(_, told)| told.sent) {
            return Some(Some(true));
        }
        let (next, _) = after.first()?;
        Some((next.went_out).or((next.state != "done").then_some(false)))
    };
    let words: Vec<_> = turns.iter().zip(told).map(word).collect();
    for (turn, word) in turns.iter_mut().zip(words) {
        if let Some(went_out) = word {
            turn.went_out = went_out;
        }
    }
}

/// `which` picks the messages, by the journal row `i`. With `by_others`, a turn also says what the
/// turns that read or later answered its message did, given what is owed here as `?3`.
fn recent_turns_sql(which: &str, by_others: bool) -> String {
    let answered = crate::owed::answered_sql("i.idempotency_key");
    let was_refused = "EXISTS (SELECT 1 FROM control_flags \
                       WHERE name = 'turn-refused:' || i.idempotency_key AND value = 1)";
    // Whether an answer of `turn`, or of the turns `readers` adds, may have reached the chat.
    let went_out = |turn: &str, readers: &str, wrote: &str| {
        format!(
            "(SELECT max({wrote}
                   OR NOT (j.receipt IS NULL AND j.attempts = 1
                           AND EXISTS (SELECT 1 FROM control_flags f
                                       WHERE f.name = 'unsent:' || j.idempotency_key AND f.value = 1)))
        FROM (SELECT {turn} AS key {readers}) a
        LEFT JOIN side_effect_journal j ON j.idempotency_key > 'out:' || a.key || ':'
        AND j.idempotency_key < 'out:' || a.key || ';'
        WHERE j.idempotency_key IS NOT NULL OR {wrote})"
        )
    };
    // What is noted of each send says more than that its turn wrote: whether it arrived, and for a
    // refused turn which messages it answered.
    let (sent, kept) = (answered_with_tool_sql("i"), kept_from_peer_sql("i"));
    let wrote = format!(
        "EXISTS (SELECT 1 FROM control_flags w WHERE w.name = 'wrote:' || a.key AND w.value = 1
                 AND coalesce({sent}, {kept}) IS NOT 0
                 AND NOT ({was_refused}
                          AND EXISTS (SELECT 1 FROM inbound_journal n
                                      WHERE n.idempotency_key = a.key
                                      AND json_extract(n.payload, '$.tool_answers') IS NOT NULL)))"
    );
    // A message another turn took in was answered by that turn's answer. One handed over from
    // another session may have been left out of it, and so may one that turn wasn't shown whole.
    let readers_of = |flag: &str, whole: &str| {
        format!(
            "SELECT substr(r.name, length('{flag}:' || i.idempotency_key) + 2)
              FROM control_flags r
              WHERE r.name >= '{flag}:' || i.idempotency_key || char(10)
              AND r.name < '{flag}:' || i.idempotency_key || char(11)
              {whole}"
        )
    };
    let reader_of =
        |flag: &str, whole: &str| format!("({} ORDER BY r.name LIMIT 1)", readers_of(flag, whole));
    let whole = |flag: &str| {
        format!(
            "AND NOT EXISTS (SELECT 1 FROM control_flags u
                             WHERE u.name = 'unshown:' || substr(r.name, length('{flag}:') + 1)
                             AND u.value = 1)"
        )
    };
    let reader = |flag: &str| reader_of(flag, &whole(flag));
    let (waiter, joiner) = (reader("waited"), reader("joined"));
    let readers = ["waited", "joined"]
        .map(|flag| format!("UNION {}", readers_of(flag, &whole(flag))))
        .join(" ");
    let own = went_out("i.idempotency_key", "", &wrote);
    let or_readers = went_out("i.idempotency_key", &readers, &wrote);
    let machine_of = |turn: &str| {
        format!("(SELECT m.machine_id FROM turn_attempts m WHERE m.inbound_key = {turn})")
    };
    let (waited_on, joined_on) = (machine_of(&waiter), machine_of(&joiner));
    // This machine's own list of what it owes has the last word.
    let not_owed = match by_others {
        true => "i.idempotency_key NOT IN (SELECT value FROM json_each(?3))",
        false => "0",
    };
    // An answer to the only part of a message that its turn was shown leaves the rest to answer.
    // Of what every copy hears, this one's partial answer still holds the others back.
    let every = crate::owed::HEARD_BY_EVERY_COPY.join("', '");
    let any_joiner = reader_of("joined", "");
    let in_part = match by_others {
        true => format!(
            "(coalesce(json_extract(i.payload, '$.sense_id'), '') NOT IN ('{every}')
              AND i.idempotency_key IN (SELECT value FROM json_each(?3))
              AND EXISTS (SELECT 1 FROM control_flags u WHERE u.value = 1
                          AND u.name = 'unshown:' || i.idempotency_key || char(10)
                            || coalesce(CASE WHEN t.attempts = 0 THEN {any_joiner} END,
                                        i.idempotency_key)))"
        ),
        false => "0".into(),
    };
    let later_went = format!(
        "coalesce({}, {})",
        went_out("l.idempotency_key", "", "0"),
        kept_from_peer_sql("l")
    );
    let later = format!(
        "({not_owed} AND {})",
        crate::owed::answered_later_sql(&later_went)
    );
    let later_by = crate::owed::answered_later_by_sql(&later_went);
    let null = || "NULL".to_string();
    let (kept, refused_as, read_as, about, sent) = match by_others {
        true => (
            kept,
            format!("CASE WHEN {was_refused} THEN {} END", refused_key_sql("i")),
            format!(
                "CASE WHEN {was_refused} THEN (SELECT {} FROM inbound_journal q
                     WHERE q.idempotency_key = coalesce({any_joiner}, {})) END",
                refused_key_sql("q"),
                reader_of("waited", "")
            ),
            "json_extract(i.payload, '$.params.transport_meta.relay.refused.about')".into(),
            sent,
        ),
        false => (null(), null(), null(), null(), null()),
    };
    let here = crate::owed::answered_here_sql("i.idempotency_key");
    let elsewhere = crate::owed::flagged_sql("answered-elsewhere:", "i.idempotency_key");
    format!(
        "\
SELECT i.idempotency_key,
       coalesce(i.transport || ':' || json_extract(i.payload, '$.params.conversation_id'),
                json_extract(i.payload, '$.session'), ''),
       t.last_started_ms,
       CASE
         WHEN NOT {in_part}
           AND ((t.status = 'completed' AND t.last_error IS NULL) OR {answered} OR {was_refused}
             OR {later})
           THEN 'done'
         WHEN t.status = 'running' THEN 'running'
         WHEN t.status = 'pending' AND t.attempts = 0 THEN 'queued'
         ELSE 'open'
       END,
       coalesce((SELECT b.generation FROM runtime_blobs b WHERE b.key =
                 'session_history:' || json_extract(i.payload, '$.session')), 0),
       coalesce((SELECT 1 FROM control_flags
                 WHERE name = 'relay-sent:' || i.idempotency_key AND value = 1),
       -- That its own answer stayed here says nothing of the later turn's.
       CASE WHEN {in_part} THEN NULL
            WHEN {later} THEN nullif({own}, 0)
            WHEN json_extract(i.payload, '$.params.transport_meta.relay') IS NULL
            THEN coalesce({or_readers}, {kept}) ELSE {own} END),
       CASE WHEN {here} THEN t.machine_id
            ELSE coalesce(CASE WHEN {not_owed} THEN {later_by} END,
                          CASE WHEN t.attempts = 0 THEN coalesce({waited_on}, {joined_on}) END,
                          t.machine_id) END,
       {elsewhere} AND NOT {here},
       {refused_as}, {read_as}, {about}, {sent}
FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
WHERE {which}
ORDER BY i.seq DESC LIMIT ?1"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffectStatus {
    Attempted,
    Receipt,
    Unknown,
    /// The target, reconciliation or the operator confirmed the effect did not happen.
    Cleared,
}

impl SideEffectStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SideEffectStatus::Attempted => "attempted",
            SideEffectStatus::Receipt => "receipt",
            SideEffectStatus::Unknown => "unknown",
            SideEffectStatus::Cleared => "cleared",
        }
    }

    fn parse(s: &str, key: &str) -> Result<Self> {
        Ok(match s {
            "attempted" => SideEffectStatus::Attempted,
            "receipt" => SideEffectStatus::Receipt,
            "unknown" => SideEffectStatus::Unknown,
            "cleared" => SideEffectStatus::Cleared,
            other => {
                return Err(corrupt(
                    "side_effect_journal",
                    key,
                    format!("unknown status `{other}`"),
                ));
            }
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SideEffectAttempt<'a> {
    pub idempotency_key: &'a str,
    pub action: &'a str,
    pub digest: &'a str,
    /// The target deduplicates on the idempotency key, so a retry with the same key is safe.
    pub supports_idempotency: bool,
    /// A read path exists to check whether the effect landed.
    pub can_reconcile: bool,
}

/// The action of a message another of the agent's machines sent for this one.
pub const SENT_ELSEWHERE: &str = "sent_elsewhere";

#[derive(Debug, Clone, PartialEq)]
pub struct SideEffectRecord {
    pub idempotency_key: String,
    pub action: String,
    pub digest: String,
    pub supports_idempotency: bool,
    pub can_reconcile: bool,
    pub status: SideEffectStatus,
    pub attempts: u32,
    pub receipt: Option<Value>,
    pub attempted_at_ms: u64,
    pub resolved_at_ms: Option<u64>,
}

/// One refusal authorizes just the next attempt, on the machine that received it. The
/// payload stays in the write-once journal; the deadline never moves on a later refusal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerWait {
    pub key: String,
    pub digest: String,
    pub attempt: u32,
    pub machine: Option<String>,
    pub due_ms: u64,
    pub until_ms: u64,
    /// Origin of a tool send, for the private delivery record only. Never sent to the peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_session: Option<String>,
    /// An earlier try may have arrived, whatever the later ones came to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub may_have_arrived: bool,
}

const PEER_WAITS: &str = "busy_peer_sends";

/// The record kind of what this copy asked another machine to do and has no answer to yet.
pub const CALLS_TO_COPIES: &str = "calls_to_copies";

impl PeerWait {
    /// Not a `refusal-` id: those wakes get only `rest`, and this one asks the agent to act.
    pub fn notice_id(digest: &str) -> String {
        format!("peer-undelivered-{digest}")
    }
}

// Only a still-unclaimed fallback belongs to the retry loop. Once a scheduler has
// taken it, even an older scheduler, never re-arm it or overwrite its result.
fn pending_peer_notice(record: &crate::Record, digest: &str) -> bool {
    record.body["peer_wait"] == digest
        && record.body["status"] == "active"
        && record.body["enabled"] == true
        && record.body["claim_token"].is_null()
        && record.body["last_run_ms"].is_null()
}

fn set_notice_prompt(tx: &Tx<'_>, record: crate::Record, prompt: &str) -> Result<()> {
    let mut body = record.body;
    body["prompt"] = json!(prompt);
    tx.cas_update(
        crate::KIND_SCHEDULED_TASKS,
        &record.id,
        record.generation,
        &body,
    )?;
    Ok(())
}

fn reserve_peer_notice(tx: &Tx<'_>, wait: &PeerWait, notice: &crate::ScheduledTask) -> Result<()> {
    let id = PeerWait::notice_id(&wait.digest);
    if notice.id != id
        || notice.next_run_ms != Some(wait.until_ms)
        || !notice.one_shot
        || notice.target_sense.is_some()
        || notice.target_conversation_id.is_some()
        || notice.machine_id != wait.machine
        || notice.trust.as_deref() != Some("friend")
    {
        return Err(ArcError::Invalid {
            what: "peer notice",
            detail: "expected a private check at the original deadline".into(),
        });
    }
    match tx.get_record(crate::KIND_SCHEDULED_TASKS, &id)? {
        None => {
            let mut body = serde_json::to_value(notice)?;
            body["peer_wait"] = json!(wait.digest);
            tx.put_record(crate::KIND_SCHEDULED_TASKS, &id, &body)?;
        }
        Some(record)
            if pending_peer_notice(&record, &wait.digest)
                && record.body["next_run_ms"] == wait.until_ms =>
        {
            // The try that spent the last refusal was refused too, so say so again.
            set_notice_prompt(tx, record, &notice.prompt)?;
        }
        Some(_) => {
            return Err(ArcError::Invalid {
                what: "peer notice",
                detail: "the private check is no longer available".into(),
            });
        }
    }
    Ok(())
}

impl SideEffectRecord {
    pub fn is_peer_send(&self) -> bool {
        self.action == "sense.outbound" && !self.supports_idempotency && self.can_reconcile
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AttemptOutcome {
    /// Journaled and committed; the caller may now perform the external write.
    Started { attempt: u32 },
    /// A record already exists for this key; do not write without recovery/reconcile.
    Existing(SideEffectRecord),
}

/// A phone call the agent made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallMade {
    /// Why it called, or empty.
    pub purpose: String,
    /// How it went, as the voice sense said it; `None` when nobody knows.
    pub outcome: Option<String>,
    /// The conversation it became, when they or their voicemail picked up.
    pub session: Option<String>,
    pub at_ms: u64,
}

/// Outcome of atomically persisting a write-once `side_effect_payloads` row and beginning its
/// `side_effect_journal` row in one SQLite `IMMEDIATE` transaction.
#[derive(Debug, Clone, PartialEq)]
pub enum SideEffectWithPayloadOutcome {
    /// Both the write-once payload row and the `attempted` journal entry are committed; the
    /// caller may now perform the external write.
    Started {
        attempt: u32,
        payload_inserted: bool,
        stored: StoredSideEffectPayload,
    },
    /// A `side_effect_journal` record already exists for this key and any pre-existing stored
    /// payload has a compatible kind/identity.
    Existing {
        record: SideEffectRecord,
        stored: Option<StoredSideEffectPayload>,
    },
    /// A pre-existing write-once `side_effect_payloads` row conflicts with the incoming kind,
    /// approval identity, or payload body. Neither table was modified; the caller MUST refuse
    /// to send or record a receipt under this key.
    PayloadConflict {
        stored: StoredSideEffectPayload,
        existing_record: Option<SideEffectRecord>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Target deduplicates on the key: retry with the identical key (call `retry_with_same_key`).
    RetrySameKey,
    /// Check the target for the effect, then call `reconcile`.
    NeedsReconcile,
    /// No idempotency and no read path: marked `unknown`, ask the operator before any resend.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SideEffectRecovery {
    pub idempotency_key: String,
    pub action: String,
    pub digest: String,
    pub decision: RecoveryDecision,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReconcileResult {
    Found(Value),
    NotFound,
    Inconclusive,
}

fn side_effect_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SideEffectRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

const SE_COLS: &str = "action, digest, supports_idempotency, can_reconcile, status, attempts, \
                       receipt, attempted_at_ms, resolved_at_ms";

fn load_side_effect(tx: &Tx<'_>, key: &str) -> Result<Option<SideEffectRecord>> {
    let raw = tx
        .conn()
        .query_row(
            &format!("SELECT {SE_COLS} FROM side_effect_journal WHERE idempotency_key = ?1"),
            params![key],
            side_effect_row,
        )
        .optional()?;
    raw.map(|row| build_side_effect(key, row)).transpose()
}

type SideEffectRow = (
    String,
    String,
    bool,
    bool,
    String,
    i64,
    Option<String>,
    i64,
    Option<i64>,
);

fn build_side_effect(key: &str, row: SideEffectRow) -> Result<SideEffectRecord> {
    let t = "side_effect_journal";
    let (action, digest, supports, reconcile, status, attempts, receipt, at, resolved) = row;
    Ok(SideEffectRecord {
        idempotency_key: key.to_string(),
        action,
        digest,
        supports_idempotency: supports,
        can_reconcile: reconcile,
        status: SideEffectStatus::parse(&status, key)?,
        attempts: u32::try_from(from_i64(attempts, t, key, "attempts")?)
            .map_err(|_| corrupt(t, key, "attempts out of range".into()))?,
        receipt: receipt
            .map(|s| serde_json::from_str(&s).map_err(|e| corrupt(t, key, e.to_string())))
            .transpose()?,
        attempted_at_ms: from_i64(at, t, key, "attempted_at_ms")?,
        resolved_at_ms: resolved
            .map(|v| from_i64(v, t, key, "resolved_at_ms"))
            .transpose()?,
    })
}

fn flight(tx: &Tx<'_>, now_ms: u64, name: &str, rec: &SideEffectRecord) -> Result<()> {
    tx.append_flight_event(
        &day_from_ms(now_ms),
        &json!({
            "event": name,
            "idempotency_key": rec.idempotency_key,
            "action": rec.action,
            "digest": rec.digest,
            "attempts": rec.attempts,
            "at_ms": now_ms,
        }),
    )?;
    Ok(())
}

fn set_side_effect(
    tx: &Tx<'_>,
    key: &str,
    status: SideEffectStatus,
    receipt: Option<&Value>,
    now_ms: u64,
) -> Result<()> {
    // Replace an older warning only when the new attempt actually becomes unknown.
    // A pause can still withdraw a booked send and leave its earlier verdict in force.
    if status == SideEffectStatus::Unknown {
        tx.conn().execute(
            "DELETE FROM runtime_blobs WHERE key = 'send-check:' || ?1",
            [key],
        )?;
    }
    tx.conn().execute(
        "UPDATE side_effect_journal SET status = ?1, receipt = COALESCE(?2, receipt), \
         resolved_at_ms = ?3, generation = generation + 1 WHERE idempotency_key = ?4",
        params![
            status.as_str(),
            receipt.map(serde_json::to_string).transpose()?,
            to_i64(now_ms, "now_ms")?,
            key
        ],
    )?;
    Ok(())
}

fn require_side_effect(tx: &Tx<'_>, key: &str) -> Result<SideEffectRecord> {
    load_side_effect(tx, key)?.ok_or_else(|| ArcError::NotFound {
        kind: "side_effect_journal".into(),
        id: key.into(),
    })
}

const INTERRUPTED_PEER: &str =
    "A try to send this ended without a clear answer. It may have arrived.";
const INTERRUPTED_IMESSAGE: &str = "The send was interrupted. It may already have arrived.";

/// A later lookup can discover accepted parts, but an absent reservation must not
/// erase a known refusal of the next part.
fn note_send_check(tx: &Tx<'_>, key: &str, detail: &str, partial: bool) -> Result<()> {
    tx.conn().execute(
        "INSERT INTO runtime_blobs(key,body) VALUES ('send-check:' || ?1,json_object('detail',?2,'partial',?3)) \
         ON CONFLICT(key) DO UPDATE SET body=excluded.body WHERE ?3 AND NOT json_extract(body,'$.partial')",
        params![key, detail, partial],
    )?;
    Ok(())
}

// A cleared effect normally permits another attempt. A target's terminal refusal does not, and
// a direct peer send goes again only on the peer's own refusal ([`PeerWait`]).
fn can_reopen(tx: &Tx<'_>, rec: &SideEffectRecord) -> Result<bool> {
    Ok(rec.status == SideEffectStatus::Cleared
        && !rec.is_peer_send()
        && !terminal_refusal(tx, &rec.idempotency_key)?)
}

fn terminal_refusal(tx: &Tx<'_>, key: &str) -> Result<bool> {
    flag_in(tx, &format!("refused:{key}"))
}

fn set_refused(tx: &Tx<'_>, key: &str, now_ms: u64) -> Result<()> {
    set_side_effect(tx, key, SideEffectStatus::Cleared, None, now_ms)?;
    tx.conn().execute(
        "INSERT OR REPLACE INTO control_flags (name, value, changed_at_ms) VALUES (?1, 1, ?2)",
        params![format!("refused:{key}"), to_i64(now_ms, "now_ms")?],
    )?;
    Ok(())
}

fn flag_in(tx: &Tx<'_>, name: &str) -> Result<bool> {
    Ok(tx.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM control_flags WHERE name = ?1 AND value = 1)",
        [name],
        |row| row.get(0),
    )?)
}

fn not_allowed(key: &str, rec: &SideEffectRecord, wanted: &str) -> ArcError {
    ArcError::Invalid {
        what: "side-effect transition",
        detail: format!("`{key}` is `{}`; {wanted}", rec.status.as_str()),
    }
}

impl ArcStore {
    /// Durably journals an inbound event before acknowledgement. A repeated idempotency key
    /// is a `Duplicate` and must not run a second turn.
    pub fn record_inbound(&self, ev: &InboundEvent<'_>, now_ms: u64) -> Result<InboundOutcome> {
        self.record_inbound_for_reminder(ev, now_ms, None)
    }

    /// Link a reminder's (occurrence, send key) to the relay in the commit that queues it.
    /// The process can stop before the tool returns or saves its result.
    pub fn record_inbound_for_reminder(
        &self,
        ev: &InboundEvent<'_>,
        now_ms: u64,
        reminder: Option<(&str, &str)>,
    ) -> Result<InboundOutcome> {
        self.transaction(|tx| {
            let c = tx.conn();
            let inserted = c.execute(
                "INSERT OR IGNORE INTO inbound_journal (idempotency_key, transport, payload, received_at_ms) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    ev.idempotency_key,
                    ev.transport,
                    serde_json::to_string(ev.payload)?,
                    to_i64(now_ms, "now_ms")?
                ],
            )?;
            if inserted == 1 {
                let seq: i64 = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO turn_attempts (inbound_key, attempts, status, generation, machine_id) \
                     VALUES (?1, 0, 'pending', 1, ?2)",
                    params![ev.idempotency_key, remembered(tx)?],
                )?;
                if let Some((run, send)) = reminder {
                    bind_relay(tx, run, &json!({"relay":ev.idempotency_key, "send":send}))?;
                    if run.starts_with("forwarded:") {
                        // The caller may stop before publishing its note. The holder
                        // must know which occurrence it owns as soon as it accepts it.
                        c.execute(
                            "INSERT OR IGNORE INTO runtime_blobs (key,body) \
                             SELECT 'holding-reminder:' || json_extract(body, '$.run'), body \
                             FROM runtime_blobs WHERE key = 'incoming-reminder:' || ?1",
                            [send],
                        )?;
                    }
                }
                return Ok(InboundOutcome::Fresh {
                    seq: from_i64(seq, "inbound_journal", ev.idempotency_key, "seq")?,
                });
            }
            let status: String = c.query_row(
                "SELECT status FROM turn_attempts WHERE inbound_key = ?1",
                params![ev.idempotency_key],
                |r| r.get(0),
            )?;
            Ok(InboundOutcome::Duplicate {
                turn_status: TurnStatus::parse(&status, ev.idempotency_key)?,
            })
        })
    }

    /// The person has the handed words, whether from the host or in the chat's own answer.
    pub fn confirm_relay(&self, key: &str, now_ms: u64) -> Result<()> {
        let evidence = if key
            .split_once(':')
            .is_some_and(|(_, rest)| rest.starts_with("a2a:relay:"))
        {
            "relay-delivered"
        } else {
            "relay-sent"
        };
        self.set_flag(&format!("{evidence}:{key}"), true, now_ms)
    }

    pub fn record_relay_submission(&self, key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("relay-submitted:{key}"), true, now_ms)
    }

    /// Retire a sender made replayable by recovery, never a live attempt that won the race.
    pub fn retire_recovered_sender(&self, run: &str) -> Result<()> {
        self.transaction(|tx| {
            if let Some(turn) = load_turn(tx, run)?
                && turn.status == TurnStatus::Pending
            {
                set_turn(tx, run, TurnStatus::Completed, turn.attempts, None, None)?;
            }
            Ok(())
        })
    }

    /// Only a request without an answer has a last possible start. A confirmed
    /// hand-off can wait in the chat as long as it needs.
    pub fn forward_reminder(
        &self,
        run: &str,
        machine: &str,
        send: &str,
        start_before: Option<u64>,
    ) -> Result<()> {
        self.transaction(|tx| {
            bind_relay(
                tx,
                run,
                &json!({"machine":machine, "send":send, "start_before":start_before}),
            )
        })
    }

    /// The receiving copy knows who asked even before it knows the task. This does
    /// not reserve the occurrence: only actually journaling a relay does that.
    pub fn expect_forwarded_reminder(&self, run: &str, sender: &str, send: &str) -> Result<()> {
        let Some((session, _)) = run.rsplit_once(':') else {
            return Err(ArcError::Invalid {
                what: "forwarded reminder",
                detail: run.into(),
            });
        };
        let Some(task) = session.strip_prefix("scheduled:") else {
            return Err(ArcError::Invalid {
                what: "forwarded reminder",
                detail: run.into(),
            });
        };
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT OR IGNORE INTO runtime_blobs (key, body) \
                 VALUES ('incoming-reminder:' || ?1, json_object('run', ?2, 'sender', ?3, 'task', ?4))",
                params![send, run, sender, task],
            )?;
            Ok(())
        })
    }

    /// The runs held for other senders, until their completed or cancelled task arrives.
    pub fn held_reminders(&self) -> Result<std::collections::HashMap<String, String>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT json_extract(b.body, '$.run'), json_extract(b.body, '$.sender') \
                 FROM runtime_blobs b LEFT JOIN scheduled_tasks t ON t.id = json_extract(b.body, '$.task') \
                 WHERE b.key >= 'holding-reminder:' AND b.key < 'holding-reminder;' \
                 AND (t.id IS NULL OR json_extract(t.body, '$.enabled') = 1)",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Store another copy's final verdict only against the send we asked it about.
    pub fn settle_forwarded_reminder(
        &self,
        machine: &str,
        send: &str,
        status: ReminderRelay,
    ) -> Result<()> {
        if status == ReminderRelay::Waiting {
            return Ok(());
        }
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES ('relay-answer:' || json_array(?1, ?2), ?3) \
                 ON CONFLICT(key) DO NOTHING",
                params![machine, send, serde_json::to_string(&status)?],
            )?;
            Ok(())
        })
    }

    /// A relay that woke the agent about a missing line also ends `completed`. Look for
    /// the host's confirmation or the exact outbound receipt, even after a crash mid-send.
    pub fn reminder_handoffs(&self, run: &str) -> Result<ReminderHandoffs> {
        self.read_transaction(|tx| {
            let sql = "SELECT t.status, coalesce(f.value, 0), \
                 json_extract(r.value, '$.machine'), json_extract(r.value, '$.send'), a.body, \
                 json_extract(r.value, '$.start_before'), j.receipt, coalesce(s.value, 0), \
                 coalesce(d.value, 0), substr(json_extract(r.value, '$.relay'), \
                    instr(json_extract(r.value, '$.relay'), ':') + 1) GLOB 'a2a:relay:*' \
                 FROM runtime_blobs b, json_each(b.body) r \
                 LEFT JOIN turn_attempts t ON t.inbound_key = json_extract(r.value, '$.relay') \
                 LEFT JOIN control_flags f ON f.name = 'relay-sent:' || json_extract(r.value, '$.relay') \
                 LEFT JOIN control_flags s ON s.name = 'relay-submitted:' || json_extract(r.value, '$.relay') \
                 LEFT JOIN control_flags d ON d.name = 'relay-delivered:' || json_extract(r.value, '$.relay') \
                 LEFT JOIN side_effect_journal j ON j.idempotency_key = json_extract(r.value, '$.send') \
                   AND j.action = 'sense.outbound' AND j.status = 'receipt' \
                 LEFT JOIN runtime_blobs a ON a.key = 'relay-answer:' || \
                   json_array(json_extract(r.value, '$.machine'), json_extract(r.value, '$.send')) \
                 WHERE b.key = 'reminder-relay:' || ?1";
            let mut stmt = tx.conn().prepare(sql)?;
            let mut rows = stmt.query([run])?;
            let mut result = ReminderHandoffs::default();
            while let Some(row) = rows.next()? {
                if let Some(machine) = row.get::<_, Option<String>>(2)? {
                    if let Some(answer) = row.get::<_, Option<String>>(4)? {
                        let answer = serde_json::from_str(&answer)?;
                        result.untold |= answer == ReminderRelay::Unconfirmed;
                        result.include(answer);
                    } else {
                        result.forwarded.push((machine, row.get(3)?, row.get(5)?));
                        result.include(ReminderRelay::Waiting);
                    }
                    continue;
                }
                let status: Option<String> = row.get(0)?;
                let sent: bool = row.get(1)?;
                let receipt: Option<String> = row.get(6)?;
                let submitted: bool = row.get(7)?;
                let delivered: bool = row.get(8)?;
                let a2a: Option<bool> = row.get(9)?;
                let relay = if delivered {
                    ReminderRelay::Delivered
                } else if let Some(receipt) = receipt {
                    ReminderRelay::from_receipt(&serde_json::from_str(&receipt)?)
                } else if submitted {
                    ReminderRelay::Submitted
                } else if sent && a2a == Some(false) {
                    ReminderRelay::Delivered
                } else if matches!(status.as_deref(), Some("running" | "pending")) {
                    ReminderRelay::Waiting
                } else {
                    ReminderRelay::Unconfirmed
                };
                let over = matches!(status.as_deref(), Some("running" | "pending" | "completed"));
                result.untold |= relay == ReminderRelay::Unconfirmed && !over;
                result.include(relay);
            }
            Ok(result)
        })
    }

    /// The turns received since `since_ms`, newest first and at most `limit`, as another copy of
    /// the agent needs to know them.
    pub fn recent_turns(&self, since_ms: u64, limit: u32) -> Result<Vec<RecentTurn>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.turns_where("i.received_at_ms >= ?2", &[&limit, &since], Some(since))
    }

    /// The newest turns of one chat that ran here, newest first and at most `limit`. A message
    /// another copy answered, or that joined a running turn, never ran. Each says what it did
    /// itself: one that failed stays `open` though a later turn answered its message.
    pub fn recent_chat_turns(
        &self,
        transport: &str,
        conversation_id: &str,
        limit: u32,
    ) -> Result<Vec<RecentTurn>> {
        let which = "i.transport = ?2 AND json_extract(i.payload, '$.params.conversation_id') = ?3
                     AND t.last_started_ms IS NOT NULL";
        self.turns_where(which, &[&limit, &transport, &conversation_id], None)
    }

    /// The transport and conversation id of every chat that had a turn here, and how many it had,
    /// the chat with the newest one first. It finds the chats in the index `inbound_chat` and
    /// opens no message's payload. The id is a `max` though it's the same in the whole group: as a
    /// bare column, SQLite would open a payload each time `newest` rises.
    pub fn chats_by_newest(&self) -> Result<Vec<(String, String, u32)>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT i.transport, max(json_extract(i.payload, '$.params.conversation_id')) AS chat,
                        count(*), max(i.seq) AS newest
                 FROM inbound_journal i INDEXED BY inbound_chat
                 CROSS JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
                 WHERE json_extract(i.payload, '$.params.conversation_id') IS NOT NULL
                   AND t.last_started_ms IS NOT NULL
                 GROUP BY i.transport, json_extract(i.payload, '$.params.conversation_id')
                 ORDER BY newest DESC",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Those since `owed_since` say what became of each message, by what this machine owes since
    /// then, which goes in after `bind`. Without that, each turn says only what it did itself.
    fn turns_where(
        &self,
        which: &str,
        bind: &[&dyn rusqlite::ToSql],
        owed_since: Option<i64>,
    ) -> Result<Vec<RecentTurn>> {
        self.read_transaction(|tx| {
            let owed = owed_since.map(|since| {
                let owed = crate::owed::owed_keys(tx.conn(), since)?;
                Ok::<_, ArcError>(serde_json::to_string(&owed)?)
            });
            let owed = owed.transpose()?;
            let mut bind: Vec<&dyn rusqlite::ToSql> = bind.to_vec();
            bind.extend(owed.iter().map(|owed| owed as &dyn rusqlite::ToSql));
            let mut stmt = tx
                .conn()
                .prepare(&recent_turns_sql(which, owed.is_some()))?;
            let rows = stmt.query_map(bind.as_slice(), |r| {
                let turn = RecentTurn {
                    key: r.get(0)?,
                    chat: r.get(1)?,
                    started_ms: r
                        .get::<_, Option<i64>>(2)?
                        .and_then(|ms| u64::try_from(ms).ok()),
                    state: r.get(3)?,
                    trail: r.get::<_, i64>(4)?.unsigned_abs(),
                    call: 0,
                    limit_ms: 0,
                    went_out: r.get(5)?,
                    machine: r.get(6)?,
                    elsewhere: r.get(7)?,
                };
                let about: Option<String> = r.get(10)?;
                let told = Told {
                    own: r.get(8)?,
                    reader: r.get(9)?,
                    about: (about.as_deref())
                        .and_then(|about| serde_json::from_str(about).ok())
                        .unwrap_or_default(),
                    sent: r.get::<_, Option<bool>>(11)? == Some(true),
                };
                Ok((turn, told))
            })?;
            let rows = rows.collect::<std::result::Result<Vec<_>, _>>()?;
            let (mut turns, told): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
            follow_refusals(&mut turns, &told);
            Ok(turns)
        })
    }

    /// The JSON that `sql`, a lookup of one stored payload, finds, whole however long it is
    /// ([`ArcStore::query_readonly`] cuts long cells for display).
    pub fn find_payload(&self, sql: &str, bind: &[&str]) -> Result<Option<Value>> {
        let found: Option<String> = self.read_transaction(|tx| {
            let row = (tx.conn()).query_row(sql, params_from_iter(bind), |r| r.get(0));
            Ok(row.optional()?)
        })?;
        Ok(found.map(|raw| serde_json::from_str(&raw)).transpose()?)
    }

    /// Each send since `since_ms` whose key starts with `prefix`, with its payload, oldest first.
    pub fn sends_since(
        &self,
        prefix: &str,
        since_ms: u64,
    ) -> Result<Vec<(SideEffectRecord, Value)>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
            let mut rows = tx.conn().prepare(
                "SELECT j.idempotency_key, p.payload FROM side_effect_journal j
                 JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                 WHERE j.attempted_at_ms >= ?1 AND substr(j.idempotency_key, 1, length(?2)) = ?2
                 ORDER BY j.attempted_at_ms, j.idempotency_key",
            )?;
            let found = rows
                .query_map(params![since, prefix], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            let mut sends = Vec::new();
            for (key, payload) in found {
                if let Some(row) = load_side_effect(tx, &key)? {
                    sends.push((row, serde_json::from_str(&payload)?));
                }
            }
            Ok(sends)
        })
    }

    /// When this machine last sent something to `conversation_id`, of what it sent since
    /// `since_ms`.
    pub fn last_sent(&self, conversation_id: &str, since_ms: u64) -> Result<Option<u64>> {
        let since = to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
            let last: Option<i64> = tx.conn().query_row(
                "SELECT max(j.resolved_at_ms) FROM side_effect_journal j
                 JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                 WHERE j.attempted_at_ms >= ?1 AND j.receipt IS NOT NULL
                 AND json_extract(p.payload, '$.conversation_id') = ?2",
                params![since, conversation_id],
                |r| r.get(0),
            )?;
            Ok(last.and_then(|ms| u64::try_from(ms).ok()))
        })
    }

    /// A snapshot may prolong a wait, never end it. A writer could be recording the turn,
    /// clearing an error on retry, or adding the reason it stopped.
    pub fn poll_turn_attempt(&self, inbound_key: &str) -> Result<Option<TurnAttempt>> {
        match self.read_transaction(|tx| load_turn(tx, inbound_key))? {
            Some(turn) if turn.is_in_progress() => Ok(Some(turn)),
            _ => self.turn_attempt(inbound_key),
        }
    }

    /// Read the marker and terminal state from one snapshot, independently of attempt budgets.
    pub fn turn_refused(&self, key: &str) -> Result<bool> {
        self.read_transaction(|tx| refused_in(tx, key))
    }

    /// Whether a model refused a turn on this message, here or on another of the agent's machines,
    /// so that its words are left out of later turns.
    pub fn words_refused(&self, key: &str) -> Result<bool> {
        Ok(self.turn_refused(key)? || self.flag(&format!("peer-refused:{key}"))?)
    }

    /// An approval closes the original attempt before the answer runs. While the
    /// answer or its recovery is in flight, it can still refuse the original key.
    pub fn turn_awaits_outcome(&self, key: &str) -> Result<bool> {
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM turn_attempts WHERE inbound_key = ?1 AND status IN ('running', 'pending')
                    UNION ALL
                    SELECT 1 FROM side_effect_payloads p
                    JOIN turn_attempts t ON t.inbound_key = substr(p.idempotency_key, length('decisions:turn:') + 1)
                    WHERE p.idempotency_key GLOB 'decisions:turn:*'
                      AND t.status IN ('running', 'pending')
                      AND json_extract(p.payload, '$.kind') = 'approval'
                      AND json_extract(p.payload, '$.origin.key') = ?1
                )",
                [key],
                |r| r.get(0),
            )?)
        })
    }

    /// Return only the marked turns in the history being read, including interleaved attempts.
    pub fn refused_keys(&self, keys: &[&str]) -> Result<std::collections::HashSet<String>> {
        self.read_transaction(|tx| {
            let mut query = tx.conn().prepare(
                "SELECT k.value FROM json_each(?1) k JOIN control_flags f \
                 ON f.name = 'turn-refused:' || k.value AND f.value = 1 \
                 JOIN turn_attempts t ON t.inbound_key = k.value AND t.status = 'completed'",
            )?;
            let rows = query.query_map([serde_json::to_string(keys)?], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Which of `keys`, the turns in the chat `session`, a stand-in answered, as far as the kept
    /// blocks can tell. A block says when its turn began but not its key, so one that more than one
    /// turn began within isn't counted.
    pub fn stood_in_keys(
        &self,
        session: &str,
        keys: &[&str],
    ) -> Result<std::collections::HashSet<String>> {
        self.read_transaction(|tx| {
            let mut query = tx.conn().prepare(
                "SELECT min(t.inbound_key) FROM arc_records b JOIN turn_attempts t \
                 ON t.inbound_key IN (SELECT value FROM json_each(?1)) \
                 AND t.last_started_ms BETWEEN json_extract(b.body, '$.at_ms') \
                 - json_extract(b.body, '$.turn_ms') AND json_extract(b.body, '$.at_ms') \
                 WHERE b.kind = ?2 AND json_extract(b.body, '$.session_id') = ?3 \
                 AND json_extract(b.body, '$.answered_by') IS NOT NULL \
                 GROUP BY b.id HAVING count(*) = 1",
            )?;
            let keys = serde_json::to_string(keys)?;
            let of = [keys.as_str(), crate::KIND_MODEL_BLOCKS, session];
            let rows = query.query_map(of, |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// When a model last refused a turn on a message of this chat, here or on another of the
    /// agent's machines, if one ever did.
    pub fn last_refusal(&self, transport: &str, conversation_id: &str) -> Result<Option<u64>> {
        self.read_transaction(|tx| {
            let at: Option<i64> = tx.conn().query_row(
                "SELECT max(f.changed_at_ms) FROM control_flags f \
                 CROSS JOIN inbound_journal i ON i.idempotency_key = substr(f.name, 14) \
                 WHERE f.name > 'turn-refused:' AND f.name < 'turn-refused;' AND f.value = 1 \
                 AND i.transport = ?1 \
                 AND json_extract(i.payload, '$.params.conversation_id') = ?2",
                [transport, conversation_id],
                |r| r.get(0),
            )?;
            let elsewhere: Option<i64> = tx.conn().query_row(
                "SELECT max(changed_at_ms) FROM control_flags WHERE name = ?1 AND value = 1",
                [peer_refused_chat(&format!("{transport}:{conversation_id}"))],
                |r| r.get(0),
            )?;
            Ok(at.max(elsewhere).and_then(|at| u64::try_from(at).ok()))
        })
    }

    /// Whether another machine's model refused a turn on the message a sense calls `id`.
    pub fn refused_elsewhere(
        &self,
        transport: &str,
        conversation_id: &str,
        id: &str,
    ) -> Result<bool> {
        let chat = format!("{transport}:{conversation_id}");
        self.flag(&peer_refused_message(&chat, id))
    }

    /// The newest refusals of chat messages on this machine, at most `limit`, for its other
    /// machines to [learn](Self::learn_refusals).
    pub fn refusals(&self, limit: u32) -> Result<Vec<Refusal>> {
        self.read_transaction(|tx| {
            let mut query = tx.conn().prepare(
                "SELECT i.idempotency_key, \
                 i.transport || ':' || json_extract(i.payload, '$.params.conversation_id'), \
                 f.changed_at_ms, \
                 CAST(json_extract(i.payload, '$.params.transport_meta.message_id') AS TEXT), \
                 CAST(json_extract(i.payload, '$.params.transport_meta.message_guid') AS TEXT) \
                 FROM control_flags f \
                 CROSS JOIN inbound_journal i ON i.idempotency_key = substr(f.name, 14) \
                 WHERE f.name > 'turn-refused:' AND f.name < 'turn-refused;' AND f.value = 1 \
                 AND json_type(i.payload, '$.params.conversation_id') = 'text' \
                 ORDER BY f.changed_at_ms DESC, i.seq DESC LIMIT ?1",
            )?;
            let rows = query.query_map([limit], |r| {
                Ok(Refusal {
                    key: r.get(0)?,
                    chat: r.get(1)?,
                    ids: [r.get::<_, Option<String>>(3)?, r.get(4)?]
                        .into_iter()
                        .flatten()
                        .collect(),
                    at_ms: u64::try_from(r.get::<_, i64>(2)?).unwrap_or_default(),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Keeps what another of the agent's machines told of its [`Self::refusals`], so that no turn
    /// here repeats those words. The chat is marked besides the message, which may never come in
    /// here. The turn itself isn't: this machine refused nothing, and may have answered it.
    pub fn learn_refusals(&self, refusals: &[Refusal]) -> Result<()> {
        let mut new = Vec::new();
        for refusal in refusals {
            if !self.flag(&format!("peer-refused:{}", refusal.key))? {
                new.push(refusal);
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        self.transaction(|tx| {
            for refusal in &new {
                let ids = refusal.ids.iter();
                let names = ids
                    .map(|id| peer_refused_message(&refusal.chat, id))
                    .chain([
                        format!("peer-refused:{}", refusal.key),
                        peer_refused_chat(&refusal.chat),
                    ]);
                for name in names {
                    tx.conn().execute(
                        "INSERT INTO control_flags (name, value, changed_at_ms) VALUES (?1, 1, ?2) \
                         ON CONFLICT(name) DO UPDATE SET \
                         changed_at_ms = max(changed_at_ms, excluded.changed_at_ms)",
                        params![name, to_i64(refusal.at_ms, "at_ms")?],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// A caller which lost its connection reads the same receipt from the terminal marker.
    /// Messages read together share one receipt, acknowledged by any of their callers.
    pub fn take_refusal_receipts(
        &self,
        session: &str,
        key: Option<&str>,
        now_ms: u64,
    ) -> Result<usize> {
        self.transaction(|tx| {
            let reader = key.map(|k| Self::joined_turn_in(tx, k)).transpose()?.flatten();
            let key = reader.as_deref().or(key);
            Ok(tx.conn().execute(
                "INSERT OR IGNORE INTO control_flags(name,value,changed_at_ms) \
                 SELECT 'refusal-read:' || i.idempotency_key, 1, ?3 \
                 FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
                 JOIN control_flags f ON f.name = 'turn-refused:' || t.inbound_key AND f.value = 1 \
                 WHERE i.transport = 'mcp' AND t.status = 'completed' \
                 AND NOT EXISTS (SELECT 1 FROM control_flags m WHERE m.name = 'refusal-member:' || t.inbound_key) \
                 AND json_extract(i.payload,'$.session') = ?1 AND (?2 IS NULL OR t.inbound_key = ?2)",
                params![session, key, to_i64(now_ms, "now_ms")?],
            )?)
        })
    }

    /// The local reference for a message whose transport key may contain private data.
    pub fn inbound_sequence(&self, key: &str) -> Result<u64> {
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT seq FROM inbound_journal WHERE idempotency_key = ?1",
                [key],
                |r| r.get(0),
            )?)
        })
    }

    /// A resumed turn still belongs to its original sender, not the approver.
    pub fn turn_origin(
        &self,
        key: &str,
    ) -> Result<Option<(String, Option<String>, ouro_core::Trust)>> {
        self.read_transaction(|tx| {
            let origin = tx.conn().query_row(
                "SELECT transport, json_extract(payload, '$.friend_id'), json_extract(payload, '$.trust') \
                 FROM inbound_journal WHERE idempotency_key = ?1", [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)),
            ).optional()?;
            Ok(origin.map(|(transport, friend, trust)| {
                let trust = trust.as_deref().and_then(ouro_core::Trust::parse);
                (transport, friend, trust.unwrap_or(ouro_core::Trust::Stranger))
            }))
        })
    }

    /// Stop just this approval answer. A restart must neither replay messages it already
    /// answered nor gather unanswered ones back into the stopped decision.
    pub fn stop_refused_answer(
        &self,
        answer: &str,
        attempt: u32,
        written: &[String],
    ) -> Result<ApprovalStop> {
        self.transaction(|tx| {
            if !owns_attempt(tx, answer, attempt)? {
                return Ok(ApprovalStop::Superseded);
            }
            if flag_in(tx, &deferred_stop_flag(answer, attempt))? {
                return Ok(ApprovalStop::Deferred);
            }
            let key = format!("decisions:refusal_stop:{answer}");
            if !insert_side_effect_payload_with_approval(tx, &key, &json!({}), None)? {
                return Ok(ApprovalStop::Recorded);
            }
            for member in written {
                if unclaimed_member(tx, member)? {
                    set_turn(tx, member, TurnStatus::Completed, 0, None, None)?;
                }
            }
            detach_stopped_answer(tx, answer)?;
            Ok(ApprovalStop::Recorded)
        })
    }

    /// If settlement rolled back, fence only the attempts this owner can settle.
    /// This write does not touch the failed turn rows. Recovery finishes them
    /// without ever handing their contents to another turn.
    pub fn defer_refused_answer(
        &self,
        answer: &str,
        attempt: u32,
        written: &[String],
        now_ms: u64,
    ) -> Result<ApprovalStop> {
        self.transaction(|tx| {
            if !owns_attempt(tx, answer, attempt)? {
                return Ok(ApprovalStop::Superseded);
            }
            let hold = deferred_stop_flag(answer, attempt);
            if flag_in(tx, &hold)? {
                return Ok(ApprovalStop::Deferred);
            }
            if load_side_effect_payload_with_approval(
                tx,
                &format!("decisions:refusal_stop:{answer}"),
            )?
            .is_some()
            {
                return Ok(ApprovalStop::Recorded);
            }
            set_flag(tx, &hold, true, now_ms)?;
            for member in written {
                if unclaimed_member(tx, member)? {
                    set_flag(tx, &deferred_stop_flag(member, 0), true, now_ms)?;
                }
            }
            detach_stopped_answer(tx, answer)?;
            Ok(ApprovalStop::Deferred)
        })
    }

    /// Recovery can claim the decision between the durable stop and host cleanup.
    pub fn complete_stopped_answer(&self, answer: &str, attempt: u32) -> Result<bool> {
        self.transaction(|tx| {
            if !owns_attempt(tx, answer, attempt)?
                || load_side_effect_payload_with_approval(
                    tx,
                    &format!("decisions:refusal_stop:{answer}"),
                )?
                .is_none()
            {
                return Ok(false);
            }
            set_turn(tx, answer, TurnStatus::Completed, attempt, None, None)?;
            Ok(true)
        })
    }

    /// Commit the terminal decision and its private wake together. Neither recording a
    /// refusal nor sending its receipt answers an unrelated question in the same chat.
    pub fn refuse_turn(
        &self,
        key: &str,
        reason: &str,
        notice: Option<&crate::ScheduledTask>,
        absorbed: &[String],
        notes: &ouro_core::SteerNotes,
        now_ms: u64,
    ) -> Result<()> {
        self.transaction(|tx| Self::refuse_in(tx, key, reason, notice, absorbed, notes, now_ms))
    }

    pub(crate) fn record_refused_notes(
        tx: &Tx<'_>,
        notes: &ouro_core::SteerNotes,
        now_ms: u64,
    ) -> Result<()> {
        let now = to_i64(now_ms, "now_ms")?;
        for (ids, read) in [(&notes.read, true), (&notes.unread, false)] {
            for id in ids {
                tx.conn().execute(
                    "INSERT OR IGNORE INTO control_flags(name,value,changed_at_ms) \
                     VALUES ('steer-read:' || ?1, ?2, ?3)",
                    params![id, read, now],
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn refuse_in(
        tx: &Tx<'_>,
        key: &str,
        reason: &str,
        notice: Option<&crate::ScheduledTask>,
        absorbed: &[String],
        notes: &ouro_core::SteerNotes,
        now_ms: u64,
    ) -> Result<()> {
        let reason = ouro_core::ModelError::refusal_category(reason).unwrap_or("refusal");
        let now = to_i64(now_ms, "now_ms")?;
        let mark = |name: String| -> Result<()> {
            tx.conn().execute(
                "INSERT OR IGNORE INTO control_flags (name, value, changed_at_ms) VALUES (?1, 1, ?2)",
                params![name, now],
            )?;
            Ok(())
        };
        Self::record_refused_notes(tx, notes, now_ms)?;
        for id in std::iter::once(key).chain(absorbed.iter().map(String::as_str)) {
            let turn = load_turn(tx, id)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: id.into(),
            })?;
            if refused_in(tx, id)? || (id != key && turn.status == TurnStatus::Completed) {
                continue;
            }
            // An approval paused a completed turn; a final recovery can answer an
            // abandoned one. Both stay terminal, with their original attempt count.
            set_turn(
                tx,
                id,
                TurnStatus::Completed,
                turn.attempts,
                None,
                Some(reason),
            )?;
            mark(format!("turn-refused:{id}"))?;
            if id != key {
                mark(format!("refusal-member:{id}"))?;
            }
            if id == key {
                // wait_together completed these rows before the reader ran. Their
                // individual timeline entries must not expose what it just refused.
                if tx.conn().query_row(
                    "SELECT json_type(payload, '$.waited') IS 'array' FROM inbound_journal WHERE idempotency_key = ?1",
                    [key], |r| r.get::<_, bool>(0),
                )? {
                    for member in Self::joined_to_in(tx, key)? {
                        mark(format!("turn-refused:{member}"))?;
                        mark(format!("refusal-member:{member}"))?;
                    }
                }
                let original = crate::answers(key);
                // A caller-supplied key that merely resembles a replay must not settle another turn.
                if original != key
                    && tx.conn().query_row(
                        "SELECT json_extract(payload, '$.sense_id') IS NOT NULL \
                     FROM inbound_journal WHERE idempotency_key = ?1",
                        [key],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    tx.conn().execute(
                        "UPDATE turn_attempts SET status = 'completed', last_error = ?2, \
                         generation = generation + 1 WHERE inbound_key = ?1 AND status IN ('completed','abandoned')",
                        params![original, reason],
                    )?;
                    mark(format!("turn-refused:{original}"))?;
                    mark(format!("refusal-member:{original}"))?;
                }
                if let Some(task) = notice {
                    let payload: String = tx.conn().query_row(
                        "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1",
                        [key],
                        |r| r.get(0),
                    )?;
                    let payload = serde_json::from_str(&payload).unwrap_or_default();
                    let mut source = crate::Source::inbound(&payload, now_ms);
                    source.machine = remembered(tx).ok().flatten();
                    tx.put_record_from(
                        crate::KIND_SCHEDULED_TASKS,
                        &task.id,
                        &serde_json::to_value(task)?,
                        &source,
                    )?;
                }
            }
        }
        Ok(())
    }

    pub fn turn_attempt(&self, inbound_key: &str) -> Result<Option<TurnAttempt>> {
        self.transaction(|tx| load_turn(tx, inbound_key))
    }

    /// A single A2A sender's turn snapshot, without reading its text, error or other chats.
    pub fn a2a_turn_status(
        &self,
        key: &str,
        sender: &str,
    ) -> Result<Option<(TurnStatus, u32, u64)>> {
        self.read_transaction(|tx| {
            let row = tx
                .conn()
                .query_row(
                    "SELECT t.status, t.attempts, i.received_at_ms
                 FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
                 WHERE i.idempotency_key = ?1 AND i.transport = 'a2a'
                   AND json_extract(i.payload, '$.sense_id') = 'a2a'
                   AND json_extract(i.payload, '$.params.sender_external_id') = ?2",
                    params![key, sender],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, u32>(1)?,
                            r.get::<_, u64>(2)?,
                        ))
                    },
                )
                .optional()?;
            row.map(|(status, attempts, received)| {
                Ok((TurnStatus::parse(&status, key)?, attempts, received))
            })
            .transpose()
        })
    }

    /// Starts an attempt, enforcing the bound: after `max_attempts` in a row that finished no step,
    /// the turn is abandoned instead.
    pub fn begin_turn(
        &self,
        inbound_key: &str,
        max_attempts: u32,
        now_ms: u64,
    ) -> Result<TurnStart> {
        // Asked before the transaction, since it may take a moment.
        let on_trial = self.on_trial.as_ref().is_some_and(|on_trial| on_trial());
        self.transaction(|tx| {
            let turn = load_turn(tx, inbound_key)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: inbound_key.into(),
            })?;
            match turn.status {
                TurnStatus::Completed => Ok(TurnStart::AlreadyCompleted),
                TurnStatus::Running => Ok(TurnStart::AlreadyRunning),
                TurnStatus::Abandoned => Ok(TurnStart::Exhausted {
                    attempts: turn.attempts,
                }),
                TurnStatus::Pending if finish_deferred_stop(tx, inbound_key, turn.attempts)? => {
                    Ok(TurnStart::AlreadyCompleted)
                }
                TurnStatus::Pending if turn.fruitless >= max_attempts => {
                    set_turn(
                        tx,
                        inbound_key,
                        TurnStatus::Abandoned,
                        turn.attempts,
                        None,
                        None,
                    )?;
                    Ok(TurnStart::Exhausted {
                        attempts: turn.attempts,
                    })
                }
                TurnStatus::Pending => {
                    let attempt = turn.attempts + 1;
                    set_turn(
                        tx,
                        inbound_key,
                        TurnStatus::Running,
                        attempt,
                        Some(now_ms),
                        None,
                    )?;
                    if on_trial {
                        // Now, since a build that crashes gets no chance to later.
                        spare_attempts(tx, "t.inbound_key = ?1", Some(inbound_key))?;
                    }
                    Ok(TurnStart::Started { attempt })
                }
            }
        })
    }

    /// Has the pending turn `reader` read the pending messages `behind` it as well, oldest first.
    /// In one step their words move into its journal entry and they are over, each recorded as
    /// joined to it, so its end is theirs whatever happens next. Stops at one that was taken up or
    /// failed meanwhile, and answers with those it took in: none when `reader` itself runs already.
    pub fn wait_together(&self, reader: &str, behind: &[&str], now_ms: u64) -> Result<Vec<String>> {
        self.transaction(|tx| {
            let pending = |key: &str| -> Result<Option<TurnAttempt>> {
                let waits = |t: &TurnAttempt| {
                    t.status == TurnStatus::Pending && t.last_error.is_none()
                };
                Ok(load_turn(tx, key)?.filter(waits))
            };
            if pending(reader)?.is_none() {
                return Ok(Vec::new());
            }
            let mut waited = waited(tx, reader)?;
            let mut read = Vec::new();
            for key in behind {
                let Some(turn) = pending(key)? else { break };
                waited.extend(self::waited(tx, key)?);
                set_turn(tx, key, TurnStatus::Completed, turn.attempts, None, None)?;
                set_flag(tx, &waited_flag(reader, key), true, now_ms)?;
                // Those it had taken in itself go along.
                tx.conn().execute(
                    "UPDATE control_flags SET name = substr(name, 1, length(name) - length(?1)) || ?2 \
                     WHERE ((name >= 'waited:' AND name < 'waited;') OR (name >= 'joined:' AND name < 'joined;')) \
                     AND substr(name, -length(?1) - 1) = char(10) || ?1",
                    [key, &reader],
                )?;
                read.push((*key).to_string());
            }
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.waited', json(?1), \
                 '$.waited_context', json(?2)) WHERE idempotency_key = ?3",
                params![serde_json::to_string(&waited.messages)?, serde_json::to_string(&waited.context)?, reader],
            )?;
            Ok(read)
        })
    }

    /// Has the running turn `reader` answer the messages that came after it and say the same from
    /// the same sender in the same session, because whoever sent it asked again. Each is over,
    /// recorded as joined to it.
    pub fn join_resent(&self, reader: &str, now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            let asked = |row: &str| {
                format!(
                    "json_remove({row}.payload, '$.inbound_key', '$.owner', '$.command', \
                     '$.stepped', '$.stalls', '$.spared', '$.unstepped', '$.alive_ms', \
                     '$.read_failed', '$.shown_to', '$.let_go', '$.ran_on', '$.peer_sends', '$.peer_files')"
                )
            };
            let sql = format!(
                "SELECT i.idempotency_key FROM inbound_journal r \
                 JOIN inbound_journal i ON i.seq > r.seq AND i.transport = r.transport \
                 JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
                 WHERE r.idempotency_key = ?1 AND t.status IN ('pending', 'running') \
                 AND t.last_error IS NULL AND {} = {}",
                asked("i"),
                asked("r"),
            );
            let resent = tx
                .conn()
                .prepare(&sql)?
                .query_map([reader], |r| r.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            for key in resent {
                let Some(turn) = load_turn(tx, &key)? else {
                    continue;
                };
                set_turn(tx, &key, TurnStatus::Completed, turn.attempts, None, None)?;
                set_flag(tx, &joined_flag(reader, &key), true, now_ms)?;
                crate::owed::pass_over(tx, reader, &key, now_ms)?;
            }
            Ok(())
        })
    }

    /// The messages turn `key` reads when a restart kept it waiting, each with when it came in.
    /// Empty for any other turn.
    pub fn waited_together(&self, key: &str) -> Result<Vec<(String, u64)>> {
        self.read_transaction(|tx| {
            let is_set: bool = tx.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM inbound_journal WHERE idempotency_key = ?1 \
                 AND json_type(payload, '$.waited') IS NOT NULL)",
                [key],
                |r| r.get(0),
            )?;
            if is_set {
                Ok(waited(tx, key)?.messages)
            } else {
                Ok(Vec::new())
            }
        })
    }

    /// Records the failed messages shown by this attempt, replacing an earlier attempt's list.
    /// They stay pending until the reader completes.
    pub fn note_failed_turns(&self, reader: &str, keys: &[String]) -> Result<()> {
        self.transaction(|tx| {
            let turn = load_turn(tx, reader)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: reader.into(),
            })?;
            if turn.status != TurnStatus::Running {
                return Err(ArcError::Invalid {
                    what: "failed messages reader",
                    detail: format!("`{reader}` is not running"),
                });
            }
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.read_failed', json(?2))
                 WHERE idempotency_key = ?1",
                params![reader, serde_json::to_string(keys)?],
            )?;
            Ok(())
        })
    }

    /// Ties the failed messages shown to `reader` to `approval`, which it now waits for, so that
    /// its end doesn't settle them: those of its list, and those tied to an earlier approval.
    pub fn hold_failed_turns(&self, reader: &str, approval: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.shown_to', \
                 json_object('turn', ?1, 'approval', ?2)) \
                 WHERE idempotency_key IN (SELECT t.inbound_key FROM turn_attempts t \
                 WHERE t.status = 'pending' AND t.last_error IS NOT NULL) \
                 AND (json_extract(payload, '$.shown_to.turn') = ?1 OR idempotency_key IN \
                 (SELECT f.value FROM inbound_journal r, json_each(r.payload, '$.read_failed') f \
                 WHERE r.idempotency_key = ?1))",
                [reader, approval],
            )?;
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_remove(payload, '$.read_failed') \
                 WHERE idempotency_key = ?1",
                [reader],
            )?;
            Ok(())
        })
    }

    /// Settles a turn: `running` once its attempt is done, or `pending` when recovery finds
    /// the turn already answered and it must not run again. Terminal turns stay as they are.
    /// Failed messages it read are settled in the same transaction, unless retried meanwhile.
    ///
    /// One that was shown only the start of its own message ([`Self::note_cut`]) is recorded as
    /// failed: starting it again cleared why it had, and its answer would pass for one to all of it.
    pub fn complete_turn(&self, inbound_key: &str) -> Result<()> {
        self.complete_turn_as(inbound_key, None)
    }

    /// [`Self::complete_turn`] for one that was stopped before it was done. `ended` says how, for a
    /// daemon that stopped before it used that ([`Self::ended_early`]).
    pub fn complete_turn_early(&self, inbound_key: &str, ended: &Value) -> Result<()> {
        self.complete_turn_as(inbound_key, Some(ended))
    }

    /// How a completed turn was stopped before it was done, if it was.
    pub fn ended_early(&self, inbound_key: &str) -> Result<Option<Value>> {
        self.find_payload(
            "SELECT json_extract(payload, '$.ended') FROM inbound_journal \
             WHERE idempotency_key = ?1 AND json_type(payload, '$.ended') = 'object'",
            &[inbound_key],
        )
    }

    fn complete_turn_as(&self, inbound_key: &str, ended: Option<&Value>) -> Result<()> {
        self.transaction(|tx| {
            if let Some(ended) = ended {
                tx.conn().execute(
                    "UPDATE inbound_journal SET payload = json_set(payload, '$.ended', json(?2)) \
                     WHERE idempotency_key = ?1",
                    params![inbound_key, serde_json::to_string(ended)?],
                )?;
            }
            let turn = load_turn(tx, inbound_key)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: inbound_key.into(),
            })?;
            if !matches!(turn.status, TurnStatus::Running | TurnStatus::Pending) {
                return Err(ArcError::Invalid {
                    what: "turn transition",
                    detail: format!(
                        "`{inbound_key}` is `{}`, not running or pending",
                        turn.status.as_str()
                    ),
                });
            }
            let cut = turn.last_error.is_none()
                && flag_in(tx, &crate::owed::unshown_flag(inbound_key, inbound_key))?;
            set_turn(
                tx,
                inbound_key,
                TurnStatus::Completed,
                turn.attempts,
                None,
                cut.then_some("it was shown only the start of its message"),
            )?;
            let failed = tx
                .conn()
                .prepare(
                    "SELECT t.inbound_key, t.attempts FROM turn_attempts t
                     JOIN inbound_journal i ON i.idempotency_key = ?1
                     JOIN json_each(i.payload, '$.read_failed') f ON f.value = t.inbound_key
                     WHERE t.status = 'pending' AND t.last_error IS NOT NULL",
                )?
                .query_map([inbound_key], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (key, attempts) in failed {
                set_turn(tx, &key, TurnStatus::Abandoned, attempts, None, None)?;
            }
            Ok(())
        })
    }

    /// Where the files people sent in `session` are kept.
    pub fn files_sent_in(&self, session: &str) -> Result<Vec<PathBuf>> {
        let unified = serde_json::json!(crate::UNIFIED_THREAD_TRANSPORTS).to_string();
        self.read_transaction(|tx| {
            let mut sent = tx.conn().prepare(
                "WITH sent AS (
                   SELECT payload, json_extract(payload, '$.session') AS named,
                          coalesce(json_extract(payload, '$.params.transport'), transport) AS via,
                          json_extract(payload, '$.params.conversation_id') AS conv,
                          json_extract(payload, '$.params.thread_id') AS thread
                   FROM inbound_journal WHERE json_array_length(payload, '$.params.attachments') > 0)
                 SELECT DISTINCT json_extract(file.value, '$.path') AS path
                 FROM sent, json_each(payload, '$.params.attachments') file
                 WHERE path IS NOT NULL AND ?1 = coalesce(named, via || ':' || conv || CASE
                   WHEN thread IS NULL OR via IN (SELECT value FROM json_each(?2)) THEN ''
                   ELSE '#' || thread END)",
            )?;
            let paths = sent.query_map([session, &unified], |row| row.get::<_, String>(0))?;
            Ok(paths.map(|p| p.map(PathBuf::from)).collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Puts back a turn that stopped waiting before its end: for an interrupted send, or for a
    /// sign-in. Returns only this claim, without spending a failure attempt on shutdown. An
    /// attempt noted by [`Self::note_turn_step`] stays counted, so that the turn is known as one
    /// cut off ([`Self::cut_off_turns`]).
    pub fn defer_waiting_turn(&self, key: &str, attempt: u32) -> Result<()> {
        self.transaction(|tx| {
            if attempt == 0 || !owns_attempt(tx, key, attempt)? {
                return Err(ArcError::Invalid {
                    what: "deferred turn",
                    detail: "the waiting attempt no longer owns the turn".into(),
                });
            }
            let (stepped, spared): (Option<u32>, Option<u32>) = tx.conn().query_row(
                "SELECT json_extract(payload, '$.stepped'), json_extract(payload, '$.spared') \
                 FROM inbound_journal WHERE idempotency_key = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let spared = spared == Some(attempt);
            if spared {
                // The next start gets this one's number, so it mustn't find it spared.
                tx.conn().execute(
                    "UPDATE inbound_journal SET payload = json_set(json_remove(payload, '$.spared'), \
                     '$.stepped', nullif(json_extract(payload, '$.stepped') - 1, 0)) WHERE idempotency_key = ?1",
                    [key],
                )?;
            }
            let counted = attempt - u32::from(spared || stepped != Some(attempt));
            if counted < attempt {
                crate::runtime::unread_chat_notes(tx.conn(), key)?;
                // Nor may what it noted pass for a note of the start that gets its number.
                tx.conn().execute(
                    "UPDATE inbound_journal SET payload = json_replace(payload, '$.ran_on.attempt', \
                     min(json_extract(payload, '$.ran_on.attempt'), ?2)) WHERE idempotency_key = ?1",
                    params![key, counted],
                )?;
            }
            set_turn(tx, key, TurnStatus::Pending, counted, None, None)
        })
    }

    /// Records a failed attempt: back to `pending` under the bound, `abandoned` at it.
    pub fn fail_turn(
        &self,
        inbound_key: &str,
        error: &str,
        max_attempts: u32,
    ) -> Result<TurnStatus> {
        self.fail_attempt(inbound_key, error, max_attempts, TurnStatus::Abandoned)
    }

    /// [`Self::fail_turn`] when a clean start still answers for a turn out of attempts. That start
    /// can be refused, and then what the turn read is hidden with it, so until it ends the turn
    /// isn't over: it stays `running`, and `Abandoned` tells the caller to abandon it afterwards.
    pub fn fail_turn_before_clean_start(
        &self,
        inbound_key: &str,
        error: &str,
        max_attempts: u32,
    ) -> Result<TurnStatus> {
        self.fail_attempt(inbound_key, error, max_attempts, TurnStatus::Running)
    }

    /// `at_bound` is what the journal says of a turn out of attempts.
    fn fail_attempt(
        &self,
        inbound_key: &str,
        error: &str,
        max_attempts: u32,
        at_bound: TurnStatus,
    ) -> Result<TurnStatus> {
        self.transaction(|tx| {
            if refused_in(tx, inbound_key)? {
                return Ok(TurnStatus::Completed);
            }
            let turn = load_turn(tx, inbound_key)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: inbound_key.into(),
            })?;
            if finish_deferred_stop(tx, inbound_key, turn.attempts)? {
                return Ok(TurnStatus::Completed);
            }
            let (kept, next) = if turn.fruitless >= max_attempts {
                (at_bound, TurnStatus::Abandoned)
            } else {
                (TurnStatus::Pending, TurnStatus::Pending)
            };
            set_turn(tx, inbound_key, kept, turn.attempts, None, Some(error))?;
            Ok(next)
        })
    }

    /// Records why the attempt failed without moving the turn: a failure no retry fixes is
    /// settled by completing the turn, which keeps this error.
    pub fn note_turn_error(&self, inbound_key: &str, error: &str) -> Result<()> {
        self.transaction(|tx| {
            if refused_in(tx, inbound_key)? {
                return Ok(());
            }
            let turn = load_turn(tx, inbound_key)?.ok_or_else(|| ArcError::NotFound {
                kind: "turn_attempts".into(),
                id: inbound_key.into(),
            })?;
            set_turn(
                tx,
                inbound_key,
                turn.status,
                turn.attempts,
                None,
                Some(error),
            )
        })
    }

    /// Startup recovery: every `pending`/`running` turn is incomplete. Under the bound it is
    /// returned for replay (reset to `pending`); at the bound it is marked `abandoned`.
    pub fn recover_incomplete(&self, max_attempts: u32) -> Result<TurnRecovery> {
        self.recover_incomplete_where(max_attempts, |_| true)
    }

    /// Names the process running a turn, as `owner` in its inbound payload, so another process
    /// can tell a turn that was cut off from one still running.
    pub fn set_turn_owner(&self, inbound_key: &str, owner: &Value) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.owner', json(?1)) \
                 WHERE idempotency_key = ?2",
                params![owner.to_string(), inbound_key],
            )?;
            Ok(())
        })
    }

    /// Notes that a turn still runs, as `alive_ms` in its inbound payload, so a long one that a
    /// restart cuts off doesn't read as having stopped when it started.
    pub fn note_turn_alive(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.alive_ms', ?1) \
                 WHERE idempotency_key = ?2",
                params![to_i64(now_ms, "now_ms")?, inbound_key],
            )?;
            Ok(())
        })
    }

    /// Bind a direct peer send to the exact turn that asked for it before dispatch. The
    /// journal, not a tool result or a matching string of words, owns its eventual outcome.
    /// A send with files is noted as `peer_files`, on the messages the turn had read only: the
    /// turn's own words still go, and so do those of a message that ends up in its own turn.
    pub fn bind_peer_send(&self, turn: &str, key: &str, covered: &[String]) -> Result<()> {
        self.transaction(|tx| {
            let send = require_side_effect(tx, key)?;
            if send.action != "sense.outbound" || send.status != SideEffectStatus::Attempted {
                return Err(not_allowed(key, &send, "not a pending peer send"));
            }
            let changed = tx.conn().execute(
                "UPDATE inbound_journal SET payload = CASE WHEN ?3 THEN json_insert( \
                   json_insert(payload, '$.peer_sends', json('[]')), '$.peer_sends[#]', ?1) \
                   ELSE payload END \
                 WHERE idempotency_key = ?2 AND EXISTS (SELECT 1 FROM turn_attempts \
                    WHERE inbound_key = ?2 AND status = 'running')",
                params![key, turn, send.is_peer_send()],
            )?;
            if changed != 1 {
                return Err(not_allowed(
                    key,
                    &send,
                    "the sending turn is no longer running",
                ));
            }
            let (list, entry) = if send.is_peer_send() {
                ("peer_sends", serde_json::json!(key))
            } else {
                let sent = serde_json::json!({"key": key, "turn": turn});
                ("peer_files", sent)
            };
            let note = format!(
                "UPDATE inbound_journal SET payload = json_insert( \
                    json_insert(payload, '$.{list}', json('[]')), '$.{list}[#]', json(?1)) \
                 WHERE idempotency_key = ?2"
            );
            // Record membership, not a timestamp: several messages may share a clock
            // tick, and an unread message may have arrived before the tool ran.
            for member in covered {
                tx.conn()
                    .execute(&note, params![entry.to_string(), member])?;
            }
            Ok(())
        })
    }

    /// Notes before it goes that the send `key` to `chat` answers those of the messages `keys` that
    /// came in there, for what the other machines hear of them should their turn be refused after.
    pub fn note_answer(&self, keys: &[String], sense: &str, chat: &str, key: &str) -> Result<()> {
        self.transaction(|tx| {
            for message in keys {
                tx.conn().execute(
                    "UPDATE inbound_journal SET payload = json_insert( \
                       json_insert(payload, '$.tool_answers', json('[]')), '$.tool_answers[#]', ?1) \
                     WHERE idempotency_key = ?2 AND json_extract(payload, '$.sense_id') = ?3 \
                     AND json_extract(payload, '$.params.conversation_id') = ?4 \
                     AND NOT EXISTS (SELECT 1 FROM json_each(payload, '$.tool_answers') \
                                     WHERE value = ?1)",
                    params![key, message, sense, chat],
                )?;
            }
            Ok(())
        })
    }

    /// For a chat, only its own peer counts. A reminder supplies its delivery target. `failed`
    /// names sends known to have failed though this journal still has them as attempted.
    pub fn peer_submission(
        &self,
        turn: &str,
        target: Option<&str>,
        failed: &[String],
    ) -> Result<Option<SideEffectStatus>> {
        self.peer_send_status("$.peer_sends", turn, target, turn, failed)
    }

    /// What became of the files `turn` sent its peer after it read this message.
    pub fn peer_files(
        &self,
        inbound_key: &str,
        turn: &str,
        failed: &[String],
    ) -> Result<Option<SideEffectStatus>> {
        self.peer_send_status("$.peer_files", inbound_key, None, turn, failed)
    }

    /// The best outcome among the sends `list` names in this message's payload. One that says
    /// which turn sent it counts only for `turn`.
    fn peer_send_status(
        &self,
        list: &str,
        inbound_key: &str,
        target: Option<&str>,
        turn: &str,
        failed: &[String],
    ) -> Result<Option<SideEffectStatus>> {
        let failed = serde_json::to_string(failed)?;
        self.read_transaction(|tx| {
            let status: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT j.status FROM inbound_journal i, json_each(i.payload, ?4) s \
                 JOIN side_effect_journal j ON j.idempotency_key = CASE \
                    WHEN s.type <> 'object' THEN s.value \
                    WHEN json_extract(s.value, '$.turn') = ?3 \
                    THEN json_extract(s.value, '$.key') END \
                 JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
                 WHERE i.idempotency_key = ?1 AND j.action = 'sense.outbound' \
                 AND json_extract(p.payload, '$.transport') = 'a2a' \
                 AND json_extract(p.payload, '$.conversation_id') = COALESCE(?2, \
                    CASE WHEN json_extract(i.payload, '$.sense_id') = 'a2a' \
                    THEN json_extract(i.payload, '$.params.conversation_id') END) \
                 AND NOT (j.status = 'attempted' \
                    AND j.idempotency_key IN (SELECT value FROM json_each(?5))) \
                 ORDER BY j.status = 'receipt' DESC, j.status = 'attempted' DESC, \
                    j.status = 'unknown' DESC LIMIT 1",
                    params![inbound_key, target, turn, list, failed],
                    |row| row.get(0),
                )
                .optional()?;
            status
                .map(|s| SideEffectStatus::parse(&s, inbound_key))
                .transpose()
        })
    }

    /// Keeps `result`, of a call that ended while its step goes on, for the next attempt of turn
    /// `inbound_key` should `attempt` be cut off in that step. An attempt that was given up keeps
    /// nothing. They go once the step or a later start from the message is saved, or the turn
    /// completes. An abandoned turn can be taken up again, so it keeps them.
    pub fn keep_call_result(&self, inbound_key: &str, attempt: u32, result: &Value) -> Result<()> {
        self.transaction(|tx| {
            if !owns_attempt(tx, inbound_key, attempt)? {
                return Ok(());
            }
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) \
                 VALUES ('call_results:' || ?1, json_array(json(?2))) \
                 ON CONFLICT(key) DO UPDATE SET body = json_insert(body, '$[#]', json(?2))",
                params![inbound_key, serde_json::to_string(result)?],
            )?;
            Ok(())
        })
    }

    /// The results of [`Self::keep_call_result`] for the step turn `inbound_key` is in.
    pub fn kept_call_results(&self, inbound_key: &str) -> Result<Vec<Value>> {
        self.read_transaction(|tx| {
            let kept: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT body FROM runtime_blobs WHERE key = 'call_results:' || ?1",
                    [inbound_key],
                    |r| r.get(0),
                )
                .optional()?;
            // Unreadable, they cost what they said and not the turn: its calls then read as unknown.
            // That something was kept is still told, by one that is no result.
            let read = |kept: String| serde_json::from_str(&kept).unwrap_or(vec![Value::Null]);
            Ok(kept.map(read).unwrap_or_default())
        })
    }

    /// Notes that a turn's running attempt finished a step, as `stepped` in its inbound payload,
    /// and that it did so on `version` ([`Self::turn_ran_on`]). The step's results are saved, so
    /// those kept one by one go.
    pub fn note_turn_step(&self, inbound_key: &str, version: &str) -> Result<()> {
        self.transaction(|tx| {
            drop_call_results(tx, inbound_key)?;
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = \
                 json_set(json_remove(payload, '$.spared', '$.unstepped'), '$.stepped', t.attempts, \
                 '$.ran_on', json_object('version', ?2, 'attempt', t.attempts)) \
                 FROM turn_attempts t WHERE t.inbound_key = ?1 AND idempotency_key = ?1 \
                 AND (json_extract(payload, '$.stepped') IS NOT t.attempts \
                 OR json_extract(payload, '$.unstepped') IS NOT NULL \
                 OR json_extract(payload, '$.ran_on.version') IS NOT ?2 \
                 OR json_extract(payload, '$.ran_on.attempt') IS NOT t.attempts)",
                params![inbound_key, version],
            )?;
            Ok(())
        })
    }

    /// Notes that a turn's running attempt waits for something outside it, so that restarts
    /// meanwhile aren't attempts that failed. It counts as `stepped`, and leaves which version the
    /// turn ran on as it was: a wait is nothing the agent did on this one.
    pub fn note_turn_waits(&self, inbound_key: &str) -> Result<()> {
        let ran_on = ran_on_kept("t.attempts");
        self.transaction(|tx| {
            tx.conn().execute(
                &format!(
                    "UPDATE inbound_journal SET payload = \
                     json_set(json_remove(payload, '$.spared', '$.unstepped'), \
                     '$.stepped', t.attempts, {ran_on}) \
                     FROM turn_attempts t WHERE t.inbound_key = ?1 AND idempotency_key = ?1 \
                     AND (json_extract(payload, '$.stepped') IS NOT t.attempts \
                     OR json_extract(payload, '$.unstepped') IS NOT NULL)"
                ),
                params![inbound_key],
            )?;
            Ok(())
        })
    }

    /// Notes that a turn's attempt stood still until it was given up, as `stalls` in its inbound
    /// payload, and says how many of its attempts have. A step finished in between doesn't start
    /// the count over.
    pub fn note_turn_stall(&self, inbound_key: &str) -> Result<u32> {
        self.transaction(|tx| {
            Ok(tx.conn().query_row(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.stalls', \
                 coalesce(json_extract(payload, '$.stalls'), 0) + 1) WHERE idempotency_key = ?1 \
                 RETURNING json_extract(payload, '$.stalls')",
                [inbound_key],
                |r| r.get(0),
            )?)
        })
    }

    /// Notes that a release being installed is about to cut off the turns this machine runs. That
    /// says nothing against them, so their running attempt doesn't count towards `max_attempts`:
    /// several releases in a row would otherwise end a turn in the middle of one long step. Other
    /// starts still count, except on a build that is on trial ([`Self::with_trial`]).
    pub fn note_update_cuts_turns(&self) -> Result<()> {
        let here = self.machine();
        let ours =
            "t.status = 'running' AND (t.machine_id IS NULL OR ?1 IS NULL OR t.machine_id = ?1)";
        self.transaction(|tx| spare_attempts(tx, ours, here.as_deref()))
    }

    /// Notes that the running attempt of turn `inbound_key` runs on `version`, without counting a
    /// step: when it starts from its message, and once what it was told or asked for is saved. A
    /// call cut off after that ran on this version, and what was kept of an earlier step's calls
    /// is saved.
    pub fn note_turn_runs(&self, inbound_key: &str, version: &str) -> Result<()> {
        self.transaction(|tx| {
            drop_call_results(tx, inbound_key)?;
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, \
                 '$.ran_on', json_object('version', ?2, 'attempt', t.attempts)) \
                 FROM turn_attempts t WHERE t.inbound_key = ?1 AND idempotency_key = ?1 \
                 AND (json_extract(payload, '$.ran_on.version') IS NOT ?2 \
                 OR json_extract(payload, '$.ran_on.attempt') IS NOT t.attempts)",
                params![inbound_key, version],
            )?;
            Ok(())
        })
    }

    /// The version turn `inbound_key` last ran on, as far as its saved history shows
    /// ([`Self::note_turn_step`], [`Self::note_turn_runs`]). `None` when that isn't known, as when
    /// a version that doesn't note it finished a step since.
    pub fn turn_ran_on(&self, inbound_key: &str) -> Result<Option<String>> {
        self.read_transaction(|tx| {
            let version = tx
                .conn()
                .query_row(
                    "SELECT json_extract(payload, '$.ran_on.version') FROM inbound_journal \
                     WHERE idempotency_key = ?1 AND json_extract(payload, '$.ran_on.attempt') \
                     >= coalesce(json_extract(payload, '$.stepped'), 0)",
                    params![inbound_key],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?;
            Ok(version.flatten())
        })
    }

    /// Notes that the running attempt of turn `inbound_key` left between two steps, so that the
    /// next attempt knows nothing of it was cut off.
    pub fn note_let_go(&self, inbound_key: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_set(payload, '$.let_go', t.attempts) \
                 FROM turn_attempts t WHERE t.inbound_key = ?1 AND idempotency_key = ?1",
                params![inbound_key],
            )?;
            Ok(())
        })
    }

    /// Whether [`Self::note_let_go`] was the last word on turn `inbound_key`. It says so once: a
    /// later attempt may be cut off like any other.
    pub fn take_let_go(&self, inbound_key: &str) -> Result<bool> {
        self.transaction(|tx| {
            let taken = tx.conn().execute(
                "UPDATE inbound_journal SET payload = json_remove(payload, '$.let_go') \
                 WHERE idempotency_key = ?1 AND json_extract(payload, '$.let_go') IS NOT NULL",
                params![inbound_key],
            )?;
            Ok(taken > 0)
        })
    }

    /// The turns of `session` keyed `<session>:<when>` that were cut off and wait to run again,
    /// newest first, each with when it first came in.
    pub fn cut_off_turns(&self, session: &str) -> Result<Vec<(String, u64)>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.inbound_key, i.received_at_ms FROM turn_attempts t \
                 JOIN inbound_journal i ON i.idempotency_key = t.inbound_key \
                 WHERE t.status = 'pending' AND t.attempts > 0 AND t.last_error IS NULL \
                 AND json_extract(i.payload, '$.session') = ?1 \
                 AND substr(t.inbound_key, 1, length(?1) + 1) = ?1 || ':' \
                 ORDER BY i.seq DESC",
            )?;
            let rows = stmt.query_map(params![session], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)?.unsigned_abs()))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// [`Self::recover_incomplete`] over only the turns `claim` accepts, decided before any
    /// state changes. A turn it declines (one still live, or another sense's) is left exactly
    /// as it is, so the worker running it can still settle it.
    pub fn recover_incomplete_where(
        &self,
        max_attempts: u32,
        claim: impl Fn(&ReplayTurn) -> bool,
    ) -> Result<TurnRecovery> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.inbound_key, t.attempts, i.transport, i.payload, t.last_started_ms, \
                 t.last_error, t.machine_id \
                 FROM turn_attempts t JOIN inbound_journal i ON i.idempotency_key = t.inbound_key \
                 WHERE t.status IN ('pending','running') ORDER BY i.seq",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            let mut out = TurnRecovery::default();
            for (key, attempts, transport, payload, last_started_ms, last_error, machine_id) in rows
            {
                let attempts =
                    u32::try_from(from_i64(attempts, "turn_attempts", &key, "attempts")?).map_err(
                        |_| corrupt("turn_attempts", &key, "attempts out of range".into()),
                    )?;
                let payload = serde_json::from_str(&payload)
                    .map_err(|e| corrupt("inbound_journal", &key, e.to_string()))?;
                let turn = ReplayTurn {
                    inbound_key: key,
                    transport,
                    payload,
                    attempts,
                    last_started_ms: last_started_ms.and_then(|v| u64::try_from(v).ok()),
                    last_error,
                    machine_id,
                };
                if !claim(&turn) || finish_deferred_stop(tx, &turn.inbound_key, attempts)? {
                    continue;
                }
                if turn.fruitless() >= max_attempts {
                    set_turn(
                        tx,
                        &turn.inbound_key,
                        TurnStatus::Abandoned,
                        attempts,
                        None,
                        None,
                    )?;
                    out.abandoned.push(turn.inbound_key);
                } else {
                    set_turn(
                        tx,
                        &turn.inbound_key,
                        TurnStatus::Pending,
                        attempts,
                        None,
                        None,
                    )?;
                    out.replay.push(turn);
                }
            }
            // A version that doesn't know kept results leaves them behind when it completes the turn.
            tx.conn().execute(
                "DELETE FROM runtime_blobs WHERE key GLOB 'call_results:*' \
                 AND substr(key, length('call_results:') + 1) NOT IN \
                 (SELECT inbound_key FROM turn_attempts WHERE status != 'completed')",
                [],
            )?;
            Ok(out)
        })
    }

    /// Journals `attempted` and commits it durably *before* the external write.
    pub fn begin_side_effect(
        &self,
        a: &SideEffectAttempt<'_>,
        now_ms: u64,
    ) -> Result<AttemptOutcome> {
        let mut guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_receipt_reentry(&guard, a.idempotency_key)?;
        let outcome = self.transaction(|tx| begin_side_effect_in_tx(tx, a, now_ms))?;
        let number = match &outcome {
            AttemptOutcome::Started { attempt } => *attempt,
            AttemptOutcome::Existing(rec) => rec.attempts,
        };
        guard
            .attempts
            .insert(a.idempotency_key.into(), (a.digest.into(), number));
        Ok(outcome)
    }

    /// Atomically persists the write-once `side_effect_payloads` row (preserving any existing
    /// payload, classification, and approval identity) AND begins the `side_effect_journal`
    /// row inside ONE single SQLite `IMMEDIATE` transaction.
    ///
    /// - On a fresh key, both rows commit together or roll back together (never leaving an
    ///   orphan payload row without a journal row).
    /// - On an existing key whose write-once payload classification or approval identity
    ///   conflicts with `approval` (for example an existing `Approval` or `LegacyUnknown` row
    ///   when an incoming `NonApproval` delivery arrives, or an existing `NonApproval` row
    ///   when an incoming `Approval` delivery arrives), returns
    ///   [`SideEffectWithPayloadOutcome::PayloadConflict`] without creating or modifying any
    ///   `side_effect_journal` row.
    pub fn begin_side_effect_with_payload(
        &self,
        a: &SideEffectAttempt<'_>,
        payload: &Value,
        approval: Option<(&str, &str)>,
        now_ms: u64,
    ) -> Result<SideEffectWithPayloadOutcome> {
        validate_approval_identity(approval)?;
        let mut guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_receipt_reentry(&guard, a.idempotency_key)?;
        let outcome = self.transaction(|tx| {
            let existing_payload = load_side_effect_payload_with_approval(tx, a.idempotency_key)?;
            let existing_record = load_side_effect(tx, a.idempotency_key)?;
            match existing_payload {
                Some(stored) => {
                    if !payload_kind_matches(&stored.kind, approval) {
                        return Ok(SideEffectWithPayloadOutcome::PayloadConflict {
                            stored,
                            existing_record,
                        });
                    }
                    match existing_record {
                        Some(rec) if rec.digest != a.digest => Err(ArcError::DigestMismatch {
                            key: a.idempotency_key.into(),
                        }),
                        Some(rec) if can_reopen(tx, &rec)? => {
                            if stored.payload != *payload {
                                return Ok(SideEffectWithPayloadOutcome::PayloadConflict {
                                    stored,
                                    existing_record: Some(rec),
                                });
                            }
                            let AttemptOutcome::Started { attempt } =
                                begin_side_effect_in_tx(tx, a, now_ms)?
                            else {
                                return Err(ArcError::Invalid {
                                    what: "side-effect transition",
                                    detail: format!(
                                        "`{}` did not start from cleared state",
                                        a.idempotency_key
                                    ),
                                });
                            };
                            Ok(SideEffectWithPayloadOutcome::Started {
                                attempt,
                                payload_inserted: false,
                                stored,
                            })
                        }
                        Some(rec) => Ok(SideEffectWithPayloadOutcome::Existing {
                            record: rec,
                            stored: Some(stored),
                        }),
                        None => {
                            // Orphan payload row with no journal row yet: only insert an initial
                            // journal entry when the incoming payload matches the write-once row.
                            if stored.payload != *payload {
                                return Ok(SideEffectWithPayloadOutcome::PayloadConflict {
                                    stored,
                                    existing_record: None,
                                });
                            }
                            let AttemptOutcome::Started { attempt } =
                                begin_side_effect_in_tx(tx, a, now_ms)?
                            else {
                                return Err(ArcError::Invalid {
                                    what: "side-effect transition",
                                    detail: format!(
                                        "`{}` did not start from absent journal state",
                                        a.idempotency_key
                                    ),
                                });
                            };
                            Ok(SideEffectWithPayloadOutcome::Started {
                                attempt,
                                payload_inserted: false,
                                stored,
                            })
                        }
                    }
                }
                None => match existing_record {
                    Some(rec) if rec.digest != a.digest => Err(ArcError::DigestMismatch {
                        key: a.idempotency_key.into(),
                    }),
                    Some(rec) if can_reopen(tx, &rec)? => {
                        let inserted = insert_side_effect_payload_with_approval(
                            tx,
                            a.idempotency_key,
                            payload,
                            approval,
                        )?;
                        let stored = load_side_effect_payload_with_approval(tx, a.idempotency_key)?
                            .ok_or_else(|| ArcError::NotFound {
                                kind: "side_effect_payloads".into(),
                                id: a.idempotency_key.into(),
                            })?;
                        let AttemptOutcome::Started { attempt } =
                            begin_side_effect_in_tx(tx, a, now_ms)?
                        else {
                            return Err(ArcError::Invalid {
                                what: "side-effect transition",
                                detail: format!(
                                    "`{}` did not start from cleared state",
                                    a.idempotency_key
                                ),
                            });
                        };
                        Ok(SideEffectWithPayloadOutcome::Started {
                            attempt,
                            payload_inserted: inserted,
                            stored,
                        })
                    }
                    Some(rec) => Ok(SideEffectWithPayloadOutcome::Existing {
                        record: rec,
                        stored: None,
                    }),
                    None => {
                        let inserted = insert_side_effect_payload_with_approval(
                            tx,
                            a.idempotency_key,
                            payload,
                            approval,
                        )?;
                        let stored = load_side_effect_payload_with_approval(tx, a.idempotency_key)?
                            .ok_or_else(|| ArcError::NotFound {
                                kind: "side_effect_payloads".into(),
                                id: a.idempotency_key.into(),
                            })?;
                        let AttemptOutcome::Started { attempt } =
                            begin_side_effect_in_tx(tx, a, now_ms)?
                        else {
                            return Err(ArcError::Invalid {
                                what: "side-effect transition",
                                detail: format!(
                                    "`{}` did not start from fresh state",
                                    a.idempotency_key
                                ),
                            });
                        };
                        Ok(SideEffectWithPayloadOutcome::Started {
                            attempt,
                            payload_inserted: inserted,
                            stored,
                        })
                    }
                },
            }
        })?;
        let attempt = match &outcome {
            SideEffectWithPayloadOutcome::Started { attempt, .. } => Some(*attempt),
            SideEffectWithPayloadOutcome::Existing { record, .. } => Some(record.attempts),
            SideEffectWithPayloadOutcome::PayloadConflict { .. } => None,
        };
        if let Some(attempt) = attempt {
            guard
                .attempts
                .insert(a.idempotency_key.into(), (a.digest.into(), attempt));
        }
        Ok(outcome)
    }

    /// Reads both the `side_effect_journal` row and the `side_effect_payloads` row for `key`
    /// inside a single SQLite WAL read-snapshot transaction so callers never observe a torn
    /// pair across the two tables.
    pub fn get_side_effect_and_payload(
        &self,
        key: &str,
    ) -> Result<(Option<SideEffectRecord>, Option<StoredSideEffectPayload>)> {
        self.read_transaction(|tx| {
            let record = load_side_effect(tx, key)?;
            let payload = load_side_effect_payload_with_approval(tx, key)?;
            Ok((record, payload))
        })
    }

    /// The copy that sent this exact receipt for this session, without reading its payload.
    pub fn a2a_sent_elsewhere(&self, session: &str, id: &str) -> Result<Option<Value>> {
        let lower = format!("tool:send_message:{session}:");
        let upper = format!("tool:send_message:{session};");
        self.read_transaction(|tx| {
            let receipt: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT receipt FROM side_effect_journal
                 WHERE idempotency_key >= ?1 AND idempotency_key < ?2
                 AND action = ?3 AND status = 'receipt'
                 AND length(substr(idempotency_key, length(?1) + 1))
                     - length(replace(substr(idempotency_key, length(?1) + 1), ':', '')) = 1
                 AND json_extract(receipt, '$.sense') = 'a2a'
                 AND json_extract(receipt, '$.external_message_id') = ?4
                 ORDER BY idempotency_key LIMIT 1",
                    params![lower, upper, SENT_ELSEWHERE, id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(receipt.as_deref().map(serde_json::from_str).transpose()?)
        })
    }

    /// A replay can finish after another turn in the same chat. Only sends bound
    /// to the tool calls of this turn, or of another try at the message it answers, count.
    pub fn echoes_imessage(&self, turn: &str, chat: &str, text: &str) -> Result<bool> {
        let message = crate::owed::answers(turn);
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT json_extract(p.payload, '$.text'), json_extract(owner.body, '$')
                 FROM side_effect_journal j
                 JOIN side_effect_payloads p USING (idempotency_key)
                 JOIN runtime_blobs owner ON owner.key = 'send-turn:' || j.idempotency_key
                 WHERE (owner.body IN (json_quote(?1), json_quote(?3))
                        OR substr(json_extract(owner.body, '$'), 1, length(?4)) = ?4)
                   AND j.action = 'sense.outbound' AND j.status IN ('attempted', 'unknown', 'receipt')
                   AND json_extract(p.payload, '$.transport') = 'imessage'
                   AND json_extract(p.payload, '$.conversation_id') = ?2",
            )?;
            let replay = crate::owed::OWED_REPLAY_PREFIX;
            let mut rows = stmt.query(params![turn, chat, message, replay])?;
            while let Some(row) = rows.next()? {
                let owner: Option<String> = row.get(1)?;
                if owner.is_none_or(|owner| crate::owed::answers(&owner) != message) {
                    continue;
                }
                if row.get::<_, Option<String>>(0)?.is_some_and(|sent| sent.trim() == text.trim()) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// Whether another try at the message that `send` is about already got these words, with these
    /// files, to the chat. What this same turn sent doesn't count: it may mean to say it twice.
    pub fn sent_by_another_try(
        &self,
        send: &str,
        chat: &str,
        text: &str,
        attachments: &Value,
    ) -> Result<bool> {
        self.read_transaction(|tx| {
            let owner =
                "SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'send-turn:' || ?1";
            let turn: Option<String> = tx
                .conn()
                .query_row(owner, [send], |r| r.get(0))
                .optional()?;
            let Some(turn) = turn else {
                return Ok(false);
            };
            let mut stmt = tx.conn().prepare(
                "SELECT json_extract(owner.body, '$')
                 FROM side_effect_journal j
                 JOIN side_effect_payloads p USING (idempotency_key)
                 JOIN runtime_blobs owner ON owner.key = 'send-turn:' || j.idempotency_key
                 WHERE j.action = 'sense.outbound' AND j.status = 'receipt'
                   AND json_extract(p.payload, '$.transport') = 'imessage'
                   AND json_extract(p.payload, '$.conversation_id') = ?1
                   AND json_extract(p.payload, '$.text') = ?2
                   AND coalesce(json_extract(p.payload, '$.attachments'), '[]') = ?3",
            )?;
            let mut rows = stmt.query(params![chat, text, attachments.to_string()])?;
            while let Some(row) = rows.next()? {
                let other: String = row.get(0)?;
                if other != turn && crate::owed::answers(&other) == crate::owed::answers(&turn) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// A direct tool send also checks for late receipts. A handoff only needs to know
    /// about unsettled text. The history window cannot expire a live upload.
    pub fn imessage_repeat(
        &self,
        chat: &str,
        reply_to: Option<&str>,
        text: &str,
        attachments: &Value,
        sending: Option<&str>,
        since_ms: u64,
    ) -> Result<Option<SideEffectRecord>> {
        self.read_transaction(|tx| {
            let key: Option<String> = tx.conn().query_row(
                "SELECT j.idempotency_key FROM side_effect_journal j
                 JOIN side_effect_payloads p USING (idempotency_key)
                 WHERE j.action = 'sense.outbound'
                   AND j.idempotency_key IS NOT ?2 AND p.payload_kind = 'non_approval'
                   AND (j.status = 'attempted' OR j.attempted_at_ms >= ?1)
                   AND (j.status IN ('attempted', 'unknown') OR
                       (?2 IS NOT NULL AND j.status = 'receipt' AND EXISTS
                         (SELECT 1 FROM runtime_blobs WHERE key = 'send-check:' || j.idempotency_key)))
                   AND json_extract(p.payload, '$.transport') = 'imessage'
                   AND json_extract(p.payload, '$.conversation_id') = ?3
                   AND json_extract(p.payload, '$.kind') = 'message'
                   AND json_extract(p.payload, '$.composed_ui') IS NULL
                   AND json_extract(p.payload, '$.in_reply_to') IS ?4
                   AND json_extract(p.payload, '$.text') = ?5
                   AND coalesce(json_extract(p.payload, '$.attachments'), '[]') = ?6
                 ORDER BY j.attempted_at_ms DESC LIMIT 1",
                params![to_i64(since_ms, "since_ms")?, sending, chat, reply_to, text, attachments.to_string()],
                |r| r.get(0),
            ).optional()?;
            key.map(|key| require_side_effect(tx, &key)).transpose()
        })
    }

    /// Old readers see an unresolved, non-replayable send, never a cleared key that a
    /// takeover could send a second way. Only this attempt's explicit refusal can arm it.
    pub fn wait_for_peer(
        &self,
        wait: &PeerWait,
        notice: &crate::ScheduledTask,
        now: u64,
    ) -> Result<()> {
        let _receipts = self.receipt_mutation(&wait.key)?;
        self.transaction(|tx| {
            let rec = require_side_effect(tx, &wait.key)?;
            if !rec.is_peer_send()
                || rec.status != SideEffectStatus::Attempted
                || rec.attempts != wait.attempt
                || rec.digest != wait.digest
                || remembered(tx)? != wait.machine
            {
                return Err(not_allowed(
                    &wait.key,
                    &rec,
                    "peer refusal is not for this attempt",
                ));
            }
            // A downgraded daemon understands a scheduled one-shot even though its
            // connected sweep may quarantine the send and never look at peer waits.
            reserve_peer_notice(tx, wait, notice)?;
            tx.put_record(PEER_WAITS, &wait.digest, &serde_json::to_value(wait)?)?;
            flight(tx, now, "side_effect.peer_busy", &rec)
        })
    }

    pub fn peer_wait(&self, digest: &str) -> Result<Option<PeerWait>> {
        self.get_record(PEER_WAITS, digest)?
            .map(|record| serde_json::from_value(record.body).map_err(Into::into))
            .transpose()
    }

    pub fn peer_waits(&self) -> Result<Vec<PeerWait>> {
        self.list(PEER_WAITS)?
            .into_iter()
            .map(|r| serde_json::from_value(r.body).map_err(Into::into))
            .collect()
    }

    /// A different reader may have retired the attempt, not the grant. A matching
    /// grant then owns only the notice; it never authorizes another write.
    pub fn interrupted_peer_waits(&self) -> Result<Vec<PeerWait>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT w.body FROM arc_records w JOIN side_effect_journal j \
                 ON j.idempotency_key = json_extract(w.body, '$.key') \
                 WHERE w.kind = ?1 AND j.digest = w.id AND j.status IN ('unknown', 'cleared')",
            )?;
            stmt.query_map([PEER_WAITS], |row| row.get::<_, String>(0))?
                .map(|row| Ok(serde_json::from_str(&row?)?))
                .collect()
        })
    }

    /// Consume the refusal and advance the attempt *before* writing. A crash from here
    /// until another refusal or a receipt is ambiguous, not permission to retry. The booked
    /// notice says so from here on: `if_cut_off` becomes its prompt.
    pub fn claim_peer_retry(
        &self,
        wait: &PeerWait,
        payload: &StoredSideEffectPayload,
        if_cut_off: &str,
        clock: &dyn ouro_core::Clock,
    ) -> Result<bool> {
        let mut receipts = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&receipts, &wait.key)? {
            return Ok(false);
        }
        let claimed = self.transaction(|tx| {
            let Some(proof) = tx.get_record(PEER_WAITS, &wait.digest)? else {
                return Ok(false);
            };
            let rec = require_side_effect(tx, &wait.key)?;
            // Acquiring the SQLite writer can itself outlast the retry window.
            let now = clock.now_ms();
            let notice = tx.get_record(
                crate::KIND_SCHEDULED_TASKS,
                &PeerWait::notice_id(&wait.digest),
            )?;
            if now < wait.due_ms
                || now >= wait.until_ms
                || (notice.as_ref()).is_some_and(|r| !pending_peer_notice(r, &wait.digest))
                || self.flag(crate::pause::PAUSED)?
                || flag_in(tx, "paused:a2a")?
                || remembered(tx)? != wait.machine
                || proof.body != serde_json::to_value(wait)?
                || !rec.is_peer_send()
                || rec.status != SideEffectStatus::Attempted
                || rec.attempts != wait.attempt
                || rec.digest != wait.digest
                || load_side_effect_payload_with_approval(tx, &wait.key)?.as_ref() != Some(payload)
            {
                return Ok(false);
            }
            tx.delete_record(PEER_WAITS, &wait.digest, proof.generation)?;
            if let Some(notice) = notice {
                set_notice_prompt(tx, notice, if_cut_off)?;
            }
            tx.conn().execute(
                "UPDATE side_effect_journal SET attempts = attempts + 1, attempted_at_ms = ?1, \
                 generation = generation + 1 WHERE idempotency_key = ?2",
                params![to_i64(now, "now_ms")?, wait.key],
            )?;
            flight(
                tx,
                now,
                "side_effect.attempted",
                &require_side_effect(tx, &wait.key)?,
            )?;
            Ok(true)
        })?;
        if claimed {
            receipts.attempts.insert(
                wait.key.clone(),
                (wait.digest.clone(), wait.attempt.saturating_add(1)),
            );
        }
        Ok(claimed)
    }

    /// Fence the key and wake the agent atomically. `cleared` would let older copies
    /// start a different send, even after expiry, so retain their no-resend fence.
    pub fn stop_peer_send(
        &self,
        rec: &SideEffectRecord,
        notice: &crate::ScheduledTask,
        now: u64,
    ) -> Result<bool> {
        let receipts = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&receipts, &rec.idempotency_key)? {
            return Ok(false);
        }
        self.transaction(|tx| {
            let key = &rec.idempotency_key;
            if !rec.is_peer_send()
                || rec.receipt.is_some()
                || notice.id != PeerWait::notice_id(&rec.digest)
                || require_side_effect(tx, key)? != *rec
            {
                return Ok(false);
            }
            let interrupted = matches!(
                rec.status,
                SideEffectStatus::Unknown | SideEffectStatus::Cleared
            );
            let mut uncertain = true;
            let event = if let Some(proof) = tx.get_record(PEER_WAITS, &rec.digest)? {
                let wait: PeerWait = serde_json::from_value(proof.body)?;
                if wait.key != *key
                    || wait.attempt != rec.attempts
                    || wait.digest != rec.digest
                    || (!interrupted && now < wait.until_ms)
                    || wait.machine != remembered(tx)?
                {
                    return Ok(false);
                }
                tx.delete_record(PEER_WAITS, &rec.digest, proof.generation)?;
                if interrupted {
                    "side_effect.peer_wait_interrupted"
                } else {
                    uncertain = wait.may_have_arrived;
                    if !uncertain {
                        set_flag(tx, &format!("refused:{key}"), true, now)?;
                    }
                    "side_effect.peer_expired"
                }
            } else if interrupted {
                return Ok(false);
            } else {
                "side_effect.unknown"
            };
            if !interrupted {
                set_side_effect(tx, key, SideEffectStatus::Unknown, None, now)?;
                if uncertain {
                    // Lists it in its chat, where a receipt the sense kept is looked up.
                    note_send_check(tx, key, INTERRUPTED_PEER, false)?;
                }
            }
            let kind = crate::KIND_SCHEDULED_TASKS;
            match tx.get_record(kind, &notice.id)? {
                Some(record) if pending_peer_notice(&record, &rec.digest) => {
                    let mut body = serde_json::to_value(notice)?;
                    if event == "side_effect.unknown" {
                        // The refusal, spent on the attempt that was cut off, named the session
                        // it came from. The words saved with it still do.
                        body["prompt"] = record.body["prompt"].clone();
                    }
                    tx.cas_update(kind, &notice.id, record.generation, &body)?;
                }
                Some(_) => {}
                None => {
                    tx.put_record(kind, &notice.id, &serde_json::to_value(notice)?)?;
                }
            }
            flight(tx, now, event, rec)?;
            Ok(true)
        })
    }

    /// Records that the first attempt at `key` certainly never left. It says nothing of a later
    /// attempt.
    pub fn mark_unsent(&self, key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("unsent:{key}"), true, now_ms)
    }

    /// Records that the turn `inbound_key` answered its chat with `send_message`, which leaves no
    /// answer of its own in the journal.
    pub fn mark_wrote(&self, inbound_key: &str, now_ms: u64) -> Result<()> {
        self.set_flag(&format!("wrote:{inbound_key}"), true, now_ms)
    }

    /// Re-attempts a record left `attempted` using the identical key. Only targets that
    /// deduplicate on the key qualify.
    pub fn retry_with_same_key(&self, key: &str, now_ms: u64) -> Result<u32> {
        self.retry_attempt(key, now_ms, None)
    }

    /// Refuse a queued recovery if another writer has advanced the send since planning.
    pub fn retry_planned_attempt(&self, key: &str, expected: u32, now_ms: u64) -> Result<u32> {
        self.retry_attempt(key, now_ms, Some(expected))
    }

    fn retry_attempt(&self, key: &str, now_ms: u64, expected: Option<u32>) -> Result<u32> {
        let mut guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&guard, key)? {
            return Err(ArcError::Invalid {
                what: "send retry",
                detail: "delivery already returned a receipt; retry saving it, not sending".into(),
            });
        }
        let (attempt, digest) = self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if expected.is_some_and(|n| n != rec.attempts) {
                return Err(not_allowed(key, &rec, "the planned send attempt changed"));
            }
            if rec.status != SideEffectStatus::Attempted || !rec.supports_idempotency {
                return Err(not_allowed(
                    key,
                    &rec,
                    "same-key retry needs an `attempted` record on an idempotent target",
                ));
            }
            let attempt = rec.attempts + 1;
            tx.conn().execute(
                "UPDATE side_effect_journal SET attempts = ?1, attempted_at_ms = ?2, \
                 generation = generation + 1 WHERE idempotency_key = ?3",
                params![attempt, to_i64(now_ms, "now_ms")?, key],
            )?;
            let rec = require_side_effect(tx, key)?;
            flight(tx, now_ms, "side_effect.attempted", &rec)?;
            Ok((attempt, rec.digest))
        })?;
        guard.attempts.insert(key.into(), (digest, attempt));
        Ok(attempt)
    }

    /// Quarantines an `attempted` side-effect record as `unknown` (for example when crash
    /// recovery detects a digest mismatch between `side_effect_journal` and its stored
    /// payload) so subsequent restarts never schedule a same-key retry for it.
    pub fn quarantine_side_effect(&self, key: &str, now_ms: u64) -> Result<()> {
        self.quarantine_attempt(key, None, now_ms, None).map(|_| ())
    }

    /// Keep the reason beside the attempt, never in `receipt`: even a partial
    /// success there would count as proof of the whole send throughout the host.
    pub fn unconfirmed_send(
        &self,
        key: &str,
        detail: &str,
        partial: bool,
        now_ms: u64,
    ) -> Result<()> {
        self.quarantine_attempt(key, None, now_ms, Some((detail, partial)))
            .map(|_| ())
    }

    /// The waiter may have read an earlier attempt on another connection. Only
    /// expire that attempt; a newer one must get its own chance to settle.
    pub fn expire_attempt(&self, key: &str, attempt: u32, now_ms: u64) -> Result<bool> {
        self.quarantine_attempt(key, Some(attempt), now_ms, None)
    }

    /// Park only the attempt recovery inspected, and leave its warning in the same commit.
    pub fn expire_imessage(
        &self,
        key: &str,
        attempt: u32,
        detail: Option<(&str, bool)>,
        now_ms: u64,
    ) -> Result<bool> {
        self.quarantine_attempt(
            key,
            Some(attempt),
            now_ms,
            Some(detail.unwrap_or((INTERRUPTED_IMESSAGE, false))),
        )
    }

    fn quarantine_attempt(
        &self,
        key: &str,
        attempt: Option<u32>,
        now_ms: u64,
        detail: Option<(&str, bool)>,
    ) -> Result<bool> {
        let _guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&_guard, key)? {
            return Ok(false);
        }
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if attempt
                .is_some_and(|n| n != rec.attempts || rec.status != SideEffectStatus::Attempted)
            {
                return Ok(false);
            }
            match rec.status {
                SideEffectStatus::Unknown => {}
                SideEffectStatus::Attempted => {
                    set_side_effect(tx, key, SideEffectStatus::Unknown, None, now_ms)?;
                    flight(
                        tx,
                        now_ms,
                        "side_effect.unknown",
                        &require_side_effect(tx, key)?,
                    )?;
                }
                _ => {
                    return Err(not_allowed(
                        key,
                        &rec,
                        "only `attempted` records can be quarantined",
                    ));
                }
            }
            if let Some((detail, partial)) = detail {
                note_send_check(tx, key, detail, partial)?;
            }
            Ok(true)
        })
    }

    /// A refusal before dispatch proves nothing about an earlier or concurrent send.
    /// Before an attempt, log the failure without claiming the key: a waiting relay still needs it.
    pub fn record_failed_send(
        &self,
        key: &str,
        attempt: Option<u32>,
        reason: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let _guard = self.receipt_mutation(key)?;
        self.transaction(|tx| {
            let row = load_side_effect(tx, key)?;
            match (&row, attempt) {
                (None, None) => {}
                (Some(rec), Some(1))
                    if rec.action == "sense.outbound"
                        && rec.status == SideEffectStatus::Attempted
                        && rec.attempts == 1 =>
                {
                    set_refused(tx, key, now_ms)?;
                }
                _ => return Ok(false),
            }
            tx.append_flight_event(
                &day_from_ms(now_ms),
                &json!({
                    "event": "side_effect.failed",
                    "idempotency_key": key,
                    "action": "sense.outbound",
                    "digest": row.as_ref().map(|r| &r.digest),
                    "attempts": attempt.unwrap_or_default(),
                    "reason": reason,
                    "at_ms": now_ms,
                }),
            )?;
            Ok(true)
        })
    }

    /// For the copy answering a fresh send request. A cleared attempt alone could be
    /// an old unknown that aged out. Check its refusal in the same snapshot.
    pub fn send_never_left(&self, key: &str) -> Result<bool> {
        let guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&guard, key)? {
            return Ok(false);
        }
        self.read_transaction(|tx| {
            let Some(row) = load_side_effect(tx, key)? else {
                return Ok(true);
            };
            Ok(row.action == "sense.outbound"
                && row.status == SideEffectStatus::Cleared
                && row.attempts == 1
                && row.receipt.is_none()
                && flag_in(tx, &format!("refused:{key}"))?)
        })
    }

    /// The target, which knows this key, says no attempt at it ever happened or will. Finish
    /// the reply's turn in the same transaction so recovery cannot replay it after a crash.
    pub fn record_refusal(&self, key: &str, turn_key: Option<&str>, now_ms: u64) -> Result<()> {
        self.store_refusal(key, turn_key, None, now_ms)
    }

    /// Whether `key` was refused in a way that rules out another attempt under it.
    pub fn refused_for_good(&self, key: &str) -> Result<bool> {
        self.read_transaction(|tx| terminal_refusal(tx, key))
    }

    /// A recovery refusal, like a recovery receipt, can only settle its own attempt.
    pub fn record_attempt_refusal(&self, key: &str, attempt: u32, now_ms: u64) -> Result<()> {
        self.store_refusal(key, None, Some(attempt), now_ms)
    }

    fn store_refusal(
        &self,
        key: &str,
        turn_key: Option<&str>,
        attempt: Option<u32>,
        now_ms: u64,
    ) -> Result<()> {
        let _guard = self.receipt_mutation(key)?;
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if rec.status != SideEffectStatus::Attempted {
                return Err(not_allowed(key, &rec, "only an attempt can be refused"));
            }
            if let Some(expected) = attempt {
                if rec.attempts != expected {
                    return Err(not_allowed(key, &rec, "another attempt owns the send"));
                }
                note_send_check(tx, key, "iMessage refused the send.", false)?;
            }
            set_refused(tx, key, now_ms)?;
            let mark = |name: String| -> Result<()> {
                tx.conn().execute(
                    "INSERT OR REPLACE INTO control_flags (name, value, changed_at_ms) VALUES (?1, 1, ?2)",
                    params![name, to_i64(now_ms, "now_ms")?],
                )?;
                Ok(())
            };
            if let Some(inbound) = turn_key
                && let Some(turn) = load_turn(tx, inbound)?
            {
                // Recovery may have exhausted the turn before retrying its send.
                if turn.status == TurnStatus::Abandoned || turn.last_error.is_some() {
                    mark(crate::owed::settled_flag(inbound))?;
                }
                if matches!(turn.status, TurnStatus::Running | TurnStatus::Pending) {
                    set_turn(tx, inbound, TurnStatus::Completed, turn.attempts, None, None)?;
                }
            }
            flight(tx, now_ms, "side_effect.cleared", &rec)
        })
    }

    /// A send already reported as unconfirmed turns out to have reached nobody. The same key never
    /// sends it later: the agent decides whether to say it again.
    pub fn refuse_unconfirmed(&self, key: &str, now_ms: u64) -> Result<()> {
        let _guard = self.receipt_mutation(key)?;
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if rec.status != SideEffectStatus::Unknown {
                return Err(not_allowed(
                    key,
                    &rec,
                    "only an unconfirmed send can be refused late",
                ));
            }
            set_refused(tx, key, now_ms)?;
            flight(tx, now_ms, "side_effect.cleared", &rec)
        })
    }

    /// The target says this attempt at `key` never happened, so the next one may go ahead.
    pub fn clear_side_effect(&self, key: &str, now_ms: u64) -> Result<()> {
        let guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&guard, key)? {
            return Err(ArcError::Invalid {
                what: "send clearance",
                detail: "delivery returned a receipt that still needs saving".into(),
            });
        }
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if !matches!(
                rec.status,
                SideEffectStatus::Attempted | SideEffectStatus::Unknown
            ) {
                return Err(not_allowed(
                    key,
                    &rec,
                    "only an open attempt can be cleared",
                ));
            }
            set_side_effect(tx, key, SideEffectStatus::Cleared, None, now_ms)?;
            flight(tx, now_ms, "side_effect.cleared", &rec)
        })
    }

    /// The same for the attempt `attempt` alone. False if that one is over already: a newer one
    /// must get its own chance to settle.
    pub fn clear_attempt(&self, key: &str, attempt: u32, now_ms: u64) -> Result<bool> {
        let _guard = self.receipt_mutation(key)?;
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if rec.attempts != attempt || rec.status != SideEffectStatus::Attempted {
                return Ok(false);
            }
            set_side_effect(tx, key, SideEffectStatus::Cleared, None, now_ms)?;
            flight(tx, now_ms, "side_effect.cleared", &rec)?;
            Ok(true)
        })
    }

    /// Takes back an attempt at `key` that was journaled and then never made, as if it had not
    /// begun, so the same send can be tried afresh.
    pub fn withdraw_side_effect(&self, key: &str, now_ms: u64) -> Result<()> {
        self.withdraw(key, 1, now_ms)
    }

    /// The same for a send every attempt at which is known to have sent nothing: all trace of it
    /// goes, however many there were, so it doesn't read as an answer.
    pub fn withdraw_unsent(&self, key: &str, now_ms: u64) -> Result<()> {
        self.withdraw(key, u32::MAX, now_ms)
    }

    fn withdraw(&self, key: &str, forgets_up_to: u32, now_ms: u64) -> Result<()> {
        let _guard = self.receipt_mutation(key)?;
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if rec.status != SideEffectStatus::Attempted {
                return Err(not_allowed(
                    key,
                    &rec,
                    "only an open attempt can be withdrawn",
                ));
            }
            if rec.attempts > forgets_up_to {
                set_side_effect(tx, key, SideEffectStatus::Cleared, None, now_ms)?;
            } else {
                for table in ["side_effect_journal", "side_effect_payloads"] {
                    tx.conn().execute(
                        &format!("DELETE FROM {table} WHERE idempotency_key = ?1"),
                        params![key],
                    )?;
                }
            }
            flight(tx, now_ms, "side_effect.withdrawn", &rec)
        })
    }

    /// Journals the receipt after the write. Idempotent once a receipt exists.
    pub fn record_receipt(&self, key: &str, receipt: &Value, now_ms: u64) -> Result<()> {
        self.store_receipt(key, receipt, now_ms, None)
    }

    /// A recovery response must not reverse an unknown result already given to a
    /// resumed caller, or settle the next attempt after this one timed out.
    pub fn record_attempt_receipt(
        &self,
        key: &str,
        attempt: u32,
        receipt: &Value,
        now_ms: u64,
    ) -> Result<()> {
        self.store_receipt(key, receipt, now_ms, Some(attempt))
    }

    pub(crate) fn commit_receipt(
        &self,
        key: &str,
        receipt: &Value,
        now_ms: u64,
        attempt: Option<u32>,
        binding: Option<(&str, u32)>,
    ) -> Result<()> {
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if binding
                .is_some_and(|(digest, attempt)| rec.digest != digest || rec.attempts != attempt)
            {
                return Err(not_allowed(
                    key,
                    &rec,
                    "the receipt belongs to a different attempt",
                ));
            }
            if rec.status == SideEffectStatus::Receipt {
                return Ok(());
            }
            if let Some(expected) = attempt
                && (rec.attempts != expected || rec.status != SideEffectStatus::Attempted)
            {
                return Err(not_allowed(
                    key,
                    &rec,
                    "the send is settled or another attempt owns it",
                ));
            }
            match rec.status {
                SideEffectStatus::Receipt => Ok(()),
                SideEffectStatus::Attempted | SideEffectStatus::Unknown => {
                    set_side_effect(tx, key, SideEffectStatus::Receipt, Some(receipt), now_ms)?;
                    if rec.is_peer_send()
                        && let Some(mut check) = tx.get_record(
                            crate::KIND_SCHEDULED_TASKS,
                            &PeerWait::notice_id(&rec.digest),
                        )?
                        && pending_peer_notice(&check, &rec.digest)
                    {
                        check.body["enabled"] = json!(false);
                        check.body["status"] = json!("cancelled");
                        check.body["next_run_ms"] = Value::Null;
                        check.body["prompt"] = json!("Peer delivery confirmed.");
                        tx.cas_update(
                            crate::KIND_SCHEDULED_TASKS,
                            &check.id,
                            check.generation,
                            &check.body,
                        )?;
                    }
                    flight(
                        tx,
                        now_ms,
                        "side_effect.receipt",
                        &require_side_effect(tx, key)?,
                    )
                }
                SideEffectStatus::Cleared => Err(not_allowed(
                    key,
                    &rec,
                    "re-attempt before recording a receipt",
                )),
            }
        })
    }

    /// Crash recovery over every `attempted` record that lacks a receipt. Never retries by
    /// itself: it returns what is safe, and parks the rest as `unknown`.
    pub fn recover_side_effects(&self, now_ms: u64) -> Result<Vec<SideEffectRecovery>> {
        self.recover_side_effects_where(now_ms, |_| true)
    }

    /// A reconnect must not take a send away from a live caller, even if the
    /// sense cannot deduplicate it and recovery would immediately park it.
    pub fn recover_side_effects_where(
        &self,
        now_ms: u64,
        claim: impl Fn(&str) -> bool,
    ) -> Result<Vec<SideEffectRecovery>> {
        let _guard = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.transaction(|tx| {
            let keys: Vec<String> = {
                let mut stmt = tx.conn().prepare(
                    "SELECT idempotency_key FROM side_effect_journal WHERE status = 'attempted' \
                     ORDER BY attempted_at_ms, idempotency_key",
                )?;
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let mut out = Vec::new();
            for key in keys.into_iter().filter(|key| claim(key)) {
                if self.has_saved_receipt_in(&_guard, &key)? {
                    continue;
                }
                let rec = require_side_effect(tx, &key)?;
                let decision = if rec.supports_idempotency {
                    RecoveryDecision::RetrySameKey
                } else if rec.can_reconcile {
                    RecoveryDecision::NeedsReconcile
                } else {
                    set_side_effect(tx, &key, SideEffectStatus::Unknown, None, now_ms)?;
                    // Any sense can be the first to reconnect. This row won't be
                    // offered to iMessage again once it leaves `attempted`.
                    if rec.action == "sense.outbound"
                        && tx.conn().query_row(
                            "SELECT EXISTS(SELECT 1 FROM side_effect_payloads
                             WHERE idempotency_key = ?1 AND payload_kind = 'non_approval'
                               AND json_valid(payload) AND json_extract(payload, '$.transport') = 'imessage'
                               AND json_extract(payload, '$.kind') = 'message'
                               AND json_extract(payload, '$.idempotency_key') = ?1)",
                            [&key],
                            |row| row.get::<_, bool>(0),
                        )?
                    {
                        note_send_check(tx, &key, INTERRUPTED_IMESSAGE, false)?;
                    }
                    flight(
                        tx,
                        now_ms,
                        "side_effect.unknown",
                        &require_side_effect(tx, &key)?,
                    )?;
                    RecoveryDecision::Unknown
                };
                out.push(SideEffectRecovery {
                    idempotency_key: key,
                    action: rec.action,
                    digest: rec.digest,
                    decision,
                });
            }
            Ok(out)
        })
    }

    /// Applies the outcome of checking the target for the effect.
    pub fn reconcile(
        &self,
        key: &str,
        result: ReconcileResult,
        now_ms: u64,
    ) -> Result<SideEffectStatus> {
        self.transaction(|tx| {
            let rec = require_side_effect(tx, key)?;
            if rec.status != SideEffectStatus::Attempted || !rec.can_reconcile {
                return Err(not_allowed(
                    key,
                    &rec,
                    "reconcile needs an `attempted` record with a read path",
                ));
            }
            let (status, name, receipt) = match &result {
                ReconcileResult::Found(r) => {
                    (SideEffectStatus::Receipt, "side_effect.receipt", Some(r))
                }
                ReconcileResult::NotFound => {
                    (SideEffectStatus::Cleared, "side_effect.cleared", None)
                }
                ReconcileResult::Inconclusive => {
                    (SideEffectStatus::Unknown, "side_effect.unknown", None)
                }
            };
            set_side_effect(tx, key, status, receipt, now_ms)?;
            flight(tx, now_ms, name, &require_side_effect(tx, key)?)?;
            Ok(status)
        })
    }

    /// Older builds cleared a send once it had been `unknown` for a day. A cleared send is one
    /// that reached nobody and may be made again, so each one they left, known by the event they
    /// logged as they cleared it, is `unknown` again. It counts from the attempt, so it isn't
    /// reported as new. Returns how many.
    pub fn restore_given_up(&self) -> Result<usize> {
        self.transaction(|tx| {
            Ok(tx.conn().execute(
                "UPDATE side_effect_journal AS j SET status = 'unknown', \
                 resolved_at_ms = attempted_at_ms, generation = generation + 1 \
                 WHERE status = 'cleared' \
                 AND NOT EXISTS (SELECT 1 FROM control_flags f \
                     WHERE f.name = 'refused:' || j.idempotency_key AND f.value = 1) \
                 AND EXISTS (SELECT 1 FROM flight_events e \
                     WHERE e.day = strftime('%Y-%m-%d', j.resolved_at_ms / 1000, 'unixepoch') \
                     AND json_extract(e.body, '$.event') = 'side_effect.given_up' \
                     AND json_extract(e.body, '$.idempotency_key') = j.idempotency_key \
                     AND json_extract(e.body, '$.at_ms') = j.resolved_at_ms)",
                [],
            )?)
        })
    }

    /// Whether the message sent under `key`, now `unknown`, is known not to have arrived whole.
    pub fn arrived_in_part(&self, key: &str) -> Result<bool> {
        let sql = "SELECT body FROM runtime_blobs WHERE key = 'send-check:' || ?1";
        let note = self.find_payload(sql, &[key])?;
        Ok(note.is_some_and(|note| matches!(note["partial"].as_u64(), Some(1))))
    }

    pub fn get_side_effect(&self, key: &str) -> Result<Option<SideEffectRecord>> {
        self.read_transaction(|tx| load_side_effect(tx, key))
    }

    /// A rest is a local decision. It has no outstanding delivery for recovery to retry.
    pub fn record_rest(&self, inbound: &str, choice: &Value, now_ms: u64) -> Result<()> {
        self.record_local("rest", &format!("rest:{inbound}"), choice, now_ms)
    }

    /// A stranger's message no turn answered, in the timeline as a rest under `stranger:<under>`.
    /// It answers nothing the chat still owes. The first note under a name stands, so a phone call
    /// whose every sentence is held under the call is noted once.
    pub fn hold_stranger(
        &self,
        inbound: &str,
        under: &str,
        note: &Value,
        now_ms: u64,
    ) -> Result<()> {
        self.mark_unanswered(inbound, now_ms)?;
        let key = format!("stranger:{under}");
        if self.get_side_effect(&key)?.is_some() {
            return Ok(());
        }
        self.record_local("rest", &key, note, now_ms)
    }

    /// How many times the number `from` has rung, answered or not. Calls the agent placed to it
    /// aren't among them.
    pub fn rings_from(&self, from: &str) -> Result<u64> {
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT count(DISTINCT json_extract(payload, '$.params.conversation_id'))
                 FROM inbound_journal
                 WHERE transport = 'voice_pstn'
                   AND json_extract(payload, '$.params.sender_external_id') = ?1
                   AND json_extract(payload, '$.params.transport_meta.direction') = 'inbound'",
                [from],
                |r| r.get(0),
            )?)
        })
    }

    /// The newest call the agent made to the number `to` in the `within_ms` before the call `ring`
    /// from it came in, or before `now_ms` when nothing of that call is journaled yet. One that
    /// never rang is cleared from the journal, so it isn't one.
    pub fn call_before(
        &self,
        to: &str,
        ring: &str,
        now_ms: u64,
        within_ms: u64,
    ) -> Result<Option<CallMade>> {
        self.read_transaction(|tx| {
            Ok(tx
                .conn()
                .query_row(
                    "WITH rang(at_ms) AS (SELECT coalesce(
                       (SELECT received_at_ms FROM inbound_journal
                        WHERE transport = 'voice_pstn'
                          AND json_extract(payload, '$.params.conversation_id') = ?2
                        ORDER BY seq LIMIT 1), ?3))
                     SELECT coalesce(json_extract(p.payload, '$.purpose'), ''),
                       json_extract(j.receipt, '$.outcome'),
                       (SELECT json_extract(i.payload, '$.params.conversation_id')
                        FROM inbound_journal i
                        WHERE i.transport = 'voice_pstn' AND i.received_at_ms >= j.attempted_at_ms
                          AND json_extract(i.payload, '$.params.sender_external_id') = ?1
                          AND json_extract(i.payload, '$.params.transport_meta.direction')
                            = 'outbound'
                        ORDER BY i.seq LIMIT 1),
                       j.attempted_at_ms
                     FROM rang CROSS JOIN side_effect_journal j
                     LEFT JOIN side_effect_payloads p USING (idempotency_key)
                     WHERE j.action = 'voice_call' AND j.status <> 'cleared'
                       AND j.attempted_at_ms BETWEEN rang.at_ms - ?4 AND rang.at_ms
                       AND coalesce(json_extract(p.payload, '$.to'),
                         json_extract(j.receipt, '$.to')) = ?1
                     ORDER BY j.attempted_at_ms DESC LIMIT 1",
                    params![
                        to,
                        ring,
                        to_i64(now_ms, "now_ms")?,
                        to_i64(within_ms, "within_ms")?
                    ],
                    |r| {
                        Ok(CallMade {
                            purpose: r.get(0)?,
                            outcome: r.get(1)?,
                            session: r.get(2)?,
                            at_ms: r.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Guidance one of the agent's sessions left for another, listed in the other's timeline
    /// under `id`. Its words travel by the session's history, not from here.
    pub fn record_steer(&self, id: &str, session: &str, text: &str, now_ms: u64) -> Result<()> {
        let note = serde_json::json!({"session": session, "text": text});
        self.record_local("steer", id, &note, now_ms)
    }

    pub fn refused_steer_read(&self, id: &str) -> Result<Option<bool>> {
        self.read_transaction(|tx| {
            Ok(tx
                .conn()
                .query_row(
                    "SELECT value FROM control_flags WHERE name = 'steer-read:' || ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    /// The receipt of a message another of the agent's machines sent for this one, kept under the
    /// key it would have had here.
    pub fn record_sent_elsewhere(&self, key: &str, receipt: &Value, now_ms: u64) -> Result<()> {
        self.record_local(SENT_ELSEWHERE, key, receipt, now_ms)
    }

    fn record_local(&self, action: &str, key: &str, receipt: &Value, now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            let attempt = SideEffectAttempt {
                idempotency_key: key,
                action,
                digest: &crate::util::sha256_hex(&serde_json::to_vec(receipt)?),
                supports_idempotency: true,
                can_reconcile: false,
            };
            if let AttemptOutcome::Started { .. } = begin_side_effect_in_tx(tx, &attempt, now_ms)? {
                set_side_effect(tx, key, SideEffectStatus::Receipt, Some(receipt), now_ms)?;
                flight(
                    tx,
                    now_ms,
                    "side_effect.receipt",
                    &require_side_effect(tx, key)?,
                )?;
            }
            Ok(())
        })
    }

    pub fn list_side_effects(
        &self,
        status: Option<SideEffectStatus>,
    ) -> Result<Vec<SideEffectRecord>> {
        self.read_transaction(|tx| {
            let keys: Vec<String> = {
                let mut stmt = tx.conn().prepare(
                    "SELECT idempotency_key FROM side_effect_journal \
                     WHERE (?1 IS NULL OR status = ?1) ORDER BY attempted_at_ms, idempotency_key",
                )?;
                stmt.query_map(params![status.map(SideEffectStatus::as_str)], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
            };
            keys.iter().map(|k| require_side_effect(tx, k)).collect()
        })
    }
}

fn begin_side_effect_in_tx(
    tx: &Tx<'_>,
    a: &SideEffectAttempt<'_>,
    now_ms: u64,
) -> Result<AttemptOutcome> {
    match load_side_effect(tx, a.idempotency_key)? {
        None => {
            tx.conn().execute(
                "INSERT INTO side_effect_journal (idempotency_key, action, digest, \
                 supports_idempotency, can_reconcile, status, attempts, attempted_at_ms, generation) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'attempted', 1, ?6, 1)",
                params![
                    a.idempotency_key,
                    a.action,
                    a.digest,
                    a.supports_idempotency,
                    a.can_reconcile,
                    to_i64(now_ms, "now_ms")?
                ],
            )?;
            let rec = require_side_effect(tx, a.idempotency_key)?;
            flight(tx, now_ms, "side_effect.attempted", &rec)?;
            Ok(AttemptOutcome::Started { attempt: 1 })
        }
        Some(rec) if rec.digest != a.digest => Err(ArcError::DigestMismatch {
            key: a.idempotency_key.into(),
        }),
        Some(rec) if can_reopen(tx, &rec)? => {
            let attempt = rec.attempts + 1;
            tx.conn().execute(
                "UPDATE side_effect_journal SET status = 'attempted', attempts = ?1, \
                 attempted_at_ms = ?2, resolved_at_ms = NULL, generation = generation + 1 \
                 WHERE idempotency_key = ?3",
                params![attempt, to_i64(now_ms, "now_ms")?, a.idempotency_key],
            )?;
            let rec = require_side_effect(tx, a.idempotency_key)?;
            flight(tx, now_ms, "side_effect.attempted", &rec)?;
            Ok(AttemptOutcome::Started { attempt })
        }
        Some(rec) => Ok(AttemptOutcome::Existing(rec)),
    }
}

fn detach_stopped_answer(tx: &Tx<'_>, answer: &str) -> Result<()> {
    for member in ArcStore::joined_to_in(tx, answer)? {
        tx.conn().execute(
            "DELETE FROM control_flags WHERE name = ?1",
            [joined_flag(answer, &member)],
        )?;
    }
    Ok(())
}

fn deferred_stop_flag(key: &str, attempt: u32) -> String {
    format!("approval-finish:{attempt}:{key}")
}

fn owns_attempt(tx: &Tx<'_>, key: &str, attempt: u32) -> Result<bool> {
    Ok(load_turn(tx, key)?
        .is_some_and(|t| t.status == TurnStatus::Running && t.attempts == attempt))
}

fn unclaimed_member(tx: &Tx<'_>, member: &str) -> Result<bool> {
    Ok(load_turn(tx, member)?.is_some_and(|t| t.status == TurnStatus::Pending && t.attempts == 0))
}

fn finish_deferred_stop(tx: &Tx<'_>, key: &str, attempt: u32) -> Result<bool> {
    let hold = deferred_stop_flag(key, attempt);
    if !flag_in(tx, &hold)? {
        return Ok(false);
    }
    // An approval answer has started. Only covered, never-started messages
    // have attempt zero; they must not acquire the decision's stop marker.
    if attempt != 0 {
        let marker = format!("decisions:refusal_stop:{key}");
        insert_side_effect_payload_with_approval(tx, &marker, &json!({}), None)?;
        detach_stopped_answer(tx, key)?;
    }
    set_turn(tx, key, TurnStatus::Completed, attempt, None, None)?;
    tx.conn()
        .execute("DELETE FROM control_flags WHERE name = ?1", [hold])?;
    Ok(true)
}

/// A chat, as `<transport>:<conversation id>`, by one name on every machine: only an iMessage DM has
/// two spellings. Other transports and groups must match exactly.
pub fn chat_id(id: &str) -> std::borrow::Cow<'_, str> {
    match id.strip_prefix("imessage:any;-;") {
        Some(to) => format!("imessage:iMessage;-;{to}").into(),
        None => id.into(),
    }
}

/// The flag of a chat in which another machine's model refused a turn, as of the last time.
fn peer_refused_chat(chat: &str) -> String {
    format!("peer-refused-chat:{}", chat_id(chat))
}

/// The flag of a message another machine's model refused a turn on, by what its sense calls it.
fn peer_refused_message(chat: &str, id: &str) -> String {
    format!("peer-refused-message:{}\n{id}", chat_id(chat))
}

fn refused_in(tx: &Tx<'_>, key: &str) -> Result<bool> {
    Ok(tx.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM turn_attempts t JOIN control_flags f \
         ON f.name = 'turn-refused:' || t.inbound_key AND f.value = 1 \
         WHERE t.inbound_key = ?1 AND t.status = 'completed')",
        [key],
        |r| r.get(0),
    )?)
}

/// Takes the last attempt of the turns the SQL condition `which` picks, with `arg` as its `?1`,
/// out of their counted starts. `stepped` holds that in the inbound payload, which every build
/// reads, and `spared` names the attempt, so doing it twice changes nothing. `unstepped` keeps
/// whether the turn had yet to finish a step. An attempt that finished one doesn't count anyway.
fn spare_attempts(tx: &Tx<'_>, which: &str, arg: Option<&str>) -> Result<()> {
    let ran_on = ran_on_kept("coalesce(json_extract(payload, '$.stepped'), 0) + 1");
    tx.conn().execute(
        &format!(
            "UPDATE inbound_journal SET payload = json_set(payload, '$.spared', t.attempts, \
             '$.stepped', coalesce(json_extract(payload, '$.stepped'), 0) + 1, \
             '$.unstepped', coalesce(json_extract(payload, '$.unstepped'), \
                 coalesce(json_extract(payload, '$.stepped'), 0) = 0), {ran_on}) \
             FROM turn_attempts t WHERE t.inbound_key = idempotency_key AND {which} \
             AND json_extract(payload, '$.spared') IS NOT t.attempts \
             AND json_extract(payload, '$.stepped') IS NOT t.attempts"
        ),
        [arg],
    )?;
    Ok(())
}

/// The `json_set` pair that goes with moving `stepped` to the SQL value `stepped` for anything but
/// a finished step. [`ArcStore::turn_ran_on`] goes by `ran_on` only while `stepped` isn't past it,
/// so this moves a note that still holds along, and keeps one that doesn't from holding again.
pub(crate) fn ran_on_kept(stepped: &str) -> String {
    format!(
        "'$.ran_on.attempt', iif(json_extract(payload, '$.ran_on.attempt') \
         >= coalesce(json_extract(payload, '$.stepped'), 0), \
         max(json_extract(payload, '$.ran_on.attempt'), {stepped}), -1)"
    )
}

fn load_turn(tx: &Tx<'_>, key: &str) -> Result<Option<TurnAttempt>> {
    let raw = tx
        .conn()
        .query_row(
            &format!(
                "SELECT t.attempts, t.status, t.last_error, \
                 max(0, t.attempts - coalesce(json_extract(payload, '$.stepped'), 0)), {HAS_STEPPED} \
                 FROM turn_attempts t JOIN inbound_journal i ON i.idempotency_key = t.inbound_key \
                 WHERE t.inbound_key = ?1"
            ),
            params![key],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, u32>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?;
    raw.map(|(attempts, status, last_error, fruitless, has_stepped)| {
        Ok(TurnAttempt {
            inbound_key: key.to_string(),
            status: TurnStatus::parse(&status, key)?,
            attempts: u32::try_from(from_i64(attempts, "turn_attempts", key, "attempts")?)
                .map_err(|_| corrupt("turn_attempts", key, "attempts out of range".into()))?,
            fruitless,
            has_stepped,
            last_error,
        })
    })
    .transpose()
}

/// Keep the original (message, time) pairs readable by older daemons. Append the matching
/// attribution in the same order, even when a reader taking in a batch is itself taken in.
struct Waited {
    messages: Vec<(String, u64)>,
    context: Vec<Value>,
}

impl Waited {
    fn extend(&mut self, other: Self) {
        self.messages.extend(other.messages);
        self.context.extend(other.context);
    }
}

fn waited(tx: &Tx<'_>, key: &str) -> Result<Waited> {
    let (list, sources): (String, String) = tx.conn().query_row(
        "SELECT COALESCE(json_extract(payload, '$.waited'), \
         json_array(json_array(json_extract(payload, '$.message'), received_at_ms))), \
         COALESCE(json_extract(payload, '$.waited_context'), json_array(json_object(\
         'trust_source', json_extract(payload, '$.trust_source'), \
         'claimed_name', json_extract(payload, '$.claimed_name'), \
         'caller_why', json_extract(payload, '$.caller_why')))) \
         FROM inbound_journal WHERE idempotency_key = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let messages: Vec<(String, u64)> = serde_json::from_str(&list)?;
    let mut context: Vec<Value> = serde_json::from_str(&sources)?;
    // An older daemon could have appended more messages without recording a source.
    context.resize_with(messages.len(), || json!({}));
    Ok(Waited { messages, context })
}

/// Drops what [`ArcStore::keep_call_result`] kept for turn `key`.
fn drop_call_results(tx: &Tx<'_>, key: &str) -> Result<()> {
    tx.conn().execute(
        "DELETE FROM runtime_blobs WHERE key = 'call_results:' || ?1",
        [key],
    )?;
    Ok(())
}

/// `last_error` says why the latest attempt failed, so starting an attempt (`started_ms`) clears
/// it and an `error` replaces it; any other move keeps it.
fn set_turn(
    tx: &Tx<'_>,
    key: &str,
    status: TurnStatus,
    attempts: u32,
    started_ms: Option<u64>,
    error: Option<&str>,
) -> Result<()> {
    tx.conn().execute(
        "UPDATE turn_attempts SET status = ?1, attempts = ?2, \
         last_started_ms = COALESCE(?3, last_started_ms), \
         last_error = CASE WHEN ?3 IS NULL THEN COALESCE(?4, last_error) END, \
         machine_id = CASE WHEN ?3 IS NULL THEN machine_id ELSE ?6 END, \
         generation = generation + 1 WHERE inbound_key = ?5",
        params![
            status.as_str(),
            attempts,
            started_ms.map(|v| to_i64(v, "now_ms")).transpose()?,
            error,
            key,
            remembered(tx)?
        ],
    )?;
    if status == TurnStatus::Completed {
        drop_call_results(tx, key)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_group_read_sees_only_committed_members_while_settlement_sees_its_own_writes() {
        let dir = tempfile::tempdir().unwrap();
        let writer = ArcStore::open_bundle(dir.path()).unwrap();
        let reader = ArcStore::open_bundle(dir.path()).unwrap();
        // A second BEGIN IMMEDIATE must fail immediately rather than wait on this test.
        reader
            .lock_conn()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        writer.join_turn("turn", "live", 1).unwrap();
        writer
            .transaction(|tx| {
                set_flag(tx, &waited_flag("turn", "waiting"), true, 2)?;
                assert_eq!(ArcStore::joined_to_in(tx, "turn")?, ["live", "waiting"]);
                assert_eq!(reader.joined_to("turn")?, ["live"]);
                Ok(())
            })
            .unwrap();
        assert_eq!(reader.joined_to("turn").unwrap(), ["live", "waiting"]);
    }

    #[test]
    fn cleanup_preserves_an_older_restart_group_but_not_ordinary_joins() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["reader", "member", "ordinary"] {
            let mut payload = json!({"session": "test", "message": "same words"});
            if key == "reader" {
                payload["waited"] = json!([["same words", 1], ["same words", 1]]);
            }
            store
                .record_inbound(
                    &InboundEvent {
                        transport: "mcp",
                        idempotency_key: key,
                        payload: &payload,
                    },
                    1,
                )
                .unwrap();
        }
        store.complete_turn("member").unwrap();
        // The on-disk shape before restart groups got their own identity.
        store.join_turn("reader", "member", 1).unwrap();
        store.join_turn("ordinary", "member-extra", 1).unwrap();
        assert_eq!(store.forget_answers(2).unwrap(), 1);
        assert_eq!(store.forget_answers(3).unwrap(), 0);
        assert_eq!(store.joined_turn("member-extra").unwrap(), None);
        assert_eq!(store.joined_to("reader").unwrap(), ["member"]);
        store.begin_turn("reader", 1, 4).unwrap();
        store
            .refuse_turn("reader", "safety", None, &[], &Default::default(), 5)
            .unwrap();
        assert!(store.turn_refused("member").unwrap());
        assert!(!store.turn_refused("ordinary").unwrap());
        assert_eq!(
            store
                .take_refusal_receipts("test", Some("member"), 6)
                .unwrap(),
            1
        );
        assert_eq!(store.take_refusal_receipts("test", None, 7).unwrap(), 0);
    }

    #[test]
    fn a_late_stop_cannot_defer_or_finish_the_next_approval_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let old = ArcStore::open_bundle(dir.path()).unwrap();
        let next = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["answer", "member"] {
            old.record_inbound(
                &InboundEvent {
                    transport: "chat",
                    idempotency_key: key,
                    payload: &json!({}),
                },
                1,
            )
            .unwrap();
        }
        old.begin_turn("answer", 3, 2).unwrap();
        let recover = || {
            next.recover_incomplete_where(3, |t| t.inbound_key == "answer")
                .unwrap()
        };
        assert_eq!(recover().replay.len(), 1);
        let written = ["member".to_string()];
        // Recovery invalidates the old owner even before the attempt count advances.
        assert_eq!(
            old.stop_refused_answer("answer", 1, &written).unwrap(),
            ApprovalStop::Superseded
        );
        assert_eq!(
            next.begin_turn("answer", 3, 3).unwrap(),
            TurnStart::Started { attempt: 2 }
        );
        assert_eq!(
            old.defer_refused_answer("answer", 1, &written, 4).unwrap(),
            ApprovalStop::Superseded
        );
        assert_eq!(
            next.begin_turn("member", 3, 5).unwrap(),
            TurnStart::Started { attempt: 1 }
        );
        assert_eq!(
            next.stop_refused_answer("answer", 2, &[]).unwrap(),
            ApprovalStop::Recorded
        );
        // This time the stop was valid but its owner lost the race to complete it.
        assert_eq!(recover().replay.len(), 1);
        assert_eq!(
            next.begin_turn("answer", 3, 6).unwrap(),
            TurnStart::Started { attempt: 3 }
        );
        assert!(!old.complete_stopped_answer("answer", 2).unwrap());
        let winner = next.turn_attempt("answer").unwrap().unwrap();
        assert_eq!((winner.status, winner.attempts), (TurnStatus::Running, 3));
        assert!(next.complete_stopped_answer("answer", 3).unwrap());
    }

    #[test]
    fn deferred_approval_settlement_fences_only_the_attempts_it_owns() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["decision", "covered", "claimed", "later"] {
            store
                .record_inbound(
                    &InboundEvent {
                        transport: "chat",
                        idempotency_key: key,
                        payload: &json!({}),
                    },
                    1,
                )
                .unwrap();
        }
        for key in ["decision", "claimed"] {
            store.begin_turn(key, 3, 2).unwrap();
        }
        let confirmed = ["covered".into(), "claimed".into()];
        store
            .defer_refused_answer("decision", 1, &confirmed, 3)
            .unwrap();
        store
            .defer_refused_answer("decision", 1, &["later".into()], 4)
            .unwrap();
        let start = |key| store.begin_turn(key, 3, 5).unwrap();
        assert_eq!(start("covered"), TurnStart::AlreadyCompleted);
        assert_eq!(start("claimed"), TurnStart::AlreadyRunning);
        assert_eq!(start("later"), TurnStart::Started { attempt: 1 });
        assert_eq!(
            store.fail_turn("decision", "interrupted", 1).unwrap(),
            TurnStatus::Completed
        );
        assert!(
            store
                .side_effect_payload("decisions:refusal_stop:decision")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .side_effect_payload("decisions:refusal_stop:covered")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn other_copies_hear_that_an_unsent_answer_left_every_message_of_its_turn_unanswered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["one", "two", "three", "handed"] {
            let meta = if key == "handed" {
                json!({"relay": {}})
            } else {
                json!({})
            };
            let event = InboundEvent {
                transport: "teams",
                idempotency_key: key,
                payload: &json!({"params": {"conversation_id": "a:chat", "transport_meta": meta}}),
            };
            store.record_inbound(&event, 1).unwrap();
            store.begin_turn(key, 3, 2).unwrap();
        }
        store.join_turn("one", "two", 3).unwrap();
        store.join_turn("one", "handed", 3).unwrap();
        let went_out = |key: &str| {
            let turns = store.recent_turns(0, 10).unwrap();
            turns.into_iter().find(|t| t.key == key).unwrap().went_out
        };
        assert_eq!(went_out("two"), None);
        let answer = SideEffectAttempt {
            idempotency_key: "out:one:1",
            action: "send_message",
            digest: "digest",
            supports_idempotency: false,
            can_reconcile: false,
        };
        store.begin_side_effect(&answer, 4).unwrap();
        store.mark_unsent("out:one:1", 5).unwrap();
        assert_eq!(
            (went_out("one"), went_out("two")),
            (Some(false), Some(false))
        );
        store.record_receipt("out:one:1", &json!({}), 6).unwrap();
        assert_eq!((went_out("one"), went_out("two")), (Some(true), Some(true)));
        assert_eq!(went_out("three"), None);
        assert_eq!(went_out("handed"), None, "the answer may have left it out");
    }

    #[test]
    fn other_copies_hear_that_a_later_turn_answered_a_message_that_had_failed() {
        // Whether another machine gave the later answer, whether the failed one may have arrived,
        // whether the later turn was shown the message, and what the other copies hear.
        for (elsewhere, sent, shown, state, went_out) in [
            (false, false, true, "done", None),
            (false, true, true, "done", Some(true)),
            (true, false, true, "open", None),
            (false, false, false, "open", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            for key in ["one", "two"] {
                let text = json!([{"kind": "text", "text": "Hello"}]);
                let event = InboundEvent {
                    transport: "teams",
                    idempotency_key: key,
                    payload: &json!({"params": {"conversation_id": "a:chat", "content_blocks": text}}),
                };
                store.record_inbound(&event, 1).unwrap();
            }
            store.begin_turn("one", 1, 2).unwrap();
            if sent {
                let answer = SideEffectAttempt {
                    idempotency_key: "out:one:1",
                    action: "send_message",
                    digest: "digest",
                    supports_idempotency: false,
                    can_reconcile: false,
                };
                store.begin_side_effect(&answer, 3).unwrap();
            }
            if !shown {
                store.note_unshown("two", &[], true, 0, 3).unwrap();
            }
            store.fail_turn("one", "the provider is down", 1).unwrap();
            store.begin_turn("two", 1, 5).unwrap();
            if elsewhere {
                store.settle_elsewhere(&["two".into()], 6).unwrap();
            }
            store.complete_turn("two").unwrap();
            let turns = store.recent_turns(0, 10).unwrap();
            let one = turns.into_iter().find(|t| t.key == "one").unwrap();
            assert_eq!((one.state.as_str(), one.went_out), (state, went_out));
        }
    }

    #[test]
    fn a_stopped_approval_answer_does_not_tell_other_copies_an_earlier_message_is_done() {
        // Whether the failed message's own answer may have arrived, so that it isn't owed here yet.
        for sent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            for key in ["one", "two"] {
                let text = json!([{"kind": "text", "text": "Hello"}]);
                let event = InboundEvent {
                    transport: "teams",
                    idempotency_key: key,
                    payload: &json!({"params": {"conversation_id": "a:chat", "content_blocks": text}}),
                };
                store.record_inbound(&event, 1).unwrap();
            }
            store.begin_turn("one", 1, 2).unwrap();
            if sent {
                let answer = SideEffectAttempt {
                    idempotency_key: "out:one:1",
                    action: "send_message",
                    digest: "digest",
                    supports_idempotency: false,
                    can_reconcile: false,
                };
                store.begin_side_effect(&answer, 3).unwrap();
            }
            store.fail_turn("one", "the provider is down", 1).unwrap();
            store.begin_turn("two", 1, 5).unwrap();
            store.stop_refused_answer("two", 1, &[]).unwrap();
            store.complete_turn("two").unwrap();
            assert_eq!(store.owed_inbound(0).unwrap().is_empty(), sent);
            let turns = store.recent_turns(0, 10).unwrap();
            let one = turns.iter().find(|t| t.key == "one").unwrap();
            assert_eq!(one.state, "open");
        }
    }

    #[test]
    fn other_copies_hear_which_machine_gave_each_answer() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let come = |key: &str, sense: &str| {
            let text = json!([{"kind": "text", "text": "Hello"}]);
            let params = json!({"conversation_id": "a:chat", "content_blocks": text});
            let event = InboundEvent {
                transport: sense,
                idempotency_key: key,
                payload: &json!({"sense_id": sense, "params": params}),
            };
            store.record_inbound(&event, 1).unwrap();
        };
        let heard = |key: &str| {
            let turns = store.recent_turns(0, 10).unwrap();
            let turn = turns.into_iter().find(|t| t.key == key).unwrap();
            (turn.state, turn.machine, turn.elsewhere)
        };
        let done_by = |machine: &str| ("done".to_string(), Some(machine.to_string()), false);
        store.set_machine("old").unwrap();
        for (one, sense) in [("teams-1", "teams"), ("text-1", "imessage")] {
            come(one, sense);
            store.begin_turn(one, 1, 2).unwrap();
            let sent = SideEffectAttempt {
                idempotency_key: &format!("out:{one}:1"),
                action: "send_message",
                digest: "digest",
                supports_idempotency: false,
                can_reconcile: false,
            };
            store.begin_side_effect(&sent, 3).unwrap();
            store
                .quarantine_side_effect(&format!("out:{one}:1"), 3)
                .unwrap();
            store.complete_turn(one).unwrap();
        }
        come("failed", "teams");
        store.begin_turn("failed", 1, 4).unwrap();
        store.fail_turn("failed", "down", 1).unwrap();
        // The database is copied to another machine, which hears the next messages.
        store.set_machine("new").unwrap();
        assert_eq!(heard("teams-1"), done_by("old"));
        assert_eq!(heard("text-1"), done_by("old"));
        for (two, sense) in [("teams-2", "teams"), ("text-2", "imessage")] {
            come(two, sense);
            store.begin_turn(two, 1, 5).unwrap();
            store.complete_turn(two).unwrap();
        }
        assert_eq!(heard("failed"), done_by("new"));
        assert_eq!(heard("text-1"), done_by("new"), "it was shown that one too");
        assert_eq!(heard("teams-1"), done_by("old"), "it never saw that one");
        // One that another machine answered.
        come("teams-3", "teams");
        store.settle_elsewhere(&["teams-3".into()], 6).unwrap();
        store.complete_turn("teams-3").unwrap();
        let (state, _, elsewhere) = heard("teams-3");
        assert_eq!((state.as_str(), elsewhere), ("done", true));
    }

    #[test]
    fn other_copies_hear_that_a_later_turn_answered_what_a_side_turn_handed_back() {
        // The later turn's key, its chat, when the handed back message's own turn starts, whether
        // the later answer never left, and what the other copies hear.
        for (later, chat, starts, unsent, state) in [
            ("owed:build:back:three", "a:chat", 2, false, "done"),
            ("four", "a:chat", 2, false, "done"),
            ("four", "a:other", 2, false, "open"),
            ("four", "a:chat", 9, false, "open"),
            ("four", "a:chat", 2, true, "open"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let come = |key: &str, chat: &str| {
                let text = json!([{"kind": "text", "text": "Hello"}]);
                let payload = json!({"params": {"conversation_id": chat, "content_blocks": text}});
                let event = InboundEvent {
                    transport: "teams",
                    idempotency_key: key,
                    payload: &payload,
                };
                store.record_inbound(&event, 1).unwrap();
            };
            come("back:two", "a:chat");
            if crate::owed::answers(later) != later {
                come(crate::owed::answers(later), chat);
            }
            come(later, chat);
            store.begin_turn("back:two", 1, starts).unwrap();
            store
                .fail_turn("back:two", "the provider is down", 1)
                .unwrap();
            let heard = || {
                let turns = store.recent_turns(0, 10).unwrap();
                turns
                    .into_iter()
                    .find(|t| t.key == "back:two")
                    .unwrap()
                    .state
            };
            assert_eq!(heard(), "open");
            store.begin_turn(later, 1, 5).unwrap();
            assert_eq!(heard(), "open", "{later} is still running");
            if unsent {
                let answer = SideEffectAttempt {
                    idempotency_key: "out:four:1",
                    action: "send_message",
                    digest: "digest",
                    supports_idempotency: false,
                    can_reconcile: false,
                };
                store.begin_side_effect(&answer, 6).unwrap();
                store.mark_unsent("out:four:1", 6).unwrap();
            }
            store.complete_turn(later).unwrap();
            assert_eq!(heard(), state, "{later} in {chat}, {starts}, {unsent}");
        }
    }

    /// Records a message `id` of the chat `a:chat`, as a sense host does, and gives its key.
    fn chat_message(store: &ArcStore, sense: &str, id: &str) -> String {
        let key = format!("{sense}:{sense}:{id}");
        let payload = json!({"sense_id": sense, "params": {
            "transport": sense, "idempotency_key": id, "conversation_id": "a:chat",
            "content_blocks": [{"kind": "text", "text": "Hello"}],
        }});
        let event = InboundEvent {
            transport: sense,
            idempotency_key: &key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        key
    }

    fn told_of(store: &ArcStore, key: &str) -> (String, Option<bool>) {
        let turns = store.recent_turns(0, 20).unwrap();
        let turn = turns.into_iter().find(|t| t.key == key).unwrap();
        (turn.state, turn.went_out)
    }

    fn answer_arrives(store: &ArcStore, turn: &str) {
        let key = format!("out:{turn}:1");
        let answer = SideEffectAttempt {
            idempotency_key: &key,
            action: "send_message",
            digest: "digest",
            supports_idempotency: false,
            can_reconcile: false,
        };
        store.begin_side_effect(&answer, 6).unwrap();
        store.record_receipt(&key, &json!({}), 7).unwrap();
    }

    #[test]
    fn other_copies_hear_that_nobody_was_told_of_a_refusal_until_its_word_is_out() {
        // How the next turn's key ends, whether it writes, and what the other copies then hear.
        for (next, writes, told) in [
            ("#refused", true, Some(true)),
            ("#alone", true, Some(true)),
            ("#alone", false, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let one = chat_message(&store, "teams", "one");
            store.begin_turn(&one, 3, 2).unwrap();
            let next = chat_message(&store, "teams", &format!("one{next}"));
            store
                .refuse_turn(&one, "safety", None, &[], &Default::default(), 3)
                .unwrap();
            let heard = || {
                let (state, went_out) = told_of(&store, &one);
                assert_eq!(state, "done", "it is not tried again here");
                went_out
            };
            assert_eq!(heard(), Some(false), "{next} waits");
            store.begin_turn(&next, 3, 4).unwrap();
            assert_eq!(heard(), Some(false), "{next} runs");
            if writes {
                answer_arrives(&store, &next);
            }
            store.complete_turn(&next).unwrap();
            assert_eq!(heard(), told, "{next} is over");
        }
    }

    /// Notes that `message` is answered with a tool as `key`, which goes out.
    fn answers_with_tool(store: &ArcStore, message: &str, key: &str) {
        let noted = [message.to_string()];
        store.note_answer(&noted, "teams", "a:chat", key).unwrap();
        let sent = SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "digest",
            supports_idempotency: false,
            can_reconcile: false,
        };
        store.begin_side_effect(&sent, 3).unwrap();
    }

    #[test]
    fn other_copies_hear_that_a_question_answered_before_its_refusal_has_its_answer() {
        const SENT: &str = "tool:send_message:1";
        type Ends = fn(&ArcStore);
        // What became of the answer, and what the other copies hear while nobody was told of the
        // refusal.
        let arrives: Ends = |store| {
            store.record_receipt(SENT, &json!({}), 4).unwrap();
        };
        let in_doubt: Ends = |store| {
            store.quarantine_side_effect(SENT, 4).unwrap();
        };
        let on_its_way: Ends = |_| {};
        let never_left: Ends = |store| {
            store.mark_unsent(SENT, 4).unwrap();
        };
        let turned_away: Ends = |store| {
            let refused = store.record_failed_send(SENT, Some(1), "no such chat", 4);
            assert!(refused.unwrap());
        };
        for (ends, told) in [
            (arrives, true),
            (in_doubt, true),
            (on_its_way, true),
            (never_left, false),
            (turned_away, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let [one, late] = ["one", "late"].map(|id| chat_message(&store, "teams", id));
            store.begin_turn(&one, 3, 2).unwrap();
            answers_with_tool(&store, &one, SENT);
            ends(&store);
            // Read after the answer, so that was none to it.
            store.join_turn(&one, &late, 5).unwrap();
            // What the host says of the whole turn as it ends.
            store.mark_wrote(&one, 5).unwrap();
            let tells = chat_message(&store, "teams", "one#refused");
            store
                .refuse_turn(
                    &one,
                    "safety",
                    None,
                    std::slice::from_ref(&late),
                    &Default::default(),
                    6,
                )
                .unwrap();
            let heard = || [&one, &late].map(|key| told_of(&store, key));
            let done = |went_out| ("done".to_string(), Some(went_out));
            assert_eq!(heard(), [done(told), done(false)]);
            store.begin_turn(&tells, 3, 7).unwrap();
            assert_eq!(heard(), [done(told), done(false)]);
            answer_arrives(&store, &tells);
            store.complete_turn(&tells).unwrap();
            assert_eq!(heard(), [done(true), done(true)]);
        }
    }

    /// The machine that has the chat was asked to post it, and hasn't said whether it did.
    #[test]
    fn other_copies_hear_that_an_answer_left_with_another_machine_may_be_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let one = chat_message(&store, "teams", "one");
        store.begin_turn(&one, 3, 2).unwrap();
        let noted = [one.clone()];
        store
            .note_answer(&noted, "teams", "a:chat", "sent")
            .unwrap();
        // One to another chat answers nothing here.
        store
            .note_answer(&noted, "teams", "b:chat", "other")
            .unwrap();
        chat_message(&store, "teams", "one#refused");
        store
            .refuse_turn(&one, "safety", None, &[], &Default::default(), 3)
            .unwrap();
        for (left, told) in [("other", false), ("sent", true)] {
            store
                .put_record(CALLS_TO_COPIES, left, &json!({"key": left}))
                .unwrap();
            assert_eq!(told_of(&store, &one).1, Some(told), "{left}");
        }
    }

    #[test]
    fn other_copies_hear_that_a_question_read_again_alone_was_answered_while_its_turn_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let one = chat_message(&store, "teams", "one");
        store.begin_turn(&one, 3, 2).unwrap();
        let alone = chat_message(&store, "teams", "one#alone");
        store
            .refuse_turn(&one, "safety", None, &[], &Default::default(), 3)
            .unwrap();
        store.begin_turn(&alone, 3, 4).unwrap();
        assert_eq!(told_of(&store, &one).1, Some(false));
        answers_with_tool(&store, &alone, "sent");
        store.record_receipt("sent", &json!({}), 5).unwrap();
        assert_eq!(told_of(&store, &one).1, Some(true));
        // Refused after that, it is still answered.
        chat_message(&store, "teams", "one#alone#refused");
        store
            .refuse_turn(&alone, "safety", None, &[], &Default::default(), 6)
            .unwrap();
        assert_eq!(told_of(&store, &one).1, Some(true));
    }

    /// The turn that tells of it then has the yes's key, and says itself what it is about.
    #[test]
    fn other_copies_hear_that_nobody_was_told_of_a_refusal_after_an_approval() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let [one, two] = ["one", "two"].map(|id| chat_message(&store, "teams", id));
        store.begin_turn(&one, 3, 2).unwrap();
        store.join_turn(&one, &two, 2).unwrap();
        // It asks, and what it had read is settled with it.
        store.complete_turn(&one).unwrap();
        store.complete_turn(&two).unwrap();
        let yes = chat_message(&store, "teams", "yes");
        store.begin_turn(&yes, 3, 3).unwrap();
        let tells = "teams:teams:yes#refused";
        let about = json!({"refused": {"about": [&one, &two]}});
        let payload = json!({"sense_id": "teams", "params": {
            "transport": "teams", "idempotency_key": "yes#refused", "conversation_id": "a:chat",
            "content_blocks": [{"kind": "text", "text": "Tell them"}],
            "transport_meta": {"relay": about},
        }});
        let event = InboundEvent {
            transport: "teams",
            idempotency_key: tells,
            payload: &payload,
        };
        store.record_inbound(&event, 4).unwrap();
        let heard = || [&one, &two].map(|key| told_of(&store, key));
        let done = |went_out| [(); 2].map(|()| ("done".to_string(), went_out));
        assert_eq!(heard(), done(None), "nothing is refused yet");
        let joined = [yes];
        store
            .refuse_turn(&one, "safety", None, &joined, &Default::default(), 5)
            .unwrap();
        assert_eq!(heard(), done(Some(false)));
        store.begin_turn(tells, 3, 6).unwrap();
        answer_arrives(&store, tells);
        store.complete_turn(tells).unwrap();
        assert_eq!(heard(), done(Some(true)));
    }

    #[test]
    fn other_copies_hear_of_each_message_a_refused_turn_had_read_whether_its_word_is_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let [one, two, three] = ["one", "two", "three"].map(|id| chat_message(&store, "teams", id));
        store.begin_turn(&one, 3, 2).unwrap();
        store.join_turn(&one, &two, 2).unwrap();
        store.join_turn(&one, &three, 2).unwrap();
        // The last is read again alone, and refused once more.
        let alone = chat_message(&store, "teams", "three#alone");
        let tells = chat_message(&store, "teams", "one#refused");
        let joined = [two.clone(), three.clone()];
        store
            .refuse_turn(&one, "safety", None, &joined, &Default::default(), 3)
            .unwrap();
        let heard = || [&one, &two, &three].map(|key| told_of(&store, key).1);
        assert_eq!(heard(), [Some(false); 3]);
        store.begin_turn(&tells, 3, 4).unwrap();
        answer_arrives(&store, &tells);
        store.complete_turn(&tells).unwrap();
        assert_eq!(heard(), [Some(true), Some(true), Some(false)]);
        store.begin_turn(&alone, 3, 5).unwrap();
        let tells = chat_message(&store, "teams", "three#alone#refused");
        store
            .refuse_turn(&alone, "safety", None, &[], &Default::default(), 6)
            .unwrap();
        assert_eq!(told_of(&store, &three).1, Some(false));
        store.begin_turn(&tells, 3, 7).unwrap();
        answer_arrives(&store, &tells);
        store.complete_turn(&tells).unwrap();
        assert_eq!(told_of(&store, &three).1, Some(true));
    }

    #[test]
    fn a_turn_that_wrote_answered_what_joined_it_but_not_what_it_saw_in_part() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let [one, two, cut] = ["one", "two", "cut"].map(|id| chat_message(&store, "teams", id));
        store.begin_turn(&one, 3, 2).unwrap();
        store.join_turn(&one, &two, 2).unwrap();
        store.join_turn(&one, &cut, 2).unwrap();
        store.note_cut(&one, std::slice::from_ref(&cut), 3).unwrap();
        store.mark_wrote(&one, 4).unwrap();
        let heard = [&one, &two, &cut].map(|key| told_of(&store, key).1);
        assert_eq!(heard, [Some(true), Some(true), None]);
    }

    #[test]
    fn other_copies_hear_that_an_answer_which_waits_for_a_busy_peer_has_not_gone_out() {
        // Whether an earlier try may have arrived, and what the other copies hear meanwhile.
        // The host also says of the turn that it wrote, which is all that is known of an older send.
        for (may_have_arrived, wrote, meanwhile) in [
            (false, false, Some(false)),
            (true, false, None),
            (false, true, Some(false)),
            (true, true, Some(true)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let one = chat_message(&store, "a2a", "one");
            store.begin_turn(&one, 3, 2).unwrap();
            let sent = SideEffectAttempt {
                idempotency_key: "tool:send_message:1",
                action: "sense.outbound",
                digest: "digest",
                supports_idempotency: false,
                can_reconcile: true,
            };
            let payload = json!({"transport": "a2a", "conversation_id": "a:chat", "text": "Yes."});
            store
                .begin_side_effect_with_payload(&sent, &payload, None, 3)
                .unwrap();
            store
                .bind_peer_send(&one, sent.idempotency_key, &[])
                .unwrap();
            let wait = PeerWait {
                key: sent.idempotency_key.into(),
                digest: sent.digest.into(),
                attempt: 1,
                machine: store.machine(),
                due_ms: 10,
                until_ms: 100,
                from_session: None,
                may_have_arrived,
            };
            let id = PeerWait::notice_id(sent.digest);
            let notice = store.wake_task(id, "Busy".into(), "Busy".into(), "friend", 100);
            store.wait_for_peer(&wait, &notice, 4).unwrap();
            if wrote {
                store.mark_wrote(&one, 5).unwrap();
            }
            store.complete_turn(&one).unwrap();
            assert_eq!(told_of(&store, &one), ("done".into(), meanwhile));
            store
                .record_receipt(sent.idempotency_key, &json!({}), 11)
                .unwrap();
            assert_eq!(
                told_of(&store, &one),
                ("done".into(), wrote.then_some(true))
            );
        }
    }

    #[test]
    fn other_copies_hear_that_a_message_answered_in_part_is_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let one = chat_message(&store, "teams", "one");
        store.begin_turn(&one, 1, 2).unwrap();
        store.fail_turn(&one, "the provider is down", 1).unwrap();
        // Its recovery is shown only both ends of it, and answers those.
        store.note_cut(&one, std::slice::from_ref(&one), 3).unwrap();
        answer_arrives(&store, &one);
        assert_eq!(store.owed_inbound(0).unwrap().len(), 1);
        assert_eq!(told_of(&store, &one), ("open".into(), None));
        store.settle_owed(&one, 8).unwrap();
        assert_eq!(told_of(&store, &one), ("done".into(), Some(true)));
    }

    #[test]
    fn a_stopped_approval_recovers_only_the_follow_ups_not_yet_answered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["decision", "said", "later", "last"] {
            store
                .record_inbound(
                    &InboundEvent {
                        transport: "chat",
                        idempotency_key: key,
                        payload: &json!({"key":key}),
                    },
                    1,
                )
                .unwrap();
            if key != "decision" {
                store.join_turn("decision", key, 2).unwrap();
            }
        }
        store.begin_turn("decision", 3, 3).unwrap();
        store.join_turn("other", "elsewhere", 2).unwrap();
        store
            .set_flag(&waited_flag("decision", "group"), true, 2)
            .unwrap();
        store
            .lock_conn()
            .execute_batch(
                "CREATE TRIGGER fail_member BEFORE UPDATE ON turn_attempts
             WHEN NEW.inbound_key = 'said' BEGIN SELECT RAISE(ABORT, 'failed member'); END;",
            )
            .unwrap();
        let written = ["said".to_string()];
        assert!(store.stop_refused_answer("decision", 1, &written).is_err());
        let marker = "decisions:refusal_stop:decision";
        assert_eq!(store.side_effect_payload(marker).unwrap(), None);
        assert_eq!(
            store.joined_turn("later").unwrap().as_deref(),
            Some("decision")
        );
        store
            .lock_conn()
            .execute_batch("DROP TRIGGER fail_member")
            .unwrap();
        store.stop_refused_answer("decision", 1, &written).unwrap();
        // A duplicate callback cannot extend the first receipt's coverage.
        store
            .stop_refused_answer("decision", 1, &["later".into()])
            .unwrap();
        assert!(store.complete_stopped_answer("decision", 1).unwrap());
        drop(store);

        let reopened = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(
            reopened.side_effect_payload(marker).unwrap(),
            Some(json!({}))
        );
        let recovered = reopened.recover_incomplete(3).unwrap();
        assert!(recovered.abandoned.is_empty());
        let pending: Vec<_> = recovered
            .replay
            .iter()
            .map(|t| t.inbound_key.as_str())
            .collect();
        assert_eq!(pending, ["later", "last"]);
        assert_eq!(reopened.joined_to("decision").unwrap(), ["group"]);
        assert_eq!(reopened.joined_to("other").unwrap(), ["elsewhere"]);
    }

    #[test]
    fn a_refusal_is_terminal_without_settling_a_different_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for key in ["older", "refused", "joined", "handed"] {
            let payload = json!({"params":{"conversation_id":"test","content_blocks":[{"kind":"text","text":"test"}]}});
            store
                .record_inbound(
                    &InboundEvent {
                        transport: "chat",
                        idempotency_key: key,
                        payload: &payload,
                    },
                    1,
                )
                .unwrap();
        }
        store.begin_turn("older", 3, 2).unwrap();
        store.fail_turn("older", "refusal", 0).unwrap();
        store.begin_turn("refused", 3, 3).unwrap();
        store.complete_turn("handed").unwrap();
        store
            .refuse_turn(
                "refused",
                "safety",
                None,
                &["joined".into(), "handed".into()],
                &Default::default(),
                4,
            )
            .unwrap();
        assert_eq!(
            store.fail_turn("refused", "late failure", 3).unwrap(),
            TurnStatus::Completed
        );
        assert!(!store.turn_refused("handed").unwrap());
        assert_eq!(
            store.turn_attempt("handed").unwrap().unwrap().last_error,
            None
        );
        for key in ["refused", "joined"] {
            assert_eq!(
                store.begin_turn(key, 3, 5).unwrap(),
                TurnStart::AlreadyCompleted
            );
            let ended = store.poll_turn_attempt(key).unwrap().unwrap();
            assert!(store.turn_refused(key).unwrap());
            assert_eq!(ended.last_error.as_deref(), Some("safety"));
        }
        let owed = store.owed_inbound(0).unwrap();
        assert_eq!(owed[0].messages.len(), 1);
        assert_eq!(owed[0].messages[0].inbound_key, "older");
        assert!(!store.turn_refused("older").unwrap());
        assert!(store.recover_incomplete(3).unwrap().replay.is_empty());
    }

    fn waiter(writer: &ArcStore) -> ArcStore {
        let reader = ArcStore::open(writer.path()).unwrap();
        // Detect a blocked lookup without sleeping through the busy timeout.
        reader
            .lock_conn()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        reader
    }

    #[test]
    fn polling_a_turn_does_not_report_an_uncommitted_first_insert_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let writer = ArcStore::open_bundle(dir.path()).unwrap();
        let reader = waiter(&writer);
        writer
            .transaction(|tx| {
                tx.conn().execute_batch(
                    "INSERT INTO inbound_journal (idempotency_key, transport, payload, received_at_ms)
                     VALUES ('new', 'test', '{}', 1);
                     INSERT INTO turn_attempts (inbound_key, attempts, status, generation)
                     VALUES ('new', 0, 'pending', 1);",
                )?;
                assert!(reader.poll_turn_attempt("new").unwrap_err().is_busy());
                Ok(())
            })
            .unwrap();
        writer
            .transaction(|_| {
                assert_eq!(
                    reader.poll_turn_attempt("new")?.unwrap().status,
                    TurnStatus::Pending
                );
                Ok(())
            })
            .unwrap();
        assert!(reader.poll_turn_attempt("missing").unwrap().is_none());
    }

    #[test]
    fn polling_a_turn_does_not_end_the_wait_on_a_failure_being_retried() {
        let dir = tempfile::tempdir().unwrap();
        let writer = ArcStore::open_bundle(dir.path()).unwrap();
        let reader = waiter(&writer);
        let event = InboundEvent {
            transport: "test",
            idempotency_key: "retry",
            payload: &Value::Null,
        };
        writer.record_inbound(&event, 1).unwrap();
        writer.begin_turn("retry", 3, 2).unwrap();
        writer.fail_turn("retry", "interrupted", 3).unwrap();
        let poll = || reader.poll_turn_attempt("retry");
        let failed = poll().unwrap().unwrap();
        assert_eq!(failed.status, TurnStatus::Pending);
        assert_eq!(failed.last_error.as_deref(), Some("interrupted"));
        writer
            .transaction(|tx| {
                // Hold begin_turn's update open after it clears the previous error.
                set_turn(tx, "retry", TurnStatus::Running, 2, Some(3), None)?;
                assert!(poll().unwrap_err().is_busy());
                Ok(())
            })
            .unwrap();
        let retried = poll().unwrap().unwrap();
        assert_eq!(retried.status, TurnStatus::Running);
        assert_eq!((retried.attempts, retried.last_error), (2, None));
    }

    #[test]
    fn polling_a_turn_waits_for_the_reason_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let writer = ArcStore::open_bundle(dir.path()).unwrap();
        let reader = waiter(&writer);
        for status in [TurnStatus::Completed, TurnStatus::Abandoned] {
            let key = status.as_str();
            let event = InboundEvent {
                transport: "test",
                idempotency_key: key,
                payload: &Value::Null,
            };
            writer.record_inbound(&event, 1).unwrap();
            writer.begin_turn(key, 1, 2).unwrap();
            if status == TurnStatus::Completed {
                writer.complete_turn(key).unwrap();
            } else {
                writer.fail_turn(key, "interrupted", 1).unwrap();
            }
            writer
                .transaction(|tx| {
                    set_turn(tx, key, status, 1, None, Some("stopped"))?;
                    assert!(reader.poll_turn_attempt(key).unwrap_err().is_busy());
                    Ok(())
                })
                .unwrap();
            let turn = reader.poll_turn_attempt(key).unwrap().unwrap();
            assert_eq!(turn.last_error.as_deref(), Some("stopped"));
        }
    }

    #[test]
    fn a_chats_last_refusal_is_its_own_and_its_newest() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (key, chat) in [("a1", "a"), ("a2", "a"), ("a3", "a"), ("b1", "b")] {
            let payload = json!({ "params": { "conversation_id": chat } });
            let event = InboundEvent {
                transport: "teams",
                idempotency_key: key,
                payload: &payload,
            };
            store.record_inbound(&event, 1).unwrap();
        }
        for (key, at) in [("a1", 5), ("a2", 9)] {
            store.begin_turn(key, 3, at).unwrap();
            store
                .refuse_turn(key, "safety", None, &[], &Default::default(), at)
                .unwrap();
        }
        assert_eq!(store.last_refusal("teams", "a").unwrap(), Some(9));
        assert_eq!(store.last_refusal("teams", "b").unwrap(), None);
        assert_eq!(store.last_refusal("imessage", "a").unwrap(), None);
    }

    #[test]
    fn a_refusal_another_machine_told_of_counts_for_its_chat_and_leaves_the_turn_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let told = |key: &str, chat: &str, at_ms| Refusal {
            key: key.into(),
            chat: chat.into(),
            ids: vec![format!("id-{key}")],
            at_ms,
        };
        let newest_first = [
            told("m2", "imessage:any;-;sam", 9),
            told("m1", "imessage:any;-;sam", 5),
            told("t1", "teams:any;-;sam", 7),
        ];
        // Twice, as every note tells of them again.
        for _ in 0..2 {
            store.learn_refusals(&newest_first).unwrap();
        }
        for chat in ["any;-;sam", "iMessage;-;sam"] {
            assert_eq!(store.last_refusal("imessage", chat).unwrap(), Some(9));
        }
        assert_eq!(store.last_refusal("teams", "any;-;sam").unwrap(), Some(7));
        assert_eq!(store.last_refusal("teams", "iMessage;-;sam").unwrap(), None);
        assert!(store.words_refused("m1").unwrap());
        assert!(!store.words_refused("m3").unwrap());
        for (sense, id, refused) in [("imessage", "id-m1", true), ("teams", "id-m1", false)] {
            let known = store.refused_elsewhere(sense, "iMessage;-;sam", id);
            assert_eq!(known.unwrap(), refused, "{sense}");
        }
        let payload = json!({ "params": { "conversation_id": "any;-;sam" } });
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: "m1",
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn("m1", 3, 1).unwrap();
        store.complete_turn("m1").unwrap();
        assert!(!store.turn_refused("m1").unwrap());
        // It tells only of its own.
        assert_eq!(store.refusals(10).unwrap(), []);
    }
}
