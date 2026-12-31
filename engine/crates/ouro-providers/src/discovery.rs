//! Chat and Responses have no native tool references. Their portable wrapper
//! exists only on the wire: hooks, approvals and history see the real call.

use ouro_core::{
    ContentBlock, ModelError, ModelEvent, ModelRequest, ModelStream, ToolDescriptor,
    available_tool_name,
};
use serde_json::json;
use std::collections::HashMap;

fn discovery_names(req: &ModelRequest) -> Option<(String, String)> {
    let search = req.tools.iter().find(|t| t.is_tool_search).or_else(|| {
        req.tools
            .iter()
            .find(|t| t.name == "find_tools" && !t.defer_loading)
    })?;
    Some((
        search.name.clone(),
        available_tool_name("use_tool", &req.tools),
    ))
}

pub(crate) fn portable(request: &ModelRequest) -> ModelRequest {
    let mut req = request.sendable();
    if !req.tools.iter().any(|d| d.defer_loading) {
        return req;
    }
    let Some((search, wrapper)) = discovery_names(&req) else {
        return req;
    };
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
                name.clone_from(&wrapper);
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
                            "\n{wrapper} name={tool_name}, input schema: {schema}"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    req.tools.retain(|t| !t.defer_loading);
    req.tools.push(ToolDescriptor::new(
        wrapper,
        format!("Call a tool from {search}. Use its exact name and pass its arguments as input."),
        json!({"type":"object", "required":["name","input"], "additionalProperties":false,
            "properties":{"name":{"type":"string"}, "input":{"type":"object"}}}),
    ));
    req
}

pub(crate) fn restore(req: &ModelRequest, stream: ModelStream) -> ModelStream {
    let Some((search, wrapper)) = discovery_names(req) else {
        return stream;
    };
    Box::new(stream.map(move |mut event| {
        if let Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) = &mut event
            && *name == wrapper
            && !input.is_string()
        {
            // A string is a cut-off call, which the turn reports and never executes.
            // A server can disappear after a search. Normal turn preflight answers
            // missing calls individually, with diagnostics scoped to the caller.
            let Some(target) = input["name"]
                .as_str()
                .filter(|t| !t.trim().is_empty() && input["input"].is_object())
            else {
                return Err(ModelError::Invalid(format!(
                    "{wrapper} needs an exact name from {search} and an input object"
                )));
            };
            *name = target.to_owned();
            *input = input["input"].take();
        }
        event
    }))
}
