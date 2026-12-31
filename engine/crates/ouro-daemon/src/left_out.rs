//! What the agent is told in place of a turn the model provider blocked.
//!
//! A blocked turn's words would get the next one blocked too, so they are left out. The agent still
//! has to know that something was there: whose it was, when, that it was blocked, and what it had
//! already said and done. All of that is read from the records each time the history is, and none
//! of it is stored to go stale. [`ouro_core::message::sendable_messages`] puts it in the gap.

use crate::{recent_exchange::evidence_of, resume::REFUSED, sent_to};
use ouro_arc::{ArcStore, BlockedRuns};
use ouro_core::redact::SecretRedactor;
use ouro_core::turn::{
    HOOK_BLOCKED_TOOL_RESULT_PREFIX, INTERRUPTED_TOOL_RESULT_PREFIX, SKIPPED_TOOL_RESULT_PREFIX,
};
use ouro_core::{ContentBlock, Message, ModelError};
use ouro_mind::prompt::{neutralize_turn_context_tags, turn_context_of};
use ouro_sense_host::host::snippet;
use ouro_sense_host::runner::{ReplyTo, is_refusal_reply};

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
    redactor: &SecretRedactor,
) -> ouro_arc::Result<String> {
    let context = turn.first().and_then(turn_context_of).unwrap_or_default();
    let (at, who, _) = evidence_of(context);
    let line = |name: &str| context.lines().find_map(|l| l.strip_prefix(name));
    let mut why = format!("{REFUSED} on ");
    why += &match (&who, line("sense: ")) {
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

    let blocked = store.words_of_blocked(key)?;
    why += &answered(store, key, "It", &blocked, redactor)?;
    let joined = store.joined_to(key)?;
    let joined: Vec<_> = joined.iter().map(String::as_str).collect();
    let refused = store.refused_keys(&joined)?;
    match refused.len() {
        0 => {}
        1 => why += " One more message had joined it.",
        n => why += &format!(" {n} more messages had joined it."),
    }
    for key in joined.iter().filter(|key| refused.contains_key(**key)) {
        why += &answered(store, key, "One that joined", &blocked, redactor)?;
    }

    let room = line("reply_to: ").and_then(|to| serde_json::from_str::<ReplyTo>(to).ok());
    let sent = room.map_or_else(Vec::new, |room| sent_to(turn, &room));
    let (notices, answers): (Vec<_>, Vec<_>) =
        (store.answers_sent(key)?.into_iter()).partition(|text| is_refusal_reply(text));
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
            let clipped: String = text.chars().take(SENT_CHARS).collect();
            let more = if clipped.len() < text.len() {
                "…"
            } else {
                ""
            };
            why += &format!(" You had already sent here: \"{clipped}{more}\".");
        }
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

/// Which message the blocked one `key` answered, when it answered one: often all that says what a
/// short message was about. `which` names the blocked one.
fn answered(
    store: &ArcStore,
    key: &str,
    which: &str,
    blocked: &[String],
    redactor: &SecretRedactor,
) -> ouro_arc::Result<String> {
    let Some(to) = store.answers_of(key)? else {
        return Ok(String::new());
    };
    let said = store.answered(&[Some(&to)])?.pop().flatten();
    // Hidden before the cut, which could leave half a key. Other sessions can read this note.
    let short = |said: &str| snippet(&redactor.redact_elsewhere(said));
    let said = match said.as_deref().map(|said| (said, short(said))) {
        Some((whole, _)) if quotes(whole, blocked) => {
            "it repeats what was blocked, so its words are left out too".into()
        }
        Some((_, Some(short))) => format!("\"{short}\""),
        _ => "its text isn't available here".into(),
    };
    let how = if to.thread {
        "was in the thread that starts with"
    } else {
        "answered"
    };
    let told = format!(" {which} {how} message {}: {said}.", to.id);
    Ok(neutralize_turn_context_tags(&told).into_owned())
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
        crate::resume::hide_refused(&store, &mut history, &SecretRedactor::new()).unwrap();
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
