//! A per-turn tool: only the host can supply a tapback's chat, or the call to hang up.

use crate::{
    Daemon, Delivered, TurnRequest, hands::tools, push_line, recent_exchange, resume, send_results,
};
use ouro_arc::{ArcStore, REPLY_UNCONFIRMED, SideEffectStatus};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, Message, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::{Host, OWED_WINDOW_MS, split_headings};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::ActionName;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RestDecision {
    pub reason: String,
    /// Only a confirmed tapback, not merely the requested one.
    pub react: Option<String>,
    /// The message that tapback is on.
    #[serde(skip)]
    pub(crate) react_to: Option<String>,
    #[serde(skip)]
    pub(crate) via_hook: bool,
}

pub(crate) struct Rest {
    key: String,
    store: Arc<ArcStore>,
    redactor: Arc<SecretRedactor>,
    clock: Arc<dyn Clock>,
    host: Option<Host>,
    reply: Option<ReplyTo>,
    group: Option<ouro_sense_host::identity::GroupChat>,
    agent: String,
    beside: bool,
    /// The phone call this turn is on. Whoever is on the line, the agent may leave it.
    call: Option<ReplyTo>,
    owed: Mutex<Vec<Owed>>,
    has_copies: bool,
    decision: OnceLock<RestDecision>,
}

/// A reminder for this turn only. Nothing here settles the host's recovery journal.
pub(crate) struct Owed {
    message_id: Option<String>,
    /// Every message a burst joined, by the headings the host gave them.
    joined: Vec<String>,
    /// The chat thread this message was written in, when there is one.
    thread_id: Option<String>,
    inbound_key: Option<String>,
    text: String,
    ambiguous: bool,
    reply: Reply,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    None,
    Sent,
    Unconfirmed,
}

impl Owed {
    pub(crate) fn new(
        message_id: Option<String>,
        inbound_key: Option<String>,
        thread_id: Option<String>,
        who: &str,
        text: &str,
    ) -> Self {
        let (joined, text) = split_headings(text);
        Self {
            message_id,
            joined,
            thread_id,
            inbound_key,
            text: format!("{who}: {text}"),
            // The host joins a burst with newlines.
            ambiguous: text.trim().contains('\n') || text.matches(['?', '？']).nth(1).is_some(),
            reply: Reply::None,
        }
    }

    fn excerpt(&self, redactor: &SecretRedactor) -> String {
        let identity = self
            .message_id
            .as_deref()
            .map(|id| format!("message {id}"))
            .into_iter()
            .chain(
                self.thread_id
                    .as_deref()
                    .map(|thread| format!("in thread {thread}")),
            )
            .collect::<Vec<_>>()
            .join(" ");
        let identity = if identity.is_empty() {
            String::new()
        } else {
            format!("{identity}: ")
        };
        let text = redactor.redact(&format!("{identity}{}", self.text));
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let flat = redactor.redact(&neutralize_turn_context_tags(&flat));
        let chars = flat.chars().collect::<Vec<_>>();
        if chars.len() <= 180 {
            return flat;
        }
        let marker_start = flat.find("[REDACTED");
        let marker_end = marker_start
            .and_then(|start| flat[start..].find(']').map(|end| (start, start + end + 1)));
        if let Some((start, end)) = marker_end
            && end > 180
            && end - start < 180
        {
            let mut excerpt: String = chars.into_iter().take(180 - (end - start) - 1).collect();
            excerpt.push('…');
            excerpt.push_str(&flat[start..end]);
            return excerpt;
        }
        chars.into_iter().take(180).collect()
    }
}

