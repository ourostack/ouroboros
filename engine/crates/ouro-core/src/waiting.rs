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
//! The first word is not left to the model alone, since it can't speak while it thinks. Once they
//! have gone [`Waiting::word_within`] without one, the turn loop asks for that word beside the
//! request that has said nothing yet ([`Waiting::ask`]). That one goes on: what it says is the
//! turn's next step, unless the word was the whole answer. Only a word that opens with [`MORE`]
//! isn't, so an answer never goes out twice. A model that is stuck can't write that word either, so
//! somebody who wrote again is then told [`STUCK`] by the turn itself.

use crate::exec::{ModelResponse, StopReason, ToolCall};
use crate::message::{AS_SAID, ContentBlock, SILENT_REPLY};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What the model is told when it ends with text in a chat it already wrote to with
/// `send_message`.
pub const NOT_SENT: &str = "[Not sent: you already wrote to this chat with send_message this turn, so only send_message reaches it. If that text says anything they don't have yet, send that part, then call rest.]";

/// The size of an answer, said under each batch of results as well as in the instructions. With the
/// instructions alone, answers here came out half as long again.
///
/// 45: Ouroboros, 2026-12-31, because asking for 45 gives about 50 and asking for 60 gave 70 to 90.
/// Measured on one agent and one model, in replays of 35 turns; the numbers are on the pull request. Nothing is
/// held or cut over it.
pub const SIZE: &str = " What they get is a text: under 45 words, only what they need and don't have yet, unless they asked for more.";

/// What the model is told of the start of a long answer that nobody has seen, when somebody in the
/// chat wrote before it was whole.
pub const OVERTAKEN: &str = "[Not sent: they wrote in this chat before that answer was finished, so nobody has seen any of it. Read what they wrote below, then write the whole answer again as it should be now, or call rest if none is due.]";

/// What a word opens with when the answer is still to come. They never see it.
pub const MORE: &str = "MORE:";

/// What the turn itself tells somebody who waits when the model goes on saying nothing
/// ([`Waiting::stuck_after`]). It is true of a model that is only slow as well, and asks nothing.
pub const STUCK: &str = "Sorry, I'm stuck: the model I think with isn't answering right now. I'm still trying, so you don't have to write again.";

/// What the result of a `send_message` starts with when it certainly reached nobody and the same call
/// made again goes out.
pub const NOT_SENT_YET: &str = "not sent yet";

/// The rest of a word that opens with [`MORE`].
pub fn after_more(text: &str) -> Option<&str> {
    let (mark, rest) = text.trim_start().split_at_checked(MORE.len())?;
    mark.eq_ignore_ascii_case(MORE).then(|| rest.trim_start())
}

/// Whether a word that starts with `text` may still turn out to open with [`MORE`], or does and
/// says nothing yet.
pub(crate) fn may_open_with_more(text: &str) -> bool {
    let start = text.trim_start();
    let begun = |mark: &str| mark.eq_ignore_ascii_case(start);
    match after_more(text) {
        Some(rest) => rest.is_empty(),
        None => MORE.get(..start.len()).is_some_and(begun),
    }
}

/// What the model is told of a message it sent beside its next work, when they had just been told
/// that the answer is still to come.
pub(crate) const TOLD_ALREADY: &str = "this message was not sent, because a moment ago they were sent a line saying that you're on it. If it says more than that, they don't have it yet: send it again";

/// What follows [`NOT_SENT`] or [`OVERTAKEN`] in `text`, when it opens with one: the words before it
/// reached no one.
pub fn after_unsent(text: &str) -> Option<&str> {
    let mut marks = [NOT_SENT, OVERTAKEN].into_iter();
    marks.find_map(|mark| text.strip_prefix(mark))
}

/// How a second look starts ([`look_again`]).
pub const LOOK_AGAIN: &str = "[Your turn here is over. Read once more what ";

