//! What the agent is told in place of a turn the model provider blocked.
//!
//! A blocked turn's words would get the next one blocked too, so they are left out. The agent still
//! has to know that something was there: whose it was, when, that it was blocked, and what it had
//! already said and done. All of that is read from the records each time the history is, and none
//! of it is stored to go stale. [`ouro_core::message::sendable_messages`] puts it in the gap.

use crate::heart::scheduler::resolve_task_trust;
use crate::{Daemon, recent_exchange::evidence_of, resume::REFUSED, sent_to};
use ouro_arc::{ArcStore, BlockedRuns, ScheduledTask, format_iso8601_utc};
use ouro_core::turn::{
    HOOK_BLOCKED_TOOL_RESULT_PREFIX, INTERRUPTED_TOOL_RESULT_PREFIX, SKIPPED_TOOL_RESULT_PREFIX,
};
use ouro_core::{ContentBlock, Message, ModelError, Role, TriedModel, Trust};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::relay::is_brought;
use ouro_sense_host::runner::{ReplyTo, asked, is_refusal_reply};
use sha2::{Digest, Sha256};

/// The most characters of one message already sent that are repeated.
const SENT_CHARS: usize = 600;

/// How many of the messages already sent are repeated, the newest.
const SENT_SHOWN: usize = 3;

/// What comes before the notes a blocked turn held. They name the agent's other chats.
const HELD: &str = " It held notes from your other sessions: ";

/// `why` for a guest's turn: a turn no higher than its own is told of whole, but for its notes.
/// Of any other, only that the provider blocked it.
pub(crate) fn for_guest(why: &str, own: bool) -> String {
    match why.split_once(HELD) {
        _ if !own => format!("{REFUSED}, so it isn't shown here"),
        Some((before, _)) => before.into(),
        None => why.into(),
    }
}

/// Why the blocked turn `key`, whose messages are `turn`, isn't shown. `category` is what its
/// provider gave, `refusal` when that was nothing.
pub(crate) fn blocked_turn(
    store: &ArcStore,
    key: &str,
    category: &str,
    turn: &[Message],
) -> ouro_arc::Result<String> {
    let context = turn.first().and_then(turn_context_of).unwrap_or_default();
    let (at, who, _) = evidence_of(context);
    let line = |name: &str| context.lines().find_map(|l| l.strip_prefix(name));
    let mut why = format!("{REFUSED} on ");
    let mut texts = (turn.iter().take(1))
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } if text != context => Some(text),
            _ => None,
        });
    why += &match (&who, line("sense: ")) {
        _ if texts.next().is_some_and(|text| is_brought(text)) => {
            "something another of your sessions had for this chat, which nobody here wrote".into()
        }
        (Some(who), _) => format!("{who}'s message"),
        (None, Some("scheduler" | "habit")) => "a task of yours, with nobody writing".into(),
        (None, _) => "a message".into(),
    };
    if let Some(at) = at {
        why += &format!(" from {}", crate::format_utc_iso8601(at));
    }
    if category != "refusal" && category != ModelError::UNLISTED_REFUSAL {
        why += &format!(" (the reason it gave: {category})");
    }
    why += ", so that turn isn't shown here. Such blocks can be mistakes, and the harness has asked the other models it may, so don't resend it, reword it or pass it on to get it through. If the same work keeps being blocked, stop, say so, and find a properly different way or a person for that part.";

    let joined = store.joined_to(key)?;
    let joined: Vec<_> = joined.iter().map(String::as_str).collect();
    match store.refused_keys(&joined)?.len() {
        0 => {}
        1 => why += " One more message had joined it.",
        n => why += &format!(" {n} more messages had joined it."),
    }

    let room = line("reply_to: ").and_then(|to| serde_json::from_str::<ReplyTo>(to).ok());
    let sent = room.map_or_else(Vec::new, |room| sent_to(turn, &room));
    let (notices, answers): (Vec<_>, Vec<_>) =
        (store.answers_sent(key)?.into_iter()).partition(|text| is_refusal_reply(text));
    let blocked = store.words_of_blocked(key)?;
    // The newest of each: only the second says when.
    for said in [&sent, &answers] {
        let older = said.len().saturating_sub(SENT_SHOWN);
        if older > 0 {
            why += &format!(
                " You had already sent here {} messages; the last {SENT_SHOWN} follow.",
                said.len()
            );
        }
        for text in &said[older..] {
            if quotes(text, &blocked) {
                why += " You had already sent here an answer that quotes what was blocked, so its words are left out too.";
                continue;
            }
            why += &format!(" You had already sent here: \"{}\".", clipped(text));
        }
    }
    // A job has no chat that shows how far it had got.
    if matches!(line("sense: "), Some("scheduler" | "habit"))
        && let text = without(&last_words(turn), &blocked)
        && !text.is_empty()
    {
        why += &format!(" The last thing you wrote in it: \"{}\".", clipped(&text));
    }
    let ran = tools_run(turn);
    if !ran.is_empty() {
        why += &format!(" It had run: {}.", ran.join(", "));
    }
    if !(sent.is_empty() && answers.is_empty()) || ran.iter().any(|call| call.contains(FINISHED)) {
        why += " What was sent or finished still stands, so don't do it again.";
    }
    if ran.iter().any(|call| call.contains(UNKNOWN)) {
        why += " Look whether an unknown one went through before you do it again.";
    }
    if !notices.is_empty() {
        why +=
            " They were told that you stopped, so a later turn needn't bring it up unless they do.";
    }
    let notes = store.notes_of_refused(key)?;
    if !notes.is_empty() {
        let each: Vec<_> = (notes.iter())
            .map(|(id, read)| format!("`{id}`{}", if *read { "" } else { " (never read)" }))
            .collect();
        why += &format!(
            "{HELD}{}. If you need one, open it by itself with peek_session's `message`.",
            each.join(", ")
        );
    }
    Ok(why)
}

