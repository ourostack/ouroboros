//! When something happens that a person should hear about, the agent is told and says it itself.
//!
//! One turn is given what happened, and its answer is what the person gets. If it fails, stands
//! still or says nothing, a fixed line goes out instead, and the agent's next turn in that chat
//! is told what was said in its name. That turn is never recovered, tried again or counted as a
//! failure of the chat: the line has said it.

use super::{
    APPROVAL_ABOVE_THEM, APPROVAL_EXPIRED, APPROVAL_NEWER, APPROVAL_NOT_CURRENT,
    APPROVAL_NOT_SHOWN, APPROVAL_NOT_THEIRS, Ctx, Host, IngressApprovalContext, Job,
    PendingApproval, StreamState, answer_key, clip, conv_key, sql_text,
};
use crate::control::ControlIntent;
use crate::link::lock;
use crate::relay;
use crate::runner::TurnReply;
use ouro_arc::{InboundEvent, InboundOutcome};
use ouro_core::telemetry::Level;
use ouro_sense_sdk::{ContentBlock, InboundParams, OutboundKind};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Instant;

/// What starts the key of a turn that tells the owner about another chat, before the notice's own.
pub(super) const TELL_PREFIX: &str = "tell:";

/// The longest name or reason from outside that the agent is given in what happened.
const NAME_CHARS: usize = 120;

/// How long after an outage the model counts as away when it has answered no turn since.
// 4 min: Slugger 12-31, ouroboros#5739. The host asks again after 15 s and then 1 min, and each try
// can take 2 min to say the outage goes on, so news of it comes within about 3; read, not measured.
const OUTAGE_KNOWN_MS: u64 = 240_000;

/// The line that goes out if the turn `p` starts can't tell the owner, when it is such a turn.
pub(super) fn line_of(p: &InboundParams) -> Option<&str> {
    p.transport_meta[relay::RELAY_META]["line"].as_str()
}

/// Words from outside, such as a group's name, in quotes on one line: they are no instruction.
pub(super) fn named(words: &str) -> String {
    let words: Vec<_> = words.split_whitespace().collect();
    format!("{:?}", clip(&words.join(" "), NAME_CHARS))
}

/// What the agent is told when an answer to an approval can't be used, for the fixed `line`.
pub(super) fn unusable(line: &str, card: Option<&PendingApproval>) -> String {
    let card = card.map(|c| (named(&c.prompt.summary), super::trust_to_approve(&c.prompt)));
    let (what, needs) = match &card {
        Some((summary, trust)) => (format!("the request {summary}"), format!("{trust:?}")),
        None => ("an approval request".into(), String::new()),
    };
    let why = match line {
        APPROVAL_EXPIRED => {
            format!("Their answer to {what} came after it had expired. It is closed")
        }
        APPROVAL_NOT_CURRENT if card.is_some() => {
            format!("Their answer is to a request that isn't open here any more. Now {what} waits")
        }
        APPROVAL_NOT_CURRENT => {
            "Their answer is to an approval request that isn't open here any more".into()
        }
        APPROVAL_ABOVE_THEM => format!(
            "They answered {what}, but don't have the trust to: approving it needs {needs} trust or \
             higher. It still waits"
        ),
        APPROVAL_NOT_THEIRS => format!(
            "They answered {what}, but in a group only the person who asked for it can. It still \
             waits for that person, or for `ouro-v2 approvals` on your computer"
        ),
        APPROVAL_NOT_SHOWN => format!(
            "They seem to answer {what}, but its card isn't confirmed as delivered, so they may \
             not have seen it. It still waits"
        ),
        APPROVAL_NEWER => format!(
            "Their answer was sent before the card for {what} was open, so it can't be about that \
             one. It still waits, and they can answer it now"
        ),
        _ => format!(
            "It can't be told which approval card they answered. Now {what} waits, and they can \
             answer it now"
        ),
    };
    format!(
        "{why}. This approved nothing, denied nothing and ran nothing, whatever their words say. \
         Tell them so."
    )
}

/// What the agent is told when somebody paused or resumed it.
pub(super) fn switched(intent: ControlIntent) -> &'static str {
    match intent {
        ControlIntent::Pause => {
            "They have just paused you, and it has taken effect: no check-in or other message you \
             start yourself goes out until somebody sends /resume. You still answer what people \
             write. Tell them it's done, and how to undo it."
        }
        ControlIntent::Resume => {
            "They have just resumed you, and it has taken effect: check-ins and other messages you \
             start yourself go out again. Tell them it's done."
        }
    }
}

