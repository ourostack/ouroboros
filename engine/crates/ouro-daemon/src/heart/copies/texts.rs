//! The texts a person sends the agent, as they show up on another of its Macs: when, to compare
//! with when they reached the agent, and the text itself when it hasn't.
//!
//! The copy whose iMessage sense is connected says in its note which addresses people text the
//! agent at. A copy on the Mac of someone who texts it there watches that one chat through
//! [`messages::watch_own_texts`] and says in its own note when each text was sent and when it
//! showed up, with no words. The first copy keeps those times, and doctor puts them next to how
//! late the same texts came in.
//!
//! Apple can deliver a text to that Mac in a second and to the agent's an hour later. So once a
//! text has been there for [`MISSING_AFTER`], that copy asks the first one by a call whether it
//! has it, and hands over its words if not. The first copy takes it in under the key its own
//! sense would have used, so whichever comes first is answered and the other starts nothing.
//! Only plain texts go: a photo handed over as its caption would be lost when it came.

use super::*;
use crate::hands::messages::{OwnText, same_address};
use ouro_core::{CancelToken, Trust};
use ouro_sense_sdk::{ContentBlock, InboundParams};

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

/// How long a text may take to reach the agent's own Mac before it is handed over.
/// 10 s: Claude 12-25, from one day's 231 texts there: none took between 5 and 10 s, and 24 took
/// longer. Over 14 days it would have handed over 68 of 1,265.
const MISSING_AFTER: u64 = 10_000;
/// How soon after it was sent a text must show up to be handed over.
/// 1 min: Claude 12-25, so a laptop that wakes doesn't hand over all it slept through; judgment.
const SHOWN_WITHIN: u64 = MINUTE;

impl Copies {
    /// Where the person whose Mac this is can have texted the agent.
    fn addresses_elsewhere(&self) -> Vec<String> {
        let state = lock(&self.state);
        let notes = state.peers.values().map(|p| &p.note);
        let all: std::collections::BTreeSet<_> = notes.flat_map(|n| &n.addresses).collect();
        all.into_iter().cloned().collect()
    }

    /// Times texts, and hands over those that need it, until the reader ends, the addresses change
    /// or this copy stops. Says why it couldn't when it couldn't.
    pub fn time_texts(&self) -> Result<(), String> {
        let addresses = self.addresses_elsewhere();
        if addresses.is_empty() {
            return Ok(());
        }
        let Some(home) = (self.here)().messages_home else {
            return Ok(());
        };
        let over = || self.calls.stopped() || self.addresses_elsewhere() != addresses;
        messages::watch_own_texts(&home, &addresses, &over, &mut |own| {
            let shown_ms = self.clock.now_ms();
            lock(&self.state).shown.push(ShownText {
                id: own.id.clone(),
                sent_ms: own.sent_ms,
                shown_ms,
            });
            let in_time = shown_ms.saturating_sub(own.sent_ms) < SHOWN_WITHIN;
            if in_time
                && own.words.is_some()
                && !own.from.is_empty()
                && let Some(daemon) = self.calls.daemon()
            {
                // The watch goes on meanwhile.
                std::thread::spawn(move || {
                    if let Some(copies) = daemon.copies() {
                        copies.see_it_there(&own, shown_ms);
                    }
                });
            }
        })
    }

    /// Waits until `at_ms`. Whether this copy still runs then.
    fn rests_until(&self, at_ms: u64) -> bool {
        while self.clock.now_ms() < at_ms && !self.calls.stopped() {
            std::thread::sleep(Duration::from_millis(200));
        }
        !self.calls.stopped()
    }

    /// Sees that the agent's own Mac has `text`, which showed up here at `shown_ms`. It tries
    /// again while that Mac can't be asked, for as long as a text's times are told.
    fn see_it_there(&self, text: &OwnText, shown_ms: u64) {
        let mut next = shown_ms.saturating_add(MISSING_AFTER);
        while self.rests_until(next) && next.saturating_sub(shown_ms) < TOLD_FOR {
            let Err(why) = self.hand_over_if_missing(text) else {
                return;
            };
            let now = self.clock.now_ms();
            self.log.emit(
                TelemetryEvent::new("copies", "text_not_handed_over", Level::Warn, now)
                    .attr("id", text.id.as_str())
                    .attr("error", why),
            );
            next = now.saturating_add(TRY_AGAIN.as_millis() as u64);
        }
    }

