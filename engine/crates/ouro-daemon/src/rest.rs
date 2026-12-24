//! A per-turn tool: only the host can supply a tapback destination, or the call to hang up.

use crate::{Daemon, TurnRequest, push_line, recent_exchange};
use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Clock, Effect, Message, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::{Host, OWED_WINDOW_MS};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::ActionName;
use serde_json::json;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RestDecision {
    pub reason: String,
    /// Only a confirmed tapback, not merely the requested one.
    pub react: Option<String>,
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
    /// The phone call this turn is on. Whoever is on the line, the agent may leave it.
    call: Option<ReplyTo>,
    owed: String,
    decision: OnceLock<RestDecision>,
}

impl Rest {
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
            call: None,
            owed: String::new(),
            decision: OnceLock::new(),
        }
    }

    pub(crate) fn new(
        daemon: &Daemon,
        store: Arc<ArcStore>,
        req: &TurnRequest,
        key: &str,
        history: &[Message],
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
                    owed.push(format!("{who}: {text}"));
                }
            }
        }
        let owed = if owed.is_empty() {
            String::new()
        } else {
            let flat = owed
                .iter()
                .rev()
                .take(3)
                .map(|s| {
                    s.split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(180)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("; ");
            let line = format!(
                "still owed ({}): {}",
                owed.len(),
                daemon.redactor.redact(&neutralize_turn_context_tags(&flat))
            );
            push_line(evidence, &line);
            line
        };
        let host = daemon.sense_host();
        let on_call = |to: &ReplyTo| {
            let host = host.as_ref();
            host.is_some_and(|h| h.offers(&to.sense, ActionName::VoiceEndCall))
        };
        Self {
            call: req.reply_to.clone().filter(on_call),
            host,
            reply: req.reply_to.clone().filter(|_| req.trust >= Trust::Friend),
            owed,
            ..Self::local(
                store,
                daemon.clock.clone(),
                daemon.redactor.clone(),
                key.into(),
            )
        }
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

    fn react(&self, name: &str, trust: Trust) -> Result<(), String> {
        if trust < Trust::Friend {
            return Err("a tapback needs Friend trust".into());
        }
        let to = self.reply.as_ref().ok_or("no message to react to")?;
        self.host
            .as_ref()
            .ok_or("no sense connected")?
            .react_to_message(to, name, &self.key)
    }
}

impl ToolExecutor for Rest {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut args = json!({"type":"object","required":["reason"],"additionalProperties":false,
        "properties":{
            "reason":{"type":"string","minLength":1,"maxLength":160,"description":"Why stay quiet? For example: already answered, or they're off to bed."},
            "react":{"type":"string","description":"Optional tapback, such as heart, thumbs_up or laugh. No text fallback."}
        }});
        let mut about = String::from(
            "End the turn without a message. Call alone with a short reason when listening, someone else was asked, or the conversation has run its course. Before you rest in a live conversation, ask whether it is alive, not only whether you owe an answer: with a friend, something you're curious about or want to tell them is reason enough to speak. If a heartbeat finds nothing surprising, rest rather than inventing work. An owed answer stays visible. Optionally react to this message on a supported chat (Friend trust).",
        );
        if self.call.is_some() {
            about.push_str(" On this phone call, rest alone keeps the line open and listens. To end the call, include hang_up.");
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
        let Some(reason) = call.input["reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 160)
        else {
            return ToolOutcome::error("Call rest with a reason of 1 to 160 characters.");
        };
        if call.input.as_object().is_some_and(|args| {
            args.keys()
                .any(|k| !matches!(k.as_str(), "reason" | "react" | "hang_up"))
        }) {
            return ToolOutcome::error(
                "Use only reason, optional react and, on a phone call, hang_up. A tapback can only reach this message.",
            );
        }
        let reason = self
            .redactor
            .redact(&reason.split_whitespace().collect::<Vec<_>>().join(" "));
        let mut result = format!("rested: {}", reason.trim_end_matches('.'));
        let mut receipt = json!({"session":ctx.session_id, "reason":reason});
        if let Some(value) = call.input.get("react") {
            let Some(name) = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
            else {
                return ToolOutcome::error(
                    "Use a short reaction name such as heart, or omit react.",
                );
            };
            receipt["react"] = json!(self.redactor.redact(name));
            match self.react(name, ctx.trust) {
                Ok(()) => {
                    receipt["reacted"] = json!(true);
                    result.push_str(&format!("; reacted with {name}"));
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
        if !self.owed.is_empty() {
            receipt["owed"] = json!(self.owed);
            result.push_str(&format!("; {}", self.owed));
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
            via_hook: false,
        });
        ToolOutcome::ok(result)
    }
}
