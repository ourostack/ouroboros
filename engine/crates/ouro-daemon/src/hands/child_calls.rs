//! What a running sub-agent did that may have changed something, saved before each call runs.
//!
//! A sub-agent a restart cuts off is started again from nothing, by a parent that knows only the
//! task it gave. So the parent is told what the first one had already begun, to check it instead
//! of doing it twice. A call that only reads isn't noted.

use ouro_core::cut::cut;
use ouro_core::redact::SecretRedactor;
use ouro_core::{ContentBlock, Effect, Message, ToolDescriptor};
use serde_json::{Value, json};
use std::collections::HashSet;

/// Most calls kept for one sub-agent, the latest ones, and most of those named to its parent.
/// Each is saved again at every step, and the parent reads its share in one result. Both are
/// guesses by the agent that wrote this on 2026-12-31.
const KEPT: usize = 200;
const NAMED: usize = 10;

/// How much of a call's input is kept: enough to know a message or a command by.
const INPUT_CHARS: usize = 400;

const CUT_OFF: &str = "interrupted: the sub-agent stopped before reporting a result, because the process running \
     it stopped.";

const UNKNOWN: &str = "cut off, so it may or may not have finished";

struct Call {
    id: String,
    tool: String,
    input: String,
    /// `None` until it is answered.
    outcome: Option<&'static str>,
}

/// One sub-agent's calls, followed through its history as it grows.
pub(crate) struct ChildCalls<'a> {
    redactor: &'a SecretRedactor,
    reads: HashSet<String>,
    calls: Vec<Call>,
    total: usize,
}

impl<'a> ChildCalls<'a> {
    pub(crate) fn new(tools: &[ToolDescriptor], redactor: &'a SecretRedactor) -> Self {
        let reads = tools.iter().filter(|t| t.effect == Effect::Read);
        Self {
            redactor,
            reads: reads.map(|t| t.name.clone()).collect(),
            calls: Vec::new(),
            total: 0,
        }
    }

    /// Notes what the newest message of `history` begins or answers. `Some` when there is
    /// something new to save.
    pub(crate) fn note(&mut self, history: &[Message]) -> Option<Value> {
        let mut changed = false;
        for block in history.last().into_iter().flat_map(|m| &m.content) {
            match block {
                ContentBlock::ToolUse { id, name, input } if !self.reads.contains(name) => {
                    let input = self.redactor.redact_value(input).to_string();
                    self.calls.push(Call {
                        id: id.clone(),
                        tool: name.clone(),
                        input: cut(&input, INPUT_CHARS),
                        outcome: None,
                    });
                    self.total += 1;
                    changed = true;
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    // Some providers use an id again at each step, also for a call that only reads.
                    let mut calls = self.calls.iter_mut();
                    let open = |c: &&mut Call| c.outcome.is_none() && c.id == *tool_use_id;
                    if let Some(call) = calls.find(open) {
                        call.outcome = Some(match is_error {
                            true => "ended with an error",
                            false => "finished",
                        });
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        let extra = self.calls.len().saturating_sub(KEPT);
        // told: `total` counts them, and [`told`] says how many came before those it names
        self.calls.drain(..extra);
        changed.then(|| {
            let calls = self.calls.iter();
            let calls =
                calls.map(|c| json!({"tool": c.tool, "input": c.input, "outcome": c.outcome.unwrap_or(UNKNOWN)}));
            json!({"total": self.total, "latest": calls.collect::<Vec<_>>()})
        })
    }
}

/// What the parent of sub-agent `id` is told when a restart cut it off, from its saved record.
pub(crate) fn told(id: &str, record: &Value) -> String {
    let calls = &record["calls"];
    let latest = calls["latest"].as_array().map_or(&[][..], Vec::as_slice);
    let total = calls["total"].as_u64().unwrap_or(0);
    if calls.is_null() {
        // From before calls were saved.
        return format!(
            "{CUT_OFF} It may already have sent or changed something, and what it did wasn't \
             saved. Check that before you start another one for the same work."
        );
    }
    if total == 0 {
        return format!(
            "{CUT_OFF} No call that changes anything was recorded for it. Spawn it again if its work is still needed."
        );
    }
    let named = &latest[latest.len().saturating_sub(NAMED)..];
    let list: String = named
        .iter()
        .map(|c| {
            let part = |name: &str| c[name].as_str().unwrap_or_default();
            format!(
                "\n- `{}` ({}): {}",
                part("tool"),
                part("outcome"),
                part("input")
            )
        })
        .collect();
    let shown = match total > named.len() as u64 {
        true => format!("The last {} of {total} calls", named.len()),
        false => "The calls".into(),
    };
    let kind = super::SUBAGENT_ARC_KIND;
    format!(
        "{CUT_OFF} It may already have sent or changed something, so the same work started again \
         could do it twice. {shown} it made that may have changed something:{list}\n\
         They are saved as `arc_query` table arc_records, kind {kind}, id {id}. Check what they \
         did first. If work is left, spawn another one for that part only, and tell it what is \
         already done."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::Role;

    fn step(role: Role, block: ContentBlock) -> Message {
        Message {
            role,
            content: vec![block],
            ..Message::user_text("")
        }
    }

    fn calls(id: &str, tool: &str, input: Value) -> Message {
        let (id, name) = (id.into(), tool.into());
        step(Role::Assistant, ContentBlock::ToolUse { id, name, input })
    }

    fn answers(id: &str, is_error: bool) -> Message {
        let answer = json!({
            "type": "tool_result", "tool_use_id": id, "content": "", "is_error": is_error,
        });
        step(Role::User, serde_json::from_value(answer).unwrap())
    }

    /// What a parent hears after these steps of a child that has one tool to read with.
    fn heard(steps: Vec<Message>) -> String {
        let redactor = SecretRedactor::new();
        let reads = ToolDescriptor::new("read", "", json!({}));
        let mut calls = ChildCalls::new(&[reads], &redactor);
        let mut record = json!({"calls": {"total": 0, "latest": []}});
        let mut history = Vec::new();
        for step in steps {
            history.push(step);
            if let Some(calls) = calls.note(&history) {
                record["calls"] = calls;
            }
        }
        told("sub-1", &record)
    }

    #[test]
    fn a_read_that_reuses_an_id_says_nothing_of_the_call_before() {
        let told = heard(vec![
            calls("call_0", "send", json!({"text": "hi"})),
            answers("call_0", false),
            calls("call_0", "read", json!({})),
            answers("call_0", true),
        ]);
        assert!(told.contains("`send` (finished)"), "{told}");
        assert!(!told.contains("`read`"), "{told}");
    }

    #[test]
    fn a_call_cut_off_is_unknown_and_only_the_latest_are_named() {
        let mut steps = Vec::new();
        for i in 0..NAMED + 2 {
            steps.push(calls(
                "call_0",
                "send",
                json!({"text": format!("order {i:02}")}),
            ));
            steps.push(answers("call_0", false));
        }
        steps.pop();
        let told = heard(steps);
        assert!(told.contains("The last 10 of 12 calls"), "{told}");
        assert!(told.contains("may or may not have finished"), "{told}");
        assert!(
            !told.contains("order 01") && told.contains("order 11"),
            "{told}"
        );
        assert!(told.contains("kind subagents, id sub-1"), "{told}");
    }

    #[test]
    fn nothing_recorded_is_not_said_to_be_nothing_done() {
        let told = heard(vec![calls("call_0", "read", json!({}))]);
        assert!(told.contains("No call that changes anything was recorded"));
        assert!(super::told("sub-1", &json!({})).contains("wasn't saved"));
    }
}