/// Keep the opening line's budget across all kinds of reminder, after removing replies.
fn reminders(owed: &[Owed], redactor: &SecretRedactor, opening: bool) -> Vec<(Reply, String)> {
    let mut lines = Vec::new();
    let status = |m: &Owed| if opening { Reply::None } else { m.reply };
    let mut left = 3;
    let mut groups = [Reply::None, Reply::Unconfirmed, Reply::Sent]
        .into_iter()
        .map(|reply| (reply, owed.iter().filter(|m| status(m) == reply).count()))
        .filter(|(_, n)| *n > 0)
        .collect::<Vec<_>>()
        .into_iter();
    while let Some((reply, count)) = groups.next() {
        // Include at least one example of each kind we name.
        let shown = count.min(left - groups.len());
        left -= shown;
        let flat = owed
            .iter()
            .rev()
            .filter(|m| status(m) == reply)
            .take(shown)
            .map(|m| m.excerpt(redactor))
            .collect::<Vec<_>>()
            .join("; ");
        let label = match reply {
            Reply::None => format!("still owed ({count})"),
            Reply::Sent => {
                let which = if count == 1 { "this" } else { "these" };
                format!("You sent a message in this chat. If it answered {which}, do nothing")
            }
            Reply::Unconfirmed => {
                "Delivery unconfirmed. Check the chat before sending again".into()
            }
        };
        lines.push((reply, format!("{label}: {flat}")));
    }
    lines
}

/// Observe this turn's own sends before a post-tool hook can redact their receipts.
struct WatchSends {
    tools: Arc<dyn ToolExecutor>,
    rest: Arc<Rest>,
}

impl ToolExecutor for WatchSends {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        // A same-chat send replaces the final text. A different thread cannot take its place.
        if self.rest.beside
            && call.name == "send_message"
            && let Some(chat) = &self.rest.reply
            && let Ok(to) = tools::destination(&call.input)
            && to.sense == chat.sense
            && to.conversation_id == chat.conversation_id
            && to.in_reply_to != chat.in_reply_to.as_deref()
        {
            return ToolOutcome::error(format!(
                "Not sent: this side turn answers elsewhere in the chat. Reply with final text or use {}.",
                chat.arguments()
            ));
        }
        let outcome = self.tools.execute_cancellable(call, ctx, cancel);
        if call.name == "send_message" {
            self.rest.note_send(
                &call.input,
                &outcome.content,
                outcome.is_error,
                Some((ctx, &call.id)),
                None,
            );
        }
        outcome
    }
}

impl Rest {
    pub(crate) fn watch(self: &Arc<Self>, tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
        if self.reply.is_none()
            || (!self.beside
                && self
                    .owed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty())
        {
            return tools;
        }
        Arc::new(WatchSends {
            tools,
            rest: Arc::clone(self),
        })
    }

