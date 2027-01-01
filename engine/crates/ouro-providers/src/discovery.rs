//! Chat and Responses have no native tool references. Their portable wrapper
//! exists only on the wire: hooks, approvals and history see the real call.

use ouro_core::{
    ContentBlock, ModelEvent, ModelRequest, ModelStream, ToolDescriptor, available_tool_name,
};
use serde_json::{Value, json};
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
            // Any other bad call goes on, so its tool's answer says what to put right.
            // A call that names no tool goes to the search, which says what it needs.
            let mut args = match input.take() {
                Value::Object(args) => args,
                _ => Default::default(),
            };
            let target = args.remove("name");
            let target = target.as_ref().and_then(Value::as_str).map(str::trim);
            let Some(target) = target.filter(|t| !t.is_empty()) else {
                name.clone_from(&search);
                *input = json!({});
                return event;
            };
            *name = target.to_owned();
            *input = match args.remove("input") {
                None | Some(Value::Null) => args.into(),
                Some(Value::String(s)) => match serde_json::from_str(&s) {
                    Ok(Value::Object(args)) => args.into(),
                    _ => json!({"value":s}),
                },
                Some(given) => given,
            };
        }
        event
    }))
}
