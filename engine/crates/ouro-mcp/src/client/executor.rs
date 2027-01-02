//! `McpToolExecutor`: connected servers exposed as `ouro_core::ToolExecutor` tools.

use super::{Client, Tool};
use crate::util::lock;
use ouro_core::outside::Words;
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const MAX_TOOL_NAME: usize = 64;

struct Server {
    name: String,
    client: Arc<Client>,
    trusted_read_only: bool,
}

pub struct McpToolExecutor {
    servers: Vec<Server>,
    /// Exposed name -> (server index, original tool name, schema).
    routes: Mutex<HashMap<String, (usize, String, Value)>>,
}

impl Default for McpToolExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl McpToolExecutor {
    pub fn new() -> Self {
        Self {
            servers: Vec::new(),
            routes: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_server(mut self, name: &str, client: Arc<Client>, trusted_read_only: bool) -> Self {
        self.servers.push(Server {
            name: name.to_string(),
            client,
            trusted_read_only,
        });
        self
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `mcp__<server>__<tool>`, sanitised to `[A-Za-z0-9_-]` and capped at 64 characters
/// (a digest of the full name keeps truncated names distinct).
pub fn exposed_name(server: &str, tool: &str) -> String {
    let full = format!("mcp__{}__{}", sanitize(server), sanitize(tool));
    if full.len() <= MAX_TOOL_NAME {
        return full;
    }
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}_{suffix}", &full[..MAX_TOOL_NAME - 9])
}

fn effect_of(tool: &Tool, trusted_read_only: bool) -> (Effect, bool) {
    if tool.destructive_hint() {
        (Effect::Consequential, true)
    } else if trusted_read_only && tool.read_only_hint() {
        (Effect::Read, false)
    } else {
        (Effect::Write, false)
    }
}

fn missing_required(schema: &Value, args: &Value) -> Vec<String> {
    let Some(required) = schema.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    required
        .iter()
        .filter_map(Value::as_str)
        .filter(|k| args.get(k).is_none_or(Value::is_null))
        .map(String::from)
        .collect()
}

impl ToolExecutor for McpToolExecutor {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut out = Vec::new();
        let mut routes = HashMap::new();
        for (idx, server) in self.servers.iter().enumerate() {
            let Ok(tools) = server.client.tools() else {
                continue;
            };
            for tool in tools {
                let name = exposed_name(&server.name, &tool.name);
                let (effect, confirm) = effect_of(&tool, server.trusted_read_only);
                let description = match (&tool.title, tool.description.is_empty()) {
                    (_, false) => tool.description.clone(),
                    (Some(t), true) => t.clone(),
                    (None, true) => format!("MCP tool `{}` from `{}`", tool.name, server.name),
                };
                out.push(
                    ToolDescriptor::new(&name, description, tool.input_schema.clone())
                        .with_effect(effect, confirm)
                        .with_outside(format!("the {} tool server", server.name)),
                );
                routes.insert(name, (idx, tool.name, tool.input_schema));
            }
        }
        *lock(&self.routes) = routes;
        out
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        let mut route = lock(&self.routes).get(&call.name).cloned();
        if route.is_none() {
            self.descriptors();
            route = lock(&self.routes).get(&call.name).cloned();
        }
        let Some((idx, tool, schema)) = route else {
            return ToolOutcome::error(format!("unknown MCP tool `{}`", call.name));
        };
        let missing = missing_required(&schema, &call.input);
        if !missing.is_empty() {
            return ToolOutcome::error(format!(
                "missing required argument(s): {}",
                missing.join(", ")
            ));
        }
        let args = if call.input.is_null() {
            serde_json::json!({})
        } else {
            call.input.clone()
        };
        let Some(server) = self.servers.get(idx) else {
            return ToolOutcome::error("MCP server is no longer configured");
        };
        match server.client.call_tool(&tool, args) {
            Ok(result) => ToolOutcome {
                content: result.text(),
                is_error: result.is_error,
                not_run: false,
                media: result.images(),
                words: Words::Unsaid,
                activity_tracked: false,
            },
            Err(e) => ToolOutcome::error(format!("MCP call failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitised_and_capped() {
        assert_eq!(exposed_name("my srv", "do.it"), "mcp__my_srv__do_it");
        let long = "x".repeat(100);
        let a = exposed_name("s", &long);
        let b = exposed_name("s", &format!("{long}y"));
        assert_eq!(a.len(), MAX_TOOL_NAME);
        assert_ne!(a, b);
    }

    #[test]
    fn required_keys_are_checked() {
        let schema = serde_json::json!({"required": ["a", "b"]});
        assert_eq!(
            missing_required(&schema, &serde_json::json!({"a": 1})),
            vec!["b"]
        );
        assert_eq!(
            missing_required(&schema, &serde_json::json!({"a": null, "b": 1})),
            vec!["a"]
        );
        assert!(missing_required(&serde_json::json!({}), &Value::Null).is_empty());
    }
}
