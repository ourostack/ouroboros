//! Chat and Responses have no native tool references. `use_tool` exists only on
//! these wires: the turn, hooks, approval checkpoint and history see the real call.

use ouro_core::{ContentBlock, ModelError, ModelEvent, ModelRequest, ModelStream, ToolDescriptor};
use serde_json::json;
use std::collections::HashMap;

fn uses_discovery(req: &ModelRequest) -> bool {
    req.tools
        .iter()
        .any(|d| d.name == "find_tools" && !d.defer_loading)
        && !req.tools.iter().any(|d| d.name == "use_tool")
}

pub(crate) fn portable(request: &ModelRequest) -> ModelRequest {
    let mut req = request.sendable();
    if !uses_discovery(&req) || !req.tools.iter().any(|d| d.defer_loading) {
        return req;
    }
    let hidden: HashMap<_, _> = req
        .tools
        .iter()
        .filter(|t| t.defer_loading)
        .map(|t| (t.name.as_str(), &t.input_schema))
        .collect();
    for block in req.messages.iter_mut().flat_map(|m| &mut m.content) {
        match block {
            ContentBlock::ToolUse { name, input, .. } if hidden.contains_key(name.as_str()) => {
                *input = json!({"name":name.as_str(), "input":input.take()});
                *name = "use_tool".into();
            }
            ContentBlock::ToolResult {
                content,
                media,
                is_error: false,
                ..
            } => {
                for part in media {
                    if let ContentBlock::ToolReference { tool_name } = part
                        && let Some(schema) = hidden.get(tool_name.as_str())
                    {
                        content.push_str(&format!(
                            "\nuse_tool name={tool_name}, input schema: {schema}"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    req.tools.retain(|t| !t.defer_loading);
    req.tools.push(ToolDescriptor::new(
        "use_tool",
        "Call a tool from find_tools. Use its exact name and pass its arguments as input.",
        json!({"type":"object", "required":["name","input"], "additionalProperties":false,
            "properties":{"name":{"type":"string"}, "input":{"type":"object"}}}),
    ));
    req
}

pub(crate) fn restore(req: &ModelRequest, stream: ModelStream) -> ModelStream {
    if !uses_discovery(req) {
        return stream;
    }
    Box::new(stream.map(|mut event| {
        if let Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) = &mut event
            && name == "use_tool"
            && !input.is_string()
        {
            // A string is a cut-off call, which the turn reports and never executes.
            // A server can disappear after a search. Normal turn preflight answers
            // missing calls individually, with diagnostics scoped to the caller.
            let Some(target) = input["name"]
                .as_str()
                .filter(|t| !t.trim().is_empty() && input["input"].is_object())
            else {
                return Err(ModelError::Invalid(
                    "use_tool needs an exact name from find_tools and an input object".into(),
                ));
            };
            *name = target.to_owned();
            *input = input["input"].take();
        }
        event
    }))
}
