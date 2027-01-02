//! What another of the agent's sessions has for a chat, as that chat's turn reads it
//! ([`crate::host::Host::put_in_chat`]). It is a message like a person's, marked
//! `transport_meta.relay` so that it is never taken for the person's words.

use crate::runner::Wrote;
use ouro_core::ModelError;
use ouro_core::exec::Trust;
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The `transport_meta` key marking a relayed item, holding the session it came from.
pub const RELAY_META: &str = "relay";

/// What came before the key of a message an older version handed to a chat's turn.
pub(crate) const OLD_KEY: &str = "relay:";

/// What a turn read first of such a message.
pub const HEAD: &str = "[from your session ";

/// What a turn reads first of what another session has for its chat ([`crate::host::Host::put_in_chat`]).
pub const BROUGHT: &str = "[brought here by your session ";

/// Said above it to a turn that runs there already. People who keep writing go first, for as long
/// as they do.
pub(crate) const TO_COME: &str = "[This gets a turn of its own once nobody here waits for an \
     answer. If it can't wait for that, or changes what you're about to say, use it now, and say \
     there only what is left.]";

const DECIDE: &str = "Decide here what to say to them, if anything.]";

/// `text` from the session `from`, as the chat's turn reads it. The line is part of the message, so
/// its words are never taken for a command or for a yes to an approval.
pub(crate) fn brought(from: &str, text: &str) -> String {
    format!(
        "{BROUGHT}{from}, for this chat. The person here didn't write it, and has only what you've \
         told them in this chat. {DECIDE}\n{text}"
    )
}

/// What a turn reads first when it is to tell its chat that a model refused the turn there.
const REFUSED: &str = "[blocked here; the person here didn't write this]";

/// The job or reminder that something put in a chat is of, kept with it for when no model will tell
/// the chat. It has none of its words, its title among them: they may be what was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    /// When the job was handed off, or the reminder set up.
    pub asked_ms: u64,
    /// The job ended before it was done.
    pub stopped: bool,
    /// It is a reminder for that chat, and not a job.
    #[serde(default)]
    pub reminder: bool,
    /// That reminder repeats, and runs again at its next time.
    #[serde(default)]
    pub repeats: bool,
}

impl About {
    /// The one kept in `meta`, if it is of a job.
    pub(crate) fn kept(meta: &Value) -> Option<Self> {
        serde_json::from_value(meta[RELAY_META]["about"].clone()).ok()
    }
}

/// What a refused turn was on, for the one that tells its chat.
pub(crate) enum On<'a> {
    /// A message the person sent at this time.
    Message(u64),
    /// What they had written, read once more after its answer.
    Look,
    /// What the session `from` had for the chat.
    News { from: &'a str, about: Option<About> },
}

/// What a chat had from a turn by the time a model refused the rest.
pub(crate) struct Got {
    /// Its messages, oldest first unless `mixed`.
    pub wrote: Vec<Wrote>,
    /// Whether `wrote` is of two kinds, whose order isn't kept.
    pub mixed: bool,
    /// Whether they also see the start of a message that the refusal cut short.
    pub unfinished: bool,
    /// How many messages they sent after the last of it. None of it answers those.
    pub later: usize,
}

/// The facts of a refused turn for the one that tells its chat. `said` is what each model asked
/// answered, when one gave its own reason. `got` is none when the chat had nothing.
pub(crate) fn refused(why: &str, said: Option<&str>, on: &On<'_>, got: Option<&Got>) -> String {
    let at = ouro_arc::format_iso8601_utc;
    let message = "that this message was blocked and isn't answered".to_string();
    let (what, state, tell) = match on {
        On::Message(sent_at) => (
            format!("the message they sent here at {}", at(*sent_at)),
            "",
            message,
        ),
        On::Look => (
            "your second look at what they wrote here".to_string(),
            "",
            message,
        ),
        On::News {
            from,
            about:
                Some(About {
                    asked_ms,
                    reminder: true,
                    repeats,
                    ..
                }),
        } => {
            let (what, state, and) = match repeats {
                true => (
                    "a repeating task",
                    " That task runs again at its next time.",
                    ", that it runs again at its next time, and that you won't tell them each \
                     time it is blocked",
                ),
                false => ("a reminder", "", ""),
            };
            (
                format!(
                    "news from your session {from}, {what} for this chat that you set up at {}, which they didn't write",
                    at(*asked_ms)
                ),
                state,
                format!("that {what} for them was blocked and when it was set up{and}"),
            )
        }
        On::News {
            from,
            about: Some(About {
                asked_ms, stopped, ..
            }),
        } => {
            let (state, and) = match stopped {
                true => (
                    " That job stopped before it was done, and may have done part of it.",
                    ", that it stopped before it was done",
                ),
                false => ("", ""),
            };
            (
                format!(
                    "news from your session {from}, a job started at {}, which they didn't write",
                    at(*asked_ms)
                ),
                state,
                format!(
                    "that there was news of that job and when it was started{and}, and that the \
                     news itself was blocked"
                ),
            )
        }
        On::News { from, about: None } => (
            format!("something your session {from} had for this chat, which they didn't write"),
            "",
            "that something you had for them was blocked".to_string(),
        ),
    };
    let none = [
        "refusal",
        ModelError::UNLISTED_REFUSAL,
        ModelError::NO_CATEGORY,
    ];
    let reason = ModelError::refusal_category(why)
        .filter(|reason| !none.contains(reason))
        .map(|reason| format!(" The reason it gave is its category `{reason}`."))
        .unwrap_or_default();
    let said = said.map(|said| format!(" {said}")).unwrap_or_default();
    let sent = got.map_or(" and sent them nothing", |_| "");
    let tell = match got {
        None => format!("Nobody has told them. Tell them here, in your own words, {tell}, and"),
        Some(got) if got.later > 0 => format!(
            "{}\nThey don't know that it ended. Tell them here, in your own words, that the rest was \
             blocked, what isn't done or answered, and",
            quoted(got)
        ),
        Some(got) => format!(
            "{}\nWhat the turn was asked isn't shown here, because it was blocked. They don't know that \
             it ended. If those words say that more is coming, or leave anything open, tell them here, \
             in your own words, that the rest was blocked, which part isn't done, and",
            quoted(got)
        ),
    };
    let rest = match got {
        Some(got) if got.later == 0 => {
            " If those words are the whole answer, they need nothing more: call rest. If you can't \
             tell, say in a line that it ended early."
        }
        _ => "",
    };
    format!(
        "{REFUSED}\nThe AI model you run on refused your turn on {what}, so it ended early{sent}.\
         {reason}{said}{state} Such a refusal can be a mistake. What the turn had finished \
         still stands.\n\
         {tell} what you can do next, \
         such as a properly different way to get there or who could do that part.{rest} Don't send the \
         same request again, and don't reword it to get it past."
    )
}

