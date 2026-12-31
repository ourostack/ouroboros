//! One look at the waits still ahead, before a turn that leaves something waiting rests.
//!
//! An agent plans the steps left before people have something in the order it wrote them down,
//! and while nothing is late it seldom asks whether one could start now. Told that beforehand, or
//! asked beside the call that puts the work off, it went on as before. Asked once it had nothing
//! else to do, it found and cut such waits (docs/testing-guide.md has the counts). So the first
//! `rest` of such a turn is handed back with the question. The next one ends the turn, whatever
//! the agent makes of it: nothing is held or refused.

use crate::exec::ToolCall;
use crate::message::{ContentBlock, Message, Role};
use serde_json::Value;

/// How the question starts, so a turn that has been asked, also before a restart, isn't again.
pub const LEAVES_WAITING: &str = "[harness: this turn is about to end, and it leaves this waiting:";

const QUESTION: &str = "]
Is the line working as fast as it can on that, or can it go faster? Follow it from here until the people it's for really have it, and look at every wait on the way.
- A step that waits for another one's answer without using it: start it now, beside the other.
- A wait that is only there because we chose it, or because a queue, updater, machine, tool or rule of ours is slow: that's a fault, not the weather. Take it out, or get its cause fixed now. Somebody being on it already counts only if you look and it's moving.
Skip no test or read, send or switch on nothing early, and keep to any order a person set. Do what you find in this turn. If there is nothing, just end the turn again.";

/// Why the first `rest` of such a turn didn't end it.
pub const NOT_YET: &str = "one look first, asked below. The next rest ends the turn";

/// The most of the turn's calls the question names, its newest, and how much it says of each.
const NAMED: usize = 8;
const SHOWN: usize = 260;

/// What `call` leaves waiting, or passes to another session or a later turn.
fn leaves(name: &str, input: &Value) -> Option<String> {
    let says = |key: &str| {
        let text = input.get(key)?.as_str()?.trim();
        (!text.is_empty()).then_some(text)
    };
    let what = match name {
        "schedule_task" => says("title").or_else(|| says("prompt")),
        "hand_off" => says("job").or_else(|| says("say")),
        "steer_session" => says("guidance"),
        "shell" => says("wake_on").and_then(|_| says("prompt").or_else(|| says("command"))),
        // Desk's cards, by whatever name its server has here.
        _ => says("next_step"),
    }?;
    let end = what
        .char_indices()
        .nth(SHOWN)
        .map_or(what.len(), |(at, _)| at);
    Some(format!("- {name}: {}", &what[..end]))
}

/// The question for a turn about to rest: `turn` is what it added to history before `calls`, the
/// step that rests. `None` when it leaves nothing waiting, was asked already, or ends a phone call.
pub(crate) fn question(turn: &[Message], calls: &[ToolCall]) -> Option<String> {
    let hangs_up = |c: &ToolCall| {
        c.name == "rest"
            && (c.input["hang_up_silently"] == true
                || c.input["hang_up"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()))
    };
    let asked = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(LEAVES_WAITING));
    if calls.iter().any(hangs_up)
        || turn
            .iter()
            .any(|m| m.role == Role::User && m.content.iter().any(asked))
    {
        return None;
    }
    let failed = |id: &str| {
        turn.iter().flat_map(|m| &m.content).any(|b| {
            matches!(b, ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == id)
        })
    };
    let before = turn
        .iter()
        .flat_map(Message::tool_uses)
        .filter(|(id, ..)| !failed(id))
        .filter_map(|(_, name, input)| leaves(name, input));
    let left: Vec<String> = before
        .chain(calls.iter().filter_map(|c| leaves(&c.name, &c.input)))
        .collect();
    if left.is_empty() {
        return None;
    }
    let newest = left[left.len().saturating_sub(NAMED)..].join("\n");
    Some(format!("{LEAVES_WAITING}\n{newest}\n{QUESTION}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        }
    }

    fn made(name: &str, input: Value, failed: bool) -> [Message; 2] {
        let mut step = Message::assistant_text("");
        step.content = vec![ContentBlock::tool_use("t", name, input)];
        [
            step,
            Message::user(vec![ContentBlock::tool_result("t", "done", failed)]),
        ]
    }

    fn rest() -> Vec<ToolCall> {
        vec![call("rest", json!({"reason": "done"}))]
    }

    #[test]
    fn names_what_the_turn_leaves_waiting() {
        for (name, input, named) in [
            (
                "schedule_task",
                json!({"title": "Is it out?", "prompt": "Look."}),
                "Is it out?",
            ),
            ("hand_off", json!({"job": "Ship it."}), "Ship it."),
            ("hand_off", json!({"id": "h1", "say": "Go on."}), "Go on."),
            (
                "steer_session",
                json!({"guidance": "Merge it when he says so."}),
                "Merge it when he says so.",
            ),
            (
                "shell",
                json!({"command": "gh run watch 1", "wake_on": "exit", "prompt": "Read it."}),
                "Read it.",
            ),
            (
                "mcp__desk__task_update",
                json!({"next_step": "Then get a reader."}),
                "Then get a reader.",
            ),
        ] {
            let line = format!("- {name}: {named}\n]\n");
            let earlier = question(&made(name, input.clone(), false), &rest()).unwrap();
            assert!(earlier.contains(&line), "{earlier}");
            let mut beside = rest();
            beside.insert(0, call(name, input));
            assert_eq!(question(&[], &beside), Some(earlier));
        }
    }

    #[test]
    fn asks_nothing_when_nothing_is_left_waiting_or_it_was_asked_before() {
        let steer = json!({"guidance": "Merge it."});
        assert_eq!(question(&[], &rest()), None);
        let ran = made("shell", json!({"command": "ls"}), false);
        assert_eq!(question(&ran, &rest()), None);
        let failed = made("steer_session", steer.clone(), true);
        assert_eq!(question(&failed, &rest()), None);

        let mut turn = made("steer_session", steer, false).to_vec();
        let asked = question(&turn, &rest()).unwrap();
        turn.push(Message::user_text(asked));
        assert_eq!(question(&turn, &rest()), None);
    }

    #[test]
    fn a_goodbye_on_the_phone_is_not_kept_waiting() {
        let turn = made("hand_off", json!({"job": "Book it."}), false);
        for bye in [
            json!({"hang_up": "Bye!"}),
            json!({"hang_up_silently": true}),
        ] {
            assert_eq!(question(&turn, &[call("rest", bye)]), None);
        }
        let blank = json!({"hang_up": "", "hang_up_silently": false});
        assert!(question(&turn, &[call("rest", blank)]).is_some());
    }
}
