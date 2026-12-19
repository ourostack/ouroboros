//! Ari's context design (docs/design/context.md): trim the oldest messages to
//! `maxTokens × (1 − contextMargin/100)`, never summarize. Changing it needs Ari's say-so.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{ContentBlock, Message, Role};
use ouro_mind::{ContextBudget, TrimReport, trim_messages};
use serde_json::json;

const DESIGN: &str = "Ari's design, docs/design/context.md: trim the oldest messages to \
maxTokens × (1 − contextMargin/100) and never summarize. Changing this needs Ari's say-so.";

fn exchange(i: usize) -> Vec<Message> {
    vec![
        Message::user_text(format!("question {i}")),
        Message::assistant(vec![ContentBlock::tool_use(
            format!("call-{i}"),
            "read_file",
            json!({"path": format!("{i}.md")}),
        )]),
        Message::user(vec![ContentBlock::tool_result(
            format!("call-{i}"),
            "contents",
            false,
        )]),
        Message::assistant_text(format!("answer {i}")),
    ]
}

fn thread(exchanges: usize) -> Vec<Message> {
    (0..exchanges).flat_map(exchange).collect()
}

/// Trims with no current turn to protect.
fn trim_all(messages: &mut Vec<Message>, budget: &ContextBudget, measured: usize) -> TrimReport {
    let n = messages.len();
    trim_messages(messages, budget, measured, n)
}

#[test]
fn context_trim_oldest_to_max_tokens_less_margin_never_summarize() {
    let budget = ContextBudget::new(1_000, 20);
    let original = thread(10);
    let mut messages = original.clone();
    // 40 messages measured at 1,200 tokens: 30 each. The target is 800, so whole blocks go
    // until 400 tokens are gone (15 messages: the last block is a tool call with its result),
    // then the answer after it goes too, so the history starts again at a question.
    let report = trim_all(&mut messages, &budget, 1_200);

    assert_eq!(report.target_tokens, 800, "{DESIGN}");
    assert!(report.trimmed(), "{DESIGN}");
    assert_eq!(
        messages[..],
        original[report.messages_dropped..],
        "the newest messages stay word for word. {DESIGN}"
    );
    assert_eq!(report.messages_dropped, 16, "{DESIGN}");
    assert!(
        messages
            .iter()
            .flat_map(|m| &m.content)
            .all(|b| !matches!(b, ContentBlock::CompactionSummary { .. })),
        "nothing is summarized. {DESIGN}"
    );
    assert_eq!(messages.len(), original.len() - report.messages_dropped);
}

#[test]
fn under_the_target_nothing_changes() {
    let budget = ContextBudget::new(1_000, 20);
    let mut messages = thread(3);
    let report = trim_all(&mut messages, &budget, 800);
    assert!(!report.trimmed());
    assert_eq!(messages, thread(3));
    let mut empty = Vec::new();
    assert!(!trim_messages(&mut empty, &budget, 5_000, 0).trimmed());
}

#[test]
fn a_tool_call_leaves_with_its_result_and_history_restarts_at_a_question() {
    let budget = ContextBudget::new(1_000, 20);
    for measured in [810, 900, 1_000, 1_500, 3_000] {
        let mut messages = thread(5);
        trim_all(&mut messages, &budget, measured);
        if let Some(first) = messages.first() {
            assert_eq!(first.role, Role::User, "measured {measured}");
            assert!(
                first
                    .content
                    .iter()
                    .all(|b| !matches!(b, ContentBlock::ToolResult { .. })),
                "measured {measured}: a tool result never opens the history"
            );
        }
    }
}

#[test]
fn the_current_turn_is_never_trimmed() {
    let budget = ContextBudget::new(1_000, 20);
    let mut messages = thread(4);
    let turn_start = 12;
    let current = messages[turn_start..].to_vec();
    let report = trim_messages(&mut messages, &budget, 100_000, turn_start);
    assert_eq!(report.messages_dropped, turn_start);
    assert_eq!(messages, current);
}