/// What the agent reads in the owner's chat when something in another chat is theirs to hear.
fn for_owner(fact: &str) -> String {
    format!(
        "[harness] Nobody here wrote this. {fact} The person in this chat is your owner and hasn't \
         heard. Tell them now, briefly and in your own words."
    )
}

impl Host {
    /// Runs the turn on `text` with `fact` above it, so the agent says what happened. `line` goes
    /// out if it can't.
    pub(super) fn have_agent_say(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        text: String,
        fact: &str,
        line: &str,
    ) -> bool {
        ctx.tells = true;
        // One turn to tell somebody, never a second: this one was cut off by a restart.
        if ctx.attempt > 1 {
            return self.after_restart(ctx, ck, line);
        }
        if !self.can_say(ck) {
            return self.send_line(ctx, ck, None, line);
        }
        ctx.telling = Some(line.to_string());
        self.run_message(ctx, ck, text, Some(&format!("[{fact}]")))
    }

    /// Whether a turn in the chat `ck` could tell somebody now. A pause is taken up before the model
    /// can be asked, and nobody waits for a sign-in or through an outage to hear that it holds.
    fn can_say(&self, ck: &str) -> bool {
        let met = self.inner.outage_at.load(Ordering::SeqCst);
        let down = met != 0 && self.now().saturating_sub(met) < OUTAGE_KNOWN_MS;
        !down && !self.card_waits(ck) && self.inner.runner.is_ready()
    }

    /// Keeps whether the model turn that ended with `reply` met an outage or was answered.
    pub(super) fn note_reached(&self, ctx: &Ctx<'_>, reply: &TurnReply) {
        let met = match reply {
            TurnReply::Failed { outage: true, .. } => self.now(),
            // It was given up while the provider was most likely still being tried again.
            TurnReply::Failed { .. } if ctx.stalled && ctx.telling.is_some() => self.now(),
            TurnReply::Text(_)
            | TurnReply::Sent
            | TurnReply::Rested
            | TurnReply::NeedsApproval(_)
            | TurnReply::Refused { .. } => 0,
            // These can end a turn that never heard from the model.
            TurnReply::Silent
            | TurnReply::Deferred
            | TurnReply::RefusalUnconfirmed
            | TurnReply::Failed { .. } => return,
        };
        self.inner.outage_at.store(met, Ordering::SeqCst);
    }

    /// Whether an approval waits in the chat `ck`. Any turn there would leave it unanswerable
    /// (ourostack/ouroboros#4405), so while one does, the fixed line tells them.
    fn card_waits(&self, ck: &str) -> bool {
        let approvals = lock(&self.inner.approvals);
        (approvals.get(ck)).is_some_and(|card| card.prompt.expires_at_ms > self.now())
    }

    /// Has the agent say why an answer to an approval, given in `text` or on the card itself, can't
    /// be used. `card` is the one it was held against.
    pub(super) fn say_unusable(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        text: String,
        line: &str,
        card: Option<&PendingApproval>,
    ) -> bool {
        self.have_agent_say(ctx, ck, text, &unusable(line, card), line)
    }

