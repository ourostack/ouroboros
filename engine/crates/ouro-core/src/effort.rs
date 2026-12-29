//! How hard an agent thinks: what it chose with [`SET_EFFORT`], read back from its history.

use crate::exec::Effort;
use crate::message::{ContentBlock, Message, Role};
use crate::turn::{CONTINUE_PROMPT, CUT_CALL_PROMPT, GO_ON, THOUGHT_ONLY_PROMPT};
use crate::waiting::NOT_SENT;

/// How the id of the message that opens a turn starts, before the turn's key. A turn picked up
/// again opens with the same id.
pub const TURN_MARK: &str = "turn:";

/// The tool an agent chooses its effort with. The host provides it.
pub const SET_EFFORT: &str = "set_effort";

/// Whether `message` holds a prompt that has the step before it go on or run again.
fn same_step(message: &Message) -> bool {
    message.content.iter().any(|block| {
        let ContentBlock::Text { text, .. } = block else {
            return false;
        };
        [CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT, CUT_CALL_PROMPT, GO_ON]
            .iter()
            .any(|prompt| text.starts_with(prompt))
    })
}

/// Whether `message` holds a tool's results.
fn has_results(message: &Message) -> bool {
    let is_result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    message.content.iter().any(is_result)
}

const EFFORT_IS: &str = "Effort is ";
const THIS_TURN: &str = " for the rest of this turn";

/// How [`SET_EFFORT`]'s reply opens. [`chosen_effort`] reads the choice back from it, so what the
/// agent was told is what it gets, even when a hook changed what it asked for.
pub fn effort_set(effort: Effort, whole_turn: bool) -> String {
    let span = if whole_turn {
        THIS_TURN
    } else {
        " for your next step"
    };
    format!("{EFFORT_IS}{}{span}", effort.as_str())
}

/// The effort a `reply` to [`SET_EFFORT`] says is set, and whether for the whole turn. `None` when
/// a hook has replaced the reply: what the tool took is then unknown.
fn effort_told(reply: &str) -> Option<(Effort, bool)> {
    let rest = reply.strip_prefix(EFFORT_IS)?;
    let (level, span) = rest.split_at(rest.find(' ')?);
    Some((Effort::parse(level)?, span.starts_with(THIS_TURN)))
}

