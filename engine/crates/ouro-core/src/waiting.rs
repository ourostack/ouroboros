//! Someone is waiting on this turn.
//!
//! A turn that answers one person on a chat tells the model, under each batch of tool results,
//! how long that person has waited and when the agent last wrote to them. It is orientation, not
//! a rule: nothing is held or refused, and what to say, and when, stays the model's call.
//!
//! A turn has one voice in the chat it answers: its final text, or, once it has written there
//! with `send_message`, only that. The turn loop then hands a final text back once
//! ([`NOT_SENT`]), so an answer written there is sent rather than lost.

use crate::exec::ToolCall;
use crate::message::{ContentBlock, Message};
use serde::{Deserialize, Serialize};

/// What the model is told when it ends with text in a chat it already wrote to with
/// `send_message`.
pub const NOT_SENT: &str = "[Not sent: you already wrote to this chat with send_message this turn, so only send_message reaches it. If that text says anything they don't have yet, send that part, then choose no reply.]";

/// What an older version's side turn, which answered beside a chat's busy one, added to the chat's
/// session for its own.
pub const BESIDE: &str = "#side";

/// The senses `in_reply_to` leads to a thread on. The others ignore it.
const THREADED: [&str; 3] = ["imessage", "teams", "telegram"];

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
    /// The `in_reply_to` that answers the message the turn opened with, when it is in a thread.
    pub thread: Option<String>,
    /// Whether text the model writes between tool calls shows up to them live.
    pub streams: bool,
    /// Whether an earlier attempt of the turn already wrote there with `send_message`.
    pub wrote: bool,
    /// Whether an earlier attempt of the turn called `send_message` where its final text goes,
    /// whatever came of it: one that failed may still have arrived.
    pub tried: bool,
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
    /// Whether the turn read a message of theirs after the one it opened with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub joined: bool,
}

impl Wait {
    /// They sent the message a turn opens with at `sent_ms`.
    pub fn since(sent_ms: u64) -> Self {
        Self {
            since_ms: sent_ms,
            last_word_ms: None,
            replied: false,
            joined: false,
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
        self.joined = true;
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

    /// Whether `call` is a message where the turn's final text goes: the main chat, or the thread
    /// the turn opened in. `history` says which messages share that thread.
    pub fn goes_there(&self, call: &ToolCall, history: &[Message]) -> bool {
        let to = call.input["in_reply_to"].as_str().map(str::trim);
        self.reaches_them(call)
            && match (self.thread.as_deref(), to.filter(|id| !id.is_empty())) {
                (None, None) => true,
                _ if !THREADED.contains(&self.sense.as_str()) => true,
                (Some(thread), Some(id)) => {
                    let there = thread_ids(history, thread);
                    thread_ids(history, id).iter().any(|id| there.contains(id))
                }
                _ => false,
            }
    }

    /// Whether a call in `steps` is a message there ([`Self::goes_there`]), whatever came of it.
    pub fn tried_in(&self, steps: &[Message], history: &[Message]) -> bool {
        let calls = steps.iter().flat_map(|m| m.tool_uses());
        calls
            .map(|(id, name, input)| ToolCall {
                id: id.into(),
                name: name.into(),
                input: input.clone(),
            })
            .any(|call| self.goes_there(&call, history))
    }

    /// What the model is told of its sends beside the choice to end without a reply, and where its
    /// final text goes. After a try there that nothing confirmed, final text isn't offered: the
    /// words may have arrived.
    pub(crate) fn sends_so_far(&self, wrote: bool, tried: bool) -> String {
        const NONE_YET: &str = "No send_message has reported success for this chat in this turn.";
        let place = match self.thread {
            Some(_) => "in the thread this turn opened in",
            None => "in the main chat",
        };
        if wrote {
            let how = match &self.thread {
                Some(id) => format!("in_reply_to \"{id}\""),
                None => "no in_reply_to".into(),
            };
            return format!(
                "send_message reported success for this chat earlier in this turn; that alone does not say whether the question was answered. If an answer is still owed {place}, only send_message with {how} takes it there."
            );
        }
        if tried {
            return NONE_YET.into();
        }
        let elsewhere = match self.thread {
            Some(_) => "Answer a message from anywhere else in the chat with send_message.",
            None => {
                "A message headed `replying to` gets its answer in its thread, with send_message and in_reply_to."
            }
        };
        format!(
            "{NONE_YET} To answer {place}, write the answer as your final text, which is sent there. {elsewhere}"
        )
    }

    /// The line the model sees, e.g. `Ari has waited 47 s for your reply; you last wrote to
    /// them 30 s ago.` Once the turn `wrote` with `send_message`, it says that is its voice. When
    /// the one message of theirs the turn read is in a thread, it says the answer goes there.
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
            ". Only send_message reaches them now, so send anything more with it, then choose no reply"
        } else {
            ""
        };
        // A batch of results puts the turn's opening, which gives the same id, further back.
        // One that joined later may be from elsewhere in the chat.
        let thread = self.thread.as_ref().filter(|_| !wait.joined);
        let thread = thread.map_or(String::new(), |id| {
            format!(
                " The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"{id}\"."
            )
        });
        Some(format!(
            "[{who} has waited {waited} for your reply; {last}{voice}.{thread}]"
        ))
    }
}