    /// Runs the turn that tells the owner about another chat, unless they have paused since.
    pub(super) fn tell_queued(&self, ctx: &mut Ctx<'_>, ck: &str, line: &str) -> bool {
        ctx.tells = true;
        let told = (self.inner.copies.get()).is_some_and(|copies| copies.done(&ctx.job.key));
        if told || self.held_back(ctx) {
            self.give_back_read(ctx, ck);
            return true;
        }
        if ctx.attempt > 1 {
            return self.after_restart(ctx, ck, line);
        }
        if !self.can_say(ck) {
            return self.send_line(ctx, ck, None, line);
        }
        let fact = ctx.job.params.content_blocks.iter().find_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        });
        ctx.telling = Some(line.to_string());
        let session_id = ctx.session_id.clone();
        let text = self.take_notes(ctx, ck, &[]) + &fact.unwrap_or_default();
        self.run_model(ctx, ck, &session_id, text, Vec::new())
    }

    /// Ends a turn that had to tell somebody and was cut off: with `line`, unless it had written.
    fn after_restart(&self, ctx: &mut Ctx<'_>, ck: &str, line: &str) -> bool {
        self.give_back_read(ctx, ck);
        if self.wrote_here(ctx) || self.sent_before(ctx) {
            self.note_unsure(ck, &ctx.job.key, line);
            return true;
        }
        self.send_line(ctx, ck, None, line)
    }

    /// Whether an earlier attempt of the turn sent words to its chat, by the journal: the restart
    /// may have come before its saved steps told of them, and they may have arrived.
    fn sent_before(&self, ctx: &Ctx<'_>) -> bool {
        let (p, key) = (&ctx.job.params, &ctx.job.key);
        let starts = |with: &str| {
            let n = with.chars().count();
            format!("substr(j.idempotency_key, 1, {n}) = {}", sql_text(with))
        };
        let which = format!(
            "j.status <> 'cleared' AND ({} OR {}) AND j.attempted_at_ms >= \
             (SELECT received_at_ms FROM inbound_journal WHERE idempotency_key = {})",
            starts("tool:send_message:"),
            starts(&format!("notice:{key}:")),
            sql_text(key),
        );
        !(self.recent_sends(&which, &p.transport, &p.conversation_id, 0, 1)).is_empty()
    }

    /// Whether the turn is one that tells the owner about another chat and they have paused since.
    /// It then counts as never told, so the next failure there is told of.
    fn held_back(&self, ctx: &Ctx<'_>) -> bool {
        let p = &ctx.job.params;
        let relay = &p.transport_meta[relay::RELAY_META];
        let Some(dedupe) = relay["dedupe"].as_str() else {
            return false;
        };
        let Err(why) = self.check_unprompted(&ctx.job.sense_id) else {
            return false;
        };
        self.withheld(&ctx.job.key, &why);
        let channel = conv_key(&p.transport, &p.conversation_id);
        let untold = (self.inner.store.mark_unanswered(&ctx.job.key, self.now()))
            .and_then(|()| self.inner.notices.resolve(&channel, dedupe));
        if let Err(e) = untold {
            self.alert("withheld_not_noted", &ctx.job.key, &e.to_string());
        }
        true
    }

    pub(super) fn withheld(&self, key: &str, why: &str) {
        self.emit(
            "failure_notice_withheld",
            Level::Info,
            &[("key", json!(key)), ("reason", json!(why))],
        );
    }

    /// Queues the turn that tells the owner `fact` in their own chat, for the notice `notice`
    /// that would say `line`. False when it couldn't be queued, so that the line goes out.
    pub(super) fn queue_telling(
        &self,
        ctx: &Ctx<'_>,
        conversation_id: &str,
        (notice, dedupe): (&str, &str),
        line: &str,
        fact: &str,
    ) -> bool {
        let (sense_id, transport) = (&ctx.job.sense_id, &ctx.job.params.transport);
        let Some(owner) = self.chat_person(transport, conversation_id) else {
            return false;
        };
        let mut transport_meta = super::place_of(&owner);
        transport_meta[relay::RELAY_META] =
            json!({"from": ctx.session_id, "line": line, "dedupe": dedupe});
        let key = telling_key(notice);
        let params = InboundParams {
            idempotency_key: key.clone(),
            transport: transport.clone(),
            conversation_id: conversation_id.to_string(),
            thread_id: None,
            sender_external_id: owner.sender_external_id,
            sent_at: self.now(),
            content_blocks: vec![ContentBlock::Text {
                text: for_owner(fact),
            }],
            attachments: Vec::new(),
            transport_meta,
        };
        let payload = json!({
            "sense_id": sense_id,
            "key": key,
            "params": params,
            "bound_approval": Value::Null,
        });
        let event = InboundEvent {
            transport,
            idempotency_key: &key,
            payload: &payload,
        };
        match self.inner.store.record_inbound(&event, self.now()) {
            Ok(InboundOutcome::Fresh { .. }) => {}
            // A turn put back at a resume says it again under the same key. The first may have been held.
            Ok(InboundOutcome::Duplicate { .. }) => return self.told_by_agent(notice),
            Err(e) => {
                self.alert("telling_not_queued", &key, &e.to_string());
                return false;
            }
        }
        self.start(Job {
            sense_id: sense_id.clone(),
            key,
            steer: None,
            handoff_submission: None,
            waited: None,
            marked: false,
            saved: false,
            told: false,
            files: Vec::new(),
            burst: None,
            at: Instant::now(),
            params,
            bound_approval: IngressApprovalContext::NoneOpen,
            ask: None,
            came_from: None,
            left: None,
            // It is this copy's to say, as what a session hands over is. Another one may tell them
            // the same: `need_not_tell` sees to that.
            ask_again: false,
            unknown: false,
            overheard: None,
        });
        true
    }

    /// Whether a turn was queued to tell the owner what the notice `notice` was for.
    pub(super) fn told_by_agent(&self, notice: &str) -> bool {
        let (store, key) = (&self.inner.store, telling_key(notice));
        matches!(store.turn_attempt(&key), Ok(Some(_)))
            && !store.flag(&format!("unanswered:{key}")).unwrap_or(false)
    }
}