    /// Asks the machine that has the address `text` went to whether it has it, by its id alone,
    /// and only when it doesn't sends the words.
    fn hand_over_if_missing(&self, text: &OwnText) -> Result<(), String> {
        let (to, name) = {
            let (state, now) = (lock(&self.state), self.clock.now_ms());
            let takes = |p: &&Peer| {
                let mut at = p.note.addresses.iter();
                p.alive(now) && p.note.takes_texts && at.any(|a| same_address(a, &text.to))
            };
            let peer = state.peers.values().find(takes);
            let peer = peer.ok_or("no machine that has that address can be asked")?;
            (peer.note.machine.clone(), peer.note.name.clone())
        };
        let ask = |input: Value| {
            let (tool, cancel) = (For::TakeText, CancelToken::new());
            // It decides itself whose text it is, and what they may ask.
            self.in_session_on(
                tool,
                (&to, &name),
                "",
                "texts",
                Trust::Stranger,
                &input,
                &cancel,
            )
            .map_err(|e| e.why)
        };
        if ask(json!({"id": text.id}))?["has"] == true {
            return Ok(());
        }
        ask(json!({
            // It waits there until this one is connected.
            "sense": "imessage",
            "id": text.id,
            "sent_ms": text.sent_ms,
            "from": text.from,
            "thread": text.thread,
            "words": text.words,
        }))
        .map(|_| ())
    }

    /// Answers the machine `by`: whether the text `asked` names has come here, by its own way or
    /// by an earlier call. One that hasn't, and has its words with it, comes in now, as the same
    /// person's in the chat they last wrote in.
    pub(super) fn take_text(
        &self,
        host: Option<&Host>,
        by: &str,
        asked: &Value,
    ) -> Result<String, String> {
        let says = |key: &str| asked[key].as_str().filter(|s| !s.is_empty());
        let id = says("id").ok_or("the text has no id")?;
        // As the iMessage sense names it.
        let key = format!("bb:msg:{id}");
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let came = (self.store).find_payload(sql, &[&format!("imessage:imessage:{key}")]);
        let has = came.map_err(|e| e.to_string())?.is_some();
        let words = says("words").filter(|_| !has);
        let Some(words) = words else {
            return Ok(json!({"has": has}).to_string());
        };
        let host = host.filter(|h| h.is_connected("imessage"));
        let host = host.ok_or("its iMessage sense isn't connected")?;
        // Who writes to the agent from which address, and in which chat, each time they did last.
        let chats = "SELECT json_group_array(json_array(sender, chat, last)) FROM \
             (SELECT json_extract(payload, '$.params.sender_external_id') AS sender, \
             json_extract(payload, '$.params.conversation_id') AS chat, max(seq) AS last \
             FROM inbound_journal WHERE transport = 'imessage' \
             AND json_extract(payload, '$.params.transport_meta.is_group') = 0 \
             GROUP BY sender, chat)";
        let chats = self.store.find_payload(chats, &[]);
        let chats = chats.map_err(|e| e.to_string())?.unwrap_or_default();
        let chats: Vec<(String, String, u64)> =
            serde_json::from_value(chats).map_err(|e| e.to_string())?;
        let from = says("from").unwrap_or_default();
        let theirs = chats.into_iter().filter(|c| same_address(&c.0, from));
        let Some((sender, chat, _)) = theirs.max_by_key(|c| c.2) else {
            // Trying again changes nothing: their first text has to come by itself.
            let why = "nobody has written here from that address in a chat of their own";
            return Ok(json!({"has": false, "why": why}).to_string());
        };
        let by = (lock(&self.state).peers.get(by)).map_or(by.into(), |p| p.note.name.clone());
        // No `message_id`: this Mac's Messages doesn't have it, so nothing can answer it inline.
        let mut meta = json!({"message_guid": id, "is_group": false, "participants": [sender],
            "participant_count": 1, "brought_by": by});
        if let Some(thread) = says("thread") {
            meta["reply_to"] = json!({"message_id": thread});
        }
        let taken = host.take_in(
            "imessage",
            InboundParams {
                idempotency_key: key,
                transport: "imessage".into(),
                conversation_id: chat,
                thread_id: says("thread").map(String::from),
                sender_external_id: sender,
                sent_at: asked["sent_ms"].as_u64().unwrap_or(0),
                content_blocks: vec![ContentBlock::Text { text: words.into() }],
                attachments: vec![],
                transport_meta: meta,
            },
        );
        taken.map_err(|e| e.message)?;
        Ok(json!({"has": true}).to_string())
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
