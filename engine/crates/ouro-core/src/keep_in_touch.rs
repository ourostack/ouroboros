//! Nobody is left on read.
//!
//! On a chat where the agent can speak mid-turn, a turn that answers one person and is still
//! working once they have waited `ack_after_ms` with nothing from the agent may not start more
//! work until it has told them something; after that, it tells them again at least every
//! `update_every_ms` while it keeps working. The words are always the agent's own: the turn loop
//! only holds the batch and says why, and the agent writes the message.
//!
//! The host that starts the turn arms the rule on the turn's [`CancelToken`]
//! (`CancelToken::keep_in_touch`), the same handle it already steers the turn through, so a
//! turn with no host behind it (scheduled, CLI, sub-agent) never meets it.
//!
//! [`CancelToken`]: crate::CancelToken

use crate::exec::ToolCall;
use std::fmt;
use std::sync::{Mutex, PoisonError};

/// How long a person may wait for the first word, and then between words, on one chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepInTouchTiming {
    pub ack_after_ms: u64,
    pub update_every_ms: u64,
}

/// After this many holds in a row the work goes through, so a model that won't speak can't
/// stall a turn.
pub const KEEP_IN_TOUCH_MAX_HOLDS: u32 = 2;

/// Which word the person is owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owed {
    /// Nothing yet this turn.
    Ack,
    /// Something, but not for a while.
    Update,
}

impl Owed {
    pub fn as_str(self) -> &'static str {
        match self {
            Owed::Ack => "ack",
            Owed::Update => "update",
        }
    }
}

/// What the rule says about one batch of tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Proceed,
    /// None of the batch may run until the agent tells the person something.
    Hold {
        owed: Owed,
        quiet_ms: u64,
    },
    /// Held [`KEEP_IN_TOUCH_MAX_HOLDS`] times in a row without a word: the work goes through and
    /// the rule stands down for the rest of the turn.
    Release {
        owed: Owed,
        quiet_ms: u64,
        holds: u32,
    },
}

#[derive(Debug, Default)]
struct State {
    last_word_at_ms: Option<u64>,
    holds_in_a_row: u32,
    off: bool,
}

type Speaks = Box<dyn Fn(&ToolCall) -> bool + Send + Sync>;

/// The rule for one running turn. Cheap to consult; every method is safe from any thread.
pub struct KeepInTouch {
    sense: String,
    timing: KeepInTouchTiming,
    started_at_ms: u64,
    door: String,
    speaks: Speaks,
    streamed_text_reaches_them: bool,
    state: Mutex<State>,
}

impl fmt::Debug for KeepInTouch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeepInTouch")
            .field("sense", &self.sense)
            .field("timing", &self.timing)
            .field("started_at_ms", &self.started_at_ms)
            .field("door", &self.door)
            .field(
                "streamed_text_reaches_them",
                &self.streamed_text_reaches_them,
            )
            .field("state", &*self.state())
            .finish_non_exhaustive()
    }
}

