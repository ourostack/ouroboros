//! Context trimming, Ari's design (docs/design/context.md): when a session is over
//! `context.maxTokens × (1 − context.contextMargin/100)`, the oldest messages are deleted until
//! it is under, and nothing is ever summarized. Agents keep what matters by writing it down as
//! they go. This is v1's `trimMessages` (`src/mind/context.ts`), ported.

use crate::budget::ContextBudget;
use ouro_core::{ContentBlock, Message, Role};

/// What [`trim_messages`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrimReport {
    pub target_tokens: usize,
    pub measured_tokens: usize,
    pub messages_before: usize,
    pub messages_dropped: usize,
}

impl TrimReport {
    pub fn trimmed(&self) -> bool {
        self.messages_dropped > 0
    }
}

/// Deletes the oldest tool-coherent blocks of `messages` while `measured_tokens` is over the
/// budget's target, counting each message as an equal share of `measured_tokens`, as v1 does.
/// A block is an assistant message with tool calls and the tool results after it, or any other
/// single message, so the history left never opens with a tool result. It may open with the
/// agent's own message, which providers take (the live contract check sends them that
/// shape, `starts_with_a_tool_call`). Messages from `keep_from` on (the current turn) are never deleted.
pub fn trim_messages(
    messages: &mut Vec<Message>,
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
) -> TrimReport {
    let report = trim_report(messages, budget, measured_tokens, keep_from);
    messages.drain(..report.messages_dropped);
    report
}

/// The same cut as [`trim_messages`], before discarding any turn metadata.
pub fn trim_report(
    messages: &[Message],
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
) -> TrimReport {
    let target = budget.target_tokens();
    let mut report = TrimReport {
        target_tokens: target,
        measured_tokens,
        messages_before: messages.len(),
        messages_dropped: 0,
    };
    if measured_tokens <= target || messages.is_empty() {
        return report;
    }
    let keep_from = keep_from.min(messages.len());
    let per_message = measured_tokens as f64 / messages.len() as f64;
    let mut remaining = measured_tokens as f64;
    let mut cut = 0;
    while cut < keep_from && remaining > target as f64 {
        let end = block_end(messages, cut).min(keep_from);
        remaining -= per_message * (end - cut) as f64;
        cut = end;
    }
    report.messages_dropped = cut;
    report
}

/// One past the last message of the block that starts at `start`.
fn block_end(messages: &[Message], start: usize) -> usize {
    let calls_tools = messages[start].role == Role::Assistant
        && messages[start]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let mut end = start + 1;
    if calls_tools {
        while end < messages.len() && is_tool_result(&messages[end]) {
            end += 1;
        }
    }
    end
}

fn is_tool_result(m: &Message) -> bool {
    m.role == Role::User
        && m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}
