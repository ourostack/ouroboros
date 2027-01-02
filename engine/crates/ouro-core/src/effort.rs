//! How hard an agent thinks: what it chose with [`SET_EFFORT`], read back from its history.

use crate::exec::Effort;
use crate::message::{ContentBlock, Message, Role};
use crate::turn::{
    CONTINUE_PROMPT, CUT_CALL_PROMPT, GO_ON, LET_GO, THOUGHT_ONLY_PROMPT, WROTE_CALL_PROMPT,
};
use crate::waiting::{after_unsent, is_line};

/// How the id of the message that opens a turn starts, before the turn's key. A turn picked up
/// again opens with the same id.
pub const TURN_MARK: &str = "turn:";

/// The tool an agent chooses its effort with. The host provides it.
pub const SET_EFFORT: &str = "set_effort";

/// How the note starts that a turn goes on behind when its call was approved after others spoke
/// (#5194). It opens that turn again, with the steps it had already done still its own.
pub const ANSWERED_LATER: &str =
    "[The conversation went on while a call you made waited for approval.";

/// Whether a text of `message` starts with one of `prompts`.
fn has_any(message: &Message, prompts: &[&str]) -> bool {
    message.content.iter().any(|block| {
        matches!(block, ContentBlock::Text { text, .. }
            if prompts.iter().any(|prompt| text.starts_with(prompt)))
    })
}

/// Whether `message` holds a prompt that has the step before it go on or run again.
fn same_step(message: &Message) -> bool {
    let prompts = [
        CONTINUE_PROMPT,
        THOUGHT_ONLY_PROMPT,
        CUT_CALL_PROMPT,
        WROTE_CALL_PROMPT,
        GO_ON,
        LET_GO,
    ];
    has_any(message, &prompts)
}

/// Whether `message` opens a turn again behind what was said after its call was asked about.
pub(crate) fn answered_later(message: &Message) -> bool {
    has_any(message, &[ANSWERED_LATER])
}

