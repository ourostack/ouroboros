//! Ari's context design (docs/design/context.md): trim the oldest messages to
//! `maxTokens × (1 − contextMargin/100)`, never summarize. Changing it needs Ari's say-so.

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

/// A chat of `talk` exchanges, one turn that runs `calls` tool calls with big results, the
/// agent's reply to it, and a new message: the shape of a busy chat after a long job.
fn chat_then_long_run(talk: usize, calls: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    for i in 0..talk {
        messages.push(Message::user_text(format!("Pat: is the {i} train on time?")));
        messages.push(Message::assistant_text(format!("Yes, train {i} leaves at 9.")));
    }
    messages.push(Message::user_text("Pat: can you sort out the router?"));
    for i in 0..calls {
        messages.push(Message::assistant(vec![ContentBlock::tool_use(
            format!("run-{i}"),
            "shell",
            json!({"command": format!("cat /etc/router/{i}.conf")}),
        )]));
        messages.push(Message::user(vec![ContentBlock::tool_result(
            format!("run-{i}"),
            "x".repeat(4_000),
            false,
        )]));
    }
    messages.push(Message::assistant_text("The router is sorted."));
    messages.push(Message::user_text("Pat: thanks! what time was that train again?"));
    messages
}

fn said(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_long_tool_run_never_takes_the_chat_before_it_with_it() {
    // 50 calls of about 1,000 tokens each: the run alone is over the 40,000 window's target.
    let budget = ContextBudget::new(40_000, 20);
    let original = chat_then_long_run(10, 50);
    let mut messages = original.clone();
    let current = messages.len() - 1;
    let measured = ouro_core::message::estimate_tokens(&messages);
    let report = trim_messages(&mut messages, &budget, measured, current);

    assert!(report.trimmed(), "{report:?}");
    assert_eq!(
        said(&messages),
        said(&original),
        "every word people and the agent said stays; old tool output goes first. {DESIGN}"
    );
    assert!(
        ouro_core::message::estimate_tokens(&messages) <= budget.target_tokens(),
        "{report:?}"
    );
    assert_paired(&messages);
}

/// Every tool call is answered by the message after it, and every result answers a call.
fn assert_paired(messages: &[Message]) {
    let calls = |m: &Message| -> Vec<String> {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    let results = |m: &Message| -> Vec<String> {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(messages[0].role, Role::User);
    assert!(results(&messages[0]).is_empty(), "a result never opens the history");
    for pair in messages.windows(2) {
        assert_eq!(calls(&pair[0]), results(&pair[1]), "calls and results stay paired");
    }
}