    fn note_send(
        &self,
        input: &Value,
        content: &str,
        error: bool,
        live: Option<(&ToolContext, &str)>,
        from_turn: Option<&str>,
    ) {
        let (Some(chat), Ok(to)) = (&self.reply, tools::destination(input)) else {
            return;
        };
        if to.sense != chat.sense || to.conversation_id != chat.conversation_id {
            return;
        }
        if error && content.to_ascii_lowercase().starts_with("not sent") {
            return;
        }
        let confirmed = if error {
            // A refused call has no attempt. A lost receipt can look like the same tool error.
            // A file's key needs its original bytes, and another copy may still have the call.
            let files = input["attachments"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            let key = live.and_then(|(ctx, id)| {
                let action = tools::action_id(ctx, id);
                if files || action.trim().is_empty() {
                    return None;
                }
                tools::sent_key(&ctx.session_id, action, input)
            });
            if let Some(key) = key {
                match self.store.get_side_effect(&key) {
                    Ok(None) if !self.has_copies => return,
                    Ok(Some(row)) if row.status == SideEffectStatus::Cleared => return,
                    _ => {}
                }
            }
            false
        } else {
            let receipt = serde_json::from_str::<Value>(content).ok();
            let delivered = receipt
                .as_ref()
                .and_then(|r| Delivered::from_receipt(input, r));
            if delivered
                .as_ref()
                .is_some_and(|d| !d.is_to(&chat.sense, &chat.conversation_id))
            {
                return;
            }
            // Without a turn-bound key a replay can belong to a previous turn.
            delivered.is_some()
                && (live.is_some_and(|(ctx, _)| ctx.action_key.is_some())
                    || !receipt.is_some_and(|r| r["replayed"] == true))
        };
        let mut owed = self.owed.lock().unwrap_or_else(PoisonError::into_inner);
        let answered_thread = if confirmed {
            to.in_reply_to.as_deref().and_then(|id| {
                owed.iter()
                    .find(|m| {
                        !m.ambiguous
                            && (m.message_id.as_deref() == Some(id)
                                || m.joined.iter().any(|joined| joined == id)
                                || m.thread_id.as_deref() == Some(id))
                    })
                    .and_then(|m| m.thread_id.clone())
            })
        } else {
            None
        };
        owed.retain_mut(|m| {
            if confirmed && answered_thread.is_some() && m.thread_id == answered_thread {
                return false;
            }
            if let Some(id) = to.in_reply_to
                && m.message_id.as_deref() != Some(id)
                && !m.joined.iter().any(|joined| joined == id)
            {
                return true;
            }
            if confirmed
                && to.in_reply_to.is_none()
                && from_turn.is_some_and(|turn| m.inbound_key.as_deref() != Some(turn))
            {
                return true;
            }
            // A top-level message may be a progress note. Even a linked reply identifies
            // a message, not which questions in it were answered.
            if confirmed && to.in_reply_to.is_some() && !m.ambiguous {
                return false;
            }
            if !confirmed {
                m.reply = Reply::Unconfirmed;
            } else if m.reply == Reply::None {
                m.reply = Reply::Sent;
            }
            true
        });
    }

    fn refresh_from_history(&self, session_id: &str) {
        let Ok(Some(saved)) = self.store.session_history_blob(session_id) else {
            return;
        };
        let Ok(history) = serde_json::from_str::<Vec<Message>>(&saved) else {
            return;
        };
        let Some((_, latest, end)) = resume::span(&history, &self.key) else {
            return;
        };
        let current = &history[latest..end];
        let mut applied_sends = 0;
        for end in 0..current.len() {
            let additions = recent_exchange::owed_in_history(
                &current[..=end],
                self.reply.as_ref(),
                self.group.as_ref(),
                &self.agent,
                self.clock.now_ms(),
            );
            {
                let mut owed = self.owed.lock().unwrap_or_else(PoisonError::into_inner);
                for message in additions {
                    let duplicate =
                        message.message_id.as_deref().is_some_and(|id| {
                            owed.iter().any(|m| m.message_id.as_deref() == Some(id))
                        }) || message.inbound_key.as_deref().is_some_and(|key| {
                            owed.iter().any(|m| m.inbound_key.as_deref() == Some(key))
                        });
                    if !duplicate {
                        owed.push(message);
                    }
                }
            }
            let sends = send_results(&current[..=end]).collect::<Vec<_>>();
            for (input, content, error) in sends.iter().skip(applied_sends) {
                self.note_send(input, content, *error, None, Some(&self.key));
            }
            applied_sends = sends.len();
        }
    }

    pub(crate) fn decision(&self, hooks: &ouro_core::hooks::Hooks) -> Option<RestDecision> {
        let mut choice = self.decision.get()?.clone();
        choice.via_hook = hooks.has_command(ouro_core::hooks::HookEvent::PostToolUse, "rest");
        Some(choice)
    }

    pub(crate) fn local(
        store: Arc<ArcStore>,
        clock: Arc<dyn Clock>,
        redactor: Arc<SecretRedactor>,
        key: String,
    ) -> Self {
        Self {
            store,
            clock,
            redactor,
            key,
            host: None,
            reply: None,
            group: None,
            agent: String::new(),
            beside: false,
            call: None,
            owed: Mutex::default(),
            has_copies: false,
            decision: OnceLock::new(),
        }
    }

    pub(crate) fn new(
        daemon: &Daemon,
        store: Arc<ArcStore>,
        req: &TurnRequest,
        key: &str,
        history: &[Message],
        continuing: Option<usize>,
        evidence: &mut String,
    ) -> Self {
        let now = daemon.clock.now_ms();
        let mut owed = Vec::new();
        if req.group.is_some() || req.reply_to.is_some() {
            let (rhythm, questions) =
                recent_exchange::turn_taking(history, req, &daemon.bundle().agent.name, now);
            if !rhythm.is_empty() {
                push_line(evidence, &daemon.redactor.redact(&rhythm));
            }
            owed = questions;
        }
        let questions = owed.len();
        if let Some(to) = &req.reply_to {
            let transport = req.transport.as_deref().unwrap_or(&to.sense);
            if let Ok(messages) = store.owed_in_chat(
                transport,
                &to.conversation_id,
                now.saturating_sub(OWED_WINDOW_MS),
            ) {
                for m in messages {
                    let p = &m.payload["params"];
                    let text = p["content_blocks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let who = p["sender_external_id"].as_str().unwrap_or("someone");
                    let text = if text.trim().is_empty() {
                        "[attachment]"
                    } else {
                        &text
                    };
                    let id = match &p["transport_meta"]["message_id"] {
                        Value::String(id) if !id.trim().is_empty() => Some(id.trim().to_string()),
                        Value::Number(id) => Some(id.to_string()),
                        _ => None,
                    };
                    let thread_id = p["thread_id"].as_str().map(str::to_string);
                    let mut pending = Owed::new(id, Some(m.inbound_key), thread_id, who, text);
                    if m.last_error.as_deref() == Some(REPLY_UNCONFIRMED) {
                        pending.reply = Reply::Unconfirmed;
                    }
                    owed.push(pending);
                }
            }
        }
        for (_, line) in reminders(&owed, &daemon.redactor, true) {
            push_line(evidence, &line);
        }
        let journal = owed.split_off(questions);
        // The opening context stays as it was. For rest, reconstruct the questions before
        // this turn spoke, then apply only its own sends, even if another turn ran between tries.
        let prior = continuing
            .and_then(|i| history.get(i))
            .and_then(resume::turn_key);
        if let Some(id) = prior
            && req.reply_to.is_some()
            && let Some(start) = history.iter().position(|m| resume::turn_key(m) == Some(id))
        {
            owed = recent_exchange::at_opening(
                &history[..=start],
                req,
                &daemon.bundle().agent.name,
                now,
            );
        }
        // A failed turn can also be in history. Only the journal knows delivery is uncertain.
        let recorded: HashSet<_> = journal
            .iter()
            .filter_map(|m| m.message_id.as_deref())
            .collect();
        let keys: HashSet<_> = journal
            .iter()
            .filter_map(|m| m.inbound_key.as_deref())
            .collect();
        owed.retain(|m| {
            m.message_id
                .as_deref()
                .is_none_or(|id| !recorded.contains(id))
                && m.inbound_key
                    .as_deref()
                    .is_none_or(|key| !keys.contains(key))
        });
        owed.extend(journal);
        let host = daemon.sense_host();
        let on_call = |to: &ReplyTo| {
            let host = host.as_ref();
            host.is_some_and(|h| h.offers(&to.sense, ActionName::VoiceEndCall))
        };
        let rest = Self {
            call: req.reply_to.clone().filter(on_call),
            host,
            reply: req.reply_to.clone().filter(|_| req.trust >= Trust::Friend),
            group: req.group.clone(),
            agent: daemon.bundle().agent.name.clone(),
            beside: req.beside.is_some(),
            owed: Mutex::new(owed),
            has_copies: daemon.copies().is_some(),
            ..Self::local(
                store,
                daemon.clock.clone(),
                daemon.redactor.clone(),
                key.into(),
            )
        };
        if let Some(id) = prior {
            for attempt in history
                .chunk_by(|_, next| resume::turn_key(next).is_none())
                .filter(|part| resume::turn_key(&part[0]) == Some(id))
            {
                for (input, content, error) in send_results(attempt) {
                    rest.note_send(input, content, error, None, Some(id));
                }
            }
        }
        rest
    }

    /// Ends the call after `last_words`. An error leaves the line open, or in doubt.
    fn hang_up(&self, last_words: &str) -> Result<&'static str, String> {
        let (Some(call), Some(host)) = (&self.call, &self.host) else {
            return Err("You're not on a phone call, so there's nothing to hang up.".into());
        };
        let words = self.redactor.redact(last_words.trim());
        match host.end_call(&call.sense, &call.conversation_id, &words, "agent hung up") {
            Ok(true) if words.is_empty() => Ok("; you hung up"),
            Ok(true) => Ok("; they heard your last words, then you hung up"),
            Ok(false) => Ok("; they had already hung up"),
            Err(e) => Err(format!(
                "{e}. To hear them, rest without hang_up. To try again, give hang_up your last words, or leave it empty to say nothing more."
            )),
        }
    }

    /// Reacts to message `on`, or the one the turn answers. Returns its id.
    fn react(&self, name: &str, on: &Value, trust: Trust) -> Result<String, String> {
        if trust < Trust::Friend {
            return Err("a tapback needs Friend trust".into());
        }
        let mut to = self.reply.clone().ok_or("no message to react to")?;
        // Some models fill every field, so a blank one names no message.
        if !on.is_null() && on.as_str().is_none_or(|id| !id.trim().is_empty()) {
            // A Telegram id can come as a number.
            let id = on.as_str().map(str::trim);
            to.message_id = Some(id.map_or_else(|| on.to_string(), Into::into));
        }
        self.host
            .as_ref()
            .ok_or("no sense connected")?
            .react_to_message(&to, name, &self.key)?;
        Ok(to.message_id.unwrap_or_default())
    }
}

impl ToolExecutor for Rest {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut args = json!({"type":"object","additionalProperties":false,
        "properties":{
            "reason":{"type":"string","description":"Why stay quiet, in a few words your other sessions see. For example: already answered, or they're off to bed."},
            "react":{"type":"string","description":"Optional tapback, such as heart, thumbs_up or laugh. No text fallback."},
            "react_to":{"type":"string","description":"The message the tapback goes on, by its id. Left out, it is the turn's `message_id`, not one that arrived later."}
        }});
        let mut about = String::from(
            "End the turn without a message. For when you are listening, someone else was asked, or the conversation is over. Calls beside it run first; if one fails or needs approval, or a message comes, the turn goes on so you can read it. Before you rest in a live conversation, ask whether it is alive, not only whether you owe an answer: with a friend, something you're curious about or want to tell them is reason enough to speak. If a heartbeat finds nothing surprising, rest rather than inventing work. An owed answer stays visible. Optionally react to a message on a supported chat (Friend trust).",
        );
        if self.call.is_some() {
            about.push_str(
                " On this phone call, rest without hang_up keeps the line open and listens.",
            );
            args["properties"]["hang_up"] = json!({"type":"string","description":"Ends this phone call. Give your last words, such as your goodbye: they hear all of it, then the line drops. A goodbye sent as a reply leaves the line open. Empty hangs up without another word, even while they talk."});
        }
        vec![ToolDescriptor::new("rest", about, args).with_effect(
            if self.reply.is_some() {
                Effect::Write
            } else {
                Effect::Read
            },
            false,
        )]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.refresh_from_history(&ctx.session_id);
        let reason = call.input["reason"].as_str().unwrap_or_default();
        if call.input.as_object().is_some_and(|args| {
            args.keys()
                .any(|k| !matches!(k.as_str(), "reason" | "react" | "react_to" | "hang_up"))
        }) {
            return ToolOutcome::error(
                "Use only reason, react, react_to and, on a phone call, hang_up.",
            );
        }
        let reason = self
            .redactor
            .redact(&reason.split_whitespace().collect::<Vec<_>>().join(" "));
        let mut result = match reason.trim_end_matches('.') {
            "" => "rested".to_string(),
            why => format!("rested: {why}"),
        };
        let mut receipt = json!({"session":ctx.session_id, "reason":reason});
        let react = &call.input["react"];
        if !react.is_null() && react.as_str().is_none_or(|name| !name.trim().is_empty()) {
            let Some(name) = react.as_str().map(str::trim).filter(|s| s.len() <= 64) else {
                return ToolOutcome::error(
                    "Use a short reaction name such as heart, or omit react.",
                );
            };
            receipt["react"] = json!(self.redactor.redact(name));
            match self.react(name, &call.input["react_to"], ctx.trust) {
                Ok(id) => {
                    receipt["reacted"] = json!(true);
                    result.push_str(&format!("; reacted with {name} to message {id}"));
                    receipt["react_to"] = json!(id);
                }
                Err(e) => {
                    receipt["reacted"] = json!(false);
                    result.push_str(&format!("; tapback not sent or unconfirmed: {e}"));
                }
            }
        }
        if let Some(value) = call.input.get("hang_up") {
            let Some(last_words) = value.as_str() else {
                return ToolOutcome::error("Give hang_up your last words, or an empty string.");
            };
            match self.hang_up(last_words) {
                Ok(how) => result.push_str(how),
                Err(e) => return ToolOutcome::error(e),
            }
        }
        let owed = self.owed.lock().unwrap_or_else(PoisonError::into_inner);
        for (reply, line) in reminders(&owed, &self.redactor, false) {
            if reply == Reply::None {
                receipt["owed"] = json!(line);
            }
            result.push_str(&format!("; {line}"));
        }
        drop(owed);
        receipt["call_id"] = json!(call.id);
        receipt["result"] = json!(self.redactor.redact(&result));
        if let Err(e) = self
            .store
            .record_rest(&self.key, &receipt, self.clock.now_ms())
        {
            return ToolOutcome::error(format!("Could not record rest: {e}"));
        }
        let _ = self.decision.set(RestDecision {
            reason,
            react: receipt["react"]
                .as_str()
                .filter(|_| receipt["reacted"] == true)
                .map(str::to_string),
            react_to: receipt["react_to"].as_str().map(str::to_string),
            via_hook: false,
        });
        ToolOutcome::ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{Role, waiting::Wait};
    use ouro_mind::prompt::attach_turn_context;

