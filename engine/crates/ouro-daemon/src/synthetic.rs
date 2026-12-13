//! A deterministic offline model for boot checks, demos and tests: no network, no credentials.
//!
//! - `/tool <name> <json>` in the latest user message makes it call that tool once.
//! - After a tool result it reports the result.
//! - A `beforeTrim` flush request is acknowledged without writing.
//! - Anything else is echoed back (clipped), which also makes compaction summaries well-formed.

use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    Role, StopReason, Usage,
};

pub const SYNTHETIC_PROVIDER: &str = "synthetic";
const ECHO_LIMIT: usize = 240;

#[derive(Debug, Default, Clone, Copy)]
pub struct SyntheticModel;

fn clip(text: &str) -> String {
    text.chars().take(ECHO_LIMIT).collect()
}

fn script(request: &ModelRequest) -> Vec<ModelEvent> {
    let flush = request
        .system
        .iter()
        .any(|s| s.text.contains("beforeTrim memory flush"));
    let last = request.messages.last();
    let mut events = Vec::new();
    let text = if flush {
        "Nothing new to record.".to_string()
    } else if let Some(result) = last.and_then(|m| {
        m.content.iter().find_map(|b| match b {
            ContentBlock::ToolResult { content, .. } if m.role == Role::User => Some(content),
            _ => None,
        })
    }) {
        format!("synthetic: tool result: {}", clip(result))
    } else {
        // What the sender wrote: the harness's `<turn_context>` evidence block is not theirs.
        let user = last
            .map(|m| {
                let skip = usize::from(ouro_mind::prompt::turn_context_of(m).is_some());
                m.content
                    .iter()
                    .skip(skip)
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        if let Some(rest) = user.strip_prefix("/tool ") {
            let (name, raw) = rest.split_once(' ').unwrap_or((rest, "{}"));
            let input = serde_json::from_str(raw).unwrap_or_else(|_| serde_json::json!({}));
            events.push(ModelEvent::Block(ContentBlock::tool_use(
                format!("syn-tool-{}", request.messages.len()),
                name,
                input,
            )));
            events.push(ModelEvent::Usage(Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            }));
            events.push(ModelEvent::Stop(StopReason::ToolUse));
            return events;
        }
        format!("synthetic reply: {}", clip(&user))
    };
    events.push(ModelEvent::TextDelta(text));
    events.push(ModelEvent::Usage(Usage {
        input_tokens: 1,
        output_tokens: 1,
        ..Usage::default()
    }));
    events.push(ModelEvent::Stop(StopReason::EndTurn));
    events
}

impl ModelExecutor for SyntheticModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        Ok(Box::new(script(request).into_iter().map(Ok)))
    }
}
