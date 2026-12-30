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
use super::{Copies, MINUTE, NOTE_WINDOW, NoReceipt, Note, lock, place_in_line, same_chat};
use crate::hands::outbound_record::sent_text;
use crate::hands::tools::{in_chat, sent_whole, text_only};
use crate::proprioception::{now_board::sender_of, receipts::RAN_MARK};
use ouro_arc::{SideEffectRecord, SideEffectStatus, TurnStatus};
use ouro_core::exec::CancelToken;
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

/// How long the first in line waits for another copy to say what became of a send to the same
/// person: twice what one push to the remote may take there, and it gives way after that.
const SETTLES: Duration = Duration::from_secs(40);

/// In the note before it went out, with no journal entry yet.
const PLANNED: &str = "planned";
/// Journaled and maybe going out now.
const TRYING: &str = "trying";
/// It has a receipt.
const SENT: &str = "sent";
/// It certainly never left.
const NOT_SENT: &str = "not_sent";
/// It may have left; nothing says so.
const UNKNOWN: &str = "unknown";

/// One send to one recipient, as a note carries it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Sent {
    /// The send's idempotency key.
    key: String,
    sense: String,
    /// The conversation it goes to.
    to: String,
    /// The session it was asked for in ([`Copies::asked_in`]).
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
    /// The journal key of the turn running in that chat that was given it to say.
    #[serde(skip)]
    given_to: Option<String>,
}

