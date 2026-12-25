//! When the texts a person sends the agent show up on another of its Macs, to compare with when
//! they reached the agent.
//!
//! The copy whose iMessage sense is connected says in its note which addresses people text the
//! agent at. A copy on the Mac of someone who texts it there watches that one chat through
//! [`messages::watch_own_texts`] and says in its own note when each text was sent and when it
//! showed up, with no words. The first copy keeps those times, and doctor puts them next to how
//! late the same texts came in. It only measures: no turn starts and nothing is sent.

use super::*;

/// A text by its message id, which is the same on every machine: when it was sent, and when this
/// Mac's Messages showed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ShownText {
    id: String,
    sent_ms: u64,
    shown_ms: u64,
}

/// The texts another machine timed, by message id.
pub(crate) const KIND_SHOWN_ELSEWHERE: &str = "texts_shown_elsewhere";
/// How long a text's times stay in the note.
/// 1 h: Claude 12-25, after [`GONE`] a copy is no company; derived. A copy away for longer never
/// learns them, which only leaves a text out of the count.
const TOLD_FOR: u64 = GONE;
/// How long the first copy keeps the times.
/// 14 d: Slugger 12-25, so ten late spells can be compared; he counted 20 in the 14 days before.
/// Doctor's own day is not this.
const KEPT_FOR: u64 = 14 * 24 * 60 * MINUTE;
/// How long before a watch that ended, or found no chat, is tried again.
/// 1 min: Claude 12-25, each try reads the list of chats once; judgment, not measured.
const TRY_AGAIN: Duration = Duration::from_secs(60);

impl Copies {
    /// Where the person whose Mac this is can have texted the agent.
    fn addresses_elsewhere(&self) -> Vec<String> {
        let state = lock(&self.state);
        let notes = state.peers.values().map(|p| &p.note);
        let all: std::collections::BTreeSet<_> = notes.flat_map(|n| &n.addresses).collect();
        all.into_iter().cloned().collect()
    }

    /// Times texts until the reader ends, the addresses change or this copy stops. Says why it
    /// couldn't when it couldn't.
    pub fn time_texts(&self) -> Result<(), String> {
        let addresses = self.addresses_elsewhere();
        if addresses.is_empty() {
            return Ok(());
        }
        let Some(home) = (self.here)().messages_home else {
            return Ok(());
        };
        let over = || self.calls.stopped() || self.addresses_elsewhere() != addresses;
        messages::watch_own_texts(&home, &addresses, &over, &mut |id, sent_ms| {
            let shown_ms = self.clock.now_ms();
            lock(&self.state).shown.push(ShownText {
                id,
                sent_ms,
                shown_ms,
            });
        })
    }

    pub(super) fn keep_timing_texts(&self) {
        while !self.calls.stopped() {
            // Without a reader or a chat there is nothing to time, and doctor then says nothing.
            let _ = self.time_texts();
            let ended = Instant::now();
            while ended.elapsed() < TRY_AGAIN && !self.calls.stopped() {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    /// The times this copy's note tells.
    pub(super) fn shown_lately(&self, now: u64) -> Vec<ShownText> {
        let mut state = lock(&self.state);
        (state.shown).retain(|t| now.saturating_sub(t.shown_ms) < TOLD_FOR);
        state.shown.clone()
    }

    /// Keeps what the machine called `on` told, for [`KEPT_FOR`].
    pub(super) fn keep_shown(&self, on: &str, texts: Vec<ShownText>, now: u64) {
        let kind = KIND_SHOWN_ELSEWHERE;
        let new = texts.into_iter().filter(|t| {
            let known = self.store.get_record(kind, &t.id);
            known.is_ok_and(|known| known.is_none())
        });
        let mut kept_any = false;
        for t in new {
            let body = json!({"sent_ms": t.sent_ms, "shown_ms": t.shown_ms, "on": on});
            kept_any |= self.store.put_record(kind, &t.id, &body).is_ok();
        }
        if !kept_any {
            return;
        }
        for old in self.store.list(kind).unwrap_or_default() {
            let shown_ms = old.body["shown_ms"].as_u64().unwrap_or(0);
            if now.saturating_sub(shown_ms) >= KEPT_FOR {
                let _ = self.store.delete_record(kind, &old.id, old.generation);
            }
        }
    }
}
