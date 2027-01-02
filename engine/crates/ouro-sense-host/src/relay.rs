//! One voice per chat: a message another of the agent's sessions wants a person to get goes out
//! through the turn running in that person's chat, so the two don't talk past each other.
//!
//! [`crate::host::Host::relay`] puts the message in that turn's context before its next step, so
//! the turn says it in its own next message. It costs no model turn of its own, ever: what the
//! turn ends without saying (it never read it, rested, failed, or waits on an approval) is sent
//! as written, once, right after it. So is a message from a session trusted below the person the
//! turn answers, which the turn never reads. When the turn read it and wrote something without
//! it, or a message holding it may not have arrived, the agent is woken to judge
//! ([`crate::runner::TurnRunner::left_out`]), once no send still being tried and no failed
//! turn's next attempt can say it. Ordinary omissions from one turn with the same writer trust
//! share a wake, but keep their own journal entries. A message that may not have arrived wakes it
//! once: see [`IN_DOUBT`].
//!
//! A message can wait minutes, and by then the chat may have moved on. So when someone has written
//! there since it was handed over, it isn't sent as written: it goes back to the session that
//! wrote it ([`crate::runner::TurnRunner::moved_on`]), which sends it, changes it or drops it. It
//! comes back once: what that turn sends ([`BACK_ONCE`]) goes out even if they write again. The
//! chat's own turn can drop one it has read ([`crate::host::Host::drop_handed`]).
//!
//! With no turn in the chat, or an authorized sender and a turn already still or a person
//! already waiting for a word, relay declines with [`Relayed::NoRunningTurn`] and journals
//! nothing, and the caller sends the message itself.
//!
//! A handed message is journaled like an inbound one, under the key its direct send would have
//! used, so a retry or a restart never says it twice. It is marked `transport_meta.relay`, so it
//! is never taken for the person's words.

use crate::runner::Wrote;
use ouro_core::ModelError;
use ouro_core::exec::Trust;
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The `transport_meta` key marking a relayed item, holding the session it came from.
pub const RELAY_META: &str = "relay";

/// What starts the journal key of a handed message, before its send's own key.
const KEY_PREFIX: &str = "relay:";

/// What a turn reads first of a handed message.
pub const HEAD: &str = "[from your session ";

/// What a turn reads first of what another session has for its chat ([`crate::host::Host::put_in_chat`]).
pub const BROUGHT: &str = "[brought here by your session ";

/// `text` from the session `from`, as the chat's turn reads it. The line is part of the message, so
/// its words are never taken for a command or for a yes to an approval.
pub(crate) fn brought(from: &str, text: &str) -> String {
    format!(
        "{BROUGHT}{from}, for this chat; the person here didn't write it and hasn't seen it. \
         Decide here what to say to them, if anything.]\n{text}"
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
    line.is_some_and(|line| ours(&line))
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

/// How the id of a task starts that wakes the agent about a message it may have said already: one
/// held by a reply that may not have arrived, or left out after that. What its session hands to
/// a chat wakes nobody when it ends in doubt again, or every lost reply could bring another copy.
pub const IN_DOUBT: &str = "in-doubt-";

/// What the key of a send holds that a returned message's turn makes for it, before that message's
/// [`Handed::id`].
pub const BACK_ONCE: &str = "back-once-";

/// How the id of the task starts whose turn has a message back, before its [`Handed::id`].
pub const MOVED_ON: &str = "moved-on-";

/// What is kept of a handed message, by its [`Handed::id`]: the machine its writer is on when that
/// isn't this one, that it went back to its writer unsent, and how that ended.
pub const HELD_WRITER: &str = "writer";
pub const HELD_BACK: &str = "back";
pub const HELD_END: &str = "end";
/// That its writer knows it was dropped.
pub const HELD_TOLD: &str = "told";

/// [`IN_DOUBT`], for words that had come back once already ([`LEFT_OUT_AGAIN`]).
pub const IN_DOUBT_AGAIN: &str = "in-doubt-again-";

/// How the id of a task starts that wakes the agent about words left out of a chat that had come
/// back once already. What its session sends there comes back no more either.
pub const LEFT_OUT_AGAIN: &str = "left-out-again-";

/// What a turn tried again reads when its saved steps hold a handed message ([`holds_handed`])
/// that the host didn't leave with it, since the turn wrote nothing after reading it: saying it too
/// would tell the person twice. One it did write after waits for it.
pub const SEEN_TO: &str = "What another of your sessions gave you to say here, above, since you \
     last wrote to them is seen to apart from this turn now. Leave it out.";

/// What [`crate::host::Host::relay`] did with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relayed {
    /// The chat's turn has it, or it goes out right after that turn.
    Handed,
    /// Nothing was journaled; the caller sends it, without waiting on the chat's turn.
    NoRunningTurn,
    /// The same item was handed over before; nothing new happened.
    AlreadyHanded,
}

/// A message from the agent's session `from` to a chat, sent under `key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handed<'a> {
    pub from: &'a str,
    pub text: &'a str,
    /// The message it answers inline.
    pub in_reply_to: Option<&'a str>,
    pub key: &'a str,
}

