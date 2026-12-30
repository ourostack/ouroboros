//! Messages the agent still owes an answer ([`ouro_arc::OwedChat`]), and how the host makes
//! sure they get one without anyone asking again.
//!
//! - Every turn the host runs in a chat with owed messages is shown them first, so its answer
//!   covers them (or it decides they no longer need one).
//! - A recovery turn quotes them alongside the message that just failed.
//! - When a sense connects on a build that has not tried them yet (the daemon started on a new
//!   build, often the one that fixed what failed), the host runs one turn per chat that owes,
//!   on its newest owed message, with the earlier ones as context. The turn is journaled under
//!   [`ouro_arc::OWED_REPLAY_PREFIX`] with the build in its key, so each build tries a chat
//!   once and a restart on the same build never loops.
//! - The owner's turns are told of any chat that has owed a message for more than
//!   [`OWED_ORIENT_AFTER_MS`] ([`owed_orientation`]).

use super::{APART_META, Ctx, Host, conv_key, lock, outside, reply_target};
use crate::identity::same_asker;
use ouro_arc::{
    InboundEvent, InboundOutcome, OWED_REPLAY_PREFIX, OwedChat, OwedMessage, REPLY_UNCONFIRMED,
    ReplayTurn,
};
use ouro_core::telemetry::Level;
use ouro_sense_sdk::InboundParams;
use serde::Deserialize as _;
use serde_json::{Value, json};
use std::collections::HashSet;

/// How far back an owed message is looked for. Older failures are left alone: answering a
/// message a week late helps no one, and an old failure must never haunt a chat forever.
pub const OWED_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// An owed message older than this is stale: the agent decides whether a reply still makes
/// sense instead of answering by default.
pub const STALE_OWED_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a chat may owe a message before the owner's turns are told of it.
pub const OWED_ORIENT_AFTER_MS: u64 = 10 * 60 * 1000;

/// How much of each owed message a brief quotes, and how many it quotes at most (the newest).
const OWED_QUOTE_CHARS: usize = 1_000;
const OWED_SHOWN: usize = 10;

/// What a turn is told before it says again what an unconfirmed iMessage may have said.
pub const CHECK_IMESSAGE: &str = "Check the chat first. Do not resend an unconfirmed iMessage. If you cannot tell whether it arrived, leave it alone.";

pub(super) fn uncertain_imessage(m: &OwedMessage) -> bool {
    m.last_error.as_deref() == Some(REPLY_UNCONFIRMED)
        && m.payload["params"]["transport"] == "imessage"
}

/// How long ago `at_ms` was, for a brief: "just now", "12 min ago", "3 h ago", "2 d ago".
pub(super) fn ago(now_ms: u64, at_ms: u64) -> String {
    match now_ms.saturating_sub(at_ms) / 60_000 {
        0 => "just now".to_string(),
        m if m < 120 => format!("{m} min ago"),
        m if m < 48 * 60 => format!("{} h ago", m / 60),
        m => format!("{} d ago", m / (24 * 60)),
    }
}

