//! Someone is waiting on this turn.
//!
//! A turn that answers one person on a chat tells the model, under each batch of tool results,
//! how long that person has waited and when the agent last wrote to them. It is orientation, not
//! a rule: nothing is held or refused, and what to say, and when, stays the model's call.

use crate::exec::ToolCall;

/// The person a turn answers on a chat where a message reaches them mid-turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// How the line names them: their display name, or "The person".
    pub who: String,
    /// When they started waiting (the turn's start, `Clock` ms).
    pub since_ms: u64,
    /// The `send_message` arguments that reach them.
    pub sense: String,
    pub conversation_id: String,
    /// Whether text the model writes between tool calls shows up to them live.
    pub streams: bool,
}

impl Waiting {
    /// Whether `call` is a message to them.
    pub fn reaches_them(&self, call: &ToolCall) -> bool {
        let arg = |key: &str| call.input[key].as_str().map(str::trim);
        call.name == "send_message"
            && arg("sense") == Some(self.sense.as_str())
            && arg("conversation_id") == Some(self.conversation_id.as_str())
    }

    /// The line the model sees, e.g. `Ari has waited 47 s for your reply; you last wrote to
    /// them 30 s ago.`
    pub fn line(&self, now_ms: u64, last_word_ms: Option<u64>) -> String {
        let waited = span(now_ms.saturating_sub(self.since_ms));
        let last = match last_word_ms {
            Some(at) => format!(
                "you last wrote to them {} ago",
                span(now_ms.saturating_sub(at))
            ),
            None => "you have not written to them yet this turn".into(),
        };
        format!("[{} has waited {waited} for your reply; {last}.]", self.who)
    }
}

/// Whether `text` is a line [`Waiting::line`] wrote, not something a person said.
pub fn is_line(text: &str) -> bool {
    text.starts_with('[') && text.contains(" has waited ") && text.contains(" for your reply; ")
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
            who: "Ari".into(),
            since_ms: 1_000,
            sense: "teams".into(),
            conversation_id: "chat-1".into(),
            streams: true,
        }
    }

    #[test]
    fn says_how_long_they_have_waited_and_since_the_last_word() {
        assert_eq!(
            ari().line(48_000, None),
            "[Ari has waited 47 s for your reply; you have not written to them yet this turn.]"
        );
        assert_eq!(
            ari().line(400_000, Some(220_000)),
            "[Ari has waited 6 min for your reply; you last wrote to them 3 min ago.]"
        );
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
