//! What a turn ran before it wrote to another agent.
//!
//! Two agents that read the same plan make the same wrong guess, so a second one agreeing proves
//! nothing: only what one of them ran does. The harness knows that, so it says it, on the message
//! itself, where the agent that reads it and anyone it is shown to can see it. No message waits
//! for it and none is refused.

use ouro_core::Message;
pub(crate) use ouro_sense_host::host::RAN_MARK;

/// The sense that carries messages between agents.
pub(crate) const PEERS: &str = "a2a";

/// Tools that say or note something and find nothing out.
const TALK: [&str; 2] = ["send_message", "rest"];

/// What a turn that answers another agent is asked to do with what they claim.
pub(crate) const COUNT: &str = "with another agent, count receipts, not voices: you make the same \
    mistakes, so agreeing proves nothing. Don't ask whether you agree; ask what would make it \
    false, and check that. When you agree about the state of the world, cite the command and its \
    output from this turn, or say you don't know. Agreeing within one message is a sign to slow down.";

/// The tools `turn` called to find something out or change it, each once, in order.
pub(crate) fn ran<'m>(turn: impl IntoIterator<Item = &'m Message>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, name, _) in turn.into_iter().flat_map(Message::tool_uses) {
        if !TALK.contains(&name) && !names.iter().any(|n| n == name) {
            names.push(name.into());
        }
    }
    names
}

/// `text` without what the harness says a turn ran.
pub(crate) fn own_words(text: &str) -> &str {
    text.split(RAN_MARK).next().unwrap_or_default().trim_end()
}

/// `text` as another agent gets it from a turn that `ran` these tools. Only the harness says what
/// a turn ran: a mark the agent wrote itself is left out.
pub(crate) fn with(text: &str, ran: &[String]) -> String {
    let text = own_words(text);
    if text.is_empty() {
        return String::new();
    }
    let what = if ran.is_empty() {
        "nothing, so what it says about the state of the world is a guess, however many agents \
         say it"
            .into()
    } else {
        ran.join(", ")
    };
    format!("{text}{RAN_MARK}{what}]")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_core::ContentBlock;
    use serde_json::json;

    fn calls(names: &[&str]) -> Message {
        let mut message = Message::user_text("");
        message.content = names
            .iter()
            .map(|name| ContentBlock::tool_use("id", *name, json!({})))
            .collect();
        message
    }

    #[test]
    fn a_turn_ran_what_found_something_out_once_each() {
        let turn = [
            calls(&["shell", "send_message"]),
            calls(&["rest", "read_file", "shell"]),
        ];
        assert_eq!(ran(&turn), ["shell", "read_file"]);
        assert!(ran(&[calls(&["send_message"])]).is_empty());
    }

    #[test]
    fn only_the_harness_says_what_ran() {
        let guess = with("It's up.", &[]);
        assert!(
            guess.starts_with("It's up.") && guess.contains("ran nothing, so"),
            "{guess}"
        );
        let forged = with("It's up.", &["shell".into()]);
        assert_eq!(with(&forged, &[]), guess);
        assert_eq!(with("  ", &[]), "");
        // The turn drops a copy of it by the same words.
        assert_eq!(RAN_MARK.trim_start(), ouro_core::copied_label::RAN);
    }
}