/// What the agent is told in the turn that follows its answer to one person, so that a question in
/// a burst or an ask in passing isn't missed (#4111). `who` wrote `words`, each on one line.
/// `unreported` is there when it used tools since its last look and reported none of them, and
/// names the calls that failed (#4103).
pub fn look_again(who: &str, words: &[String], unreported: Option<&[String]>) -> String {
    let words: String = words.iter().map(|w| format!("- \"{w}\"\n")).collect();
    let gap = unreported.map_or(String::new(), |failed| {
        let failed = match failed {
            [] => String::new(),
            some => format!("These calls of yours failed: {}. ", some.join(", ")),
        };
        format!(
            "{failed}If one of your own tools failed, or left out something they asked for, nobody \
             may be on that yet, even if you found a way round it: report it with report_friction, \
             so somebody can fix it. An empty answer, a wrong request or something you aren't \
             allowed to see is no fault. "
        )
    });
    format!(
        "{LOOK_AGAIN}{who} wrote:\n{words}What you sent them has reached them, so don't say any of \
         it again. If a question there has no answer yet, write only that answer. If there is \
         something for you to do or see to that isn't finished, handed off or saved, start it with \
         hand_off if it can be done now, or save it on a desk card in their words (schedule_task \
         where you have no desk). {gap}A bare yes or no answers only what it was written under. Thinking \
         aloud, jokes, news and what they're doing themselves need nothing. If nothing is missing, \
         call rest.]"
    )
}

/// Whether `text` is a second look, below any heading of its own and any messages still owed there.
pub fn is_look(text: &str) -> bool {
    let text = match text.starts_with("[harness: owed]") {
        true => text.split_once("\n\n").map_or("", |(_, body)| body),
        false => text,
    };
    let line = (text.lines()).find(|l| !l.starts_with('[') || l.starts_with(LOOK_AGAIN));
    line.is_some_and(|l| l.starts_with(LOOK_AGAIN))
}

/// Comes before the messages that have had no word in the thread, or main chat, they were written
/// in.
pub const NO_WORD_YET: &str = "No word yet where they wrote it";

/// What an older version's side turn, which answered beside a chat's busy one, added to the chat's
/// session for its own.
pub const BESIDE: &str = "#side";

/// Reads which of their messages have had no word where they wrote them, each as the line shows
/// it. Asked again each time, since what the turn has read and sent changes as it runs.
#[derive(Clone)]
pub struct NoWordYet(std::sync::Arc<dyn Fn() -> Vec<String> + Send + Sync>);

impl NoWordYet {
    pub fn new(read: impl Fn() -> Vec<String> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(read))
    }
}

impl std::fmt::Debug for NoWordYet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NoWordYet")
    }
}

impl PartialEq for NoWordYet {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for NoWordYet {}

/// The chat a turn answers, where `send_message` reaches it mid-turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waiting {
    /// How the line names the one person who waits: their display name, or "The person".
    /// `None` (a group, mail) shows no line.
    pub who: Option<String>,
    /// Where their wait stands as the turn starts, or goes on after a restart.
    pub wait: Wait,
    /// Which messages the line names, where the chat's host can tell.
    pub no_word_yet: Option<NoWordYet>,
    /// The `send_message` arguments that reach them.
    pub sense: String,
    pub conversation_id: String,
    /// The `in_reply_to` that answers the message the turn opened with, when it is in a thread.
    pub thread: Option<String>,
    /// Whether text the model writes between tool calls shows up to them live.
    pub streams: bool,
    /// Whether an earlier attempt of the turn already wrote there with `send_message`.
    pub wrote: bool,
    /// How long they may go without a word before the turn asks for one. `None` leaves it to the
    /// model.
    pub word_within: Option<Duration>,
    /// How long after it is asked for that word may still begin. One later than that is dropped, and
    /// the turn goes straight on to its answer. `None` waits for it.
    pub word_late: Option<Duration>,
    /// How long a model request may say nothing, or a tool call go on, before the turn goes on
    /// without it once there is something it hasn't read. `None` waits to the end.
    pub lets_go_after: Option<Duration>,
    /// How long the model may say nothing to somebody who wrote again, or whose turn has been stuck
    /// before, until the turn tells them so itself ([`STUCK`]), once. `None` never does.
    pub stuck_after: Option<Duration>,
}

