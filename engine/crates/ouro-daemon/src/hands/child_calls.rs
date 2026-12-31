//! What a running sub-agent did that may have changed something, saved before each call runs.
//!
//! A sub-agent a restart cuts off is started again from nothing, by a parent that knows only the
//! task it gave. So the parent is told what the first one had already begun, to check it instead
//! of doing it twice. A call that only reads isn't noted.

use ouro_core::redact::cut_before_key;
use ouro_core::{ContentBlock, Effect, Message, SecretRedactor, ToolDescriptor};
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

struct Call {
    id: String,
    tool: String,
    input: String,
    outcome: &'static str,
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
                        input: cut_before_key(&input, INPUT_CHARS).to_string(),
                        outcome: "cut off, so it may or may not have finished",
                    });
                    self.total += 1;
                    changed = true;
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    // A model may use an id again, so the newest call has the answer.
                    let mut calls = self.calls.iter_mut().rev();
                    if let Some(call) = calls.find(|c| c.id == *tool_use_id) {
                        call.outcome = if *is_error { "failed" } else { "finished" };
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        let extra = self.calls.len().saturating_sub(KEPT);
        self.calls.drain(..extra);
        changed.then(|| {
            let calls = self.calls.iter();
            let calls =
                calls.map(|c| json!({"tool": c.tool, "input": c.input, "outcome": c.outcome}));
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
            "{CUT_OFF} By what was saved, it had made no call that changes anything. Spawn it \
             again if its work is still needed."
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
        true => format!(
            "The last {} of {total} calls it made that may have changed something (`arc_query` \
             with table arc_records, kind {} and id {id} has more):",
            named.len(),
            super::SUBAGENT_ARC_KIND,
        ),
        false => "The calls it made that may have changed something:".into(),
    };
    format!(
        "{CUT_OFF} It may already have sent or changed something, so the same work started again \
         could do it twice. {shown}{list}\nCheck what these did first. If work is left, spawn \
         another one for that part only, and tell it what is already done."
    )
}
