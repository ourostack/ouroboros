//! One look at the waits still ahead, before a turn that leaves something waiting rests.
//!
//! An agent plans the steps left before people have something in the order it wrote them down,
//! and while nothing is late it seldom asks whether one could start now. Told that beforehand, or
//! asked beside the call that puts the work off, it went on as before. Asked once it had nothing
//! else to do, it found and cut such waits ("A question before a turn rests" in
//! docs/testing-guide.md has the counts). So the first `rest` of such a turn is handed back once,
//! with the question. It can rest again straight away, whatever it makes of it.

use crate::effort::TURN_MARK;
use crate::exec::ToolCall;
use crate::message::{ContentBlock, Message, Role, ToolDescriptor};
use serde_json::Value;

/// How the question starts, so a turn that has been asked, also before a restart, isn't again.
pub const LEAVES_WAITING: &str = "[harness: this turn is about to end, and it leaves this waiting:";

const QUESTION: &str = "]
Is the line working as fast as it can on that, or can it go faster? Follow it from here until the people it's for really have it, and look at every wait on the way.
- A step that waits for another one's answer without using it: start it now, beside the other.
- A wait that is only there because we chose it, or because a queue, updater, machine, tool or rule of ours is slow: that's a fault, not the weather. Take it out, or get its cause fixed now. Somebody being on it already counts only if you look and it's moving.
Skip no test or read, send or switch on nothing early, and keep to any order a person set. Do what you find in this turn. If there is nothing, just end the turn again.";

/// Why the first `rest` of such a turn didn't end it.
pub const NOT_YET: &str = "one look first, asked below. Call rest again to end the turn";

/// The most of the turn's calls the question names, its newest, and how much it says of each.
const NAMED: usize = 8;
const SHOWN: usize = 260;

/// Where the turn that starts at `turn_start` really began: after a restart it goes on under the
/// same mark, further down.
fn own_start(history: &[Message], turn_start: usize) -> usize {
    let turn_start = turn_start.min(history.len());
    history
        .get(turn_start)
        .and_then(|m| m.id.as_deref())
        .filter(|id| id.starts_with(TURN_MARK))
        .and_then(|id| history.iter().position(|m| m.id.as_deref() == Some(id)))
        .map_or(turn_start, |first| first.min(turn_start))
}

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

/// The question for a turn about to rest. `history` ends just before `calls`, the step that rests,
/// and the turn's own part starts at `turn_start`. `None` when it leaves nothing waiting or was
/// asked already, when the `rest` also puts a tapback on a message, and on a phone call, where
/// `rest` is how the agent listens.
pub(crate) fn question(
    history: &[Message],
    turn_start: usize,
    calls: &[ToolCall],
    tools: &[ToolDescriptor],
) -> Option<String> {
    let rest = calls.iter().find(|c| c.name == "rest")?;
    let on_a_call = tools
        .iter()
        .any(|t| t.name == "rest" && t.input_schema["properties"].get("hang_up").is_some());
    let reacts = rest.input["react"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    if on_a_call || reacts {
        return None;
    }
    let turn = &history[own_start(history, turn_start)..];
    let asked = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(LEAVES_WAITING));
    if turn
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

    fn tools(on_a_call: bool) -> Vec<ToolDescriptor> {
        let mut args = json!({"type": "object", "properties": {"reason": {"type": "string"}}});
        if on_a_call {
            args["properties"]["hang_up"] = json!({"type": "string"});
        }
        vec![ToolDescriptor::new("rest", "end the turn", args)]
    }

    fn asks(turn: &[Message], calls: &[ToolCall]) -> Option<String> {
        question(turn, 0, calls, &tools(false))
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
            let earlier = asks(&made(name, input.clone(), false), &rest()).unwrap();
            assert!(earlier.contains(&line), "{earlier}");
            let mut beside = rest();
            beside.insert(0, call(name, input));
            assert_eq!(asks(&[], &beside), Some(earlier));
        }
    }

    #[test]
    fn asks_nothing_when_nothing_is_left_waiting_or_it_was_asked_before() {
        let steer = json!({"guidance": "Merge it."});
        assert_eq!(asks(&[], &rest()), None);
        let ran = made("shell", json!({"command": "ls"}), false);
        assert_eq!(asks(&ran, &rest()), None);
        let failed = made("steer_session", steer.clone(), true);
        assert_eq!(asks(&failed, &rest()), None);

        let mut turn = made("steer_session", steer, false).to_vec();
        let asked = asks(&turn, &rest()).unwrap();
        turn.push(Message::user_text(asked));
        assert_eq!(asks(&turn, &rest()), None);
    }

    #[test]
    fn a_turn_that_goes_on_after_a_restart_keeps_what_it_left_and_whether_it_was_asked() {
        let steer = json!({"guidance": "Merge it."});
        let opening = |text: &str, id: &str| Message::user_text(text).with_id(id);
        let mut history = made("hand_off", json!({"job": "An older turn's."}), false).to_vec();
        history.push(opening("Is it out?", "turn:b"));
        history.extend(made("steer_session", steer, false));
        history.push(opening(crate::turn::GO_ON, "turn:b"));
        let start = history.len() - 1;
        let asked = question(&history, start, &rest(), &tools(false)).unwrap();
        assert!(
            asked.contains("Merge it.") && !asked.contains("An older turn's."),
            "{asked}"
        );

        history.insert(start, Message::user_text(asked));
        assert_eq!(question(&history, start + 1, &rest(), &tools(false)), None);
    }

    #[test]
    fn a_phone_call_and_a_tapback_are_not_kept_waiting() {
        let turn = made("hand_off", json!({"job": "Book it."}), false);
        assert_eq!(question(&turn, 0, &rest(), &tools(true)), None);
        let taps = [call("rest", json!({"react": "heart"}))];
        assert_eq!(asks(&turn, &taps), None);
        // Some models fill every field.
        assert!(asks(&turn, &[call("rest", json!({"react": ""}))]).is_some());
    }
}
