//! A job's question in the chat that made the job: what the job waits to run, as text, and the
//! answer a person sends there. Only code reads an answer; the agent is told what it did.
//!
//! The question and its answer are write-once facts beside the host's other decisions
//! (`decisions.rs`). The scheduler asks, and resumes the job on the answer or on silence.

use super::{
    Host, IngressApprovalContext, conv_key, reply_target, unified_threads, whole_arguments,
};
use crate::runner::ApprovalPrompt;
use crate::{compose, identity};
use ouro_arc::{ArcStore, SideEffectStatus, TurnStatus};
use ouro_core::CancelToken;
use ouro_core::chat_names::{one_chat, other_name};
use ouro_core::exec::{OsRng, Rng, Trust};
use ouro_core::policy::{ApprovalCheckpoint, answer_needs};
use ouro_sense_sdk::{ContentBlock, DELIVERY_UNCONFIRMED, InboundParams};
use serde::{Deserialize, Serialize};

/// Questions are numbered from 101, so low numbers stay the chat cards' own Approve and Deny.
/// Chosen with this feature on 2026-12-29, to keep the two apart; nothing depends on the size.
pub(super) const NUMBERED_AFTER: u64 = 100;

/// From here up a number is random, so whoever sends it has seen its message. Four digits are quick
/// to type and not met by chance; this lane chose them on 2027-01-01, a guess.
pub(super) const SEEN_FROM: u64 = 1000;
/// Past every number given out, for a card whose number isn't to be read.
pub(super) const NO_NUMBER: u64 = 10 * SEEN_FROM;

fn ask_key(checkpoint_id: &str) -> String {
    format!("decisions:ask:{checkpoint_id}")
}

fn answer_key(checkpoint_id: &str) -> String {
    format!("decisions:ask_answer:{checkpoint_id}")
}

/// Holds the turn that says the question or card ended without an answer.
fn told_key(checkpoint_id: &str) -> String {
    format!("decisions:ask_told:{checkpoint_id}")
}

/// Holds that the chat's turn let an approved request run after more was said there.
fn goes_key(checkpoint_id: &str) -> String {
    format!("decisions:ask_goes:{checkpoint_id}")
}

/// What the key of a job's wait for a yes starts with, as its chat is told of it and as it's sent.
pub(super) const ASK: &str = "ask:";

/// The side-effect key a question is sent under.
pub fn ask_send_key(checkpoint_id: &str) -> String {
    format!("{ASK}{checkpoint_id}")
}

/// The session whose turn stopped at `checkpoint_id`, once its question has been made.
pub fn asked_by(store: &ArcStore, checkpoint_id: &str) -> ouro_arc::Result<Option<String>> {
    let ask = store.side_effect_payload(&ask_key(checkpoint_id))?;
    Ok(ask.and_then(|a| Some(a["session"].as_str()?.to_string())))
}

/// Whether the message sent under `key` is out: its sense took it, or may have without saying so.
/// One still on its way isn't, nor one that is known not to have arrived whole.
fn is_out(store: &ArcStore, key: &str) -> Result<bool, String> {
    let sent = store.get_side_effect(key).map_err(|e| e.to_string())?;
    match sent.map(|r| r.status) {
        Some(SideEffectStatus::Receipt) => Ok(true),
        Some(SideEffectStatus::Unknown) => {
            let part = store.arrived_in_part(key).map_err(|e| e.to_string())?;
            Ok(!part)
        }
        _ => Ok(false),
    }
}

/// Whether the message sent under `key` is known to have arrived: its chat said so.
pub fn arrived(store: &ArcStore, key: &str) -> Result<bool, String> {
    let sent = store.get_side_effect(key).map_err(|e| e.to_string())?;
    Ok(sent.is_some_and(|r| {
        let unconfirmed = |r: &serde_json::Value| r["delivered_at"] == DELIVERY_UNCONFIRMED;
        r.status == SideEffectStatus::Receipt && !r.receipt.as_ref().is_some_and(unconfirmed)
    }))
}

/// A job's question, as its chat was asked it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub number: u64,
    pub sense: String,
    pub conversation: String,
    pub checkpoint_id: String,
    pub digest: String,
    pub min_trust: Trust,
    /// The job's session, and whose trust it runs with.
    pub session: String,
    pub asker_trust: Trust,
    /// The turn that asked, kept after its checkpoint is retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_key: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub expires_at_ms: u64,
    /// The whole message, kept so that a retry sends the same words. Empty when the call's
    /// arguments can't be read: nobody is asked for a yes to what they can't be shown.
    pub text: String,
    /// What the job would run, when it is too long for `text`: the messages that go out first.
    #[serde(default)]
    pub before: Vec<String>,
    /// Kept only to name the request its job hears about: its chat didn't ask, so it never goes out.
    #[serde(default)]
    pub unasked: bool,
}

impl Ask {
    /// The messages that ask it, in order, each with the key it is sent under. The last one holds
    /// the number.
    pub fn messages(&self) -> impl Iterator<Item = (String, &str)> {
        let last = ask_send_key(&self.checkpoint_id);
        let key = last.clone();
        let before = (self.before.iter().enumerate())
            .map(move |(nth, text)| (format!("{key}:{nth}"), &**text));
        before.chain([(last, &*self.text)])
    }

