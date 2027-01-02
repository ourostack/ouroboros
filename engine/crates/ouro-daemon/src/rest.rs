//! A per-turn tool: only the host can supply a tapback's chat, or the call to hang up.

use crate::proprioception::room_left::CanWait;
use crate::{
    Daemon, Delivered, TurnRequest, hands::tools, outbound_record::TakenSends, push_line,
    recent_exchange, resume, send_results,
};
use ouro_arc::{ArcStore, REPLY_UNCONFIRMED, SideEffectStatus};
use ouro_core::cut::cut;
use ouro_core::outside;
use ouro_core::redact::SecretRedactor;
use ouro_core::waiting::NO_WORD_YET;
use ouro_core::{
    CancelToken, Clock, Effect, Message, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_mind::now::{Piece, What};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::{Host, OWED_WINDOW_MS, Unanswered, split_headings};
use ouro_sense_host::identity;
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::{ActionName, InboundParams};
use serde::Deserialize as _;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Where the host is asked what has had no word.
    chat: Option<Chat>,
    reply: Option<ReplyTo>,
    /// The phone call this turn is on. Whoever is on the line, the agent may leave it.
    call: Option<ReplyTo>,
    /// Whether last words already failed to end it this turn.
    words_failed: AtomicBool,
    owed: Mutex<Vec<Owed>>,
    has_copies: bool,
    decision: OnceLock<RestDecision>,
}

/// The chat a turn answers, as the host knows it.
pub(crate) struct Chat {
    host: Host,
    transport: String,
    conversation_id: String,
}

impl Chat {
    pub(crate) fn of(daemon: &Daemon, req: &TurnRequest) -> Option<Self> {
        let to = req.reply_to.as_ref()?;
        Some(Self {
            host: daemon.sense_host()?,
            transport: req.transport.as_deref().unwrap_or(&to.sense).into(),
            conversation_id: to.conversation_id.clone(),
        })
    }

    pub(crate) fn unanswered(&self) -> Vec<Unanswered> {
        self.host.unanswered(&self.transport, &self.conversation_id)
    }

    fn answers_there(&self, id: &str, to: &str) -> bool {
        self.host
            .answers_there(&self.transport, &self.conversation_id, id, to)
    }
}

/// How much of a message is quoted to name it beside its id.
// 80 characters: this lane 12-28, ouroboros#4251's "a few of its words"; guess, not measured
const NAMED_CHARS: usize = 80;

/// A few words of `m` and its id, as the wait line and `rest` name it.
pub(crate) fn named(m: &Unanswered, redactor: &SecretRedactor) -> String {
    let words = excerpt(&m.text, NAMED_CHARS, redactor);
    let id = m.message_id.as_ref().map(|id| format!("message_id {id}"));
    let sent = m
        .unsure
        .then(|| "a reply may have arrived, so check the chat before sending again".to_string());
    let about: Vec<_> = id.into_iter().chain(sent).collect();
    match about.as_slice() {
        [] => format!("\"{words}\""),
        about => format!("\"{words}\" ({})", about.join("; ")),
    }
}

fn no_word_yet(left: &[Unanswered], redactor: &SecretRedactor) -> Option<String> {
    let left: Vec<_> = left.iter().map(|m| named(m, redactor)).collect();
    (!left.is_empty()).then(|| {
        format!(
            "{NO_WORD_YET} (leave any that need none): {}",
            left.join("; ")
        )
    })
}

fn excerpt(text: &str, chars: usize, redactor: &SecretRedactor) -> String {
    let text = redactor.redact(text);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    outside::closed(cut(
        &redactor.redact(&neutralize_turn_context_tags(&flat)),
        chars,
    ))
}