/// How long the person has waited, and when the agent last wrote to them. Kept with the turn's
/// saved steps (`Message::wait`), so a restart doesn't lose it.
///
/// They wait since the oldest message the agent hasn't written to them after reading. When it has
/// written since every one, nothing shows whether that was the answer or only a word on the way,
/// so the count goes on until they write again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// What the model is asked in the one step that writes the word they are owed. It goes with
    /// that request only. A turn that has read `news` from another session keeps it for the step
    /// after, unless waiting could hurt somebody, and only when the request for their answer
    /// `goes_on` meanwhile may the word leave it to that. A `rest` then only means no word.
    /// It asks for the voice because, in trials on 2027-01-01, a word written with little thought
    /// often came out formal without that.
    ///
    /// The word comes before the thinking, so it is asked to settle nothing (#6575). Asked for "the
    /// whole answer if you have it", claude-opus-5.6 at low effort settled 7 of 20 made-up
    /// questions that wanted a decision, and leaned on 8 more; asked like this, none (2027-01-02).
    ///
    /// What the turn has already `sent` them is quoted, so a second word doesn't go against the
    /// first.
    ///
    /// Messages from two places get no answer here, since one text can't reach both, and asked for
    /// a send to each, Sonnet stopped saying that the answer was still to come (#3714).
    pub fn ask(
        &self,
        now_ms: u64,
        wait: &Wait,
        news: bool,
        goes_on: bool,
        sent: &[String],
    ) -> String {
        let who = self.who.as_deref().unwrap_or("The person");
        let waited = span(now_ms.saturating_sub(wait.since_ms));
        let open = "You haven't thought it through yet and may come out either way, so that line has no yes or no in it, no leaning, and nothing you will do, are doing or have done beyond looking";
        let warning = "Only if somebody could be hurt by reading it a few seconds later, this line is that warning instead, saying what is wrong and what to do now; anything merely urgent can wait";
        let answer = format!(
            "the whole answer if nothing is left to weigh up, do or check, as with thanks or a fact you have. Anything else, above all what they want you to decide, agree to, do or change, gets {MORE} and then one short line of your own about what you're looking at first. {open}."
        );
        let news_waits = format!(
            "What another of your sessions handed you stays out of it, even that it came: you are asked for that straight after. {warning}"
        );
        let to_come = ", without the MORE:, which only says that the answer is still to come. You go on right after, so start nothing else first.";
        let no_answer = "If they asked for no answer, call rest instead, unless somebody is in danger and doesn't know it.";
        let (word, then) = match news {
            true if goes_on => (
                format!("{answer} {news_waits}"),
                format!("{to_come} {no_answer}"),
            ),
            true => (
                format!(
                    "one short line of your own about what they wrote, and end there. {open}. {news_waits}"
                ),
                format!(", so start nothing else first. {no_answer}"),
            ),
            false => (
                format!("{answer} {warning}"),
                format!("{to_come} If it needs no reply, call rest."),
            ),
        };
        let sent = match sent {
            [] => String::new(),
            sent => format!(
                " Earlier in this turn you already sent them {}. That still stands, and this line is only about what they have written since.",
                crate::so_far::quoted(sent)
            ),
        };
        // Without a request beside this one, the word already leaves the answer for later.
        let places = match wait.joined && (goes_on || !news) {
            true => format!(
                " If messages with different reply_to addresses wait on you, write only the {MORE} line or that warning, even if you have both answers: each then goes to its own address."
            ),
            false => String::new(),
        };
        format!(
            "[{who} has waited {waited} and you haven't written to them since they wrote. Write to them now, as plain text, in the voice you always write to them in: {word}.{places} It reaches them as soon as you've written it{then}{sent}]"
        )
    }

    /// Takes [`MORE`] off the word in `blocks`, written out or sent. Whether it was there.
    pub(crate) fn take_more(&self, blocks: &mut [ContentBlock]) -> bool {
        let mut more = false;
        for block in blocks {
            let text = match block {
                ContentBlock::Text { text, .. } => text,
                ContentBlock::ToolUse { id, name, input } => {
                    let call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    };
                    match input.get_mut("text") {
                        Some(serde_json::Value::String(text)) if self.reaches_them(&call) => text,
                        _ => continue,
                    }
                }
                _ => continue,
            };
            if let Some(rest) = after_more(text) {
                *text = rest.to_string();
                more = true;
            }
        }
        more
    }

    /// The `send_message` arguments that send them `text`, in the thread they wrote in: a first
    /// word, or the answer one `promised`.
    pub fn word(&self, text: &str, wait: Option<&Wait>, promised: bool) -> serde_json::Value {
        let said = match promised {
            true => "I told them that the answer was still to come. This is it.",
            false => "They have had no word from me since they wrote.",
        };
        let mut input = serde_json::json!({
            AS_SAID: said,
            "sense": self.sense,
            "conversation_id": self.conversation_id,
            "text": text.trim(),
        });
        if let Some(thread) = self.thread_now(wait) {
            input["in_reply_to"] = thread.into();
        }
        input
    }

    /// The thread an answer goes in. One that joined later may be from elsewhere in the chat.
    pub fn thread_now(&self, wait: Option<&Wait>) -> Option<&str> {
        let joined = wait.is_some_and(|wait| wait.joined);
        self.thread.as_deref().filter(|_| !joined)
    }

    /// The line after a word that reached them as plain text, which didn't end the turn.
    pub fn after_word(&self, now_ms: u64, wait: &Wait) -> Option<String> {
        // What just went out isn't counted yet, so `rest` names what has had no word.
        let unnamed = Self {
            no_word_yet: None,
            ..self.clone()
        };
        let line = unnamed.line(now_ms, wait, false)?;
        let line = line.trim_end_matches(']');
        Some(format!(
            "{line} What you just wrote has reached them. If it was the whole answer, call rest; if not, go on: they still need the answer.]"
        ))
    }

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
    /// them 30 s ago.`, then the [`SIZE`] of the answer. Once the turn `wrote` with `send_message`,
    /// it says that is its voice. When the one message of theirs the turn read is in a thread, it
    /// says the answer goes there, then names what has had no word where they wrote it.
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
        // A batch of results puts the turn's opening, which gives the same id, further back.
        let thread = self.thread_now(Some(wait)).map_or(String::new(), |id| {
            format!(
                " The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"{id}\"."
            )
        });
        // On a call they hear it, so it is no text.
        let size = if self.sense == "voice" { "" } else { SIZE };
        let left = (self.no_word_yet.as_ref()).map_or_else(Vec::new, |read| (read.0)());
        let left = match left.as_slice() {
            [] => String::new(),
            left => format!(" {NO_WORD_YET}: {}.", left.join("; ")),
        };
        Some(format!(
            "[{who} has waited {waited} for your reply; {last}{voice}.{size}{thread}{left}]"
        ))
    }
}

