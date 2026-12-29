//! A deterministic offline model for boot checks, demos and tests: no network, no credentials.
//!
//! - `/tool <name> <json>` in the latest user message makes it call that tool once.
//! - After a tool result it reports the result.
//! - Shown the person's words again before the turn ends, it adds nothing: it calls `rest` again,
//!   or answers `NO_REPLY`.
//! - A `beforeTrim` flush request is acknowledged without writing.
//! - Anything else is echoed back (clipped).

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
    let last = request.messages.last();
    let mut events = Vec::new();
    // What a provider would measure: the request's estimated size.
    let usage = Usage {
        input_tokens: ouro_core::estimate_tokens(&request.messages) as u64,
        output_tokens: 1,
        ..Usage::default()
    };
    let looks = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(ouro_core::waiting::LOOK_AGAIN));
    let text = if last.is_some_and(|m| m.content.iter().any(looks)) {
        let before = request.messages.iter().rev().nth(1);
        let rest = before.and_then(|m| {
            m.tool_uses()
                .into_iter()
                .find(|(_, name, _)| *name == "rest")
        });
        if let Some((_, name, input)) = rest {
            events.push(ModelEvent::Block(ContentBlock::tool_use(
                format!("syn-tool-{}", request.messages.len()),
                name,
                input.clone(),
            )));
            events.push(ModelEvent::Usage(usage));
            events.push(ModelEvent::Stop(StopReason::ToolUse));
            return events;
        }
        ouro_core::SILENT_REPLY.into()
    } else if let Some(result) = last.and_then(|m| {
        m.content.iter().find_map(|b| match b {
            ContentBlock::ToolResult { content, .. } if m.role == Role::User => Some(content),
            _ => None,
        })
    }) {
        format!("synthetic: tool result: {}", clip(result))
    } else {
        // What the sender wrote: the harness's `<turn_context>` evidence block is not theirs, nor
        // is the news of other sessions that can join a turn before its first step.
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
                    .filter(|text| !text.starts_with(ouro_mind::now::NEWS_PREFIX))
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
            events.push(ModelEvent::Usage(usage));
            events.push(ModelEvent::Stop(StopReason::ToolUse));
            return events;
        }
        format!("synthetic reply: {}", clip(&user))
    };
    events.push(ModelEvent::TextDelta(text));
    events.push(ModelEvent::Usage(usage));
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

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::Message;
    use serde_json::json;

    #[test]
    fn news_that_joins_the_message_is_not_part_of_the_tool_call() {
        let message = Message::user(vec![
            ContentBlock::text(r#"/tool send_message {"sense":"imessage"}"#),
            ContentBlock::text(format!("{} news", ouro_mind::now::NEWS_PREFIX)),
        ]);
        let request = ModelRequest::new("outward", "synthetic-1", vec![message]);
        let events = script(&request);
        let input = events.iter().find_map(|e| match e {
            ModelEvent::Block(ContentBlock::ToolUse { input, .. }) => Some(input),
            _ => None,
        });
        assert_eq!(input, Some(&json!({"sense": "imessage"})));
    }
}