/// What the message sent under `key` is journaled as when it is handed over.
pub(crate) fn journal_key(key: &str) -> String {
    format!("{KEY_PREFIX}{key}")
}

pub(crate) fn turn_key(sense_id: &str, transport: &str, key: &str) -> String {
    format!("{sense_id}:{transport}:{}", journal_key(key))
}

impl<'a> Handed<'a> {
    /// The handed message `p` journals, if it is one.
    pub fn of(p: &'a InboundParams) -> Option<Self> {
        let relay = p.transport_meta.get(RELAY_META)?;
        let [ContentBlock::Text { text }] = &p.content_blocks[..] else {
            return None;
        };
        Some(Self {
            from: relay["from"].as_str()?,
            text: text.split_once('\n')?.1,
            in_reply_to: relay["in_reply_to"].as_str(),
            key: p.idempotency_key.strip_prefix(KEY_PREFIX)?,
        })
    }

    pub fn journal_key(&self) -> String {
        journal_key(self.key)
    }

    /// Its short name: what its turn calls it by, and what is kept of it goes under. The same
    /// after a restart.
    pub fn id(&self) -> String {
        let hash = Sha256::digest(self.key);
        hash[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Whether it comes from a turn that had it back once: it goes out now, whoever wrote since.
    pub fn came_back(&self) -> bool {
        let task = self.from.strip_prefix("scheduled:");
        self.key.contains(BACK_ONCE) || {
            let again = [LEFT_OUT_AGAIN, IN_DOUBT_AGAIN];
            task.is_some_and(|id| again.iter().any(|of| id.starts_with(of)))
        }
    }

    pub fn meta(&self, trust: Trust) -> Value {
        json!({"from": self.from, "in_reply_to": self.in_reply_to, "trust": trust.as_str()})
    }

    /// The trust of the session that wrote the message `p` journals. A message an older build
    /// journaled doesn't say, so it gets the least that may hand one over.
    pub(crate) fn trust_of(p: &InboundParams) -> Trust {
        let trust = p.transport_meta[RELAY_META]["trust"].as_str();
        trust.and_then(Trust::parse).unwrap_or(Trust::Friend)
    }

    /// Whether an earlier copy may have arrived: its session was woken about that ([`IN_DOUBT`]).
    pub fn in_doubt(&self) -> bool {
        let task = self.from.strip_prefix("scheduled:");
        task.is_some_and(|id| id.starts_with(IN_DOUBT))
    }

    /// The words the chat's turn reads: one line saying what this is, then the message.
    pub fn framed(&self) -> String {
        self.framed_for(Trust::Friend)
    }

    /// The same for a turn of `trust`: only one of Friend or above has `drop_message`.
    pub fn framed_for(&self, trust: Trust) -> String {
        let mut so = String::from(if self.in_doubt() {
            "the person here didn't write it and may already have it, from a message that may not \
             have arrived. If they do, leave it out of your next message, and it comes back to \
             you later. If not, say it there, in these words where you can. If you send none, it \
             goes out as written."
        } else {
            "the person here didn't write it and hasn't seen it. Say it in your next message, in \
             these words where you can; if you send none, it goes out as written, and if you \
             leave it out, it comes back to you later."
        });
        if trust >= Trust::Friend {
            so.push_str(" If it's wrong or pointless now, end it with `drop_message`.");
        }
        self.headed(&so)
    }

    /// The words it reads instead once the message has gone out some other way.
    pub(crate) fn went(&self, submission: Option<ouro_sense_sdk::A2aSubmission>) -> String {
        self.headed(match submission {
            Some(ouro_sense_sdk::A2aSubmission::Relay) => {
                "the relay queued it. The receiver hasn't confirmed it. Don't send it again."
            }
            Some(ouro_sense_sdk::A2aSubmission::Receiver) => {
                "the receiving agent accepted it, which doesn't say its turn finished. Don't send it again."
            }
            None => "it has gone out since, so they have it. Don't send it again.",
        })
    }

    /// Whether `text`, from a turn that had read it, says it: its words in a row as whole
    /// sentences, however they are set. "I'll check whether the flight is on time" doesn't say
    /// "The flight is on time", and nor does asking it. An "and" or "also" may open the first one,
    /// as when it is the next of several messages. Past the start of `text` it needs its capital:
    /// "I can't promise your bag, the gate, etc. and the flight is on time" goes on. One or two
    /// words turn up in other answers ("yes"), so they must be all `text` says (Slugger,
    /// 2026-12-26, reviewing ouroboros#3830: a wrong "not said" costs one turn, a wrong "said"
    /// loses the message).
    pub(crate) fn is_said_in(&self, text: &str) -> bool {
        let (own, text) = (words(self.own()), words(text));
        let says = |said: &[Word]| {
            let same = |(own, said): (&Word, &Word)| own.is(said) && own.ends == said.ends;
            own.len() == said.len() && own.iter().zip(said).all(same)
        };
        let opens = |at: usize| at == 0 || text[at - 1].ends.is_some();
        let joins = |at: usize| {
            let joint = &text[at - 1];
            matches!(&*joint.word, "and" | "also") && (at == 1 || (joint.capital && opens(at - 1)))
        };
        let sentences = |(at, said): (usize, &[Word])| says(said) && (opens(at) || joins(at));
        says(&text) || (own.len() > 2 && text.windows(own.len()).enumerate().any(sentences))
    }

    /// Whether `text` has its words in a row, even inside a sentence that says something else.
    pub fn has_words_in(&self, text: &str) -> bool {
        let (own, text) = (words(self.own()), words(text));
        // One or two words turn up in other answers ("Yes, still looking").
        let same = |said: &[Word]| own.iter().zip(said).all(|(own, said)| own.is(said));
        own.len() > 2 && text.windows(own.len()).any(same)
    }

    fn own(&self) -> &str {
        own(self.text)
    }

    fn headed(&self, so: &str) -> String {
        let answers = self
            .in_reply_to
            .map(|id| format!(", answering message {id}"))
            .unwrap_or_default();
        format!(
            "{HEAD}{}, for this chat{answers}, id {}; {so}]\n{}",
            self.from,
            self.id(),
            self.text
        )
    }
}

/// What the agent wrote of `text`, without the tools its harness says it ran.
fn own(text: &str) -> &str {
    text.split(crate::host::RAN_MARK)
        .next()
        .unwrap_or_default()
        .trim()
}

/// A word of a message in lower case, and whether it had a `capital`; `to`, the address, when a
/// Markdown link ends at it; and what a sentence `ends` with there: `?`, or `.` for any other end.
struct Word {
    word: String,
    capital: bool,
    to: Option<String>,
    ends: Option<char>,
}

impl Word {
    /// Whether `said` is this word. It may have gained a link; one this word has must go to the
    /// same place, or its address was never said.
    fn is(&self, said: &Word) -> bool {
        self.word == said.word && (self.to.is_none() || self.to == said.to)
    }
}

/// The last word of a Markdown link's label and where the link goes, from `label](address`.
/// `None` when more is stuck to the link, or that word has no letter or digit, or looks like an
/// address the link could contradict (a `/` or an `@`): those stay one word.
fn linked(word: &str) -> Option<(&str, &str)> {
    let (label, to) = word.split_once("](")?;
    let link = to.contains("://") && !to.contains(')');
    let names = label.contains(char::is_alphanumeric) && !label.contains(['/', '@']);
    (link && names).then_some((label, to))
}

/// The words of `text`, however they are set. A sign or a mark inside a word or a number counts:
/// "-5" isn't "5". A line ends a sentence unless it leads on to the next one ("Not confirmed:"),
/// past any blank lines.
fn words(text: &str) -> Vec<Word> {
    const AROUND: &[char] = &[
        '*', '_', '`', '"', '\'', '(', ')', '[', ']', '\u{201c}', '\u{201d}',
    ];
    const LEADS_ON: &[char] = &[',', ';', ':'];
    const ENDS: &[char] = &['.', '!', '?', '\u{2026}'];
    let trails = |c: char| [AROUND, LEADS_ON, ENDS].iter().any(|set| set.contains(&c));
    let text = text.replace(['\u{2018}', '\u{2019}'], "'");
    let mut all = Vec::new();
    let mut leads_on = false;
    for line in text.lines() {
        for raw in line.split_whitespace() {
            let raw = raw.trim_start_matches(AROUND);
            let whole = raw.trim_end_matches(trails);
            let (label, to) = linked(whole).map_or((whole, None), |(label, to)| (label, Some(to)));
            let word = label.trim_end_matches(trails);
            // What follows the word: its label's own marks, then those after the link.
            let after = [&label[word.len()..], &raw[whole.len()..]].concat();
            leads_on = after.contains(LEADS_ON) || (leads_on && word.is_empty());
            let ends = after.contains(ENDS).then_some('.');
            if !word.is_empty() {
                all.push(Word {
                    word: word.to_lowercase(),
                    capital: word.starts_with(char::is_uppercase),
                    to: to.map(str::to_string),
                    ends: after.contains('?').then_some('?').or(ends),
                });
            }
        }
        if let Some(last) = all.last_mut().filter(|_| !leads_on) {
            last.ends.get_or_insert('.');
        }
    }
    all
}

/// Whether `text` is a handed message as a turn reads it.
pub fn holds_handed(text: &str) -> bool {
    text.starts_with(HEAD)
}

/// Whether an inbound item was relayed from another session.
pub fn is_relay(transport_meta: &Value) -> bool {
    transport_meta.get(RELAY_META).is_some()
}