/// A reminder for this turn only. Nothing here settles the host's recovery journal.
#[derive(Clone)]
pub(crate) struct Owed {
    message_id: Option<String>,
    /// Every message a burst joined, by the headings the host gave them.
    joined: Vec<String>,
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
        who: &str,
        text: &str,
    ) -> Self {
        let (joined, text) = split_headings(text);
        let words = outside::unmarked(&text).trim();
        Self {
            message_id,
            joined,
            inbound_key,
            // The host joins a burst with newlines.
            ambiguous: words.contains('\n') || words.matches(['?', '？']).nth(1).is_some(),
            text: format!("{who}: {text}"),
            reply: Reply::None,
        }
    }

    fn excerpt(&self, redactor: &SecretRedactor) -> String {
        excerpt(&self.text, 180, redactor)
    }

    fn ids(&self) -> impl Iterator<Item = &String> {
        self.message_id.iter().chain(&self.joined)
    }

    fn is(&self, m: &Unanswered) -> bool {
        self.inbound_key.as_ref() == Some(&m.inbound_key)
            || (m.message_id.as_ref()).is_some_and(|id| self.ids().any(|own| own == id))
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
            // told: the count in its label, or how many more after the last
            .take(shown)
            .map(|m| m.excerpt(redactor))
            .collect::<Vec<_>>()
            .join("; ");
        let more = match count - shown {
            n if n > 0 && reply != Reply::None => format!("; and {n} more"),
            _ => String::new(),
        };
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
        lines.push((reply, format!("{label}: {flat}{more}")));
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
        let outcome = self.tools.execute_cancellable(call, ctx, cancel);
        if call.name == "send_message" {
            self.rest.note_send(
                &call.input,
                &outcome.content,
                outcome.is_error,
                Some((ctx, &call.id)),
            );
        }
        outcome
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

impl Rest {
    pub(crate) fn watch(self: &Arc<Self>, tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
        if self.reply.is_none()
            || self
                .owed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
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
    ) {
        let (Some(chat), Ok(to)) = (&self.reply, tools::destination(input)) else {
            return;
        };
        if to.sense != chat.sense || to.conversation_id != chat.conversation_id {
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
        owed.retain_mut(|m| {
            // A reply to another message in the same thread answers there too.
            let there = |own: &String| {
                let chat = self.chat.as_ref();
                chat.is_some_and(|chat| chat.answers_there(own, to.in_reply_to.unwrap_or_default()))
            };
            if let Some(id) = to.in_reply_to
                && !m.ids().any(|own| own == id)
                && !(confirmed && m.ids().any(there))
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
            chat: None,
            reply: None,
            call: None,
            words_failed: AtomicBool::new(false),
            owed: Mutex::default(),
            has_copies: false,
            decision: OnceLock::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        daemon: &Daemon,
        store: Arc<ArcStore>,
        req: &TurnRequest,
        key: &str,
        history: &[Message],
        continuing: Option<usize>,
        evidence: &mut String,
        can_wait: &mut CanWait,
    ) -> Self {
        let now = daemon.clock.now_ms();
        let prior = continuing
            .and_then(|i| history.get(i))
            .and_then(resume::turn_key);
        // A turn for a person another agent asked for owes only what that person asked.
        let heard = daemon
            .for_asker(req, prior.or(req.inbound_key.as_deref()))
            .map(|asker| {
                recent_exchange::heard_by(
                    req.trust.min(Trust::Friend),
                    req.reply_to.as_ref(),
                    history,
                    history.len(),
                    &TakenSends::of(history).read_for(Some(asker)),
                )
            });
        let asked_here = heard.as_deref().unwrap_or(history);
        let mut owed = Vec::new();
        if req.group.is_some() || req.reply_to.is_some() {
            let agent = &daemon.bundle().agent.name;
            let last_sent = (req.reply_to.as_ref())
                .and_then(|to| store.last_sent(&to.conversation_id, 0).ok().flatten());
            let before = &history[..continuing.unwrap_or(history.len())];
            if let Some(facts) = crate::room::facts(before, req, agent, now, last_sent) {
                push_line(evidence, &daemon.redactor.redact(&facts));
            }
            let (rhythm, questions) = recent_exchange::turn_taking(asked_here, req, agent, now);
            if !rhythm.is_empty() {
                let line = daemon.redactor.redact(&rhythm);
                // In a group it is part of how to talk there.
                let line = match req.group {
                    Some(_) => line.into(),
                    None => Piece::waits(line, What::Alive, 1, "its own messages show it"),
                };
                can_wait.push(evidence, vec![line]);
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
                let asker = req.asked_by.as_ref().map(identity::asker_key);
                for m in messages {
                    let p = &m.payload["params"];
                    let theirs = InboundParams::deserialize(p).map_or(true, |p| {
                        identity::asked_by(&p).as_ref().map(identity::asker_key) == asker
                    });
                    if !theirs {
                        continue;
                    }
                    let text = p["content_blocks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let who = match ouro_sense_host::relay::is_relay(&p["transport_meta"]) {
                        true => "another of your sessions",
                        false => p["sender_external_id"].as_str().unwrap_or("someone"),
                    };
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
                    let mut pending = Owed::new(id, Some(m.inbound_key), who, text);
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
        let chat = Chat::of(daemon, req);
        let mut left = chat.as_ref().map_or_else(Vec::new, Chat::unanswered);
        left.retain(|m| m.carried && !owed.iter().any(|owed| owed.is(m)));
        if let Some(line) = no_word_yet(&left, &daemon.redactor) {
            push_line(evidence, &line);
        }
        let journal = owed.split_off(questions);
        // The opening context stays as it was. For rest, reconstruct the questions before
        // this turn spoke, then apply only its own sends, even if another turn ran between tries.
        if let Some(id) = prior
            && req.reply_to.is_some()
            && let Some(start) = history.iter().position(|m| resume::turn_key(m) == Some(id))
        {
            owed = recent_exchange::at_opening(
                &asked_here[..=start],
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
            chat,
            reply: req.reply_to.clone().filter(|_| req.trust >= Trust::Friend),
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
                    rest.note_send(input, content, error, None);
                }
            }
        }
        rest
    }

    /// Ends the call after `last_words`, if there are any. An error leaves the line open, or in doubt.
    fn hang_up(&self, last_words: &str) -> Result<&'static str, String> {
        let (Some(call), Some(host)) = (&self.call, &self.host) else {
            return Err("You're not on a phone call, so there's nothing to hang up.".into());
        };
        let words = self.redactor.redact(last_words.trim());
        match host.end_call(&call.sense, &call.conversation_id, &words, "agent hung up") {
            Ok(true) if words.is_empty() => Ok("; you hung up without another word"),
            Ok(true) => Ok("; they heard your last words, then you hung up"),
            Ok(false) => Ok("; they had already hung up"),
            Err(e) => {
                if !words.is_empty() {
                    self.words_failed.store(true, Ordering::SeqCst);
                }
                Err(format!(
                    "{e}. To hear them, rest without hanging up. To try your last words again, give hang_up alone. To hang up without them, pass hang_up_silently: true."
                ))
            }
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

/// What `rest` takes. The last two are only for a phone call.
const FIELDS: [&str; 5] = ["reason", "react", "react_to", "hang_up", "hang_up_silently"];

impl ToolExecutor for Rest {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut args = json!({"type":"object","additionalProperties":false,
        "properties":{
            "reason":{"type":"string","description":"Why, in a few words your other sessions see."},
            "react":{"type":"string","description":"Tapback to leave, such as heart, thumbs_up or laugh."},
            "react_to":{"type":"string","description":"A message id. Default: the one that opened the turn."}
        }});
        let mut about = String::from(
            "End the turn without a message. Calls beside it run first; if one fails or needs approval, or a message comes, the turn goes on. With a friend, something you're curious about or want to tell them is reason enough to speak. Don't invent work for a quiet heartbeat.",
        );
        if self.call.is_some() {
            about.push_str(
                " On this phone call, rest keeps the line open and listens, unless you hang up.",
            );
            args["properties"]["hang_up"] = json!({"type":"string","description":"Ends this phone call. Give your last words, such as your goodbye: they hear all of it, then the line drops. A goodbye sent as a reply leaves the line open. Left out or blank, you stay on the line."});
            args["properties"]["hang_up_silently"] = json!({"type":"boolean","description":"true hangs up without another word, once they've heard what you're already saying; if they talk over that, the line stays open. For when your last words can't be spoken, or you've already said goodbye. Given with hang_up, your last words are tried first. Text you write beside this isn't said: put it in hang_up."});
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
        let reason = call.input["reason"].as_str().unwrap_or_default();
        if call
            .input
            .as_object()
            .is_some_and(|args| args.keys().any(|k| !FIELDS.contains(&k.as_str())))
        {
            return ToolOutcome::error(
                "Use only reason, react, react_to and, on a phone call, hang_up and hang_up_silently.",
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
        let last_words = match &call.input["hang_up"] {
            Value::Null => "",
            Value::String(words) => words.trim(),
            _ => return ToolOutcome::error("Give hang_up your last words, as text."),
        };
        let silently = match &call.input["hang_up_silently"] {
            Value::Null => false,
            Value::Bool(silently) => *silently,
            Value::String(blank) if blank.trim().is_empty() => false,
            _ => return ToolOutcome::error("hang_up_silently is true or false."),
        };
        // Some models fill every field, and a call cut off can't be taken back: a blank `hang_up`
        // isn't one.
        if !last_words.is_empty() || silently {
            // With both, the words are said, unless that has already failed.
            let give_up = silently && self.words_failed.load(Ordering::SeqCst);
            match self.hang_up(if give_up { "" } else { last_words }) {
                Ok(how) => result.push_str(how),
                Err(e) => return ToolOutcome::error(e),
            }
        } else if self.call.is_some() {
            result.push_str("; you didn't hang up");
        }
        let mut owed = self
            .owed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut left = (self.chat.as_ref()).map_or_else(Vec::new, Chat::unanswered);
        // Each message once: by its id, unless its answer may have arrived.
        left.retain(|m| !(owed.iter()).any(|owed| owed.reply == Reply::Unconfirmed && owed.is(m)));
        owed.retain(|owed| !left.iter().any(|m| owed.is(m)));
        let mut still = Vec::new();
        for (reply, line) in reminders(&owed, &self.redactor, false) {
            result.push_str(&format!("; {line}"));
            if reply == Reply::None {
                still.push(line);
            }
        }
        if let Some(line) = no_word_yet(&left, &self.redactor) {
            result.push_str(&format!("; {line}"));
            still.push(line);
        }
        if !still.is_empty() {
            receipt["owed"] = json!(still.join("; "));
        }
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
