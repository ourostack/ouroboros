//! Someone is waiting on this turn.
//!
//! A turn that answers one person on a chat tells the model, under each batch of tool results,
//! how long that person has waited and when the agent last wrote to them. It is orientation, not
//! a rule: nothing is held or refused, and what to say, and when, stays the model's call.
//!
//! A turn has one voice in the chat it answers: its final text, or, once it has written there
//! with `send_message`, only that. The turn loop then hands a final text back once
//! ([`NOT_SENT`]), so an answer written there is sent rather than lost.
//!
//! Before such a turn ends, it is shown what the person wrote once more ([`Waiting::look_again`]),
//! so a question or an ask it passed over is still caught. What it already wrote goes out whatever
//! comes of that ([`held_reply`](crate::turn::held_reply)).

use crate::exec::ToolCall;
use serde::{Deserialize, Serialize};

/// What the model is told when it ends with text in a chat it already wrote to with
/// `send_message`.
pub const NOT_SENT: &str = "[Not sent: you already wrote to this chat with send_message this turn, so only send_message reaches it. If that text says anything they don't have yet, send that part, then call rest.]";

/// Added to a second look in a turn that used a tool and reported nothing ([`Waiting::look_again`]).
const GAP: &str = " If one of your own tools failed, or left out something they asked for, nobody may be on that yet, even if you found a way round it: report it with report_friction, so somebody can fix it.";

/// How [`Waiting::look_again`] starts.
pub const LOOK_AGAIN: &str = "[Before this turn ends, read once more what ";

/// What the session of a turn that answers beside a chat's busy one adds to the chat's own.
pub const BESIDE: &str = "#side";

/// The chat a turn answers, where `send_message` reaches it mid-turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// How the line names the one person who waits: their display name, or "The person".
    /// `None` (a group, mail) shows no line.
    pub who: Option<String>,
    /// Where their wait stands as the turn starts, or goes on after a restart.
    pub wait: Wait,
    /// The `send_message` arguments that reach them.
    pub sense: String,
    pub conversation_id: String,
    /// Whether text the model writes between tool calls shows up to them live.
    pub streams: bool,
    /// Whether an earlier attempt of the turn already wrote there with `send_message`.
    pub wrote: bool,
    /// Whether they are a guest, whose turn keeps an ask with `schedule_task`: it has no
    /// `track_promise`.
    pub guest: bool,
}

/// How long the person has waited, and when the agent last wrote to them. Kept with the turn's
/// saved steps (`Message::wait`), so a restart doesn't lose it.
///
/// They wait since the oldest message the agent hasn't written to them after reading. When it has
/// written since every one, nothing shows whether that was the answer or only a word on the way,
/// so the count goes on until they write again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    /// When they sent the message they wait on (`Clock` ms).
    pub since_ms: u64,
    /// When the agent last wrote to them, if it has this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_word_ms: Option<u64>,
    /// Whether it wrote after it read the newest of their messages.
    #[serde(default)]
    pub replied: bool,
}

impl Wait {
    /// They sent the message a turn opens with at `sent_ms`.
    pub fn since(sent_ms: u64) -> Self {
        Self {
            since_ms: sent_ms,
            last_word_ms: None,
            replied: false,
        }
    }

    /// The turn read one more message of theirs, sent at `sent_ms`.
    pub fn read(&mut self, sent_ms: u64) {
        self.since_ms = if self.replied {
            sent_ms
        } else {
            self.since_ms.min(sent_ms)
        };
        self.replied = false;
    }

    /// The agent wrote to them.
    pub fn wrote(&mut self, now_ms: u64) {
        self.last_word_ms = Some(now_ms);
        self.replied = true;
    }
}

impl Waiting {
    /// Whether `call` is a message to them.
    pub fn reaches_them(&self, call: &ToolCall) -> bool {
        let arg = |key: &str| call.input[key].as_str().map(str::trim);
        call.name == "send_message"
            && arg("sense") == Some(self.sense.as_str())
            && arg("conversation_id").is_some_and(|id| {
                // `send_message` also takes the session id, `<sense>:<conversation>`.
                let bare = id.strip_prefix(&self.sense);
                id == self.conversation_id
                    || bare.and_then(|b| b.strip_prefix(':')) == Some(&self.conversation_id)
            })
    }