/// Message `id` and the messages the line above it in `history` says it answers: the ids two
/// messages of one thread have in common.
fn thread_ids(history: &[Message], id: &str) -> Vec<String> {
    let own = format!("[message {id}, ");
    let mut ids = vec![id.to_string()];
    let messages = history.iter().flat_map(|m| m.sent_before.iter().chain([m]));
    for block in messages.flat_map(|m| &m.content) {
        let ContentBlock::Text { text, .. } = block else {
            continue;
        };
        let above = text
            .lines()
            .filter_map(|line| Some(line.split_once(&own)?.1));
        for named in above.flat_map(|line| line.split("message ").skip(1)) {
            let end = named.find(|c: char| c.is_whitespace() || ",)]".contains(c));
            // A quote on the line may say "message" too: most words after that end in a space.
            if let Some(end) = end.filter(|&end| !named[end..].starts_with(char::is_whitespace)) {
                ids.push(named[..end].into());
            }
        }
    }
    ids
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
    use serde_json::{Value, json};

    fn ari() -> Waiting {
        Waiting {
            who: Some("Ari".into()),
            wait: Wait::since(1_000),
            sense: "teams".into(),
            conversation_id: "chat-1".into(),
            thread: None,
            streams: true,
            wrote: false,
            tried: false,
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
            "[Ari has waited 6 min for your reply; you last wrote to them 3 min ago. Only send_message reaches them now, so send anything more with it, then choose no reply.]"
        );
        let group = Waiting { who: None, ..ari() };
        assert_eq!(group.line(48_000, &ari().wait, true), None);
    }

    #[test]
    fn says_which_thread_the_answer_goes_in_before_and_after_a_first_word() {
        let threaded = Waiting {
            thread: Some("m-7".into()),
            ..ari()
        };
        let line = threaded.line(48_000, &ari().wait, false).unwrap();
        assert_eq!(
            line,
            "[Ari has waited 47 s for your reply; you have not written to them yet this turn. The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"m-7\".]"
        );
        assert!(is_line(&line));
        let mut wrote = ari().wait;
        wrote.wrote(47_000);
        let line = threaded.line(48_000, &wrote, true).unwrap();
        assert!(line.ends_with("then choose no reply. The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"m-7\".]"), "{line}");
    }

    /// Final text is offered until a try where it goes, so a send elsewhere in the chat is no try.
    #[test]
    fn a_send_goes_there_only_in_the_same_thread_or_the_main_chat() {
        let history = [
            "[message m-7, replying to Ari: \"any message, really?\" (message root)]\nwhen?",
            "<turn_context/>\n[message m-8, replying to a thread. Its newest message, 2 min ago: \"six\" (message m-7). Its first: message root]\nand where?",
            "[message m-9, replying to message other, reply_to: `in_reply_to` `m-9`]\nhi",
        ]
        .map(Message::user_text);
        let goes = |sense: &str, thread: Option<&str>, to: Value| {
            let w = Waiting {
                sense: sense.into(),
                thread: thread.map(str::to_string),
                ..ari()
            };
            let call = ToolCall {
                id: "s1".into(),
                name: "send_message".into(),
                input: json!({"sense": sense, "conversation_id": "chat-1", "text": "At six", "in_reply_to": to}),
            };
            let step = [Message::assistant(vec![ContentBlock::tool_use(
                "s1",
                "send_message",
                call.input.clone(),
            )])];
            let there = w.goes_there(&call, &history);
            assert_eq!(w.tried_in(&step, &history), there);
            there
        };
        for none in [Value::Null, json!(" ")] {
            assert!(goes("imessage", None, none.clone()));
            assert!(!goes("imessage", Some("m-7"), none));
        }
        assert!(!goes("imessage", None, json!("m-7")));
        // Its own id, the message that opened the thread, and another message in it.
        for same in ["m-7", " root ", "m-8"] {
            assert!(goes("imessage", Some("m-7"), json!(same)), "{same}");
        }
        for other in ["m-9", "other", "m-10"] {
            assert!(!goes("imessage", Some("m-7"), json!(other)), "{other}");
        }
        // A sense with no threads ignores the id.
        assert!(goes("voice", None, json!("m-7")));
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