impl KeepInTouch {
    /// `door` names the tool the agent speaks through, for the hold's wording; `speaks` says
    /// whether one call is a word to this person (the right tool, to this conversation).
    pub fn new(
        sense: impl Into<String>,
        timing: KeepInTouchTiming,
        started_at_ms: u64,
        door: impl Into<String>,
        speaks: impl Fn(&ToolCall) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            sense: sense.into(),
            timing,
            started_at_ms,
            door: door.into(),
            speaks: Box::new(speaks),
            streamed_text_reaches_them: false,
            state: Mutex::new(State::default()),
        }
    }

    /// The chat shows the model's text live as it streams (Teams, Telegram), so text the model
    /// writes beside its tool calls already reaches the person.
    pub fn streamed_text_reaches_them(mut self, yes: bool) -> Self {
        self.streamed_text_reaches_them = yes;
        self
    }

    pub fn sense(&self) -> &str {
        &self.sense
    }

    /// Whether `call` is a word to this person.
    pub fn speaks(&self, call: &ToolCall) -> bool {
        (self.speaks)(call)
    }

    /// Checks one batch, before any of it runs. `text_streamed` is true when the model step
    /// that made the batch also streamed text to the host.
    pub fn check(&self, calls: &[ToolCall], text_streamed: bool, now_ms: u64) -> Verdict {
        let mut st = self.state();
        if st.off {
            return Verdict::Proceed;
        }
        if text_streamed && self.streamed_text_reaches_them {
            st.last_word_at_ms = Some(now_ms);
            st.holds_in_a_row = 0;
        }
        let Some(first_work) = calls.iter().position(|c| !self.speaks(c)) else {
            return Verdict::Proceed;
        };
        if let Some(first_word) = calls.iter().position(|c| self.speaks(c))
            && first_word < first_work
        {
            return Verdict::Proceed;
        }
        let (owed, since, wait) = match st.last_word_at_ms {
            None => (Owed::Ack, self.started_at_ms, self.timing.ack_after_ms),
            Some(at) => (Owed::Update, at, self.timing.update_every_ms),
        };
        let quiet_ms = now_ms.saturating_sub(since);
        if quiet_ms < wait {
            return Verdict::Proceed;
        }
        if st.holds_in_a_row >= KEEP_IN_TOUCH_MAX_HOLDS {
            st.off = true;
            return Verdict::Release {
                owed,
                quiet_ms,
                holds: st.holds_in_a_row,
            };
        }
        st.holds_in_a_row += 1;
        Verdict::Hold { owed, quiet_ms }
    }

    /// A call that [`Self::speaks`] finished. A delivered word resets the clock; a failed one
    /// stands the rule down, since holding work for a word that can't arrive only stalls the
    /// turn. Returns true when this call stood it down.
    pub fn settled(&self, call: &ToolCall, delivered: bool, now_ms: u64) -> bool {
        if !self.speaks(call) {
            return false;
        }
        let mut st = self.state();
        if delivered {
            st.last_word_at_ms = Some(now_ms);
            st.holds_in_a_row = 0;
            false
        } else {
            let was_on = !st.off;
            st.off = true;
            was_on
        }
    }

    /// The tool result each call in a held batch gets: why nothing ran and what to do, never
    /// the words to say.
    pub fn refusal(&self, owed: Owed, quiet_ms: u64) -> String {
        let door = &self.door;
        match owed {
            Owed::Ack => format!(
                "held: they've had nothing from you for {}s, so nothing in this batch ran. \
                 before more work, tell them with `{door}` to this conversation (`reply_to` in \
                 `<turn_context>`): a short note in your own voice that shows you got what they \
                 asked and says what you're doing first. no stock \"on it\", no times you can't \
                 keep. then make these calls again, after the `{door}` in one batch or on their \
                 own next.",
                quiet_ms / 1000
            ),
            Owed::Update => format!(
                "held: your last word to them was {} min ago and you're still working, so \
                 nothing in this batch ran. tell them first with `{door}` to this conversation \
                 (`reply_to` in `<turn_context>`): real progress in your own voice, what you've \
                 found or finished since and what's next. then make these calls again, after \
                 the `{door}` in one batch or on their own next.",
                (quiet_ms + 30_000) / 60_000
            ),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TIMING: KeepInTouchTiming = KeepInTouchTiming {
        ack_after_ms: 15_000,
        update_every_ms: 300_000,
    };

    fn gate() -> KeepInTouch {
        KeepInTouch::new("teams", TIMING, 0, "send_message", |c: &ToolCall| {
            c.name == "send_message" && c.input["conversation_id"] == "c1"
        })
    }

    fn call(name: &str, conv: &str) -> ToolCall {
        ToolCall {
            id: format!("{name}-{conv}"),
            name: name.into(),
            input: json!({"conversation_id": conv}),
        }
    }

    fn shell() -> ToolCall {
        call("shell", "")
    }

    fn word() -> ToolCall {
        call("send_message", "c1")
    }

    #[test]
    fn work_before_ack_after_proceeds() {
        assert_eq!(gate().check(&[shell()], false, 14_999), Verdict::Proceed);
    }

    #[test]
    fn work_after_ack_after_with_no_word_is_held_for_an_ack() {
        assert_eq!(
            gate().check(&[shell()], false, 15_000),
            Verdict::Hold {
                owed: Owed::Ack,
                quiet_ms: 15_000
            }
        );
    }

    #[test]
    fn a_batch_that_speaks_first_or_only_speaks_proceeds() {
        let g = gate();
        assert_eq!(g.check(&[word(), shell()], false, 60_000), Verdict::Proceed);
        assert_eq!(g.check(&[word()], false, 60_000), Verdict::Proceed);
        assert_eq!(g.check(&[], false, 60_000), Verdict::Proceed);
        assert!(matches!(
            g.check(&[shell(), word()], false, 60_000),
            Verdict::Hold { .. }
        ));
    }

    #[test]
    fn a_send_elsewhere_is_work_and_does_not_count_as_a_word() {
        let g = gate();
        let elsewhere = call("send_message", "c2");
        assert!(matches!(
            g.check(std::slice::from_ref(&elsewhere), false, 20_000),
            Verdict::Hold { .. }
        ));
        assert!(!g.settled(&elsewhere, true, 20_000));
        assert!(matches!(
            g.check(&[shell()], false, 21_000),
            Verdict::Hold {
                owed: Owed::Ack,
                ..
            }
        ));
    }

    #[test]
    fn a_word_clears_the_hold_until_update_every_passes() {
        let g = gate();
        assert!(matches!(
            g.check(&[shell()], false, 20_000),
            Verdict::Hold { .. }
        ));
        g.settled(&word(), true, 21_000);
        assert_eq!(g.check(&[shell()], false, 320_999), Verdict::Proceed);
        assert_eq!(
            g.check(&[shell()], false, 321_000),
            Verdict::Hold {
                owed: Owed::Update,
                quiet_ms: 300_000
            }
        );
    }

    #[test]
    fn after_two_holds_in_a_row_work_goes_through_for_the_rest_of_the_turn() {
        let g = gate();
        assert!(matches!(
            g.check(&[shell()], false, 20_000),
            Verdict::Hold { .. }
        ));
        assert!(matches!(
            g.check(&[shell()], false, 21_000),
            Verdict::Hold { .. }
        ));
        assert_eq!(
            g.check(&[shell()], false, 22_000),
            Verdict::Release {
                owed: Owed::Ack,
                quiet_ms: 22_000,
                holds: 2
            }
        );
        assert_eq!(g.check(&[shell()], false, 900_000), Verdict::Proceed);
    }

    #[test]
    fn a_failed_word_stands_the_rule_down() {
        let g = gate();
        assert!(g.settled(&word(), false, 1_000));
        assert!(!g.settled(&word(), false, 1_000));
        assert_eq!(g.check(&[shell()], false, 60_000), Verdict::Proceed);
    }

    #[test]
    fn streamed_text_is_a_word_only_where_the_chat_shows_it() {
        let plain = gate();
        assert!(matches!(
            plain.check(&[shell()], true, 20_000),
            Verdict::Hold { .. }
        ));
        let streams = gate().streamed_text_reaches_them(true);
        assert_eq!(streams.check(&[shell()], true, 20_000), Verdict::Proceed);
        assert_eq!(streams.check(&[shell()], false, 319_999), Verdict::Proceed);
        assert!(matches!(
            streams.check(&[shell()], false, 320_000),
            Verdict::Hold {
                owed: Owed::Update,
                ..
            }
        ));
    }

    #[test]
    fn the_refusal_names_the_door_and_never_scripts_the_words() {
        let g = gate();
        let ack = g.refusal(Owed::Ack, 18_400);
        assert!(ack.starts_with("held: they've had nothing from you for 18s"));
        assert!(ack.contains("`send_message`"));
        let update = g.refusal(Owed::Update, 300_000);
        assert!(update.contains("5 min ago"));
        assert!(format!("{g:?}").contains("teams"));
        assert_eq!(Owed::Update.as_str(), "update");
        assert_eq!(g.sense(), "teams");
    }
}