    /// The line the model sees, e.g. `Ari has waited 47 s for your reply; you last wrote to
    /// them 30 s ago.` Once the turn `wrote` with `send_message`, it says that is its voice.
    pub fn line(&self, now_ms: u64, wait: &Wait, wrote: bool) -> Option<String> {
        let who = self.who.as_ref()?;
        let waited = span(now_ms.saturating_sub(wait.since_ms));
        let last = match wait.last_word_ms {
            Some(at) => format!(
                "you last wrote to them {} ago",
                span(now_ms.saturating_sub(at))
            ),
            None => "you have not written to them yet this turn".into(),
        };
        let voice = if wrote {
            ". Only send_message reaches them now, so send anything more with it, then call rest"
        } else {
            ""
        };
        Some(format!(
            "[{who} has waited {waited} for your reply; {last}{voice}.]"
        ))
    }

    /// What the model reads as the turn would end: `theirs`, what they wrote. `replied` is whether
    /// its own text is their reply, `wrote` whether `send_message` was, and `streamed` whether they
    /// saw text it wrote on the way. `unreported` is whether it used a tool and could still report
    /// what the tool couldn't do.
    pub fn look_again(
        &self,
        theirs: &[String],
        replied: bool,
        wrote: bool,
        streamed: bool,
        unreported: bool,
    ) -> Option<String> {
        let who = self.who.as_ref().filter(|_| !theirs.is_empty())?;
        let (went, how) = if wrote {
            (
                "What you sent with send_message has gone.",
                "send only that answer with send_message",
            )
        } else if replied {
            (
                "Your reply goes out as you wrote it, with anything you write now under it.",
                "write only that answer",
            )
        } else if streamed {
            ("They have what you wrote so far.", "write only that answer")
        } else {
            ("You have not replied.", "write only that answer")
        };
        let keep = if self.guest {
            "schedule_task a check on it, with their words in it"
        } else {
            "save it with track_promise in their words"
        };
        let gap = if unreported { GAP } else { "" };
        Some(format!(
            "{LOOK_AGAIN}{who} wrote:\n- \"{}\"\n{went} If a question there has no answer yet, {how}. If there is something for you to do or see to that isn't finished, handed off or saved, start it with hand_off if it can be done now, or {keep}.{gap} Thinking aloud, jokes, news and what they're doing themselves need nothing. If nothing is missing, call rest.]",
            theirs.join("\"\n- \"")
        ))
    }
}

/// Whether `text` is one [`Waiting`] wrote, not something a person said.
pub fn is_line(text: &str) -> bool {
    text.starts_with(LOOK_AGAIN)
        || text.starts_with('[')
            && text.contains(" has waited ")
            && text.contains(" for your reply; ")
}

fn span(ms: u64) -> String {
    let s = ms / 1000;
    if s < 120 {
        format!("{s} s")
    } else {
        format!("{} min", s / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ari() -> Waiting {
        Waiting {
            who: Some("Ari".into()),
            wait: Wait::since(1_000),
            sense: "teams".into(),
            conversation_id: "chat-1".into(),
            streams: true,
            wrote: false,
            guest: false,
        }
    }

    #[test]
    fn says_how_long_they_have_waited_and_since_the_last_word() {
        assert_eq!(
            ari().line(48_000, &ari().wait, false).unwrap(),
            "[Ari has waited 47 s for your reply; you have not written to them yet this turn.]"
        );
        let mut wrote = ari().wait;
        wrote.wrote(220_000);
        assert_eq!(
            ari().line(400_000, &wrote, true).unwrap(),
            "[Ari has waited 6 min for your reply; you last wrote to them 3 min ago. Only send_message reaches them now, so send anything more with it, then call rest.]"
        );
        let group = Waiting { who: None, ..ari() };
        assert_eq!(group.line(48_000, &ari().wait, true), None);
    }

    #[test]
    fn a_word_is_a_send_message_to_their_conversation() {
        let send = |sense: &str, conv: &str| ToolCall {
            id: "s1".into(),
            name: "send_message".into(),
            input: json!({"sense": sense, "conversation_id": conv, "text": "on it"}),
        };
        assert!(ari().reaches_them(&send(" teams ", " chat-1 ")));
        assert!(!ari().reaches_them(&send("teams", "chat-2")));
        assert!(!ari().reaches_them(&send("telegram", "chat-1")));
        let mut shell = send("teams", "chat-1");
        shell.name = "shell".into();
        assert!(!ari().reaches_them(&shell));
    }
}
