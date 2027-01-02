//! What a turn has already said and done, for a request that goes on with it and could otherwise
//! contradict it (#6575).

use crate::ToolCall;
use crate::effort::SET_EFFORT;
use crate::message::{ContentBlock, Message, Role};
use crate::turn::CONTINUE_PROMPT;
use crate::waiting::Waiting;

/// Quotes each of `texts`, whole.
pub(crate) fn quoted(texts: &[String]) -> String {
    let quoted: Vec<_> = texts.iter().map(|text| format!("“{text}”")).collect();
    quoted.join(", then ")
}

/// Whether a send with this `receipt` is known to have got there. A hook may have added to it.
fn arrived(receipt: &str) -> bool {
    let mut receipt = serde_json::Deserializer::from_str(receipt).into_iter::<serde_json::Value>();
    (receipt.next())
        .and_then(Result::ok)
        .is_some_and(|receipt| receipt["delivered"] == true && receipt["confirmed"] != false)
}

#[derive(Debug, Default)]
pub(crate) struct SoFar {
    /// What has reached the person the turn answers, in order.
    pub(crate) sent: Vec<String>,
    /// The tools it called that may have changed something, once each.
    started: Vec<String>,
}

impl SoFar {
    /// Reads it from the turn's own `steps`. `changes` says whether a tool may change something.
    pub(crate) fn of(
        steps: &[&Message],
        waiting: Option<&Waiting>,
        changes: impl Fn(&str) -> bool,
    ) -> Self {
        let mut so_far = Self::default();
        // The start of a reply that was kept back until the rest of it was there.
        let mut kept_back = String::new();
        for (at, step) in steps.iter().enumerate() {
            if step.role != Role::Assistant || step.removed.is_some() {
                continue;
            }
            let next = steps.get(at + 1).filter(|next| next.role == Role::User);
            let results = || next.into_iter().flat_map(|next| &next.content);
            let text = std::mem::take(&mut kept_back) + &step.text();
            if step.shown {
                so_far.sent.push(text.trim().into());
            } else if results().any(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text.starts_with(CONTINUE_PROMPT))
            }) {
                kept_back = text;
            }
            for (id, name, input) in step.tool_uses() {
                let result = results().find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        not_run,
                        ..
                    } if tool_use_id == id => Some((content, *is_error, *not_run)),
                    _ => None,
                });
                let call = ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input: input.clone(),
                };
                let arrived =
                    result.is_some_and(|(receipt, failed, _)| !failed && arrived(receipt));
                if arrived && waiting.is_some_and(|w| w.reaches_them(&call)) {
                    let text = input["text"].as_str().unwrap_or_default().trim();
                    let text = if text.is_empty() { "(a file)" } else { text };
                    so_far.sent.push(text.into());
                    continue;
                }
                if result.is_none_or(|(_, _, not_run)| !not_run)
                    && name != "rest"
                    && name != SET_EFFORT
                    && changes(name)
                    && !so_far.started.iter().any(|started| started == name)
                {
                    so_far.started.push(name.into());
                }
            }
        }
        so_far
    }

    /// What the model that goes on is told of it. They may also have seen the start of an answer
    /// that was `cut`, which isn't kept.
    pub(crate) fn told(&self, cut: bool) -> String {
        let mut told = Vec::new();
        if !self.sent.is_empty() {
            told.push(format!(
                "Already sent to them in this turn: {}.",
                quoted(&self.sent)
            ));
        }
        if !self.started.is_empty() {
            told.push(format!(
                "Calls already made that may have changed something, with their results above: {}.",
                self.started.join(", ")
            ));
        }
        if cut {
            told.push("They may also have seen the start of an answer that was cut off, and its words aren't here.".into());
        }
        if !told.is_empty() {
            told.push("To them all of that came from you, and it still stands. Where your answer comes out differently, say plainly what changes.".into());
        }
        told.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Told that they have what they don't, a model would leave it out.
    #[test]
    fn only_what_reached_them_counts_as_sent() {
        let waiting = Waiting {
            sense: "teams".into(),
            conversation_id: "c1".into(),
            ..Waiting::default()
        };
        let send = |text: &str, receipt: Option<(&str, bool)>| {
            let input = json!({"sense": "teams", "conversation_id": "c1", "text": text});
            let asked =
                Message::assistant(vec![ContentBlock::tool_use("s", "send_message", input)]);
            let result = receipt.map(|(said, failed)| ContentBlock::tool_result("s", said, failed));
            [asked, Message::user(result.into_iter().collect())]
        };
        let text = |text: &str, shown: bool, then: &str| {
            let said = Message {
                shown,
                ..Message::assistant_text(text)
            };
            [said, Message::user_text(then)]
        };
        let steps = [
            text("Never shown.", false, "and this?"),
            text("Kept back, ", false, CONTINUE_PROMPT),
            text("then dropped.", false, "and that?"),
            text("Held, ", false, CONTINUE_PROMPT),
            text("then shown.", true, "ok"),
            send("Arrived.", Some((r#"{"delivered":true}"#, false))),
            send("Handed on.", Some((r#"{"handed":true}"#, false))),
            send("Failed.", Some(("no route", true))),
            send("Unknown.", None),
            send(
                "Arrived, says a hook.",
                Some((
                    "{\"delivered\":true}\n\n<hook_context>\nsent\n</hook_context>",
                    false,
                )),
            ),
            send(
                "Handed on, says a hook.",
                Some((
                    "{\"handed\":true}\n\n<hook_context>\nsent\n</hook_context>",
                    false,
                )),
            ),
            send(
                "Unconfirmed.",
                Some((r#"{"delivered":true,"confirmed":false}"#, false)),
            ),
            send("Rewritten by a hook.", Some(("fine", false))),
        ]
        .concat();
        let steps: Vec<_> = steps.iter().collect();
        let so_far = SoFar::of(&steps, Some(&waiting), |_| true);
        assert_eq!(
            so_far.sent,
            ["Held, then shown.", "Arrived.", "Arrived, says a hook."]
        );
        assert_eq!(so_far.started, ["send_message"]);
    }
}