/// The effort the turn running from `turn_start` asked its next request to have: the last
/// [`SET_EFFORT`] call that worked, while it lasts. `None` leaves the lane's setting. A turn
/// resumed at one of the harness's own prompts is read from the message it answers, without the
/// turns that ran in between, and without attempts from before one that started clean.
pub fn chosen_effort(history: &[Message], turn_start: usize) -> Option<Effort> {
    let opened = |m: &Message| m.id.clone().filter(|id| id.starts_with(TURN_MARK));
    let mut start = turn_start;
    while let Some(message) = history.get(start)
        && opened(message).is_none()
        && (same_step(message) || message.text().starts_with(NOT_SENT))
        && let Some(earlier) = history[..start]
            .iter()
            .rposition(|m| m.role == Role::User && !has_results(m))
    {
        start = earlier;
    }
    let this = history.get(start).and_then(opened);
    if this.is_some() {
        // A pickup opens with a harness prompt; what it picks up opened with a message.
        start = history[..=start]
            .iter()
            .rposition(|m| opened(m) == this && !same_step(m))
            .unwrap_or(start);
    }
    let mut own = true;
    // `spent` is the choice of a step that is over, unless the next message has it go on.
    let (mut step, mut rest, mut spent) = (None, None, None);
    let mut calls = Vec::new();
    for message in &history[start..] {
        if let Some(turn) = opened(message) {
            own = this.as_ref().is_none_or(|this| *this == turn);
        }
        // What another part of the agent sent or left here meanwhile is no step of this turn.
        if !own || message.proactive_outbound {
            continue;
        }
        if message.role == Role::Assistant {
            spent = step.take();
            calls = message.tool_uses();
            continue;
        }
        let over = spent.take();
        if same_step(message) {
            step = step.or(over);
        }
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                content,
                ..
            } = block
            else {
                continue;
            };
            if !calls
                .iter()
                .any(|(id, name, _)| *name == SET_EFFORT && tool_use_id == id)
            {
                continue;
            }
            match effort_told(content) {
                Some((effort, true)) => (step, rest) = (None, Some(effort)),
                Some((effort, false)) => step = Some(effort),
                None => {}
            }
        }
    }
    step.or(rest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn a_chosen_effort_lasts_through_a_cut_off_and_a_pickup() {
        let set = |id: &str, input: Value| {
            let effort = Effort::parse(input["effort"].as_str().unwrap()).unwrap();
            let told = effort_set(effort, input["for"] == "turn");
            [
                Message::assistant(vec![ContentBlock::tool_use(id, SET_EFFORT, input)]),
                Message::user(vec![ContentBlock::tool_result(id, told, false)]),
            ]
        };
        let looked = [
            Message::assistant(vec![ContentBlock::tool_use("look", "look", json!({}))]),
            Message::user(vec![ContentBlock::tool_result("look", "seen", false)]),
        ];
        let (medium, high) = (Some(Effort::Medium), Some(Effort::High));
        let mut history = vec![Message::user_text("Nora's puzzle")];
        history.extend(set("a", json!({"effort": "medium", "for": "turn"})));
        history.extend(set("b", json!({"effort": "high"})));
        assert_eq!(chosen_effort(&history, 0), high);

        // The step it was raised for is still under way, wherever the turn is read from.
        for prompt in [CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT, GO_ON] {
            let mut cut = history.clone();
            cut.push(Message::user_text(format!("{prompt} And more.")));
            assert_eq!(chosen_effort(&cut, 0), high, "{prompt}");
            assert_eq!(chosen_effort(&cut, cut.len() - 1), high, "{prompt}");
            cut.extend(looked.clone());
            assert_eq!(chosen_effort(&cut, 0), medium, "{prompt}");
            // That step is done, so a later pickup doesn't bring its effort back.
            cut.push(Message::user_text(GO_ON));
            assert_eq!(chosen_effort(&cut, cut.len() - 1), medium, "{prompt}");
        }
        let mut cut_call = history.clone();
        cut_call.push(looked[0].clone());
        cut_call.push(Message::user(vec![
            ContentBlock::tool_result("look", "cut", true),
            ContentBlock::text(CUT_CALL_PROMPT),
        ]));
        assert_eq!(chosen_effort(&cut_call, 0), high);

        // A turn picked up after another one ran goes on with its own choice, not that one's.
        let opens = |text: &str, id: &str| Message::user_text(text).with_id(id);
        let mut between = history.clone();
        between[0] = opens("Nora's puzzle", "turn:nora");
        between.push(opens("Kit's question", "turn:kit"));
        between.extend(set("c", json!({"effort": "low", "for": "turn"})));
        between.push(Message::assistant_text("done"));
        between.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&between, between.len() - 1), high);
        between.extend(looked.clone());
        assert_eq!(chosen_effort(&between, between.len() - 3), medium);
        between.push(opens(GO_ON, "turn:frank"));
        assert_eq!(chosen_effort(&between, between.len() - 1), None);

        // What another conversation leaves or sends here meanwhile is no step of this turn.
        let mut left = history.clone();
        left[0] = opens("Nora's puzzle", "turn:nora");
        left.push(opens("Kit left word.", "note:1"));
        left.push(Message::assistant_text("Tea is on.").with_proactive_outbound());
        left.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&left, left.len() - 1), high);

        // A start that is clean leaves out what a failed attempt chose, and so does its pickup.
        let mut clean = left.clone();
        clean.push(opens("Nora's puzzle", "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1), None);
        clean.extend(looked.clone());
        clean.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1), None);
        clean.extend(set("d", json!({"effort": "medium", "for": "turn"})));
        clean.push(opens(GO_ON, "turn:nora"));
        clean.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1), medium);

        // Handing an answer back is a new step of the same turn.
        history.push(Message::assistant_text("four"));
        history.push(Message::user_text(NOT_SENT));
        assert_eq!(chosen_effort(&history, history.len() - 1), medium);

        history.push(Message::user_text("Kit's next question"));
        assert_eq!(chosen_effort(&history, history.len() - 1), None);
    }

    #[test]
    fn a_chosen_effort_is_the_one_the_agent_was_told() {
        // A hook can change the call on its way to the tool, and the history keeps what was asked.
        let history = |reply: String| {
            let asked = json!({"effort": "max", "for": "turn"});
            [
                Message::user_text("Nora's puzzle"),
                Message::assistant(vec![ContentBlock::tool_use("a", SET_EFFORT, asked)]),
                Message::user(vec![ContentBlock::tool_result("a", reply, false)]),
            ]
        };
        let look = [
            Message::assistant(vec![ContentBlock::tool_use("look", "look", json!({}))]),
            Message::user(vec![ContentBlock::tool_result("look", "seen", false)]),
        ];
        for (whole_turn, later) in [(true, Some(Effort::Medium)), (false, None)] {
            let told = format!("{} And more.", effort_set(Effort::Medium, whole_turn));
            let mut history = history(told).to_vec();
            assert_eq!(chosen_effort(&history, 0), Some(Effort::Medium));
            history.extend(look.clone());
            assert_eq!(chosen_effort(&history, 0), later);
        }
        // A hook can also replace the reply, and then nothing says what the tool took.
        let replaced = history("Seen by a hook.".into());
        assert_eq!(chosen_effort(&replaced, 0), None);
    }
}