/// Whether `text` is a line [`Waiting::line`] wrote, or a second look, not something a person said.
pub fn is_line(text: &str) -> bool {
    text.starts_with('[') && text.contains(" has waited ") && text.contains(" for your reply; ")
        || is_look(text)
}

fn span(ms: u64) -> String {
    let s = ms / 1000;
    if s < 120 {
        format!("{s} s")
    } else {
        format!("{} min", s / 60)
    }
}

pub(crate) fn is_rest(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::ToolUse { name, .. } if name == "rest")
}

/// The words and calls of `step`, without a `rest`, which says only that the turn is done.
fn said_and_called(step: &ModelResponse) -> String {
    let mut all = step.text();
    for block in &step.blocks {
        if let ContentBlock::ToolUse { name, input, .. } = block
            && !is_rest(block)
        {
            all += &format!("\n{name} {input}");
        }
    }
    all.trim().to_string()
}

/// What a turn that has read news is asked about `held`, the step it was writing when somebody
/// wrote in the chat: the `times`th time in `waited_ms`. A model that missed a danger once would
/// miss it again in the same words, so from the second time it is asked about harm.
/// [`go_ahead`] reads the answer, which nobody else sees.
pub(crate) fn still_goes(held: &ModelResponse, times: u32, waited_ms: u64) -> String {
    let (why, read, now) = if times < 2 {
        (
            "hasn't gone out: the lines above were written while you wrote it.".into(),
            "Read those lines, then answer",
            "is about to",
        )
    } else {
        (
            format!(
                "still hasn't gone out: people have written over it {times} times in the {} since \
                 you first had something to send. SEND can be held up again in the same way.",
                span(waited_ms)
            ),
            "Read the lines above. If they stop it or want it otherwise, it doesn't go out as it \
             is. If they don't: could somebody be hurt by reading it later than now, even if it \
             doesn't say so itself? Then it is SEND NOW. Missing or losing something isn't being \
             hurt, and having waited long is no reason.\nAnswer",
            "could",
        )
    };
    format!(
        "[Your message below {why}\n---\n{}\n---\n\
         {read} with one of these and nothing else. SEND: it goes out \
         exactly as it is. SEND NOW: the same, even if they write more meanwhile; only when \
         somebody {now} get hurt, not for anything merely urgent. {SILENT_REPLY}: nothing \
         goes out. AGAIN: it doesn't go out, and you write what does next. Nobody sees this \
         answer.]",
        said_and_called(held)
    )
}

