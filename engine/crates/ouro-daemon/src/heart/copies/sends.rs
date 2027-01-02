//! What a copy sent to people outside the chat it was answering, recipient by recipient, so that
//! another copy can tell who has heard (#3757).
//!
//! Such a send goes into this copy's note before it goes out ([`Copies::before_send`]), and the
//! note then says how it went, from the send journal. A copy reading the note of one that went
//! quiet shows its agent, in the chat the sends were made from and nowhere else
//! ([`Copies::sends_from`]), which recipients have a receipt, which may have heard and that the
//! rest have no record. Nothing here sends anything again by itself; a send that may already
//! have gone is pointed out once before the agent repeats it ([`Copies::sent_elsewhere`]).
//!
//! A plain answer in the chat a turn answers waits for none of this.

use super::calls::is_abroad;
use super::{Copies, MINUTE, NOTE_WINDOW, NoReceipt, Note, lock, same_chat, same_session};
use crate::hands::outbound_record::{is_unconfirmed, sent_text};
use crate::hands::tools::{in_chat, sent_whole, text_only};
use crate::proprioception::{now_board::sender_of, receipts::RAN_MARK};
use ouro_arc::{SideEffectRecord, SideEffectStatus};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_sense_host::host::{TELLS, is_look};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// In the note before it went out, with no journal entry yet.
const PLANNED: &str = "planned";
/// Journaled and maybe going out now.
const TRYING: &str = "trying";
/// It has a receipt.
const SENT: &str = "sent";
/// It left, and its service hasn't said it arrived.
const UNCONFIRMED: &str = "unconfirmed";
/// It certainly never left.
const NOT_SENT: &str = "not_sent";
/// It is in that chat as a message to who is there, and the chat's own turn decides what is said.
const IN_CHAT: &str = "in_chat";
/// It may have left; nothing says so.
const UNKNOWN: &str = "unknown";

/// What `send_message` does about a send that may have arrived.
const ASKED_FIRST: &str = "Before `send_message` sends there again, it reads that chat where it can \
                           and tells you what it shows. Where it can't, say so in what you send, \
                           like \"in case this didn't reach you\"";
/// How many messages of a chat the agent is shown before it sends there again.
// 10: agent 2027-01-02, #6455, the one in doubt is among the first after it was announced; guess
const SHOWN: usize = 10;

/// One send to one recipient, as a note carries it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Sent {
    /// The send's idempotency key.
    key: String,
    sense: String,
    /// The conversation it goes to.
    to: String,
    /// The session of the turn that made it: where it was asked for.
    from: String,
    state: String,
    at_ms: u64,
    /// The [`digest`] of its words, when they are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    said: Option<String>,
    /// The [`digest`] of its text alone, while its files may still be left behind. In the note
    /// too, for this copy may restart before it hears that they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