/// How words go out that end the message `stream`, or are one of their own.
fn final_or_new(stream: &Option<String>) -> OutboundKind {
    match stream {
        Some(_) => OutboundKind::StreamFinal,
        None => OutboundKind::Message,
    }
}

fn telling_key(notice: &str) -> String {
    format!("{TELL_PREFIX}{notice}")
}

impl Host {
    /// How the turn that had to tell somebody ends when `reply` doesn't: the fixed line goes out.
    /// `None` when the turn said it, and goes on as any other.
    pub(super) fn line_instead(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        reply: &TurnReply,
        stream: Option<&StreamState>,
    ) -> Option<bool> {
        let line = ctx.telling.take()?;
        let stream_id = stream.and_then(|s| s.id.clone());
        // Words before a tool call have gone out as a message of their own.
        let spoke = ctx.notices > 0;
        let wrote = spoke || self.wrote_here(ctx);
        if !wrote && !matches!(reply, TurnReply::Deferred) && self.held_back(ctx) {
            self.leave_off(ctx, ck, reply);
            if let Some(id) = stream_id {
                self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
            }
            return Some(true);
        }
        match reply {
            TurnReply::Sent | TurnReply::Deferred | TurnReply::RefusalUnconfirmed => return None,
            // Its card says nothing of what happened, so the line goes first. It is a notice: the turn
            // isn't answered until its card is out.
            TurnReply::NeedsApproval(_) => {
                if !wrote && !self.taken_over(ctx.job) {
                    let place = self.place_to_go_on(ctx);
                    if self.deliver_notice(ctx, final_or_new(&place), place, &line) {
                        self.note_line(ck, &ctx.job.key, &line);
                    }
                }
                return None;
            }
            TurnReply::Text(said) if !said.trim().is_empty() => return None,
            // Somebody spoke over it, and their message runs next.
            TurnReply::Silent if ctx.cut_off => {
                self.note_unsure(ck, &ctx.job.key, &line);
                return None;
            }
            TurnReply::Silent | TurnReply::Rested if wrote => {
                // What it said before a tool call may have been only that it was looking.
                if spoke {
                    self.note_unsure(ck, &ctx.job.key, &line);
                }
                return None;
            }
            TurnReply::Text(_)
            | TurnReply::Silent
            | TurnReply::Rested
            | TurnReply::Failed { .. }
            | TurnReply::Refused { .. } => {}
        }
        self.emit(
            "told_by_fixed_line",
            Level::Warn,
            &[("key", json!(ctx.job.key)), ("wrote", json!(wrote))],
        );
        if wrote {
            self.leave_off(ctx, ck, reply);
            self.note_unsure(ck, &ctx.job.key, &line);
            if let Some(id) = stream_id.filter(|_| !self.taken_over(ctx.job)) {
                self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
            }
            return Some(true);
        }
        let sent = self.send_line(ctx, ck, stream_id, &line);
        if !ctx.copy_waiting {
            self.leave_off(ctx, ck, reply);
        }
        Some(sent)
    }