/// Tells one text from another without carrying it.
fn digest(said: &str) -> String {
    let hash = Sha256::digest(said.as_bytes());
    hash[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// How a send went, as the journal has it.
fn went(row: &SideEffectRecord) -> &'static str {
    match row.status {
        // The other machine gave it to a turn to say, which is no proof it was said.
        SideEffectStatus::Receipt if row.receipt.as_ref().is_some_and(only_handed) => UNKNOWN,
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
        let from = &self.asked_in(from);
        let words = sent_text(text, &[]);
        let alone = {
            let mut state = lock(&self.state);
            state.sending.entry(key.into()).or_insert_with(|| Sent {
                key: key.into(),
                sense: sense.into(),
                to: to.into(),
                from: from.clone(),
                state: PLANNED.into(),
                at_ms: now,
                said: Some(digest(said)),
                text: (words != said).then(|| digest(&words)),
                given_to: None,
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

    /// The send `key`, announced here, gave way to another copy's and never left. That copy may be
    /// waiting to hear so before it sends, so it is told at once.
    pub(crate) fn gave_way(&self, key: &str) {
        lock(&self.state).sending.remove(key);
        if self.publish(false).is_err() {
            self.kick();
        }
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
            let sent = !receipt.is_null() && !only_handed(&receipt);
            send.state = if sent { SENT } else { UNKNOWN }.into();
            send.left_files(&receipt["message_id"]);
        }
        self.kick();
    }

    /// The send `key`, announced here, was given to the turn journaled as `turn` to say.
    pub(crate) fn after_handing(&self, key: &str, turn: String) {
        if let Some(send) = lock(&self.state).sending.get_mut(key) {
            send.given_to = Some(turn);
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
                    // Planned here just now, or from before this copy's store was rebuilt. Once
                    // the turn it was given to is over, it was said in that turn's own words or
                    // came back to the agent, and nothing here says which.
                    Ok(None) => {
                        let over = |turn: &String| {
                            let turn = self.store.turn_attempt(turn).ok().flatten();
                            turn.is_none_or(|t| {
                                !matches!(t.status, TurnStatus::Pending | TurnStatus::Running)
                            })
                        };
                        if s.given_to.as_ref().is_some_and(over) {
                            s.state = UNKNOWN.into();
                        }
                    }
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

    /// Whether the scheduled task `id` wrote, or may have written, to the chat it was asked in.
    pub(super) fn told_the_asker(&self, id: &str, now: u64) -> bool {
        self.sends_here(now).iter().any(|s| {
            let task = sender_of(&s.key).and_then(|from| from.strip_prefix("scheduled:"));
            task == Some(id) && (s.open() || s.state == SENT) && in_chat(&s.from, &s.sense, &s.to)
        })
    }

    /// The sends this copy made before it restarted: those its own last note among `notes` told
    /// of, and those of the last day in the journal, since a copy that was alone publishes few
    /// notes. One that was on its way then may have arrived. One made here for another machine is
    /// that machine's to tell: told from here too, it would refuse that machine's next try.
    pub(super) fn sends_before(&self, notes: &[Note], now: u64) -> Vec<Sent> {
        let own = notes.iter().filter(|n| n.machine == self.place.machine);
        let mut sends: Vec<Sent> = own
            .flat_map(|n| n.sends.iter().flatten().cloned())
            .collect();
        let since = now.saturating_sub(NOTE_WINDOW);
        let journal = self.store.sends_since("tool:send_message:", since);
        let journal = journal.unwrap_or_else(|e| {
            self.log.emit(
                TelemetryEvent::new("copies", "sends_not_recovered", Level::Warn, now)
                    .attr("message", e.to_string()),
            );
            Vec::new()
        });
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
                from: self.asked_in(from),
                state: went(&row).into(),
                at_ms: row.attempted_at_ms,
                said: Some(digest(&sent_whole(text, files))),
                text: (!files.is_empty()).then(|| digest(&sent_text(text, &[]))),
                given_to: None,
            })
        }));
        for s in sends.iter_mut().filter(|s| s.open()) {
            s.state = UNKNOWN.into();
        }
        sends
    }

    /// For a turn in the chat `sessions` name (a session as it came and as it is kept), what the
    /// other copies sent from that chat to anybody else lately, recipient by recipient. `None`
    /// when they sent nothing from there.
    pub fn sends_from(&self, sessions: &[&str]) -> Option<String> {
        let now = self.clock.now_ms();
        let asked: Vec<String> = sessions.iter().map(|s| self.asked_in(s)).collect();
        let carries_on = asked.iter().zip(sessions).any(|(asked, at)| asked != at);
        // A turn that carries on has none of this copy's own earlier sends in its history.
        let own = if carries_on {
            self.sends_here(now)
        } else {
            Vec::new()
        };
        let here = |s: &Sent| {
            now.saturating_sub(s.at_ms) < NOTE_WINDOW
                && asked.iter().any(|at| same_chat(at) == same_chat(&s.from))
        };
        let state = lock(&self.state);
        let mut out = Vec::new();
        let own: Vec<&Sent> = own.iter().filter(|s| here(s)).collect();
        if !own.is_empty() {
            out.push("Sent for that chat from this machine:".to_string());
        }
        for s in own {
            let how = match s.state.as_str() {
                SENT => "sent, with a receipt",
                NOT_SENT => "never left",
                _ => "may have arrived. Look in that chat before you send it again",
            };
            out.push(format!(
                "- {} {}: {how} ({})",
                s.sense,
                s.to,
                ago(now, s.at_ms)
            ));
        }
        for peer in state.peers.values() {
            let sends = peer.note.sends.iter().flatten();
            let sends: Vec<&Sent> = sends.filter(|s| here(s)).collect();
            if sends.is_empty() {
                continue;
            }
            let name = &peer.note.name;
            let alive = peer.alive(now);
            let heard = ago(now, peer.moved_ms);
            out.push(if alive {
                format!("Sent from this chat by your copy on {name} (heard {heard}):")
            } else {
                format!(
                    "Sent from this chat by your copy on {name}, which went quiet (last heard \
                     {heard}):"
                )
            });
            for s in sends {
                let how = match (s.state.as_str(), alive) {
                    (SENT, _) => "sent, with a receipt".to_string(),
                    (NOT_SENT, _) => "never left".to_string(),
                    (UNKNOWN, true) => format!(
                        "may have arrived: {name} can't tell. Look in that chat before you send \
                         it again"
                    ),
                    (_, true) => format!("going out on {name} now; leave it to that copy"),
                    (_, false) => format!(
                        "may have arrived: {name} went quiet before it said how this went. Look \
                         in that chat before you send it again. Where you can't look, say so in \
                         what you send, like \"in case this didn't reach you\""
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
    /// (`said`), or may have arrived: their keys, and what to tell the agent before it sends
    /// there too. `None` when there are none. Two copies never word a message alike, so for one
    /// job on both ([`Self::shares_job`]) any words from the chat it was asked in count.
    pub(crate) fn sent_elsewhere(
        &self,
        sense: &str,
        to: &str,
        said: &str,
        session: &str,
    ) -> Option<(Vec<String>, String)> {
        let now = self.clock.now_ms();
        let said = digest(said);
        let job = (self.shares_job(session)).then(|| self.asked_in(session));
        let same_job = |s: &Sent| {
            let job = job.as_deref();
            job.is_some_and(|job| same_chat(job) == same_chat(&s.from))
        };
        let mut other_words = false;
        let (mut keys, mut told) = (Vec::new(), Vec::new());
        let (mut look, mut wait) = (false, false);
        if let Some((turn, name)) = self.answered_after_all(session, sense, to) {
            keys.push(turn);
            look = true;
            told.push(format!(
                "your copy on {name} was only slow, and has since answered in this chat itself."
            ));
        }
        let state = lock(&self.state);
        for peer in state.peers.values() {
            let there: Vec<&Sent> = (peer.note.sends.iter().flatten())
                .filter(|s| {
                    s.sense == sense
                        && same_chat(&s.to) == same_chat(to)
                        && now.saturating_sub(s.at_ms) < NOTE_WINDOW
                        && (s.open()
                            || s.state == SENT
                                && (s.said.as_ref().is_none_or(|there| *there == said)
                                    || same_job(s)))
                })
                .collect();
            other_words |= there
                .iter()
                .any(|s| s.state == SENT && s.said.as_ref().is_some_and(|there| *there != said));
            keys.extend(there.iter().map(|s| s.key.clone()));
            let name = &peer.note.name;
            let alive = peer.alive(now);
            // When those in one of `states` went, if any did.
            let when = |states: &[&str]| {
                let mut at = there.iter().filter(|s| states.contains(&s.state.as_str()));
                let last = ago(now, at.next_back()?.at_ms);
                Some(match at.count() {
                    0 => last,
                    before => format!("{} times, the last {last}", before + 1),
                })
            };
            if let Some(when) = when(&[SENT]) {
                let what = if other_words {
                    "already wrote to this chat for the same job"
                } else {
                    "already sent this to this chat"
                };
                told.push(format!(
                    "your copy on {name} {what} {when}, and it arrived."
                ));
            }
            let unsure: &[&str] = if alive {
                &[UNKNOWN]
            } else {
                &[PLANNED, TRYING, UNKNOWN]
            };
            if let Some(when) = when(unsure) {
                look = true;
                told.push(if alive {
                    format!(
                        "your copy on {name} may already have sent to this chat {when}, and can't \
                         tell."
                    )
                } else {
                    format!(
                        "your copy on {name} may already have sent to this chat {when}; it went \
                         quiet before it said how that went."
                    )
                });
            }
            if alive && when(&[PLANNED, TRYING]).is_some() {
                wait = true;
                told.push(format!(
                    "your copy on {name} is sending to this chat now; leave it to that copy."
                ));
            }
        }
        if keys.is_empty() {
            return None;
        }
        let next = if look {
            "Look in the chat first. To send anyway, make the same call again, and if it may be a \
             repeat, say so."
        } else if wait {
            "To send anyway, make the same call again."
        } else {
            "To send it anyway, make the same call again."
        };
        Some((
            keys,
            format!("not sent yet: {} {next}", told.join(" Also, ")),
        ))
    }

    /// Whether the send `key`, just announced here for a job another copy may be on too, gives
    /// way to that copy's send to the same person, and what to tell the agent then. Both announce
    /// before they look, so at least one sees the other. The later in a fixed order gives way at
    /// once; the first waits to hear that it did, or that its send went. `known` are the sends
    /// the agent was told of and chose to follow with its own. With the word comes the other send,
    /// when the agent may still follow that one with its own.
    pub(crate) fn gives_way(
        &self,
        key: &str,
        session: &str,
        known: &[String],
        cancel: &CancelToken,
    ) -> Option<(String, Option<String>)> {
        let now = self.clock.now_ms();
        let mine = {
            let state = lock(&self.state);
            if state.alone(now) {
                return None;
            }
            state.sending.get(key)?.clone()
        };
        // Sent or tried before: this only asks again how it went.
        if !matches!(self.store.get_side_effect(key), Ok(None)) {
            return None;
        }
        if !self.may_share_job(session) {
            return None;
        }
        // Read after its own word is out: notes read before may not say yet that the job was
        // taken up.
        let connected = (self.here)().senses;
        let _ = self.read(&connected);
        if !self.shares_job(session) {
            return None;
        }
        let end = Instant::now() + SETTLES;
        let mut met: Option<(String, String)> = None;
        loop {
            let theirs = {
                let state = lock(&self.state);
                let now = self.clock.now_ms();
                let mut found = state.peers.values().flat_map(|p| {
                    let sends = p.note.sends.iter().flatten();
                    sends.map(move |s| (p, s))
                });
                found
                    .find(|(p, s)| match &met {
                        Some((machine, key)) => p.note.machine == *machine && s.key == *key,
                        None => {
                            p.alive(now)
                                && s.key != key
                                && !known.contains(&s.key)
                                && s.sense == mine.sense
                                && same_chat(&s.to) == same_chat(&mine.to)
                                && same_chat(&s.from) == same_chat(&mine.from)
                                && now.saturating_sub(s.at_ms) < NOTE_WINDOW
                                && s.state != NOT_SENT
                        }
                    })
                    .map(|(p, s)| ((p.note.machine.clone(), p.note.name.clone()), s.clone()))
            };
            let ((machine, name), send) = theirs.filter(|(_, s)| s.state != NOT_SENT)?;
            let gives = |how: &str| {
                let why = format!(
                    "not sent: your copy on {name} is on the same job and {how}. Leave this one to \
                     it and go on with what is left."
                );
                Some((why, None))
            };
            match send.state.as_str() {
                SENT => return gives("already wrote to this chat"),
                UNKNOWN => return gives("may already have written to this chat"),
                _ => {}
            }
            let first =
                place_in_line(&self.place.machine, &mine.to) < place_in_line(&machine, &mine.to);
            if !first {
                return gives("is writing to this chat now");
            }
            if cancel.is_cancelled() || Instant::now() >= end {
                let why = format!(
                    "not sent yet: your copy on {name} is on the same job and was about to write \
                     to this chat, but hasn't said how that went. Look in the chat first. If it \
                     isn't there, make the same call again."
                );
                return Some((why, Some(send.key)));
            }
            met = Some((machine, send.key));
            std::thread::sleep(Duration::from_millis(500));
            let _ = self.read(&connected);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            given_to: None,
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