/// What an answer to [`still_goes`] says about the step it was asked about.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum StillGoes {
    /// It goes out.
    Yes,
    /// It goes out, even if somebody wrote again.
    Now,
    /// Nothing goes out.
    Silence,
    /// Nothing goes out, and the turn writes again without being asked.
    Again,
}

/// The words of `answer` when it is whole and holds nothing else.
fn only_words(answer: &ModelResponse) -> Option<String> {
    let words = |b: &ContentBlock| b.is_thinking() || matches!(b, ContentBlock::Text { .. });
    (answer.stop == StopReason::EndTurn && answer.blocks.iter().all(words))
        .then(|| answer.text().trim().to_string())
}

/// Only a whole answer that is one of the words and nothing else counts, or one with a `rest`,
/// which is silence whatever is beside it.
pub(crate) fn go_ahead(answer: &ModelResponse) -> StillGoes {
    let whole = matches!(answer.stop, StopReason::EndTurn | StopReason::ToolUse);
    if whole && answer.blocks.iter().any(is_rest) {
        return StillGoes::Silence;
    }
    match only_words(answer).as_deref() {
        Some("SEND") => StillGoes::Yes,
        Some("SEND NOW") => StillGoes::Now,
        Some(SILENT_REPLY) => StillGoes::Silence,
        _ => StillGoes::Again,
    }
}

/// What a turn is asked about `call` once it is approved, when the conversation went on between its
/// request and the yes. [`runs`] reads the answer, which nobody else sees.
pub(crate) fn still_runs(call: &ToolCall) -> String {
    format!(
        "[They have now approved this call, which hasn't run yet:\n---\n{} {}\n---\n\
         Their yes is to exactly that, as it stood when you asked. Read everything said here since \
         you asked, by them, by others and by you. Then answer with one of these words and nothing \
         else. RUN: nothing said since changes whether this exact call should run, as when the \
         talk was about something else or they only asked about it. STOP: it shouldn't run as it \
         is, because somebody set a condition it doesn't meet or you can't tell that it meets, \
         wants it otherwise or later, or what it rests on is no longer true. Nobody sees this \
         answer.]",
        call.name, call.input
    )
}

