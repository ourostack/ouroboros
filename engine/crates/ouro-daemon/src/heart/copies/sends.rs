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

use super::{Copies, MINUTE, NOTE_WINDOW, lock, same_chat};
use ouro_arc::SideEffectStatus;
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};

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
    /// The session of the turn that made it: where it was asked for.
    from: String,
    state: String,
    at_ms: u64,
}

impl Sent {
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
    /// Puts a send to `sense` conversation `to`, made by a turn in session `from`, in this copy's
    /// note, and publishes the note before the send goes out. With no other copy around it only
    /// keeps the plan. An error says why the other copies don't know of it yet; the send goes
    /// anyway.
    pub(crate) fn before_send(
        &self,
        key: &str,
        sense: &str,
        to: &str,
        from: &str,
    ) -> Result<(), String> {
        let now = self.clock.now_ms();
        let alone = {
            let mut state = lock(&self.state);
            state.sending.entry(key.into()).or_insert_with(|| Sent {
                key: key.into(),
                sense: sense.into(),
                to: to.into(),
                from: from.into(),
                state: PLANNED.into(),
                at_ms: now,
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
                let state = match self.store.get_side_effect(&s.key) {
                    Ok(None) => PLANNED,
                    Ok(Some(r)) => match r.status {
                        SideEffectStatus::Attempted => TRYING,
                        SideEffectStatus::Receipt => SENT,
                        SideEffectStatus::Cleared => NOT_SENT,
                        SideEffectStatus::Unknown => UNKNOWN,
                    },
                    // Unread, it may have gone.
                    Err(_) => UNKNOWN,
                };
                s.state = state.into();
                s
            })
            .collect();
        sends.sort_by(|a, b| (a.at_ms, &a.key).cmp(&(b.at_ms, &b.key)));
        sends
    }

    /// For a turn in the chat `sessions` name (a session as it came and as it is kept), what the
    /// other copies sent from that chat to anybody else lately, recipient by recipient. `None`
    /// when they sent nothing from there.
    pub fn sends_from(&self, sessions: &[&str]) -> Option<String> {
        let now = self.clock.now_ms();
        let here = |s: &Sent| {
            now.saturating_sub(s.at_ms) < NOTE_WINDOW
                && sessions
                    .iter()
                    .any(|at| same_chat(at) == same_chat(&s.from))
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

    /// When another copy sent, or may have sent, to `sense` conversation `to` lately: that send's
    /// key and what to tell the agent before it sends there too.
    pub(crate) fn sent_elsewhere(&self, sense: &str, to: &str) -> Option<(String, String)> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let mut found = None;
        for peer in state.peers.values() {
            let sends = peer.note.sends.iter().flatten();
            let mut there = sends.filter(|s| {
                s.sense == sense
                    && same_chat(&s.to) == same_chat(to)
                    && now.saturating_sub(s.at_ms) < NOTE_WINDOW
                    && (s.state == SENT || s.open())
            });
            let Some(s) = there.next_back() else {
                continue;
            };
            let name = &peer.note.name;
            let when = ago(now, s.at_ms);
            let note = if s.state == SENT {
                format!(
                    "not sent yet: your copy on {name} already sent to this chat {when}, and it \
                     arrived. Look at what it said there first. To send anyway, make the same \
                     call again."
                )
            } else if peer.alive(now) {
                format!(
                    "not sent yet: your copy on {name} is sending to this chat now; leave it to \
                     that copy. To send anyway, make the same call again."
                )
            } else {
                format!(
                    "not sent yet: your copy on {name} may already have sent to this chat \
                     {when}; it went quiet before it said how that went. Look in the chat first. \
                     To send anyway, make the same call again, and if it may be a repeat, say so."
                )
            };
            found = Some((s.key.clone(), note));
            if s.state == SENT {
                break;
            }
        }
        found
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