    #[test]
    fn rest_names_a_message_steered_during_a_tool_result() {
        let mut opening = attach_turn_context(
            &Message::user_text("I will check."),
            "time_utc: 2025-12-10T09:00:00Z\nsense: teams\nsender: Pat (friend_id: f-1)\ntrust: Friend",
        );
        opening.id = Some("turn:opening".into());
        let mut wait = Wait::since(0);
        wait.read_message("van-7".into(), Some("van-thread".into()));
        let history = [
            opening,
            Message {
                role: Role::User,
                content: vec![
                    ouro_core::ContentBlock::ToolResult {
                        tool_use_id: "t1".into(),
                        content: "tool finished".into(),
                        is_error: false,
                        cache_control: None,
                        media: Vec::new(),
                    },
                    ouro_core::ContentBlock::text(
                        "[message van-7, thread: van-thread, reply_to: van-thread]\nCan you tell me when the van arrives?",
                    ),
                ],
                id: None,
                read_notes: Vec::new(),
                wait: Some(wait),
                proactive_outbound: false,
                removed: None,
            },
        ];
        let owed = recent_exchange::owed_in_history(&history, None, None, "Blue", 0);
        let output = reminders(&owed, &SecretRedactor::new(), true);
        assert!(
            output[0].1.contains("message van-7 in thread van-thread"),
            "{}",
            output[0].1
        );
    }
}