/// Tells one text from another without carrying it.
fn digest(said: &str) -> String {
    let hash = Sha256::digest(said.as_bytes());
    hash[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// How a send went, as the journal has it.
fn went(row: &SideEffectRecord) -> &'static str {
    match row.status {
        SideEffectStatus::Receipt if row.receipt.as_ref().is_some_and(only_handed) => IN_CHAT,
        SideEffectStatus::Receipt if row.receipt.as_ref().is_some_and(is_unconfirmed) => {
            UNCONFIRMED
        }
        SideEffectStatus::Attempted => TRYING,
        SideEffectStatus::Receipt => SENT,
        SideEffectStatus::Cleared => NOT_SENT,
        SideEffectStatus::Unknown => UNKNOWN,
    }
}

fn only_handed(receipt: &Value) -> bool {
    receipt["handed"] == true
}

impl Sent {
    pub(super) fn key(&self) -> &str {
        &self.key
    }

    /// Another agent may take only the text of a message with files. They then have the words
    /// alone, so the files are still to send and the words aren't.
    fn left_files(&mut self, message_id: &Value) {
        if text_only(&self.sense, message_id.as_str().unwrap_or_default())
            && let Some(text) = self.text.take()
        {
            self.said = Some(text);
        }
    }

    /// It may have reached them, and nothing says so yet.
    fn open(&self) -> bool {
        matches!(self.state.as_str(), PLANNED | TRYING | UNKNOWN)
    }
}

/// The send that `put` is the journal's row of, when `send_message` put it in a chat here.
fn brought_here(put: &Value) -> Option<Sent> {
    let params = &put["params"];
    let key = params["idempotency_key"].as_str()?;
    if !key.starts_with("tool:send_message:") || key.ends_with(TELLS) || is_look(key) {
        return None;
    }
    let from = sender_of(key).filter(|from| !is_abroad(from))?;
    let transport = params["transport"].as_str()?;
    let (_, text) = params["content_blocks"][0]["text"]
        .as_str()?
        .split_once('\n')?;
    // As they were sent, before they were files of this chat.
    let mut files = params["attachments"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for file in &mut files {
        let handle = file["handle"].as_str().unwrap_or_default();
        file["handle"] = handle.replacen(transport, "outbound", 1).into();
    }
    Some(Sent {
        key: key.into(),
        sense: put["sense_id"].as_str()?.into(),
        to: params["conversation_id"].as_str()?.into(),
        from: from.into(),
        state: IN_CHAT.into(),
        at_ms: params["sent_at"].as_u64()?,
        said: Some(digest(&sent_whole(text, &files))),
        text: None,
    })
}

fn ago(now: u64, at: u64) -> String {
    match now.saturating_sub(at) / MINUTE {
        0 => "just now".into(),
        1 => "1 minute ago".into(),
        m => format!("{m} minutes ago"),
    }
}

impl Copies {
    /// Puts a send of `text` to `sense` conversation `to`, made by a turn in session `from`, in
    /// this copy's note, and publishes the note before the send goes out. `said` is the text with
    /// its files. With no other copy around it only keeps the plan. An error says why the other
    /// copies don't know of it yet; the send goes anyway.
    pub(crate) fn before_send(
        &self,
        key: &str,
        sense: &str,
        to: &str,
        from: &str,
        text: &str,
        said: &str,
    ) -> Result<(), String> {
        let now = self.clock.now_ms();
        let words = sent_text(text, &[]);
        let alone = {
            let mut state = lock(&self.state);
            state.sending.entry(key.into()).or_insert_with(|| Sent {
                key: key.into(),
                sense: sense.into(),
                to: to.into(),
                from: from.into(),
                state: PLANNED.into(),
                at_ms: now,
                said: Some(digest(said)),
                text: (words != said).then(|| digest(&words)),
            });
            let first = state.noted_ms == 0;
            (state.alone(now) && state.unread.is_empty(), first)
        };
        let (alone, first) = alone;
        if alone {
            return Ok(());
        }
        // Until its first note this copy may not have read the one it left before a rebuild;
        // a note now would replace it. The beat carries the plan once it has read.
        if first {
            return Err("this copy hasn't read the others' notes yet".into());
        }
        let published = self.publish(false);
        if let Err(why) = &published {
            self.log.emit(
                TelemetryEvent::new("copies", "send_unannounced", Level::Warn, now)
                    .attr("sense", sense)
                    .attr("message", why.as_str()),
            );
        }
        published
    }

    /// A send [`Self::before_send`] announced, `key`, is over: the next note says how it went,
    /// and goes out now. One that `failed` before the journal had it never left, and is dropped.
    pub(crate) fn after_send(&self, key: &str, failed: bool) {
        if failed && matches!(self.store.get_side_effect(key), Ok(None)) {
            lock(&self.state).sending.remove(key);
        }
        self.kick();
    }

    /// Whether this copy has told of the send `key`, so that making it again is another try.
    pub(crate) fn announced(&self, key: &str) -> bool {
        lock(&self.state).sending.contains_key(key)
    }

    /// The send `key`, announced here, was left to another machine, which answered `said`.
    pub(crate) fn after_send_elsewhere(&self, key: &str, said: &Result<String, NoReceipt>) {
        let receipt: Value = match said {
            Ok(receipt) => serde_json::from_str(receipt).unwrap_or_default(),
            Err(e) if e.never_sent => return self.after_send(key, true),
            Err(_) => Value::Null,
        };
        if let Some(send) = lock(&self.state).sending.get_mut(key) {
            send.state = if receipt.is_null() {
                UNKNOWN
            } else if only_handed(&receipt) {
                IN_CHAT
            } else if receipt["confirmed"] == false {
                UNCONFIRMED
            } else {
                SENT
            }
            .into();
            send.left_files(&receipt["message_id"]);
        }
        self.kick();
    }

    /// The send `key`, announced here, turned out to be the `earlier` one, so the next note says
    /// how that went, and this copy made no other.
    pub(super) fn was_earlier(&self, key: &str, earlier: &str) {
        let sending = &mut lock(&self.state).sending;
        if let Some(mut send) = sending.remove(key) {
            // The journal says more, unless it couldn't be kept there.
            send.state = UNKNOWN.into();
            send.key = earlier.into();
            sending.insert(earlier.into(), send);
        }
    }

    /// The send `key`, announced here, is in that chat now.
    pub(crate) fn after_handing(&self, key: &str) {
        if let Some(send) = lock(&self.state).sending.get_mut(key) {
            send.state = IN_CHAT.into();
        }
        self.kick();
    }

    /// The sends this copy announced lately, each as the journal now has it.
    pub(super) fn sends_here(&self, now: u64) -> Vec<Sent> {
        let since = now.saturating_sub(NOTE_WINDOW);
        let planned: Vec<Sent> = {
            let mut state = lock(&self.state);
            state.sending.retain(|_, s| s.at_ms >= since);
            state.sending.values().cloned().collect()
        };
        let mut sends: Vec<Sent> = planned
            .into_iter()
            .map(|mut s| {
                match self.store.get_side_effect(&s.key) {
                    // Planned here just now, put in its chat, or from before this copy's store was
                    // rebuilt.
                    Ok(None) => {}
                    // Whatever was sending it before a restart isn't any more.
                    Ok(Some(r))
                        if r.status == SideEffectStatus::Attempted && s.state == UNKNOWN => {}
                    Ok(Some(r)) => {
                        s.state = went(&r).into();
                        if let Some(receipt) = &r.receipt {
                            s.left_files(&receipt["external_message_id"]);
                        }
                    }
                    // Unread, it may have gone.
                    Err(_) => s.state = UNKNOWN.into(),
                }
                s
            })
            .collect();
        sends.sort_by(|a, b| (a.at_ms, &a.key).cmp(&(b.at_ms, &b.key)));
        sends
    }

    /// The sends this copy made before it restarted: those its own last note among `notes` told
    /// of, and those of the last day in the journal, since a copy that was alone publishes few
    /// notes. One that was on its way then may have arrived. One made here for another machine is
    /// that machine's to tell: told from here too, it would refuse that machine's next try.
    pub(super) fn sends_before(&self, notes: &[Note], now: u64) -> Vec<Sent> {
        let own = notes.iter().filter(|n| n.machine == self.place.machine);
        let since = now.saturating_sub(NOTE_WINDOW);
        let unread = |e: ouro_arc::ArcError| {
            self.log.emit(
                TelemetryEvent::new("copies", "sends_not_recovered", Level::Warn, now)
                    .attr("message", e.to_string()),
            );
        };
        // First, since the note may be from before it was in its chat.
        let brought = self.store.brought_since(since);
        let brought = brought.map_err(unread).unwrap_or_default();
        let mut sends: Vec<Sent> = brought.iter().filter_map(brought_here).collect();
        sends.extend(own.flat_map(|n| n.sends.iter().flatten().cloned()));
        let journal = self.store.sends_since("tool:send_message:", since);
        let journal = journal.map_err(unread).unwrap_or_default();
        sends.extend(journal.into_iter().filter_map(|(row, payload)| {
            let word = |name: &str| payload[name].as_str();
            let (sense, to) = (word("transport")?, word("conversation_id")?);
            let from = sender_of(&row.idempotency_key)?;
            let files = payload["attachments"].as_array();
            let files = files.map(Vec::as_slice).unwrap_or_default();
            let text = word("text").unwrap_or_default();
            let text = text.split(RAN_MARK).next().unwrap_or_default();
            (!is_abroad(from) && !in_chat(from, sense, to)).then(|| Sent {
                key: row.idempotency_key.clone(),
                sense: sense.into(),
                to: to.into(),
                from: from.into(),
                state: went(&row).into(),
                at_ms: row.attempted_at_ms,
                said: Some(digest(&sent_whole(text, files))),
                text: (!files.is_empty()).then(|| digest(&sent_text(text, &[]))),
            })
        }));
        for s in sends.iter_mut().filter(|s| s.open()) {
            s.state = UNKNOWN.into();
        }
        sends
    }

    /// Whether another copy announced the send `key` and nothing says how it went.
    pub(super) fn leaves_open(&self, key: &str) -> bool {
        let state = lock(&self.state);
        state.peers.values().any(|p| {
            let mut sends = p.note.sends.iter().flatten();
            sends.any(|s| {
                s.key == key && s.open() && self.settled(&state, &p.note.machine, s).is_none()
            })
        })
    }

    /// How `send`, which the note of `machine` leaves open, went, if this copy has its receipt or
    /// another note says: whoever takes over a turn asks about what was sent for it.
    fn settled(&self, state: &super::State, machine: &str, send: &Sent) -> Option<String> {
        if let Ok(Some(row)) = self.store.get_side_effect(&send.key)
            && row.receipt.is_some()
            && went(&row) != UNKNOWN
        {
            return Some(went(&row).into());
        }
        let others = state.peers.values().filter(|p| p.note.machine != machine);
        let mut same = others
            .flat_map(|p| p.note.sends.iter().flatten())
            // One that never left there says nothing of another copy's try.
            .filter(|s| {
                s.key == send.key && matches!(s.state.as_str(), SENT | UNCONFIRMED | IN_CHAT)
            });
        same.next().map(|s| s.state.clone())
    }

    /// For a turn in the chat `sessions` name (a session as it came and as it is kept), what the
    /// other copies sent from that chat to anybody else lately, recipient by recipient. `None`
    /// when they sent nothing from there.
    pub fn sends_from(&self, sessions: &[&str]) -> Option<String> {
        self.sends_made_from(sessions, "this chat,")
    }

    /// [`Self::sends_from`] for a turn elsewhere, which knows that chat as `place`.
    pub(crate) fn sends_made_from(&self, sessions: &[&str], place: &str) -> Option<String> {
        let now = self.clock.now_ms();
        let here = |s: &Sent| {
            now.saturating_sub(s.at_ms) < NOTE_WINDOW
                && sessions.iter().any(|at| same_session(at, &s.from))
        };
        let state = lock(&self.state);
        let mut out = Vec::new();
        for peer in state.peers.values() {
            let sends = peer.note.sends.iter().flatten();
            let sends: Vec<&Sent> = sends.filter(|s| here(s)).collect();
            if sends.is_empty() {
                continue;
            }
            let name = &peer.note.name;
            let alive = peer.alive(now);
            // This turn has the work of a run there that stood still, so nothing is left to it.
            let taken = (sessions.iter()).any(|at| state.took_over(at, &peer.note.machine));
            let on_it = alive && !taken;
            let quiet = if alive { "stood still" } else { "went quiet" };
            let heard = ago(now, peer.moved_ms);
            out.push(if alive {
                format!("From {place} by your copy on {name} (heard {heard}):")
            } else {
                format!(
                    "From {place} by your copy on {name}, which went quiet (last heard \
                     {heard}):"
                )
            });
            for s in sends {
                let settled = s
                    .open()
                    .then(|| self.settled(&state, &peer.note.machine, s));
                let went = settled.flatten().unwrap_or_else(|| s.state.clone());
                let how = match (went.as_str(), on_it) {
                    (SENT, _) => "sent, with a receipt".to_string(),
                    (UNCONFIRMED, _) => "sent, but its service hasn't said it arrived. Don't send \
                                         it again"
                        .to_string(),
                    (NOT_SENT, _) => "never left".to_string(),
                    (IN_CHAT, _) => "in that chat, and what's said there is decided there. Don't \
                                     send it again"
                        .to_string(),
                    (UNKNOWN, true) => {
                        format!("may have arrived: {name} can't tell. {ASKED_FIRST}")
                    }
                    (_, true) => format!("going out on {name} now; leave it to that copy"),
                    (_, false) => format!(
                        "may have arrived: {name} {quiet} before it said how this went. \
                         {ASKED_FIRST}"
                    ),
                };
                let when = ago(now, s.at_ms);
                out.push(format!("- {} {}: {how} ({when})", s.sense, s.to));
            }
            out.push(format!(
                "Recipients not listed have no record of a send from {name}. None of these is \
                 sent again by itself; a step marked done is not a receipt."
            ));
        }
        (!out.is_empty()).then(|| out.join("\n"))
    }

    /// The sends another copy made to `sense` conversation `to` lately that had these words
    /// (`said`), or may have arrived, as the agent is told of them before it sends there too from
    /// a turn in `session`. A `guest` isn't told the machine's name. `None` when there are none.
    /// While two copies may be at work on what was asked in `session` at `asked_ms`, also what was
    /// sent from there since in other words: no two copies word one thing alike.
    pub(crate) fn sent_elsewhere(
        &self,
        session: &str,
        guest: bool,
        sense: &str,
        to: &str,
        said: &str,
        asked_ms: Option<u64>,
    ) -> Option<SentElsewhere> {
        let now = self.clock.now_ms();
        let said = digest(said);
        let state = lock(&self.state);
        let (mut keys, mut told) = (Vec::new(), Vec::new());
        let (mut unsure_since, mut wait) = (None, false);
        let in_words = |s: &Sent| s.said.as_ref().is_none_or(|there| *there == said);
        let for_it = |s: &Sent| {
            asked_ms.is_some_and(|asked| s.at_ms >= asked) && same_session(&s.from, session)
        };
        for peer in state.peers.values() {
            let there: Vec<&Sent> = (peer.note.sends.iter().flatten())
                .filter(|s| {
                    s.sense == sense
                        && same_chat(&s.to) == same_chat(to)
                        && now.saturating_sub(s.at_ms) < NOTE_WINDOW
                        && (s.open() && self.settled(&state, &peer.note.machine, s).is_none()
                            || matches!(s.state.as_str(), SENT | UNCONFIRMED | IN_CHAT)
                                && (in_words(s) || for_it(s)))
                })
                .collect();
            keys.extend(there.iter().map(|s| s.key.clone()));
            let who = if guest {
                "another copy of you".to_string()
            } else {
                format!("your copy on {}", peer.note.name)
            };
            let alive = peer.alive(now);
            let quiet = if alive { "stood still" } else { "went quiet" };
            // This turn has the work of a run there that stood still, so nothing is left to it.
            let taken = state.took_over(session, &peer.note.machine);
            let on_it = |s: &Sent| alive && !(taken && same_session(&s.from, session));
            let going = |s: &Sent| matches!(s.state.as_str(), PLANNED | TRYING);
            // When those that are `so` went, if any did.
            let when = |so: &dyn Fn(&Sent) -> bool| {
                let mut at = there.iter().filter(|s| so(s));
                let last = ago(now, at.next_back()?.at_ms);
                Some(match at.count() {
                    0 => last,
                    before => format!("{} times, the last {last}", before + 1),
                })
            };
            for (in_these, what) in [
                (true, "already sent this to this chat"),
                (
                    false,
                    "already wrote to this chat, in other words, for what was asked where you are,",
                ),
            ] {
                let so = |s: &Sent, state| s.state == state && in_words(s) == in_these;
                if let Some(when) = when(&|s| so(s, SENT)) {
                    told.push(format!("{who} {what} {when}, and it arrived."));
                }
                if let Some(when) = when(&|s| so(s, UNCONFIRMED)) {
                    told.push(format!(
                        "{who} {what} {when}; it left, but its service hasn't said it arrived."
                    ));
                }
            }
            let unsure = |s: &&&Sent| s.open() && !(going(s) && on_it(s));
            let since = there.iter().filter(unsure).map(|s| s.at_ms).min();
            unsure_since = unsure_since.into_iter().chain(since).min();
            for (in_these, what) in [
                (true, "already put this in this chat"),
                (
                    false,
                    "already put something in this chat, in other words, for what was asked where \
                     you are,",
                ),
            ] {
                if let Some(when) = when(&|s| s.state == IN_CHAT && in_words(s) == in_these) {
                    told.push(format!(
                        "{who} {what} {when}, and what's said there is decided there."
                    ));
                }
            }
            if let Some(when) = when(&|s| s.state == UNKNOWN && on_it(s)) {
                told.push(format!(
                    "{who} may already have sent to this chat {when}, and can't tell."
                ));
            }
            if let Some(when) = when(&|s| s.open() && !on_it(s)) {
                told.push(format!(
                    "{who} may already have sent to this chat {when}; it {quiet} before it said \
                     how that went."
                ));
            }
            if when(&|s| going(s) && on_it(s)).is_some() {
                wait = true;
                told.push(format!(
                    "{who} is sending to this chat now; leave it to that copy."
                ));
            }
        }
        if keys.is_empty() {
            return None;
        }
        Some(SentElsewhere {
            keys,
            told: told.join(" Also, "),
            wait,
            unsure_since,
        })
    }
}

/// What other copies sent to a chat ([`Copies::sent_elsewhere`]).
pub(crate) struct SentElsewhere {
    pub(crate) keys: Vec<String>,
    told: String,
    /// One of them is going out now.
    pub(crate) wait: bool,
    /// When the first went of those nobody can say arrived, by the clock of the machine it went
    /// from. The chat itself may show them.
    pub(crate) unsure_since: Option<u64>,
}

impl SentElsewhere {
    /// What the agent is told in place of sending `said`. `chat` is what the chat shows from it
    /// since [`Self::unsure_since`], oldest first, or `None` where that can't be read. A `guest`
    /// isn't shown another chat's words.
    pub(crate) fn instead(&self, said: &str, chat: Option<&[String]>, guest: bool) -> String {
        let told = &self.told;
        let next = match (self.unsure_since, chat) {
            (None, _) if self.wait => "To send anyway, make the same call again.".to_string(),
            (None, _) => "To send it anyway, make the same call again.".to_string(),
            (Some(_), None) => "The chat can't be read from here, so nothing more can be found \
                                out. To send anyway, make the same call again with a few words \
                                added to say that it may be a repeat."
                .to_string(),
            (Some(_), Some([])) => "The chat was just read: it shows nothing from you since just \
                                    before then, so most likely that never arrived. To send yours, \
                                    make the same call again."
                .to_string(),
            (Some(_), Some(shown)) if shown.iter().any(|s| s.trim() == said) => {
                "The chat was just read: this same message is there, so most likely it arrived, \
                 and there is nothing left to send. Only if you mean to say it once more, make the \
                 same call again."
                    .to_string()
            }
            (Some(_), Some(_)) if guest => "The chat was just read: it shows messages from you \
                                            since then, but not in these words. To send anyway, \
                                            make the same call again."
                .to_string(),
            (Some(_), Some(shown)) => {
                let more = match shown.len().saturating_sub(SHOWN) {
                    0 => String::new(),
                    more => format!(" and {more} more after them"),
                };
                let first = &shown[..shown.len().min(SHOWN)];
                format!(
                    "The chat was just read. From you since just before then it shows, oldest \
                     first, {}{more}. If these already say what yours does, it arrived: don't send \
                     it again. Otherwise, to send yours, make the same call again.",
                    serde_json::json!(first)
                )
            }
        };
        format!("{}: {told} {next}", ouro_core::waiting::NOT_SENT_YET)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_send_message_put_in_a_chat_is_told_as_sent() {
        let put = |key: &str| {
            brought_here(&serde_json::json!({"sense_id": "teams", "params": {
                "idempotency_key": key, "transport": "teams", "conversation_id": "room",
                "sent_at": 1, "content_blocks": [{"type": "text", "text": "[brought]\nReady"}],
            }}))
        };
        let sent = put("tool:send_message:imessage:asker:turn:call").unwrap();
        assert_eq!((&*sent.from, &*sent.state), ("imessage:asker", IN_CHAT));
        assert_eq!(sent.said, Some(digest(&sent_whole("Ready", &[]))));
        for key in [
            "tool:send_message:imessage:asker:turn:call#refused",
            "tool:send_message:imessage:asker:turn:call#look",
            "tool:voice_call:imessage:asker:turn:call",
            "job:imessage:asker:turn:call",
        ] {
            assert!(put(key).is_none(), "{key}");
        }
    }

    #[test]
    fn an_old_reader_ignores_the_sends_and_a_new_one_reads_a_note_without_them() {
        let at = 1_800_000_000_000;
        let mut value = serde_json::json!({"machine": "studio", "name": "studio", "at_ms": at});
        let old: super::super::Note = serde_json::from_value(value.clone()).unwrap();
        assert!(old.sends.is_none());
        value["sends"] = serde_json::json!([Sent {
            key: "k".into(),
            sense: "teams".into(),
            to: "guest-01".into(),
            from: "imessage:asker".into(),
            state: PLANNED.into(),
            at_ms: at,
            said: None,
            text: None,
        }]);
        #[derive(Deserialize)]
        struct Old {
            machine: String,
        }
        assert_eq!(
            serde_json::from_value::<Old>(value).unwrap().machine,
            "studio"
        );
    }
}