/// What a chat got from a turn, whole, a line for each message.
fn quoted(got: &Got) -> String {
    let line = |wrote: &Wrote| {
        let words: Vec<_> = wrote.text.split_whitespace().collect();
        let what = match words.is_empty() {
            true => "files without words".to_string(),
            false => format!("\"{}\"", words.join(" ")),
        };
        let unsure = match wrote.confirmed {
            true => "",
            false => " (it isn't known whether this arrived)",
        };
        format!("\n- {what}{unsure}")
    };
    let order = match got.mixed {
        true => " (perhaps not in this order)",
        false => "",
    };
    let mut told = match got.wrote.is_empty() {
        true => "It had already written to them, and what it wrote can't be read now.".to_string(),
        false => format!(
            "It had already sent them this{order}:{}",
            got.wrote.iter().map(line).collect::<String>()
        ),
    };
    if got.unfinished {
        told += "\nThey also see the start of a message that was cut short.";
    }
    match got.later {
        0 => {}
        1 => told += "\nThey wrote once more after that, and that message isn't answered.",
        n => told += &format!("\nThey wrote {n} more messages after that, and none is answered."),
    }
    told
}

/// Whether `text` opens with what another session brought, or with a refused turn's facts, below
/// any heading of its own.
pub fn is_brought(text: &str) -> bool {
    let ours = |line: &&str| {
        [BROUGHT, REFUSED]
            .iter()
            .any(|start| line.starts_with(start))
    };
    let line = (text.lines()).find(|line| !line.starts_with('[') || ours(line));
    line.is_some_and(|line| ours(&line)) || text.starts_with(HEAD)
}

/// The message `p` journals. One an older version handed over told the turn that its words would go
/// out as written; it reads like any other now, and still says when the person may have it already.
pub(crate) fn read(mut p: InboundParams) -> InboundParams {
    let [ContentBlock::Text { text }] = &mut p.content_blocks[..] else {
        return p;
    };
    let Some((line, words)) = text.strip_prefix(HEAD).and_then(|t| t.split_once('\n')) else {
        return p;
    };
    let told = [" Say it in your next", " If they do, leave"];
    let end = told.iter().find_map(|told| line.find(told));
    *text = format!(
        "{BROUGHT}{} {DECIDE}\n{words}",
        &line[..end.unwrap_or(line.len())]
    );
    if let Some(id) = p.transport_meta[RELAY_META]["in_reply_to"].as_str() {
        p.transport_meta["reply_to"] = json!({"message_id": id});
    }
    p
}

/// Who asked for something and where, as `p` says it: its sender, chat and thread, without what
/// they wrote.
pub fn asked(p: &InboundParams) -> InboundParams {
    const KEPT: [&str; 11] = [
        "tenant_id",
        "tenantId",
        "is_group",
        "participants",
        "chat_name",
        "peer",
        "admitted",
        "conversation_type",
        "chat_type",
        "member_id",
        "reply_to",
    ];
    let kept = KEPT
        .iter()
        .filter_map(|k| Some((k.to_string(), p.transport_meta.get(k)?.clone())));
    InboundParams {
        content_blocks: Vec::new(),
        attachments: Vec::new(),
        transport_meta: Value::Object(kept.collect()),
        ..p.clone()
    }
}

/// The trust of the session that brought `p`. A message an older version journaled may not say, so
/// it gets the least that could hand one over.
pub(crate) fn trust_of(p: &InboundParams) -> Trust {
    let trust = p.transport_meta[RELAY_META]["trust"].as_str();
    trust.and_then(Trust::parse).unwrap_or(Trust::Friend)
}

/// Whether an inbound item was relayed from another session.
pub fn is_relay(transport_meta: &Value) -> bool {
    transport_meta.get(RELAY_META).is_some()
}