fn clipped(text: &str) -> String {
    let mut chars = text.chars();
    let mut clipped: String = chars.by_ref().take(SENT_CHARS).collect();
    if chars.next().is_some() {
        clipped.push('…');
    }
    clipped
}

/// The last words of the agent's own in `turn`.
fn last_words(turn: &[Message]) -> String {
    (turn.iter().rev())
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.text().trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// `text` with a mark for each piece that repeats the `blocked` words. How far a job had got is
/// worth keeping, and what it wrote often names what it was asked.
fn without(text: &str, blocked: &[String]) -> String {
    let runs = BlockedRuns::of(blocked.iter().map(String::as_str));
    let (mut kept, mut at) = (String::new(), 0);
    let mut open = false;
    for piece in runs.find(text) {
        if piece.start > at || !open {
            kept.push_str(&text[at.min(piece.start)..piece.start]);
            kept.push_str("[…]");
        }
        (at, open) = (piece.end, true);
    }
    kept.push_str(&text[at..]);
    match quotes(&kept, blocked) {
        true => "[left out: it repeats what was blocked]".into(),
        false => kept,
    }
}

/// The last thing a blocked job wrote, for the chat that waits for it.
pub(crate) fn wrote(store: &ArcStore, key: &str, turn: &[Message]) -> String {
    unblocked(store, key, &last_words(turn))
}

/// `text` without what repeats the words of the blocked turn `key`.
pub(crate) fn unblocked(store: &ArcStore, key: &str, text: &str) -> String {
    // Without the records nobody can tell what in it was blocked.
    (store.words_of_blocked(key)).map_or_else(|_| String::new(), |b| without(text, &b))
}

/// The category the provider gave for the blocked turn `key`, `refusal` when that isn't known.
pub(crate) fn category_of(store: &ArcStore, key: &str) -> String {
    let known = store.refused_keys(&[key]).ok();
    known
        .and_then(|mut of| of.remove(key))
        .unwrap_or_else(|| "refusal".into())
}

/// Makes the task that tells `task`'s chat that the provider blocked its turn `key`; `false` when
/// the agent can't tell it.
pub(crate) fn tell_chat(
    daemon: &Daemon,
    store: &ArcStore,
    task: &ScheduledTask,
    key: &str,
    who: (&str, &[TriedModel]),
    asked_first: bool,
) -> ouro_arc::Result<bool> {
    let session = format!("scheduled:{}", task.id);
    let history = daemon.load_history(&session).unwrap_or_default();
    let turn = crate::resume::span(&history, key)
        .map(|(_, start, end)| &history[start..end])
        .unwrap_or_default();
    let tells = tell_of_blocked(
        store,
        task,
        key,
        who,
        turn,
        asked_first,
        daemon.clock().now_ms(),
    )?;
    let Some(tells) = tells else {
        return Ok(false);
    };
    if store.get_scheduled_task(&tells.id)?.is_none() {
        store.create_scheduled_task(&tells)?;
    }
    Ok(true)
}

/// Which tools `turn` had run by the time it was blocked, for somebody else to read.
fn had_run(turn: &[Message]) -> String {
    let ran = tools_run(turn);
    if ran.is_empty() {
        return String::new();
    }
    let unknown = ran.iter().any(|call| call.contains(UNKNOWN));
    format!(
        " In that turn it had run: {}. What finished still stands{}.",
        ran.join(", "),
        match unknown {
            true => "; look whether an unknown one went through before anybody does it again",
            false => "",
        }
    )
}

/// How the id of a task begins that tells a chat what kept another task from writing there. The
/// news of a handed-off job goes out once, so there the rest is that task's id.
pub(crate) const TELLS_OF_TASK: &str = "refusal-of-task-";

/// `task` was to write to a person and the provider blocked its turn `key`. The task that tells
/// them, in the agent's own words; `None` where the agent can't, or nobody would read it.
fn tell_of_blocked(
    store: &ArcStore,
    task: &ScheduledTask,
    key: &str,
    (category, tried): (&str, &[TriedModel]),
    turn: &[Message],
    asked_first: bool,
    now_ms: u64,
) -> ouro_arc::Result<Option<ScheduledTask>> {
    let trust = resolve_task_trust(task);
    let sense = task.target_sense.as_deref().unwrap_or_default();
    if trust < Trust::Friend || matches!(sense, "a2a" | "voice") {
        return Ok(None);
    }
    let made = task.created_at_ms.map_or_else(
        || "when it was set up isn't known".into(),
        |at| format!("set up at {}", format_iso8601_utc(at)),
    );
    let (what, which) = match asked_first {
        true => (
            "a job of yours that had stopped to ask for approval",
            "A job of yours that had stopped to ask for approval",
        ),
        false if crate::heart::hand_off::is_of_one(&task.id) => (
            "news of a job you had handed off for this chat",
            "A task of yours that was to write in this chat",
        ),
        false => (
            "something to tell or remind them of",
            "A task of yours that was to write in this chat",
        ),
    };
    let sent = match store.session_sent(&format!("scheduled:{}", task.id))? {
        Some(_) => "a message of it may have gone out. Look at the exchange above first",
        None => "no message of it is known to have gone out here",
    };
    let under = (task.target_in_reply_to.as_deref()).map_or_else(String::new, |id| {
        format!("\n- Where: in a reply thread, so send with `in_reply_to` `{id}`.")
    });
    let mut tells = store.wake_task(
        match crate::heart::hand_off::is_of_one(&task.id) {
            true => format!("{TELLS_OF_TASK}{}", task.id),
            false => format!("{TELLS_OF_TASK}{:x}", Sha256::digest(key.as_bytes())),
        },
        "Tell them what became of a blocked task".into(),
        format!(
            "{which} was blocked before it was done. They know nothing of it yet unless the exchange above shows otherwise.\n\
             What is known:\n\
             - Task: {what}, {made}. Its words are left out, since they were part of what was blocked. The exchange above may show what it was for.\n\
             - Blocked by: the model provider's safety check. Such a check can be wrong, and it reads all that the turn held, so what set it off isn't known.\n\
             - {}\n\
             - Done before the block: {sent}.{}\n\
             - Next: nothing does it again by itself. What they write next goes to your usual model as always.{under}\n\
             If they wait for it or would miss it, tell them now, in your own words and in a sentence or two, the way you talk to them: what it was about, that it was blocked and by whom, that the other models were tried if they were, and that it isn't coming by itself. \
             Go only by what is here, and leave out what isn't known. Don't try the task again, reworded or not. \
             Rest if nobody waits for it, or they have been told already.",
            asked(category, tried),
            had_run(turn),
        ),
        trust.as_str(),
        now_ms,
    );
    tells.target_sense.clone_from(&task.target_sense);
    tells
        .target_conversation_id
        .clone_from(&task.target_conversation_id);
    tells
        .target_in_reply_to
        .clone_from(&task.target_in_reply_to);
    tells
        .created_by_session
        .clone_from(&task.created_by_session);
    Ok(Some(tells))
}

/// What became of a background turn that the provider blocked, for whoever waits for it: who was
/// asked, and which tools `turn` had run by then.
pub(crate) fn blocked_job(category: &str, tried: &[TriedModel], turn: &[Message]) -> String {
    let mut why = format!(
        "the model provider's safety check blocked its turn. {}",
        asked(category, tried)
    );
    why += &had_run(turn);
    why += " Such a check can be wrong, and it reads all that the turn held, so what set it off isn't known. Told to go on, the job finds a note of this in that turn's place, and none of that turn's words. Its new prompt still holds the job it was given. The same work can be blocked again, so don't send it back reworded to get it through: give it what is left, or say that this part needs a different way or a person. If somebody waits for this, tell them so in your own words";
    why
}

/// Whether `text` repeats any of the `blocked` words, a line of them or a long piece, which would
/// carry them along. A few common words count only when they are quoted.
fn quotes(text: &str, blocked: &[String]) -> bool {
    let runs = BlockedRuns::of(blocked.iter().map(String::as_str));
    if runs.find(text).next().is_some() {
        return true;
    }
    (blocked.iter())
        .flat_map(|words| std::iter::once(words.as_str()).chain(words.lines()))
        .map(str::trim)
        .filter(|words| !words.is_empty())
        .any(|words| match words.chars().count() {
            0..12 => ['"', '\u{201c}', '\'', '\u{2018}']
                .iter()
                .any(|q| text.contains(&format!("{q}{words}"))),
            _ => text.contains(words),
        })
}

const NOT_RUN: &str = "";
const FINISHED: &str = "(finished)";
const UNKNOWN: &str = "(not known to have finished)";

/// The tools `turn` ran and how each call ended, by name. Its arguments aren't told: they may be
/// what was blocked. An `id` is, since it says which thing was changed.
fn tools_run(turn: &[Message]) -> Vec<String> {
    let mut calls: Vec<(&str, String, &str)> = Vec::new();
    for block in turn.iter().flat_map(|m| &m.content) {
        match block {
            ContentBlock::ToolUse { id, name, input } => {
                let which = (input["id"].as_str())
                    .filter(|id| id.len() <= 80 && !id.contains(char::is_whitespace))
                    .map(|id| format!(" {id}"))
                    .unwrap_or_default();
                calls.push((id, format!("{name}{which}"), UNKNOWN));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                // Providers can use an id again in a later step, so a result ends the latest call.
                let call = calls.iter_mut().rev().find(|(id, ..)| id == tool_use_id);
                if let Some((.., how)) = call {
                    *how = match is_error {
                        true if content.starts_with(SKIPPED_TOOL_RESULT_PREFIX) => NOT_RUN,
                        // A hook can say no after the call has run.
                        true if content.starts_with(INTERRUPTED_TOOL_RESULT_PREFIX)
                            || content.starts_with(HOOK_BLOCKED_TOOL_RESULT_PREFIX) =>
                        {
                            UNKNOWN
                        }
                        true => "(failed)",
                        false => FINISHED,
                    };
                }
            }
            _ => {}
        }
    }
    let mut ran: Vec<(String, usize)> = Vec::new();
    for (_, call, how) in calls.into_iter().filter(|(.., how)| *how != NOT_RUN) {
        let line = format!("{call} {how}");
        match ran.iter_mut().find(|(told, _)| *told == line) {
            Some((_, times)) => *times += 1,
            None => ran.push((line, 1)),
        }
    }
    (ran.into_iter())
        .map(|(line, times)| match times {
            1 => line,
            n => format!("{line} {n} times"),
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_arc::InboundEvent;
    use serde_json::json;

    /// A blocked turn `k` with `evidence`, which ran `steps`, as the history is then read.
    fn told(evidence: &str, reason: &str, steps: Vec<Message>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let payload = json!({ "session": "chat:orchard" });
        let event = InboundEvent {
            transport: "chat",
            idempotency_key: "k",
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn("k", 3, 1).unwrap();
        store
            .refuse_turn("k", reason, None, &[], &Default::default(), 2)
            .unwrap();
        let mut opening = Message::user_text("SECRET").with_id("turn:k");
        let block = ouro_mind::prompt::render_turn_context(evidence).unwrap();
        opening.content.insert(0, ContentBlock::text(block));
        let mut history = vec![opening];
        history.extend(steps);
        crate::resume::hide_refused(&store, &mut history).unwrap();
        let sent = ouro_core::message::sendable_messages(&history);
        assert_eq!(sent.len(), 1, "one note for the whole turn: {sent:?}");
        let note = sent[0].text();
        assert!(!note.contains("SECRET"), "{note}");
        note
    }

    #[test]
    fn a_blocked_message_leaves_who_when_why_and_what_was_done() {
        let to = json!({ "sense": "chat", "conversation_id": "orchard" });
        let send = json!({ "sense": "chat", "conversation_id": "orchard", "text": "On it." });
        let steps = vec![
            Message::assistant(vec![
                ContentBlock::tool_use("a", "send_message", send),
                ContentBlock::tool_use("b", "pause_watch", json!({ "id": "w1" })),
                ContentBlock::tool_use("c", "read_file", json!({ "path": "SECRET" })),
                ContentBlock::tool_use("d", "read_file", json!({ "path": "SECRET 2" })),
            ]),
            Message::user(vec![
                ContentBlock::tool_result("a", r#"{"delivered": true}"#, false),
                ContentBlock::tool_result("b", "done", false),
                ContentBlock::tool_result("c", "SECRET", false),
            ]),
        ];
        let evidence = format!(
            "time_utc: 2027-03-04T05:06:07Z\nsense: chat\nreply_to: {to}\nsender: Nora (friend_id: nora)\ntrust: Friend"
        );
        let note = told(&evidence, "policy", steps);
        for part in [
            "the model provider blocked your turn on Nora's message from 2027-03-04T05:06:07",
            "(the reason it gave: policy)",
            "You had already sent here: \"On it.\"",
            "send_message (finished)",
            "pause_watch w1 (finished)",
            "read_file (finished)",
            "read_file (not known to have finished)",
            "still stands, so don't do it again",
            "Look whether an unknown one went through",
        ] {
            assert!(note.contains(part), "no {part:?} in {note}");
        }
        assert!(!note.contains("They were told"), "nobody was: {note}");
    }

    #[test]
    fn a_blocked_job_claims_no_message_and_an_unnamed_reason_is_left_out() {
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: scheduler\ntrust: Own";
        let note = told(evidence, "words of the provider's own", Vec::new());
        assert!(
            note.contains("a task of yours, with nobody writing"),
            "{note}"
        );
        for part in [
            "'s message",
            "the reason it gave",
            "already sent",
            "had run",
        ] {
            assert!(!note.contains(part), "{part:?} in {note}");
        }
    }

    #[test]
    fn a_call_is_told_as_it_ended_though_a_later_one_has_its_id() {
        let step = |id: &str, error: bool| {
            [
                Message::assistant(vec![ContentBlock::tool_use(
                    "c",
                    "pay",
                    json!({ "id": id }),
                )]),
                Message::user(vec![ContentBlock::tool_result("c", "SECRET", error)]),
            ]
        };
        let failed = step("one", true);
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: chat\ntrust: Friend";
        let note = told(evidence, "safety", failed.to_vec());
        assert!(note.contains("pay one (failed)"), "{note}");
        assert!(
            !note.contains("don't do it again"),
            "nothing was done: {note}"
        );
        let both = [failed, step("two", false)].concat();
        let note = told(evidence, "safety", both);
        assert!(
            note.contains("pay one (failed), pay two (finished)"),
            "{note}"
        );
    }

    #[test]
    fn an_answer_that_repeats_what_was_blocked_is_told_without_its_words() {
        let blocked = [
            "Where is the green ladder?\nAnd the paint".to_string(),
            "wtf".into(),
        ];
        for said in [
            "You asked: Where is the green ladder?",
            "\"wtf\" is fair",
            "And the paint: shed",
            "You asked where is the green ladder, so: Where is the green ladd… In the shed.",
        ] {
            assert!(quotes(said, &blocked), "{said}");
        }
        for said in [
            "In the shed.",
            "The green ladder is there.",
            "no wtf moments today",
        ] {
            assert!(!quotes(said, &blocked), "{said}");
        }
    }

    /// A restart, or a hook that hid the result, leaves open whether it ran. A skipped call didn't.
    #[test]
    fn a_call_is_told_as_unknown_when_nobody_knows_and_not_at_all_when_it_never_ran() {
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: chat\ntrust: Friend";
        let note = |result: &str| {
            let call = ContentBlock::tool_use("c", "pay", json!({ "id": "one" }));
            let result = ContentBlock::tool_result("c", result, true);
            let steps = vec![Message::assistant(vec![call]), Message::user(vec![result])];
            told(evidence, "safety", steps)
        };
        for unknown in ["interrupted: SECRET", "blocked by hook: SECRET"] {
            let note = note(unknown);
            assert!(
                note.contains("pay one (not known to have finished)"),
                "{note}"
            );
            assert!(note.contains("Look whether"), "{note}");
        }
        assert!(!note("skipped: cancelled").contains("pay"));
    }

    #[test]
    fn what_a_blocked_job_wrote_keeps_its_place_but_not_the_blocked_words() {
        let blocked = ["Where is the green ladder in the old shed?".to_string()];
        let said = without(
            "Checked. You asked: Where is the green ladder in the old shed? So I looked.",
            &blocked,
        );
        assert!(
            !said.contains("green ladder")
                && said.contains("Checked.")
                && said.contains("So I looked."),
            "{said}"
        );
        assert_eq!(
            without("Tram A is done; B is next.", &blocked),
            "Tram A is done; B is next."
        );
        assert_eq!(without("", &blocked), "");
    }

    #[test]
    fn a_guest_hears_of_a_higher_turn_only_that_it_was_blocked() {
        let why = format!("{REFUSED} on Nora's message{HELD}`note:chat:other:1`");
        assert_eq!(
            for_guest(&why, true),
            format!("{REFUSED} on Nora's message")
        );
        let bare = for_guest(&why, false);
        assert!(!bare.contains("Nora") && !bare.contains("note:"), "{bare}");
    }
}