/// Whether `message`, which opens a turn, goes on with what that turn did before.
fn picks_up(message: &Message) -> bool {
    same_step(message) || answered_later(message)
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

/// The turn whose approval a turn answers. The answer has a key of its own, and other turns can have
/// run in between.
#[derive(Debug, Clone)]
pub struct GoesOn {
    /// The keys the work ran under so far, the oldest first.
    pub keys: Vec<String>,
    /// Where the answering turn's own messages start in the history.
    pub from: usize,
}

/// The effort the turn running from `turn_start` asked its next request to have: the last
/// [`SET_EFFORT`] call that worked, while it lasts. `None` leaves the lane's setting. A turn
/// resumed at one of the harness's own prompts is read from the message it answers, without the
/// turns that ran in between, and without attempts from before one that started clean. One that
/// answers an approval is read from the turn that asked for it.
pub fn chosen_effort(
    history: &[Message],
    turn_start: usize,
    goes_on: Option<&GoesOn>,
) -> Option<Effort> {
    // `spent` is the choice of a step that is over, unless the next message has it go on.
    let (mut step, mut rest, mut spent) = (None, None, None);
    let mut calls = Vec::new();
    for (at, message, own) in since_start(history, turn_start, goes_on) {
        if !own && goes_on.is_some_and(|goes_on| at < goes_on.from) {
            // The call that waits for the approval was the step it was for.
            step = None;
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

/// The messages of the turn running from `turn_start`, found as [`chosen_effort`] finds them.
pub(crate) fn turn_steps<'a>(
    history: &'a [Message],
    turn_start: usize,
    goes_on: Option<&GoesOn>,
) -> Vec<&'a Message> {
    since_start(history, turn_start, goes_on)
        .filter(|(_, message, own)| *own && !message.proactive_outbound)
        .map(|(_, message, _)| message)
        .collect()
}

/// Each message since the turn running from `turn_start` began, with its place and whether it is
/// that turn's.
fn since_start<'a>(
    history: &'a [Message],
    turn_start: usize,
    goes_on: Option<&GoesOn>,
) -> impl Iterator<Item = (usize, &'a Message, bool)> {
    let opened = |m: &Message| m.id.clone().filter(|id| id.starts_with(TURN_MARK));
    let mut start = turn_start;
    while let Some(message) = history.get(start)
        && opened(message).is_none()
        && (same_step(message)
            || after_unsent(&message.text()).is_some()
            || is_line(&message.text()))
        && let Some(earlier) = history[..start]
            .iter()
            .rposition(|m| m.role == Role::User && !has_results(m))
    {
        start = earlier;
    }
    let mut this: Vec<String> = history.get(start).and_then(opened).into_iter().collect();
    if let Some(GoesOn { keys, from }) = goes_on {
        this = history.get(*from).and_then(opened).into_iter().collect();
        this.extend(keys.iter().map(|key| format!("{TURN_MARK}{key}")));
        start = keys
            .iter()
            .find_map(|key| {
                let id = format!("{TURN_MARK}{key}");
                (history.iter()).rposition(|m| m.id.as_ref() == Some(&id) && !picks_up(m))
            })
            // Its opening can have been trimmed away, with what it did since still there.
            .or_else(|| {
                let own = |m: &Message| opened(m).is_some_and(|id| this.contains(&id));
                history.iter().position(own)
            })
            .unwrap_or(*from);
    } else if !this.is_empty() {
        // A pickup opens with a harness prompt; what it picks up opened with a message.
        start = history[..=start]
            .iter()
            .rposition(|m| opened(m).as_ref() == this.first() && !picks_up(m))
            .unwrap_or(start);
    }
    let from = goes_on.map(|goes_on| goes_on.from);
    let mut own = true;
    history
        .iter()
        .enumerate()
        .skip(start)
        .map(move |(at, message)| {
            if let Some(turn) = opened(message) {
                own = this.is_empty() || this.contains(&turn);
            } else if from == Some(at) {
                // The approved call's results come after whatever ran while it waited.
                own = true;
            }
            (at, message, own)
        })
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
        assert_eq!(chosen_effort(&history, 0, None), high);

        // The step it was raised for is still under way, wherever the turn is read from.
        for prompt in [
            CONTINUE_PROMPT,
            THOUGHT_ONLY_PROMPT,
            WROTE_CALL_PROMPT,
            GO_ON,
        ] {
            let mut cut = history.clone();
            cut.push(Message::user_text(format!("{prompt} And more.")));
            assert_eq!(chosen_effort(&cut, 0, None), high, "{prompt}");
            assert_eq!(chosen_effort(&cut, cut.len() - 1, None), high, "{prompt}");
            cut.extend(looked.clone());
            assert_eq!(chosen_effort(&cut, 0, None), medium, "{prompt}");
            // That step is done, so a later pickup doesn't bring its effort back.
            cut.push(Message::user_text(GO_ON));
            assert_eq!(chosen_effort(&cut, cut.len() - 1, None), medium, "{prompt}");
        }
        let mut cut_call = history.clone();
        cut_call.push(looked[0].clone());
        cut_call.push(Message::user(vec![
            ContentBlock::tool_result("look", "cut", true),
            ContentBlock::text(CUT_CALL_PROMPT),
        ]));
        assert_eq!(chosen_effort(&cut_call, 0, None), high);

        // A turn picked up after another one ran goes on with its own choice, not that one's.
        let opens = |text: &str, id: &str| Message::user_text(text).with_id(id);
        let mut between = history.clone();
        between[0] = opens("Nora's puzzle", "turn:nora");
        between.push(opens("Kit's question", "turn:kit"));
        between.extend(set("c", json!({"effort": "low", "for": "turn"})));
        between.push(Message::assistant_text("done"));
        between.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&between, between.len() - 1, None), high);
        between.extend(looked.clone());
        assert_eq!(chosen_effort(&between, between.len() - 3, None), medium);
        between.push(opens(GO_ON, "turn:frank"));
        assert_eq!(chosen_effort(&between, between.len() - 1, None), None);

        // What another conversation leaves or sends here meanwhile is no step of this turn.
        let mut left = history.clone();
        left[0] = opens("Nora's puzzle", "turn:nora");
        left.push(opens("Kit left word.", "note:1"));
        left.push(Message::assistant_text("Tea is on.").with_proactive_outbound());
        left.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&left, left.len() - 1, None), high);

        // A start that is clean leaves out what a failed attempt chose, and so does its pickup.
        let mut clean = left.clone();
        clean.push(opens("Nora's puzzle", "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1, None), None);
        clean.extend(looked.clone());
        clean.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1, None), None);
        clean.extend(set("d", json!({"effort": "medium", "for": "turn"})));
        clean.push(opens(GO_ON, "turn:nora"));
        clean.push(opens(GO_ON, "turn:nora"));
        assert_eq!(chosen_effort(&clean, clean.len() - 1, None), medium);

        // Handing an answer back is a new step of the same turn.
        history.push(Message::assistant_text("four"));
        history.push(Message::user_text(crate::waiting::NOT_SENT));
        assert_eq!(chosen_effort(&history, history.len() - 1, None), medium);

        // So is what comes after a first word.
        history.push(Message::assistant_text("Looking at the puzzle."));
        history.push(Message::user_text(
            "[Nora has waited 9 s for your reply; you last wrote to them 0 s ago.]",
        ));
        assert_eq!(chosen_effort(&history, history.len() - 1, None), medium);

        history.push(Message::user_text("Kit's next question"));
        assert_eq!(chosen_effort(&history, history.len() - 1, None), None);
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
            assert_eq!(chosen_effort(&history, 0, None), Some(Effort::Medium));
            history.extend(look.clone());
            assert_eq!(chosen_effort(&history, 0, None), later);
        }
        // A hook can also replace the reply, and then nothing says what the tool took.
        let replaced = history("Seen by a hook.".into());
        assert_eq!(chosen_effort(&replaced, 0, None), None);
    }

    #[test]
    fn a_turn_that_answers_an_approval_goes_on_at_the_effort_of_the_one_that_asked() {
        let opens = |text: &str, id: &str| Message::user_text(text).with_id(id);
        let step = |id: &str, name: &str, input: Value, reply: &str| {
            [
                Message::assistant(vec![ContentBlock::tool_use(id, name, input)]),
                Message::user(vec![ContentBlock::tool_result(id, reply, false)]),
            ]
        };
        let set = |id: &str, effort: Effort, whole_turn: bool| {
            let told = effort_set(effort, whole_turn);
            step(id, SET_EFFORT, json!({}), &told)
        };
        let from = |keys: &[&str], from: usize| {
            let keys = keys.iter().map(|key| (*key).into()).collect();
            Some(GoesOn { keys, from })
        };
        let (low, medium, high) = (Some(Effort::Low), Some(Effort::Medium), Some(Effort::High));
        let mut asked = vec![opens("Nora's booking", "turn:nora")];
        asked.extend(set("a", Effort::Medium, true));
        asked.extend(set("b", Effort::High, false));
        // Another turn ran while the call waited.
        asked.push(opens("Kit's question", "turn:kit"));
        asked.extend(set("c", Effort::Low, true));
        asked.push(Message::assistant_text("done"));

        // The approved call runs, and the turn goes on under its own key.
        let at = asked.len();
        let mut resumed = asked.clone();
        resumed.extend(step("sign", "sign", json!({}), "signed"));
        let goes_on = from(&["nora"], at);
        assert_eq!(chosen_effort(&resumed, 3, goes_on.as_ref()), medium);
        let mut later = resumed.clone();
        later.extend(set("d", Effort::High, false));
        assert_eq!(chosen_effort(&later, 3, goes_on.as_ref()), high);

        // The approved step can also move behind a note that opens the turn again.
        let mut moved = asked.clone();
        moved.push(opens(ANSWERED_LATER, "turn:nora"));
        moved.extend(step("sign", "sign", json!({}), "signed"));
        let end = moved.len();
        let goes_on_there = from(&["nora"], end - 1);
        assert_eq!(chosen_effort(&moved, at, goes_on_there.as_ref()), medium);

        // Its opening is trimmed, but what it chose behind the note still holds.
        let mut moved = moved[asked.len()..].to_vec();
        moved.extend(set("d", Effort::Low, true));
        let retried = from(&["nora"], moved.len());
        assert_eq!(chosen_effort(&moved, 0, retried.as_ref()), low);

        // The model failed after the call, so the answer opens a turn that carries on.
        let at = resumed.len();
        resumed.push(opens("[approved earlier: sign]", "turn:yes"));
        let goes_on = from(&["nora"], at);
        assert_eq!(chosen_effort(&resumed, at, goes_on.as_ref()), medium);
        resumed.extend(set("e", Effort::Low, true));
        // It dies too, and is picked up after another turn.
        resumed.push(opens("Kit again", "turn:kit"));
        resumed.extend(set("f", Effort::High, true));
        resumed.push(opens(GO_ON, "turn:yes"));
        let last = resumed.len() - 1;
        assert_eq!(chosen_effort(&resumed, last, goes_on.as_ref()), low);

        // It asks for another approval, and still goes on with what the first one chose.
        let mut again = asked[..5].to_vec();
        again.push(opens("[approved earlier: sign]", "turn:yes"));
        let at = again.len();
        again.extend(step("send", "send", json!({}), "sent"));
        let goes_on = from(&["nora", "yes"], at);
        assert_eq!(chosen_effort(&again, 5, goes_on.as_ref()), medium);

        // The one that asked has been trimmed away: nobody else's choice stands in.
        let left = asked[5..].to_vec();
        let goes_on = from(&["nora"], left.len());
        assert_eq!(chosen_effort(&left, 0, goes_on.as_ref()), None);
    }
}