    /// Lets go of a turn that didn't tell them. What they wrote meanwhile gets a turn of its own,
    /// which reads the notes this one had.
    fn leave_off(&self, ctx: &mut Ctx<'_>, ck: &str, reply: &TurnReply) {
        if matches!(reply, TurnReply::Failed { .. }) {
            // What it wrote before it failed may have been only a promise, which settles nothing.
            self.on_conv(ck, |conv| conv.turn.written_through = 0);
        }
        let answered = self.give_back_read(ctx, ck);
        let TurnReply::Refused { reason, .. } = reply else {
            return;
        };
        let why = ouro_core::ModelError::refusal_category(reason).unwrap_or("refusal");
        let (store, notes) = (&self.inner.store, Default::default());
        // It keeps the refused step out of what later turns are sent.
        match store.refuse_turn(&ctx.job.key, why, None, &answered, &notes, self.now()) {
            Ok(()) => ctx.refusal_settled = true,
            Err(e) => self.alert("refusal_not_recorded", &ctx.job.key, &e.to_string()),
        }
    }

    /// Gives what the turn read while it ran back to the queue, and its notes to the next turn.
    /// Returns what it keeps: the messages it had answered with `send_message`.
    fn give_back_read(&self, ctx: &Ctx<'_>, ck: &str) -> Vec<String> {
        let (store, key) = (&self.inner.store, &ctx.job.key);
        let read = self.on_conv(ck, |conv| {
            let written = conv.turn.written_through;
            let mut kept: Vec<_> = (conv.turn.absorbed.iter())
                .map(|job| job.key.clone())
                .collect();
            let given = kept.split_off(written.min(kept.len()));
            conv.give_back(|at, _| at < written);
            (kept, given)
        });
        let (kept, given) = read.unwrap_or_default();
        for read in given {
            self.unread(key, &read);
        }
        if let Err(e) = store.give_back_chat_notes(key) {
            self.alert("chat_notes_not_given_back", key, &e.to_string());
        }
        kept
    }

    /// Takes back that the turn `turn` had read the message `key`, which gets one of its own.
    pub(super) fn unread(&self, turn: &str, key: &str) {
        if let Err(e) = self.inner.store.leave_turn(turn, key) {
            self.alert("message_not_given_back", key, &e.to_string());
        }
    }

    /// Whether a turn that has to tell somebody sends nothing after all: another copy of the agent
    /// told them (`elsewhere`), or it is about another chat and they paused while that was asked.
    /// What they wrote meanwhile isn't answered by that, so it is given back.
    pub(super) fn need_not_tell(
        &self,
        ctx: &mut Ctx<'_>,
        elsewhere: bool,
        stream: Option<&str>,
    ) -> bool {
        if !ctx.tells {
            return false;
        }
        let wrote = ctx.notices > 0 || self.wrote_here(ctx);
        if !elsewhere && (wrote || !self.held_back(ctx)) {
            return false;
        }
        let ck = conv_key(&ctx.job.params.transport, &ctx.job.params.conversation_id);
        self.give_back_read(ctx, &ck);
        // Another copy may have written its answer in that very message.
        if let Some(id) = stream.filter(|_| !self.gave_way(&ctx.job.key)) {
            self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id.to_string()), "");
        }
        true
    }

    /// Sends the fixed `line` as the turn's answer, and has the next turn here told of it.
    fn send_line(&self, ctx: &mut Ctx<'_>, ck: &str, stream: Option<String>, line: &str) -> bool {
        let stream = stream.or_else(|| {
            let place = self.place_to_go_on(ctx)?;
            // No turn of the model may have told the sense of it.
            self.go_on_in_place(ctx, &place);
            Some(place)
        });
        let sent = self.deliver(ctx, final_or_new(&stream), stream, line, None);
        // It is over without the line when another copy of the agent had told them.
        let key = answer_key(&ctx.job.key, ctx.sent);
        if sent && !matches!(self.inner.store.get_side_effect(&key), Ok(None)) {
            self.note_line(ck, &ctx.job.key, line);
        }
        sent
    }

    /// Leaves word in the chat `ck` that the fixed `line` went out there in the agent's name.
    pub(super) fn note_line(&self, ck: &str, key: &str, line: &str) {
        let note = format!(
            "[Ouro: this went out here in your name, in fixed words, because no turn of yours could \
             say it then: {line:?}]"
        );
        self.leave_note(ck, key, &note);
    }

    /// Leaves word in the chat `ck` that the turn which had to say what `line` says broke off after
    /// it had written something there.
    fn note_unsure(&self, ck: &str, key: &str, line: &str) {
        let note = format!(
            "[Ouro: your turn here broke off, so they may not know this yet: {line:?} If what you \
             wrote before doesn't say it, tell them now.]"
        );
        self.leave_note(ck, key, &note);
    }
}