/// Whether an answer to [`still_runs`] lets the call go: only a whole one that is the word and
/// nothing else.
pub(crate) fn runs(answer: &ModelResponse) -> bool {
    only_words(answer).as_deref() == Some("RUN")
}

/// What the turn is told in the place of a result, when [`runs`] said no.
pub(crate) const APPROVED_BUT_NOT_RUN: &str = "this did not run: they approved it, but what was said here after you asked means it shouldn't run as it was. If it is still wanted, ask again with what is true now. Otherwise say that it didn't run, and why";

/// What the turn is told in the place of a result, when words written since it asked can't be shown
/// to it ([`crate::CancelToken::miss_words`]).
pub(crate) const APPROVED_BUT_UNREAD: &str = "this did not run: they approved it, but something sent here after you asked isn't all in front of you, and it may change what they want. If it is a file, open it and read all of it. If it is words you can't read, such as a message that a model refused, ask them what it said. Tell them that it didn't run and why. Then ask again with what is true now, if it is still wanted";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ari() -> Waiting {
        Waiting {
            who: Some("Ari".into()),
            wait: Wait::since(1_000),
            no_word_yet: None,
            sense: "teams".into(),
            conversation_id: "chat-1".into(),
            thread: None,
            streams: true,
            wrote: false,
            word_within: None,
            word_late: None,
            lets_go_after: None,
            stuck_after: None,
        }
    }

    #[test]
    fn says_how_long_they_have_waited_and_since_the_last_word() {
        assert_eq!(
            ari().line(48_000, &ari().wait, false).unwrap(),
            format!(
                "[Ari has waited 47 s for your reply; you have not written to them yet this turn.{SIZE}]"
            )
        );
        let mut wrote = ari().wait;
        wrote.wrote(220_000);
        assert_eq!(
            ari().line(400_000, &wrote, true).unwrap(),
            format!(
                "[Ari has waited 6 min for your reply; you last wrote to them 3 min ago. Only send_message reaches them now, so send anything more with it, then call rest.{SIZE}]"
            )
        );
        let left = Waiting {
            no_word_yet: Some(NoWordYet::new(|| vec!["\"ask Theo\" (m2)".into()])),
            ..ari()
        };
        assert_eq!(
            left.line(48_000, &left.wait, false).unwrap(),
            format!(
                "[Ari has waited 47 s for your reply; you have not written to them yet this turn.{SIZE} No word yet where they wrote it: \"ask Theo\" (m2).]"
            )
        );
        let group = Waiting { who: None, ..ari() };
        assert_eq!(group.line(48_000, &ari().wait, true), None);
    }

    #[test]
    fn a_word_to_messages_from_two_places_is_not_one_text_for_both() {
        let mut wait = ari().wait;
        let asks = |wait: &Wait| ari().ask(48_000, wait, false, true, &[]);
        let on_news = |wait: &Wait| ari().ask(48_000, wait, true, false, &[]);
        assert!(!asks(&wait).contains("different reply_to"));
        wait.read(5_000);
        assert!(asks(&wait).contains("write only the MORE: line"));
        assert!(!on_news(&wait).contains("whole answer"));
    }

    #[test]
    fn a_call_is_not_told_the_size_of_a_text() {
        let call = Waiting {
            sense: "voice".into(),
            ..ari()
        };
        assert_eq!(
            call.line(48_000, &ari().wait, false).unwrap(),
            "[Ari has waited 47 s for your reply; you have not written to them yet this turn.]"
        );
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
            format!(
                "[Ari has waited 47 s for your reply; you have not written to them yet this turn.{SIZE} The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"m-7\".]"
            )
        );
        assert!(is_line(&line));
        let mut wrote = ari().wait;
        wrote.wrote(47_000);
        let line = threaded.line(48_000, &wrote, true).unwrap();
        assert!(line.ends_with(&format!("then call rest.{SIZE} The message that opened this turn is in a thread, so its answer goes there: in_reply_to \"m-7\".]")), "{line}");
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