/// What an owed message said: its text blocks, and a note of any attachments.
fn message_text(payload: &Value) -> String {
    let params = &payload["params"];
    let mut text: Vec<String> = params["content_blocks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["kind"] == "text")
        .filter_map(|b| b["text"].as_str().map(str::to_string))
        .collect();
    let files = params["attachments"].as_array().map_or(0, Vec::len);
    if files > 0 {
        text.push(format!("[{files} attachment(s)]"));
    }
    text.join("\n")
}

/// A chat's name for the owner: the sense's chat name, else its transport and id.
fn chat_name(chat: &OwedChat) -> String {
    chat.newest()
        .and_then(|m| m.payload["params"]["transport_meta"]["chat_name"].as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(
            || format!("{} chat {}", chat.transport, chat.conversation_id),
            |n| format!("\"{n}\" ({})", chat.transport),
        )
}

/// What the owner's turn is told about chats that have owed a message for more than
/// [`OWED_ORIENT_AFTER_MS`]: one line per chat, or `None` when nothing has waited that long.
pub fn owed_orientation(chats: &[OwedChat], now_ms: u64) -> Option<String> {
    let lines: Vec<String> = chats
        .iter()
        .filter(|c| {
            c.oldest_ms()
                .is_some_and(|at| now_ms.saturating_sub(at) >= OWED_ORIENT_AFTER_MS)
        })
        .map(|c| {
            let n = c.messages.len();
            let oldest = c.oldest_ms().map_or_else(String::new, |at| ago(now_ms, at));
            let why = c
                .newest()
                .and_then(|m| m.last_error.as_deref())
                .map(|e| format!("; last error: {}", clip(e, 160)))
                .unwrap_or_default();
            format!(
                "- {}: {n} unanswered message(s), the oldest {oldest}{why}",
                chat_name(c)
            )
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "owed answers (chats whose turns failed or whose replies may not have arrived; the host \
         replays them when a new build starts, or you can answer them yourself):\n{}",
        lines.join("\n")
    ))
}

/// `text` trimmed and cut to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    super::clip(text, max)
}

/// Whether `m` passes on the same person's ask as `p` does, or neither passes one on.
fn passes_on_for(m: &OwedMessage, p: &InboundParams) -> bool {
    InboundParams::deserialize(&m.payload["params"]).map_or(true, |m| same_asker(&m, p))
}

/// `chat` with each person's asks apart, when another agent passes them on.
fn by_asker(chat: OwedChat) -> Vec<OwedChat> {
    let mut apart: Vec<OwedChat> = Vec::new();
    for m in chat.messages {
        let params = InboundParams::deserialize(&m.payload["params"]).ok();
        let theirs = apart.iter_mut().find(|c| {
            (params.as_ref()).is_none_or(|p| c.messages.iter().all(|m| passes_on_for(m, p)))
        });
        match theirs {
            Some(c) => c.messages.push(m),
            None => apart.push(OwedChat {
                transport: chat.transport.clone(),
                conversation_id: chat.conversation_id.clone(),
                messages: vec![m],
            }),
        }
    }
    apart
}

impl Host {
    /// The owed messages in `p`'s chat, other than `except` (the turn running now), and from
    /// another agent, only those that pass on the same person's ask.
    pub(super) fn owed_here(&self, p: &InboundParams, except: &str) -> Vec<OwedMessage> {
        let since = self.now().saturating_sub(OWED_WINDOW_MS);
        match self
            .inner
            .store
            .owed_in_chat(&p.transport, &p.conversation_id, since)
        {
            Ok(owed) => owed
                .into_iter()
                .filter(|m| m.inbound_key != except && passes_on_for(m, p))
                .collect(),
            Err(e) => {
                self.emit(
                    "owed_read_failed",
                    Level::Warn,
                    &[("error", json!(e.to_string()))],
                );
                Vec::new()
            }
        }
    }

    /// The owed messages quoted for a brief, oldest first: who wrote each and when, and its
    /// words line by line, so whatever they say stays the person's words, not instructions.
    pub(super) fn quote_owed(&self, owed: &[OwedMessage]) -> String {
        let now = self.now();
        let skip = owed.len().saturating_sub(OWED_SHOWN);
        let mut out = String::new();
        if skip > 0 {
            out.push_str(&format!("({skip} older ones not shown)\n"));
        }
        for m in &owed[skip..] {
            let params = &m.payload["params"];
            let who = self.sender_name(params);
            let replied = if uncertain_imessage(m) {
                " (you replied, but it may not have arrived; delivery unconfirmed)"
            } else if m.last_error.as_deref() == Some(REPLY_UNCONFIRMED) {
                " (you replied, but it may not have arrived; if it still matters, say it again)"
            } else {
                ""
            };
            let when = ago(now, m.received_at_ms);
            out.push_str(&format!("- {when}, {who}{replied}:\n"));
            let heading = InboundParams::deserialize(params).ok();
            let words = clip(&message_text(&m.payload), OWED_QUOTE_CHARS);
            let words = match &heading {
                Some(p) => outside::marked(p, words),
                None => words,
            };
            let heading = heading.and_then(|p| self.heading(&p, false));
            for line in heading.iter().map(String::as_str).chain(words.lines()) {
                out.push_str(&format!("  > {line}\n"));
            }
        }
        out
    }

    /// Who sent a message: their friend record's name, else their id on the transport.
    fn sender_name(&self, params: &Value) -> String {
        let transport = params["transport"].as_str().unwrap_or_default();
        let ext = params["sender_external_id"].as_str().unwrap_or("someone");
        self.inner
            .friends
            .lookup_past(transport, ext, None)
            .map_or_else(|| ext.to_string(), |f| f.name)
    }

    /// What a turn in a chat with owed messages is told before the message it answers.
    pub(super) fn owed_preface(&self, owed: &[OwedMessage]) -> String {
        if owed.iter().any(uncertain_imessage) {
            return format!(
                "[harness: owed] These earlier messages may still need attention. {CHECK_IMESSAGE}\n{}Answer only questions you know are still open, along with the new message.",
                self.quote_owed(owed)
            );
        }
        format!(
            "[harness: owed] Before the message below, these earlier messages in this chat never \
             got an answer that is known to have arrived:\n{}Answer them along with this one, \
             each where it was written, unless they no longer need it. Don't mention the failure.",
            self.quote_owed(owed)
        )
    }

    /// What the turn that answers a chat's owed messages starts from.
    pub(super) fn owed_replay_brief(&self, owed: &[OwedMessage]) -> String {
        let now = self.now();
        let uncertain = owed.iter().any(uncertain_imessage);
        let mut brief = if uncertain {
            format!(
                "[harness: owed] Some replies may already be in the chat. {CHECK_IMESSAGE}\n{}",
                self.quote_owed(owed)
            )
        } else {
            format!(
                "[harness: owed] These messages in this chat never got an answer that is known to \
             have arrived: your turn on each failed, or its reply was lost. You are now running on build {}, which may have fixed the cause, so \
             answer them now, in your own voice, each where it was written and otherwise in one reply. Don't mention the \
             failure or quote any error there.\n{}",
                self.inner.config.build,
                self.quote_owed(owed)
            )
        };
        // What the agent sent there since, in case it already answered some other way.
        let since = owed.first().map_or(now, |m| m.received_at_ms);
        let sent: Vec<(u64, String)> = owed
            .last()
            .map(|m| {
                let p = &m.payload["params"];
                self.recent_sends(
                    super::LANDED,
                    p["transport"].as_str().unwrap_or_default(),
                    p["conversation_id"].as_str().unwrap_or_default(),
                    since,
                    super::RECENT_SENDS,
                )
            })
            .unwrap_or_default();
        if !sent.is_empty() {
            brief.push_str(
                "Since the oldest of them, you sent this chat (newest first); if that already \
                 answered them, reply NO_REPLY:\n",
            );
            for (at, text) in &sent {
                brief.push_str(&format!("- {}: {}\n", ago(now, *at), clip(text, 300)));
            }
        }
        let newest = owed.last().map_or(now, |m| m.received_at_ms);
        if uncertain {
            brief.push_str("Reply NO_REPLY unless you know a question still needs an answer.");
        } else if now.saturating_sub(newest) >= STALE_OWED_MS {
            brief.push_str(&format!(
                "The newest of them arrived {}: decide whether a reply still makes sense. If it \
                 doesn't, reply NO_REPLY.",
                ago(now, newest)
            ));
        } else {
            brief.push_str(
                "Answering is the default. Reply NO_REPLY only if a reply would really be out \
                 of place now.",
            );
        }
        brief
    }

    /// The agent was woken for answers that may not have arrived, and rested: it judged they did,
    /// so a later build doesn't ask again. A message whose turn failed stays owed.
    pub(super) fn settle_judged(&self, p: &InboundParams, turn: &str) {
        let owed = self.owed_here(p, turn);
        let replied = |m: &OwedMessage| m.last_error.as_deref() == Some(REPLY_UNCONFIRMED);
        // Settling a message also settles the ones before it.
        for m in owed.iter().take_while(|m| replied(m)) {
            let _ = self.inner.store.settle_owed(&m.inbound_key, self.now());
        }
    }

    /// For a recovery turn: the message that failed and the chat's other owed messages. A
    /// replay of owed messages has no message of its own, so its newest owed one stands in.
    pub(super) fn recovery_owed(&self, ctx: &Ctx<'_>) -> (String, Vec<OwedMessage>, bool) {
        let mut owed = self.owed_here(&ctx.job.params, &ctx.job.key);
        let check_first = ctx.check_imessage || owed.iter().any(uncertain_imessage);
        let p = &ctx.job.params;
        if is_owed_replay(&ctx.job.key)
            && let Some(newest) = owed.last()
        {
            let notes = self.take_notes(ctx, &conv_key(&p.transport, &p.conversation_id), &owed);
            let asked = notes + &outside::marked(p, message_text(&newest.payload));
            owed.pop();
            return (asked, owed, check_first);
        }
        (ctx.asked.clone(), owed, check_first)
    }

    /// The flag that says turn `inbound_key` failed on this build for a reason no retry fixes.
    fn failed_here_flag(&self, inbound_key: &str) -> String {
        format!("owed-failed-on:{}:{inbound_key}", self.inner.config.build)
    }

    /// Records that turn `inbound_key` failed on this build for a reason no retry fixes, so
    /// [`Self::replay_owed`] leaves it to a later build. An outage is not recorded: it passes
    /// on its own, and the next connect tries again.
    pub(super) fn note_failed_here(&self, inbound_key: &str) {
        let _ = self
            .inner
            .store
            .set_flag(&self.failed_here_flag(inbound_key), true, self.now());
    }

    /// Runs one turn per chat that owes messages and came through `sense_id`, on its newest
    /// owed message with the earlier ones as context, unless this build already tried that
    /// chat. A chat with another agent gets one for each person it passes on asks for. Returns how many it queued. Held while the agent or the sense is paused; a resume
    /// calls it again.
    pub fn replay_owed(&self, sense_id: &str) -> usize {
        if !self.is_connected(sense_id) {
            return 0;
        }
        let store = &self.inner.store;
        if self.holds_replays(sense_id) {
            return 0;
        }
        let now = self.now();
        let since = now.saturating_sub(OWED_WINDOW_MS);
        let read = store
            .forget_answers(since)
            .and_then(|_| match self.inner.copies.get() {
                Some(_) => store.owed_anywhere(since),
                // Nothing tells whether the other machine is still there.
                None => store.owed_inbound(since),
            });
        let chats = match read {
            Ok(chats) => chats,
            Err(e) => {
                self.alert("owed_replay_failed", sense_id, &e.to_string());
                return 0;
            }
        };
        let mut queued = 0;
        let mut ours = HashSet::new();
        for chat in chats.into_iter().flat_map(by_asker) {
            let Some(newest) = chat.newest() else {
                continue;
            };
            if newest.payload["sense_id"].as_str() != Some(sense_id) {
                continue;
            }
            // A chat with a turn queued or running answers its owed messages in that turn.
            let ck = conv_key(&chat.transport, &chat.conversation_id);
            let waits = |job: &super::Job| {
                conv_key(&job.params.transport, &job.params.conversation_id) == ck
            };
            // One queued just now for somebody else's ask leaves this one out.
            if !ours.contains(&ck)
                && (lock(&self.inner.convs).contains_key(&ck)
                    || lock(&self.inner.held).iter().any(waits))
            {
                continue;
            }
            // It failed on this build for a reason no retry fixes: it would fail the same way.
            if store
                .flag(&self.failed_here_flag(&newest.inbound_key))
                .unwrap_or(false)
            {
                continue;
            }
            let key = format!(
                "{OWED_REPLAY_PREFIX}{}:{}",
                self.inner.config.build, newest.inbound_key
            );
            let mut payload = newest.payload.clone();
            payload["key"] = json!(key);
            payload["came_from"] = json!(newest.machine);
            // It answers them all, so when they answer different messages no one place is right.
            let target = |payload: &Value| {
                serde_json::from_value(payload["params"].clone())
                    .ok()
                    .and_then(|p: InboundParams| reply_target(&p))
            };
            let newest_target = target(&newest.payload);
            if chat
                .messages
                .iter()
                .any(|m| target(&m.payload) != newest_target)
                && let Some(meta) = payload["params"]["transport_meta"].as_object_mut()
            {
                meta.insert(APART_META.into(), json!(true));
            }
            let recorded = store.record_inbound(
                &InboundEvent {
                    transport: &chat.transport,
                    idempotency_key: &key,
                    payload: &payload,
                },
                now,
            );
            if !matches!(recorded, Ok(InboundOutcome::Fresh { .. })) {
                continue;
            }
            // Paused while it was being recorded.
            if self.held_by_pause(&key, sense_id) {
                continue;
            }
            let Some(job) = self.replay_job(
                sense_id,
                ReplayTurn {
                    inbound_key: key.clone(),
                    transport: chat.transport.clone(),
                    payload,
                    attempts: 0,
                    last_started_ms: None,
                    last_error: None,
                    machine_id: None,
                },
            ) else {
                continue;
            };
            self.emit(
                "owed_replay",
                Level::Info,
                &[
                    ("key", json!(key)),
                    ("owed", json!(chat.messages.len())),
                    ("oldest_ms", json!(chat.oldest_ms())),
                ],
            );
            self.enqueue(job);
            ours.insert(ck);
            queued += 1;
        }
        queued
    }
}

/// Whether `key` is a turn that answers a chat's owed messages.
pub(super) fn is_owed_replay(key: &str) -> bool {
    key.starts_with(OWED_REPLAY_PREFIX)
}
