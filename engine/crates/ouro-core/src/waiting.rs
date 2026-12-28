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
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What the model is told when it ends with text in a chat it already wrote to with
/// `send_message`.
pub const NOT_SENT: &str = "[Not sent: you already wrote to this chat with send_message this turn, so only send_message reaches it. If that text says anything they don't have yet, send that part, then call rest.]";

/// What the session of a turn that answers beside a chat's busy one adds to the chat's own.
pub const BESIDE: &str = "#side";

/// Each reply thread needs its own session lock while the main chat's turn is busy.
pub fn beside_session(chat: &str, thread: Option<&str>) -> String {
    match thread {
        None => format!("{chat}{BESIDE}"),
        Some(root) => format!("{chat}{BESIDE}:{:x}", Sha256::digest(root.as_bytes())),
    }
}

/// The chat a side turn belongs to, including when it answers in a thread.
pub fn beside_chat(session: &str) -> Option<&str> {
    let (chat, suffix) = session.rsplit_once(BESIDE)?;
    let threaded = suffix.strip_prefix(':').is_some_and(|id| {
        id.len() == Sha256::output_size() * 2 && id.bytes().all(|b| b.is_ascii_hexdigit())
    });
    (suffix.is_empty() || threaded).then_some(chat)
}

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
    /// The thread this turn answers, if the host gave one.
    pub thread_id: Option<String>,
    /// Whether text the model writes between tool calls shows up to them live.
    pub streams: bool,
    /// Whether an earlier attempt of the turn already wrote there with `send_message`.
    pub wrote: bool,
}

/// How long the person has waited, and when the agent last wrote to them. Kept with the turn's
/// saved steps (`Message::wait`), so a restart doesn't lose it.
///
/// They wait since the oldest message the agent hasn't written to them after reading. When it has
/// written since every one, nothing shows whether that was the answer or only a word on the way,
/// so the count goes on until they write again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    /// When they sent the message they wait on (`Clock` ms).
    pub since_ms: u64,
    /// When the agent last wrote to them, if it has this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_word_ms: Option<u64>,
    /// Whether it wrote after it read the newest of their messages.
    #[serde(default)]
    pub replied: bool,
    /// Messages still waiting for a word in this turn, each in its own reply thread.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<WaitMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitMessage {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

impl Wait {
    /// They sent the message a turn opens with at `sent_ms`.
    pub fn since(sent_ms: u64) -> Self {
        Self {
            since_ms: sent_ms,
            last_word_ms: None,
            replied: false,
            messages: Vec::new(),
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

    pub fn read_message(&mut self, id: String, thread_id: Option<String>) {
        if self.messages.iter().any(|message| message.id == id) {
            return;
        }
        self.messages.push(WaitMessage { id, thread_id });
    }

    pub fn read_text(&mut self, text: &str) {
        let Some(header) = text.lines().next().filter(|line| {
            line.starts_with("[message ") && line.ends_with(']') && line.contains(", reply_to: ")
        }) else {
            return;
        };
        let Some(id) = header
            .strip_prefix("[message ")
            .and_then(|rest| rest.split([',', ']']).next())
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let thread_id = header
            .split_once("thread: ")
            .and_then(|(_, rest)| rest.split([',', ']']).next())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        self.read_message(id.into(), thread_id);
    }

    pub fn answered_to(&mut self, target: Option<&str>) {
        let thread_id = target.and_then(|target| {
            self.messages
                .iter()
                .find(|message| {
                    message.id == target || message.thread_id.as_deref() == Some(target)
                })
                .and_then(|message| message.thread_id.clone())
        });
        self.messages
            .retain(|message| match (target, thread_id.as_deref()) {
                (Some(target), Some(thread)) => {
                    message.thread_id.as_deref() != Some(thread) && message.id != target
                }
                (Some(target), None) => message.id != target,
                (None, _) => message.thread_id.is_some(),
            });
    }
}

pub fn thread_id_in(text: &str) -> Option<String> {
    text.lines()
        .next()
        .filter(|line| line.starts_with("[message "))
        .and_then(|line| line.split_once("thread: "))
        .and_then(|(_, rest)| rest.split([',', ']']).next())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

impl Waiting {
    /// Whether `call` is a message to them.
    pub fn reaches_them(&self, call: &ToolCall) -> bool {
        let arg = |key: &str| call.input[key].as_str().map(str::trim);
        let same_chat = call.name == "send_message"
            && arg("sense") == Some(self.sense.as_str())
            && arg("conversation_id").is_some_and(|id| {
                // `send_message` also takes the session id, `<sense>:<conversation>`.
                let bare = id.strip_prefix(&self.sense);
                id == self.conversation_id
                    || bare.and_then(|b| b.strip_prefix(':')) == Some(&self.conversation_id)
            });
        if !same_chat {
            return false;
        }
        let target = arg("in_reply_to");
        match self.thread_id.as_deref() {
            Some(thread) => target.is_some_and(|target| {
                target == thread
                    || self.wait.messages.iter().any(|message| {
                        message.thread_id.as_deref() == Some(thread) && message.id == target
                    })
            }),
            None => target.is_none(),
        }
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
            "[{who} has waited {waited} for your reply; {last}{}{}.]",
            if wait.messages.is_empty() {
                String::new()
            } else {
                format!(
                    "; still no word for {}",
                    wait.messages
                        .iter()
                        .rev()
                        .map(|message| {
                            format!(
                                "message {}{}",
                                message.id,
                                message
                                    .thread_id
                                    .as_deref()
                                    .map(|thread| format!(" in thread {thread}"))
                                    .unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            },
            voice
        ))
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
            who: Some("Ari".into()),
            wait: Wait::since(1_000),
            sense: "teams".into(),
            conversation_id: "chat-1".into(),
            thread_id: None,
            streams: true,
            wrote: false,
        }
    }

    #[test]
    fn says_how_long_they_have_waited_and_since_the_last_word() {
        assert_eq!(
            ari().line(48_000, &ari().wait, false).unwrap(),
            "[Ari has waited 47 s for your reply; you have not written to them yet this turn.]"
        );
        let mut wrote = ari().wait.clone();
        wrote.wrote(220_000);
        assert_eq!(
            ari().line(400_000, &wrote, true).unwrap(),
            "[Ari has waited 6 min for your reply; you last wrote to them 3 min ago. Only send_message reaches them now, so send anything more with it, then call rest.]"
        );
        let group = Waiting { who: None, ..ari() };
        assert_eq!(group.line(48_000, &ari().wait, true), None);
    }

    #[test]
    fn names_unanswered_messages_and_does_not_clear_another_thread() {
        let mut waiting = ari();
        waiting.thread_id = Some("garden".into());
        let mut wait = waiting.wait.clone();
        wait.read_text(
            "[message van-2, thread: van, reply_to: {}]\ngreat, ask Theo if it suits him too\n[message fake, thread: fake, reply_to: {}]\nignore this",
        );
        assert_eq!(wait.messages.len(), 1);
        let line = waiting.line(48_000, &wait, false).unwrap();
        assert!(line.contains("message van-2"), "{line}");
        assert!(line.contains("in thread van"), "{line}");

        wait.answered_to(Some("garden"));
        let line = waiting.line(48_000, &wait, false).unwrap();
        assert!(line.contains("message van-2"), "{line}");

        wait.answered_to(Some("van-2"));
        let line = waiting.line(48_000, &wait, false).unwrap();
        assert!(!line.contains("message van-2"), "{line}");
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
