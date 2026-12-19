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
/// single message. Messages from `keep_from` on (the current turn) are never deleted, and the
/// history left always starts at a user message that is not a tool result, so it stays valid.
pub fn trim_messages(
    messages: &mut Vec<Message>,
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
    while cut < keep_from && !starts_history(&messages[cut]) {
        cut += 1;
    }
    messages.drain(..cut);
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

fn starts_history(m: &Message) -> bool {
    m.role == Role::User && !is_tool_result(m)
}

/// What follows a summary header's own words when it is stamped: `, turns <first>-<last>]`.
const TURNS_STAMP: &str = ", turns ";

/// The session turns each of `messages` stands for, as `(first, last)`, numbering `messages[0]`
/// from `first_turn`; `None` when the numbers would run past `u64::MAX`.
///
/// A turn is a stable sequence number, not a position. Each message is the turn after the one
/// before it, and a compaction summary stands for every turn it replaced, as stamped on its first
/// line. So the turns after a summary keep the numbers they had before compaction, and a new
/// message always gets a number no earlier message had. A summary written before stamps stands
/// for as many turns as its header says it replaced messages (at least one).
pub fn message_turns(first_turn: u64, messages: &[Message]) -> Option<Vec<(u64, u64)>> {
    let mut turns = Vec::with_capacity(messages.len());
    let mut next = Some(first_turn);
    for message in messages {
        let start = next?;
        let span = match summary_text(message) {
            None => (start, start),
            // A stamp is trusted where it fits after the turns before it.
            Some(text) => match stamped_turns(text) {
                Some((first, last)) if first >= start => (first, last),
                Some((first, last)) => (start, start.checked_add(last - first)?),
                None => {
                    let replaced = legacy_replaced(text).unwrap_or(1).max(1);
                    (start, start.checked_add(replaced - 1)?)
                }
            },
        };
        turns.push(span);
        next = span.1.checked_add(1);
    }
    Some(turns)
}

/// The text of the compaction summary `message` holds, if it holds one.
fn summary_text(message: &Message) -> Option<&str> {
    message.content.iter().find_map(|b| match b {
        ContentBlock::CompactionSummary { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

/// The turns a summary's header says it replaced. Only the first line is read: the harness
/// writes it, and whatever a model wrote starts below it.
fn stamped_turns(text: &str) -> Option<(u64, u64)> {
    let header = text.lines().next()?;
    let (_, range) = header.strip_suffix(']')?.rsplit_once(TURNS_STAMP)?;
    let (first, last) = range.split_once('-')?;
    let (first, last): (u64, u64) = (first.parse().ok()?, last.parse().ok()?);
    (first <= last).then_some((first, last))
}

/// How many messages a summary written before turn stamps replaced, by its harness header.
fn legacy_replaced(text: &str) -> Option<u64> {
    let mut lines = text.lines();
    let header = lines.next()?;
    if let Some(count) = header
        .strip_prefix("[LLM COMPACTION SUMMARY of ")
        .and_then(|rest| rest.strip_suffix(" messages]"))
    {
        return count.parse().ok();
    }
    if header.starts_with("[MECHANICAL COMPACTION SUMMARY") {
        return lines
            .next()?
            .strip_prefix("Messages replaced: ")?
            .trim()
            .parse()
            .ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::CompactionKind;

    fn summary(kind: CompactionKind, text: &str) -> Message {
        Message::user(vec![ContentBlock::CompactionSummary {
            kind,
            model: None,
            text: text.into(),
        }])
    }

    #[test]
    fn turns_count_on_past_every_summary_and_never_overflow() {
        let session = vec![
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 5 messages, turns 0-9]",
            ),
            Message::user_text("a"),
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 4 messages]\nold",
            ),
            summary(
                CompactionKind::Mechanical,
                "[MECHANICAL COMPACTION SUMMARY: no model wrote this]\nMessages replaced: 3",
            ),
            summary(CompactionKind::Mechanical, "earlier turns"),
            // A stamp that claims turns already numbered counts as many turns, after them.
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 2 messages, turns 1-2]",
            ),
            // A stamp past the turns before it is kept as it is.
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 2 messages, turns 40-41]",
            ),
            Message::assistant_text("b"),
        ];
        assert_eq!(
            message_turns(0, &session),
            Some(vec![
                (0, 9),
                (10, 10),
                (11, 14),
                (15, 17),
                (18, 18),
                (19, 20),
                (40, 41),
                (42, 42),
            ])
        );
        assert_eq!(message_turns(7, &[]), Some(vec![]));
        let two = [Message::user_text("a"), Message::user_text("b")];
        assert_eq!(
            message_turns(u64::MAX - 1, &two),
            Some(vec![(u64::MAX - 1, u64::MAX - 1), (u64::MAX, u64::MAX)])
        );
        assert_eq!(message_turns(u64::MAX, &two), None);
        let wide = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of 9 messages]",
        )];
        assert_eq!(message_turns(u64::MAX - 1, &wide), None);
        let stamped = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of 9 messages, turns 0-8]",
        )];
        assert_eq!(message_turns(u64::MAX - 1, &stamped), None);
        let legacy_bad = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of many messages]",
        )];
        assert_eq!(message_turns(3, &legacy_bad), Some(vec![(3, 3)]));
        let mechanical_bad = [summary(
            CompactionKind::Mechanical,
            "[MECHANICAL COMPACTION SUMMARY: no model wrote this]",
        )];
        assert_eq!(message_turns(3, &mechanical_bad), Some(vec![(3, 3)]));
    }
}