    /// Whether all of it is out: every part before the last is known to have arrived, and the last
    /// is out as [`is_out`] has it.
    pub fn is_out(&self, store: &ArcStore) -> Result<bool, String> {
        let last = ask_send_key(&self.checkpoint_id);
        for (key, _) in self.messages() {
            let there = match key == last {
                true => is_out(store, &key)?,
                false => arrived(store, &key)?,
            };
            if !there {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether no answer to it can ever count: nobody is asked, its arguments can't be read, a part
    /// of it isn't known to have arrived, or its chat refused one.
    pub fn is_lost(&self, store: &ArcStore) -> Result<bool, String> {
        if self.unasked || self.text.is_empty() {
            return Ok(true);
        }
        let last = ask_send_key(&self.checkpoint_id);
        for (key, _) in self.messages() {
            let sent = store.get_side_effect(&key).map_err(|e| e.to_string())?;
            use SideEffectStatus::{Cleared, Receipt, Unknown};
            let Some(Cleared | Receipt | Unknown) = sent.map(|r| r.status) else {
                return Ok(false);
            };
            let there = match key == last {
                true => is_out(store, &key)?,
                false => arrived(store, &key)?,
            };
            if !there {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// What a person answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskAnswer {
    pub approved: bool,
    pub trust: Trust,
    /// The turn of the message that says it. An older build kept none.
    #[serde(default)]
    pub turn: Option<String>,
    /// Whether it is a yes, and something else was said in the chat since it was told of the
    /// request. What was approved then runs only once the chat says it still goes.
    #[serde(default)]
    pub after_talk: bool,
}

impl AskAnswer {
    /// The turn that has yet to say whether what this approves still goes.
    pub fn held_for(&self, store: &ArcStore, checkpoint_id: &str) -> Result<Option<&str>, String> {
        let Some(turn) = self
            .turn
            .as_deref()
            .filter(|_| self.approved && self.after_talk)
        else {
            return Ok(None);
        };
        let goes = fact_in::<bool>(store, &goes_key(checkpoint_id))?;
        Ok(goes.is_none().then_some(turn))
    }
}

/// What a message did about its chat's questions, kept with the message in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AskReading {
    /// The question it answers, when it answers one.
    pub answers: Option<(String, AskAnswer)>,
    /// The line the agent reads above the person's words.
    pub note: String,
    /// Questions and cards that ended without an answer, which the note says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ended: Vec<String>,
}

impl AskReading {
    fn nothing(note: impl Into<String>) -> Self {
        Self {
            answers: None,
            note: note.into(),
            ended: Vec::new(),
        }
    }

    /// Whether it is a yes that the chat has to look at again. Like an answer to a card, it gets a
    /// turn of its own, which is told what anybody writes meanwhile.
    pub(super) fn looks_again(&self) -> bool {
        let answers = self.answers.as_ref();
        answers.is_some_and(|(_, answer)| answer.after_talk)
    }
}

/// A message by which a chat was told of a job's request, or said yes to it.
#[derive(Debug, Deserialize)]
pub struct Told {
    pub key: String,
    pub at_ms: u64,
    sense: String,
    params: InboundParams,
}

impl Told {
    /// The chat it came to, whatever its thread.
    pub fn chat(&self) -> String {
        conv_key(&self.params.transport, &self.params.conversation_id)
    }
}

/// A question open in a chat, and when it was made.
struct OpenAsk {
    ask: Ask,
    made_at_ms: u64,
    /// The message that asked it, or `None` when nothing confirmed that message.
    sent: Option<String>,
}

/// A short message that could be an answer.
#[derive(Debug, PartialEq, Eq)]
struct Words {
    /// Yes or no, when it says either.
    says: Option<bool>,
    /// Whether it says so with `approve` or `deny`, which people don't use in passing.
    outright: bool,
    number: Option<u64>,
}

fn words_of(text: &str) -> Option<Words> {
    if compose::is_amount(text) {
        return None;
    }
    let text = text.to_lowercase();
    let plain = |part: &str| {
        part.trim_matches(|c: char| !c.is_alphanumeric())
            .to_string()
    };
    let mut parts = text
        .split_whitespace()
        .filter(|part| !plain(part).is_empty());
    let (first, second) = (plain(parts.next()?), parts.next());
    if parts.next().is_some() {
        return None;
    }
    let (says, outright) = match first.as_str() {
        "approve" => (true, true),
        "deny" => (false, true),
        "yes" => (true, false),
        "no" => (false, false),
        _ => {
            return (second.is_none())
                .then(|| first.parse::<u64>().ok())
                .flatten()
                .map(|n| Words {
                    says: None,
                    outright: false,
                    number: Some(n),
                });
        }
    };
    let number = match second {
        Some(_) if text.contains('?') => return None,
        Some(part) => Some(compose::number_after_word(part)?),
        None => None,
    };
    Some(Words {
        says: Some(says),
        outright,
        number,
    })
}

/// Whether whoever decides on a yes has to have read the message `said`, kept under `key`. Not what
/// another session or a stranger brought, nor what the host settles itself: a reaction, an answer
/// with its number, a pause. A "no" from `somebody_else` than who was asked settles nothing.
pub fn bears_on_a_yes(key: &str, said: &serde_json::Value, somebody_else: bool) -> bool {
    let Ok(p) = serde_json::from_value::<InboundParams>(said["params"].clone()) else {
        return true;
    };
    let settled = match p.content_blocks.as_slice() {
        [ContentBlock::Text { text }] if p.attachments.is_empty() => {
            let answers = |words: Words| {
                (words.outright || words.number.and(words.says).is_some())
                    && (words.says == Some(true) || !somebody_else)
            };
            super::control::classify(text).is_some() || words_of(text).is_some_and(answers)
        }
        blocks => {
            let silent = |b: &ContentBlock| match b {
                ContentBlock::Text { .. } => false,
                ContentBlock::ApprovalAnswer { decision, .. } => {
                    *decision == ouro_sense_sdk::Decision::Granted || !somebody_else
                }
                ContentBlock::Reaction { .. } => true,
            };
            !blocks.is_empty() && p.attachments.is_empty() && blocks.iter().all(silent)
        }
    };
    !(settled
        || said["unknown"] == true
        || said["ask"]["answers"][1]["approved"] == true
        || crate::relay::is_relay(&p.transport_meta)
        || super::owed::is_owed_replay(key))
}

/// The question for `checkpoint_id` kept in `store`, if one was put.
pub fn asked_in(store: &ArcStore, checkpoint_id: &str) -> Result<Option<Ask>, String> {
    fact_in(store, &ask_key(checkpoint_id))
}

/// What a person answered to the question for `checkpoint_id` kept in `store`.
pub fn answer_in(store: &ArcStore, checkpoint_id: &str) -> Result<Option<AskAnswer>, String> {
    fact_in(store, &answer_key(checkpoint_id))
}

fn fact_in<T: serde::de::DeserializeOwned>(
    store: &ArcStore,
    key: &str,
) -> Result<Option<T>, String> {
    let found = store.side_effect_payload(key);
    let found = found.map_err(|e| e.to_string())?;
    found
        .map(|body| serde_json::from_value(body).map_err(|e| e.to_string()))
        .transpose()
}

impl Ask {
    fn is_in(&self, sense: &str, p: &InboundParams) -> bool {
        one_chat(&self.conversation, &p.conversation_id)
            && (self.sense == sense || self.sense == p.transport)
    }
}

fn prompt_of(checkpoint: &ApprovalCheckpoint) -> ApprovalPrompt {
    ApprovalPrompt {
        checkpoint_id: checkpoint.id.clone(),
        digest: checkpoint.digest.clone(),
        summary: format!("Run `{}`", checkpoint.tool_call.name),
        min_trust: checkpoint.min_approver_trust,
        expires_at_ms: checkpoint.expires_at_ms,
    }
}

impl Host {
    /// What a yes to `checkpoint` would run, and with what.
    pub fn would_run(&self, checkpoint: &ApprovalCheckpoint) -> String {
        let prompt = prompt_of(checkpoint);
        let (before, said) = self.asked_arguments(&prompt);
        let parts = std::iter::once(prompt.summary).chain(before).chain([said]);
        parts.collect::<Vec<_>>().join("\n\n")
    }

    /// What a yes to `prompt` would run, short enough to tell it from another.
    fn in_short(&self, prompt: &ApprovalPrompt) -> String {
        match self.told_apart_by(prompt) {
            Some(arguments) => format!("{} with {arguments}", prompt.summary),
            None => prompt.summary.clone(),
        }
    }

    fn would_run_in_short(&self, ask: &Ask) -> String {
        let kept = self
            .inner
            .store
            .get_approval_with_generation(&ask.checkpoint_id);
        match kept {
            Ok(Some(kept)) => self.in_short(&prompt_of(&kept.checkpoint)),
            _ => ask.summary.clone(),
        }
    }

    /// [`Self::would_run`], or that it can't be read.
    fn would_run_for(&self, checkpoint_id: &str) -> String {
        let kept = self.inner.store.get_approval_with_generation(checkpoint_id);
        match kept {
            Ok(Some(kept)) => self.would_run(&kept.checkpoint),
            _ => "(It can't be read.)".into(),
        }
    }

    /// The question `checkpoint` puts to `conversation`: `title` names the job. Asking again
    /// gives the same one.
    pub fn put_question(
        &self,
        checkpoint: &ApprovalCheckpoint,
        title: &str,
        sense: &str,
        conversation: &str,
        unasked: bool,
    ) -> Result<Ask, String> {
        if let Some(ask) = self.asked(&checkpoint.id)? {
            return Ok(ask);
        }
        let prompt = prompt_of(checkpoint);
        let minutes = checkpoint
            .expires_at_ms
            .saturating_sub(self.now())
            .div_ceil(60_000);
        let store = &self.inner.store;
        let asked = self.asks_of(conversation)?;
        let number = self.free_number(NUMBERED_AFTER + 1, |n| {
            asked.iter().any(|ask| ask.number == n) || self.names_a_card(n)
        });
        // What a job asks for after an earlier request may no longer be what its title says.
        let again = (asked.iter()).any(|ask| ask.session == checkpoint.session_id);
        let job = match again {
            true => "A job".to_string(),
            false => format!("\"{title}\""),
        };
        let (before, text) = match self.stored_arguments(&prompt) {
            Some(arguments) => {
                let (before, arguments) = whole_arguments(&arguments);
                let text = format!(
                    "{job} is waiting for a yes: {}\n\n{arguments}\n\n\
                     Send \"approve {number}\" or \"deny {number}\" within {minutes} min. Without \
                     an answer it won't run.",
                    prompt.summary,
                );
                (before, text)
            }
            None => Default::default(),
        };
        let ask = Ask {
            number,
            sense: sense.into(),
            conversation: conversation.into(),
            checkpoint_id: prompt.checkpoint_id,
            digest: prompt.digest,
            min_trust: prompt.min_trust,
            session: checkpoint.session_id.clone(),
            asker_trust: checkpoint.asker_trust,
            turn_key: checkpoint.answers.clone().map(|answers| {
                ouro_core::exec::Answering::going_on(answers)
                    .key()
                    .to_string()
            }),
            summary: prompt.summary,
            expires_at_ms: prompt.expires_at_ms,
            text,
            before,
            unasked,
        };
        let body = serde_json::to_value(&ask).map_err(|e| e.to_string())?;
        store
            .save_side_effect_payload(&ask_key(&ask.checkpoint_id), &body)
            .map_err(|e| e.to_string())?;
        // Another process may have asked first; its words are the ones that count.
        Ok(self.asked(&ask.checkpoint_id)?.unwrap_or(ask))
    }

    /// The question already made for `checkpoint_id`, sent or not.
    pub fn asked(&self, checkpoint_id: &str) -> Result<Option<Ask>, String> {
        asked_in(&self.inner.store, checkpoint_id)
    }

    /// What a person answered the question for `checkpoint_id`.
    pub fn ask_answer(&self, checkpoint_id: &str) -> Result<Option<AskAnswer>, String> {
        answer_in(&self.inner.store, checkpoint_id)
    }

    /// Lets what was approved for `checkpoint_id` run, though more was said since it was asked.
    pub fn still_goes(&self, checkpoint_id: &str) -> Result<(), String> {
        (self.inner.store)
            .save_side_effect_payload(&goes_key(checkpoint_id), &true.into())
            .map_err(|e| e.to_string())
    }

    /// What the chat that was told of the request for `checkpoint_id` was told it with or, with
    /// `yes`, that message of the chat.
    pub fn told(&self, checkpoint_id: &str, yes: Option<&str>) -> Result<Option<Told>, String> {
        const TOLD: &str = "SELECT json_object('key', idempotency_key, 'at_ms', received_at_ms,
             'sense', json_extract(payload, '$.sense_id'), 'params', json_extract(payload, '$.params'))
             FROM inbound_journal WHERE idempotency_key = ?1";
        let told = || -> ouro_arc::Result<_> {
            let row = match yes {
                Some(yes) => Some(yes.to_string()),
                None => self
                    .put_as(&ask_send_key(checkpoint_id))?
                    .map(|(row, ..)| row),
            };
            let told = row.map(|row| self.inner.store.find_payload(TOLD, &[&row]));
            Ok(told
                .transpose()?
                .flatten()
                .map(serde_json::from_value)
                .transpose()?)
        };
        told().map_err(|e| e.to_string())
    }

    /// What was said in the chat of `told` since, by key, for a turn that goes on elsewhere.
    pub fn said_since(&self, told: &Told, token: &CancelToken) -> Vec<(String, String)> {
        self.unread_in((&told.sense, &told.params), "", &told.key, false, token)
    }

    /// Whether anything but the message `key` came to `p`'s chat, or was first read there, since it
    /// was told of the request for `checkpoint_id`, or the agent wrote there after the request. A
    /// second look at what was written before isn't talk.
    fn talked_since(
        &self,
        p: &InboundParams,
        key: &str,
        checkpoint_id: &str,
    ) -> Result<bool, String> {
        const TALK: &str = concat!(
            "SELECT i.payload FROM inbound_journal i \
             LEFT JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
             LEFT JOIN inbound_journal told ON told.idempotency_key = ?4 \
             WHERE i.transport = ?1 \
             AND json_extract(i.payload, '$.params.transport_meta.relay.look') IS NULL \
             AND i.idempotency_key NOT IN (?3, ?4, ?5) \
             AND json_extract(i.payload, '$.params.conversation_id') ",
            ouro_arc::in_chat_sql!("?2"),
            " \
             AND (told.seq IS NULL OR i.seq > told.seq OR t.status = 'pending' \
                  OR t.last_started_ms > told.received_at_ms) \
             UNION ALL \
             SELECT p.payload FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             JOIN side_effect_journal asked ON asked.idempotency_key = ?6 \
             WHERE (j.rowid > asked.rowid OR j.attempted_at_ms > asked.attempted_at_ms) \
             AND instr(j.idempotency_key, ?7) != 1 \
             AND json_extract(p.payload, '$.transport') = ?1 \
             AND json_extract(p.payload, '$.conversation_id') ",
            ouro_arc::in_chat_sql!("?2"),
            " LIMIT 1"
        );
        let store = &self.inner.store;
        let asked = ask_send_key(checkpoint_id);
        let told = self.put_as(&asked);
        let told = told.map_err(|e| e.to_string())?;
        let told = told.map_or(String::new(), |(row, ..)| row);
        let alone = told.clone() + super::ALONE;
        let (transport, chat) = (&p.transport, &p.conversation_id);
        let bind = [transport, chat, key, &told, &alone, &asked, ASK];
        let talk = store.find_payload(TALK, &bind);
        Ok(talk.map_err(|e| e.to_string())?.is_some())
    }

    /// The message that asked the question for `checkpoint_id`: `None` when not all of it went
    /// out, and an empty inner one when nothing confirmed it.
    fn ask_sent(&self, checkpoint_id: &str) -> Result<Option<Option<String>>, String> {
        let Some(ask) = self.asked(checkpoint_id)? else {
            return Ok(None);
        };
        if !ask.is_out(&self.inner.store)? {
            return Ok(None);
        }
        let sent = (self.inner.store).get_side_effect_and_payload(&ask_send_key(checkpoint_id));
        let sent = sent.map_err(|e| e.to_string())?.0;
        let id = |r: serde_json::Value| r["external_message_id"].as_str().map(String::from);
        Ok(sent
            .filter(|r| r.status != SideEffectStatus::Cleared)
            .map(|r| r.receipt.and_then(id)))
    }

    /// The questions open in `p`'s chat that went out whole, lowest number first.
    fn open_asks(&self, sense: &str, p: &InboundParams) -> Result<Vec<OpenAsk>, String> {
        let waiting = self.inner.store.list_approvals(Some(self.now()));
        let mut open = Vec::new();
        for cp in waiting.map_err(|e| e.to_string())? {
            let Some(ask) = self.asked(&cp.id)? else {
                continue;
            };
            if !ask.is_in(sense, p) || !cp.stage.is_pending() || self.ask_answer(&cp.id)?.is_some()
            {
                continue;
            }
            if let Some(sent) = self.ask_sent(&cp.id)? {
                open.push(OpenAsk {
                    ask,
                    made_at_ms: cp.created_at_ms.unwrap_or_default(),
                    sent,
                });
            }
        }
        open.sort_by_key(|o| o.ask.number);
        Ok(open)
    }

    /// The questions a bare word in `p` may be for, though they are no longer open: those that
    /// ended without an answer while one of what waits now, the oldest made at `since`, already
    /// did. Once the chat has been told so, it can't mean them.
    fn ended_asks(
        &self,
        sense: &str,
        p: &InboundParams,
        open: &[OpenAsk],
        since: u64,
    ) -> Result<Vec<Ask>, String> {
        let mut ended = Vec::new();
        for ask in self.asks_in(sense, p)? {
            let id = &ask.checkpoint_id;
            if ask.expires_at_ms > since
                && !open.iter().any(|o| o.ask.checkpoint_id == *id)
                && self.ask_answer(id)?.is_none()
                && self.ask_sent(id)?.is_some()
                && !self.told_ended(id)?
                && !self.still_waits(id)?
            {
                ended.push(ask);
            }
        }
        Ok(ended)
    }

    fn still_waits(&self, checkpoint_id: &str) -> Result<bool, String> {
        let now = self.now();
        let kept = self.inner.store.get_approval_with_generation(checkpoint_id);
        Ok(kept.map_err(|e| e.to_string())?.is_some_and(|kept| {
            kept.checkpoint.stage.is_pending() && kept.checkpoint.expires_at_ms > now
        }))
    }

    /// Whether a question made before `before` waits in the conversation `ck`, or can't be ruled out.
    pub(super) fn job_asked_in(&self, ck: &str, before: u64) -> bool {
        let Ok(waiting) = self.inner.store.list_approvals(Some(self.now())) else {
            return true;
        };
        waiting.iter().any(|cp| {
            let chat = ck.split_once(':').map_or(ck, |(_, chat)| chat);
            let here = |ask: Ask| one_chat(&ask.conversation, chat);
            cp.created_at_ms.unwrap_or_default() < before
                && (self.asked(&cp.id)).map_or(true, |ask| ask.is_some_and(here))
        })
    }

    /// Every question `p`'s chat was ever asked.
    fn asks_in(&self, sense: &str, p: &InboundParams) -> Result<Vec<Ask>, String> {
        let mut asks = self.asks_of(&p.conversation_id)?;
        asks.retain(|ask| ask.is_in(sense, p));
        Ok(asks)
    }

    /// Every question ever put to a chat called `conversation`, or its other name, on any sense.
    fn asks_of(&self, conversation: &str) -> Result<Vec<Ask>, String> {
        let store = &self.inner.store;
        let mut asks = Vec::new();
        for name in std::iter::once(conversation.to_string()).chain(other_name(conversation)) {
            let here = store.side_effect_payloads_with(&ask_key(""), "$.conversation", &name);
            for body in here.map_err(|e| e.to_string())? {
                asks.push(serde_json::from_value(body).map_err(|e| e.to_string())?);
            }
        }
        Ok(asks)
    }

    /// The numbers of the questions put to `conversation` that may still be answered. One that
    /// can't be read has none to give.
    pub(super) fn numbers_asked(&self, conversation: &str) -> Vec<u64> {
        let asks = self.asks_of(conversation).unwrap_or_default();
        let waits = |ask: &Ask| self.still_waits(&ask.checkpoint_id).unwrap_or(true);
        asks.iter().filter(|a| waits(a)).map(|a| a.number).collect()
    }

    /// A number for a request: the first from a random one up that isn't `taken`. Nobody can name
    /// it who hasn't seen the message it is in. Tests count from `low`.
    pub(super) fn free_number(&self, low: u64, taken: impl Fn(u64) -> bool) -> u64 {
        let start = if self.inner.config.numbers_in_order {
            low
        } else {
            let mut random = [0; 8];
            OsRng.fill(&mut random);
            SEEN_FROM + u64::from_le_bytes(random) % (NO_NUMBER - SEEN_FROM)
        };
        (start..).find(|n| !taken(*n)).unwrap_or(start)
    }

    /// Whether the turn that says a question or card ended has reached the chat, or is over.
    pub(super) fn told_ended(&self, checkpoint_id: &str) -> Result<bool, String> {
        let Some(turn) = fact_in::<String>(&self.inner.store, &told_key(checkpoint_id))? else {
            return Ok(false);
        };
        let over = self.inner.store.turn_attempt(&turn);
        let over = over.map_err(|e| e.to_string())?;
        let running = |status| matches!(status, TurnStatus::Pending | TurnStatus::Running);
        Ok(over.is_some_and(|t| !running(t.status)) || self.reply_landed(&turn))
    }

    /// Whether `p` is an inline reply to a question that no longer waits.
    fn replies_to_a_closed_ask(
        &self,
        sense: &str,
        p: &InboundParams,
        target: &str,
    ) -> Result<bool, String> {
        for ask in self.asks_in(sense, p)? {
            if self.ask_sent(&ask.checkpoint_id)?.flatten().as_deref() == Some(target) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What `p` does about the questions open in its chat. `None` for a message that has nothing
    /// to do with one, and for an answer to one of the chat's own `cards`.
    pub(super) fn read_ask(
        &self,
        sense: &str,
        p: &InboundParams,
        cards: &IngressApprovalContext,
    ) -> Option<AskReading> {
        let [ContentBlock::Text { text }] = p.content_blocks.as_slice() else {
            return None;
        };
        if !p.attachments.is_empty() {
            return None;
        }
        let words = words_of(text)?;
        self.read_words(sense, p, cards, &words)
            .unwrap_or_else(|e| {
                self.alert("asks_unread", &p.idempotency_key, &e);
                if words
                    .number
                    .is_some_and(|n| n >= SEEN_FROM && self.names_a_card(n))
                {
                    return None;
                }
                // It may be for a question, so it can't be left to answer a card either. A low
                // number is never a question's.
                let answers = match words.number {
                    Some(n) if n <= NUMBERED_AFTER => {
                        matches!(cards, IngressApprovalContext::NoneOpen) && words.says.is_some()
                    }
                    Some(_) => {
                        words.says.is_some() || !matches!(cards, IngressApprovalContext::NoneOpen)
                    }
                    None => words.outright,
                };
                answers.then(|| {
                    AskReading::nothing(
                        "[This approved and denied nothing: which requests wait here couldn't be \
                         read. Ask them to send it again.]",
                    )
                })
            })
    }

    fn read_words(
        &self,
        sense: &str,
        p: &InboundParams,
        cards: &IngressApprovalContext,
        words: &Words,
    ) -> Result<Option<AskReading>, String> {
        let open = self.open_asks(sense, p)?;
        // iMessage names only the message that opened the thread, so a yes there may answer
        // anything said in it since.
        let exact = !unified_threads(&p.transport);
        let target = reply_target(p);
        let replies = target.is_some();
        let target = target.filter(|_| exact);
        let replied = target
            .as_ref()
            .and_then(|id| open.iter().find(|o| o.sent.as_ref() == Some(id)));
        let has_card = !matches!(cards, IngressApprovalContext::NoneOpen);
        let now = self.now();
        let cards_here = self.waiting_cards(&conv_key(&p.transport, &p.conversation_id));
        let (ran_out, live): (Vec<_>, Vec<_>) =
            cards_here.into_iter().partition(|card| card.expired(now));

        // What a bare word may be for besides the one request that waits.
        let bare = words.outright && words.number.is_none() && replied.is_none();
        let (mut ended, mut another) = (Vec::new(), false);
        if bare {
            let made = open.iter().map(|o| o.made_at_ms);
            if let Some(since) = made.chain(live.iter().map(|c| c.opened_at_ms)).min() {
                ended = self.ended_asks(sense, p, &open, since)?;
            }
            another = !ended.is_empty()
                || (!open.is_empty() && !ran_out.is_empty())
                || match &target {
                    Some(id) => self.replies_to_a_closed_ask(sense, p, id)?,
                    None => false,
                }
                || match has_card {
                    // One answered since the cards were read.
                    true => self
                        .unheard_answers(&p.transport, &p.conversation_id)
                        .is_none_or(|answers| {
                            let known = |id: &str| {
                                (cards.cards().iter()).any(|card| card.checkpoint_id == id)
                            };
                            answers.iter().any(|a| !known(&a.checkpoint_id))
                        }),
                    false => {
                        open.len() == 1 && self.may_mean_another(&p.transport, &p.conversation_id)
                    }
                };
        }
        let names_card =
            (words.number).is_some_and(|n| live.iter().chain(&ran_out).any(|card| card.has(n)));
        let chosen = match (words.number, words.says) {
            (Some(_), _) if names_card => None,
            (Some(n), _) => open.iter().find(|o| o.ask.number == n),
            (None, Some(_)) if replied.is_some() => replied,
            // One they may never have seen needs its number.
            (None, Some(_)) if bare && !replies && !has_card && !another && open.len() == 1 => {
                open.first().filter(|o| o.sent.is_some())
            }
            _ => None,
        };
        if let Some(chosen) = chosen {
            let approved = words.says.unwrap_or(true);
            return Ok(Some(self.answer_to(sense, p, &chosen.ask, approved)));
        }
        let elsewhere = match words.number {
            // Low numbers are the cards' own.
            Some(n) if n <= NUMBERED_AFTER => has_card || open.is_empty(),
            Some(n) if names_card => open.iter().all(|o| o.ask.number != n),
            // A number on its own may answer anything the two were talking about.
            Some(_) => words.says.is_none() && open.is_empty(),
            None => (open.is_empty() && !another) || (has_card && !words.outright),
        };
        if elsewhere {
            return Ok(None);
        }
        let asks = open.iter().map(|o| {
            let does = self.would_run_in_short(&o.ask);
            match o.sent {
                Some(_) => format!("a job's request ({does})"),
                None => format!("one that nothing confirms has arrived ({does})"),
            }
        });
        let waiting: Vec<_> = asks
            .chain(live.iter().map(|card| {
                let does = self.in_short(&card.prompt);
                match card.delivered {
                    true => format!("the card in this chat ({does})"),
                    false => format!("a card that nothing confirms has arrived ({does})"),
                }
            }))
            .collect();
        let mut note = "[This approved and denied nothing".to_string();
        // Said of a number no request has, and of a word for something that is gone.
        let gone = words.number.map_or(waiting.is_empty(), |n| {
            n > NUMBERED_AFTER && open.iter().all(|o| o.ask.number != n)
        });
        note += match gone {
            true => {
                ": the request it is for isn't open here. It was answered already, ran out of \
                 time, its job was cancelled, or what it was for was settled or put on hold \
                 elsewhere, or nothing had confirmed that all of it arrived: once they can see \
                 all of it, they can send this again."
            }
            false => ".",
        };
        if !waiting.is_empty() {
            note += &format!(" Waiting for an answer here: {}.", waiting.join("; "));
        }
        let asks = (ended.into_iter()).map(|ask| (ask.checkpoint_id, format!("({})", ask.summary)));
        let cards = ran_out.into_iter().filter(|_| bare);
        let cards = cards.map(|card| {
            let summary = format!("on a card ({})", card.prompt.summary);
            (card.prompt.checkpoint_id, summary)
        });
        let mut ended = Vec::new();
        for (id, request) in asks.chain(cards) {
            note +=
                &format!(" They may mean the request {request}, which ended without an answer.");
            ended.push(id);
        }
        if !open.is_empty() {
            note += &format!(
                " An answer needs \"approve\" or \"deny\" with the number at the end of that \
                 request, which only they see{}.",
                match exact && !has_card {
                    true => ", or a reply to that very message",
                    false => "",
                }
            );
        }
        if !waiting.is_empty() {
            note += " If they meant one of these, ask which, and say what each would do.";
        }
        // A stranger may get no reply, so nobody hears it from theirs.
        if self.trust_of(sense, p) == Trust::Stranger {
            ended.clear();
        }
        Ok(Some(AskReading {
            ended,
            ..AskReading::nothing(note + "]")
        }))
    }

    /// The questions answered in a chat by messages whose turns aren't settled, each with its
    /// turn's key.
    pub(super) fn asks_in_progress(
        &self,
        transport: &str,
        conversation: &str,
    ) -> Result<Vec<(String, String)>, String> {
        // Where [`AskReading::answers`] is journaled.
        (self.inner.store)
            .unsettled_turns_noting(transport, conversation, "$.ask.answers[0]")
            .map_err(|e| e.to_string())
    }

    /// How far whoever sent `p` is trusted. A sense's word for a stranger lets them talk, never
    /// approve.
    fn trust_of(&self, sense: &str, p: &InboundParams) -> Trust {
        (self.inner.config.binding(sense))
            .and_then(|b| identity::bind_inbound(b, &self.inner.friends, p, || false).ok())
            .map_or(Trust::Stranger, |sender| sender.effective)
    }

    fn answer_to(&self, sense: &str, p: &InboundParams, ask: &Ask, approved: bool) -> AskReading {
        let summary = &ask.summary;
        // A sense's word for a stranger lets them talk, never approve.
        let sender = (self.inner.config.binding(sense))
            .and_then(|b| identity::bind_inbound(b, &self.inner.friends, p, || false).ok());
        let trust = (sender.as_ref()).map_or(Trust::Stranger, |sender| sender.effective);
        let needed = answer_needs(approved, ask.min_trust, ask.asker_trust);
        if trust < needed {
            return AskReading::nothing(format!(
                "[This didn't answer the request ({summary}), which still waits: only \
                 someone with {} can.]",
                needed.at_least()
            ));
        }
        // Someone else trusted may read a group too.
        if identity::is_group(&p.transport, &p.transport_meta) {
            let source = self.inner.store.source_for_session(&ask.session, None);
            let asker = source.ok().and_then(|source| source.said_by);
            if asker.is_none() || asker != sender.and_then(|sender| sender.friend_id) {
                let who = match asker {
                    Some(_) => "only the person who asked for the job can answer it here",
                    None => {
                        "nothing says who here asked for the job, so it is answered with \
                             `ouro-v2 approvals` on the agent's computer"
                    }
                };
                return AskReading::nothing(format!(
                    "[This didn't answer the request ({summary}), which still waits: \
                         {who}.]"
                ));
            }
        }
        let did = match approved {
            true => "approved",
            false => "denied",
        };
        let (key, id) = (super::inbound_key(sense, p), &ask.checkpoint_id);
        // Unread, it counts as talk: the turn here can tell.
        let talked = approved && self.talked_since(p, &key, id).unwrap_or(true);
        let note = match talked {
            true => format!(
                "[This approved the request ({summary}) as it was put to them, and more was said \
                 here since, so it hasn't run yet. It would run exactly this:\n\n{}\n\nRead what \
                 was said since the request. If none of it changes whether this should run, \
                 exactly so and now, call `ask_for_yes` with `still_goes` true and `request` \
                 \"{id}\", and it runs in the job's own session. If they want it otherwise, later \
                 or not at all, if it depends on something that isn't so or that you can't tell, or \
                 if what it rests on is no longer true, don't: it then won't run, and the job hears \
                 that. Say so here, and why.]",
                self.would_run_for(id),
            ),
            false => format!(
                "[This {did} the request ({summary}). The job that asked has the answer and \
                 goes on in its own session, so don't do it here.]"
            ),
        };
        let answer = AskAnswer {
            approved,
            trust,
            turn: Some(key),
            after_talk: talked,
        };
        AskReading {
            answers: Some((id.clone(), answer)),
            note,
            ended: Vec::new(),
        }
    }

    /// Keeps the answer that `reading` of the turn `key` holds, for the scheduler to act on. The
    /// first one counts. A message that just came in is at `seq` in the journal.
    pub(super) fn keep_answer(&self, key: &str, seq: Option<u64>, reading: &mut AskReading) {
        for id in &reading.ended {
            let told = (self.inner.store)
                .save_side_effect_payload(&told_key(id), &serde_json::Value::from(key));
            // Unkept, the next bare word is taken as one that may mean it too.
            if let Err(e) = told {
                self.alert("ask_told_not_kept", key, &e.to_string());
            }
        }
        let Some((checkpoint_id, answer)) = &reading.answers else {
            return;
        };
        let body = serde_json::to_value(answer).map_err(|e| e.to_string());
        let kept = body
            .and_then(|body| {
                (self.inner.store)
                    .save_side_effect_payload_with_approval(&answer_key(checkpoint_id), &body, None)
                    .map_err(|e| e.to_string())
            })
            .and_then(|counts| Ok((counts, self.ask_answer(checkpoint_id)?)));
        match kept {
            Ok((counts, Some(first))) if first.approved == answer.approved => {
                // A second yes may be newer than a wait that came after the first.
                if let Some(seq) = seq.filter(|_| counts && answer.approved) {
                    self.inner.runner.hears_yes(checkpoint_id, seq);
                }
            }
            Ok(_) => {
                reading.note = "[Another answer to that request came first and counts.]".into()
            }
            Err(e) => {
                self.alert("ask_answer_not_kept", key, &e);
                reading.note =
                    "[This answer couldn't be saved, so it approved and denied nothing. \
                                Ask them to send it again.]"
                        .into();
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::HostConfig;
    use crate::friends::StaticFriends;
    use crate::host::HostParts;
    use crate::media::MediaPolicy;
    use crate::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
    use ouro_core::exec::CancelToken;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Heard(Mutex<Vec<u64>>);

    impl TurnRunner for Heard {
        fn hears_yes(&self, _: &str, seq: u64) {
            self.0.lock().unwrap().push(seq);
        }

        fn run(&self, _: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
            unreachable!()
        }

        fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
            unreachable!()
        }
    }

    #[test]
    fn only_the_yes_that_counts_lets_a_job_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let heard = Arc::new(Heard::default());
        let host = Host::new(HostParts {
            config: HostConfig::new("testagent", MediaPolicy::new(&dir.path().join("staging"))),
            store: ArcStore::open_bundle(dir.path()).unwrap(),
            friends: Arc::new(StaticFriends(Vec::new())),
            runner: heard.clone(),
            clock: Arc::new(ouro_core::exec::SystemClock),
            telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
        });
        let mut yes = AskReading {
            answers: Some((
                "checkpoint".into(),
                AskAnswer {
                    approved: true,
                    trust: Trust::Family,
                    turn: None,
                    after_talk: false,
                },
            )),
            note: String::new(),
            ended: Vec::new(),
        };
        // Both were read as answers while the question was open.
        host.keep_answer("first", Some(3), &mut yes);
        host.keep_answer("second", Some(5), &mut yes);
        assert_eq!(*heard.0.lock().unwrap(), [3]);
    }

    #[test]
    fn only_a_short_plain_answer_reads_as_one() {
        let words = |says, outright, number| {
            Some(Words {
                says,
                outright,
                number,
            })
        };
        assert_eq!(words_of("Approve 101."), words(Some(true), true, Some(101)));
        assert_eq!(words_of("deny #102"), words(Some(false), true, Some(102)));
        for quoted in ["\"approve 101\".", "approve [101]", "approve 101:"] {
            assert_eq!(words_of(quoted), words(Some(true), true, Some(101)));
        }
        assert_eq!(words_of("Yes!"), words(Some(true), false, None));
        assert_eq!(words_of(" 101 "), words(None, false, Some(101)));
        for talk in [
            "yes please",
            "approve $101",
            "deny 101 %",
            "approve -101",
            "approve 101?",
            "approve 101 ?",
            "approve it",
            "101 people",
            "no 101 is fine",
            "",
            "ok",
        ] {
            assert_eq!(words_of(talk), None, "{talk}");
        }
    }
}
