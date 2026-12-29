//! Typed views of MCP result payloads.

use ouro_core::ContentBlock;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub annotations: Option<Value>,
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

impl Tool {
    fn hint(&self, name: &str) -> bool {
        self.annotations
            .as_ref()
            .and_then(|a| a.get(name))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn read_only_hint(&self) -> bool {
        self.hint("readOnlyHint")
    }

    pub fn destructive_hint(&self) -> bool {
        self.hint("destructiveHint")
    }

    /// It says that it destroys nothing, and doesn't say that it reaches outside. MCP reads a
    /// missing `openWorldHint` as true, but Desk's tools for notes and tasks leave it out.
    pub fn only_records(&self) -> bool {
        let says_no = |a: &Value| a.get("destructiveHint").and_then(Value::as_bool) == Some(false);
        self.annotations.as_ref().is_some_and(says_no) && !self.hint("openWorldHint")
    }

    /// Calling it again with the same arguments changes nothing more.
    pub fn idempotent_hint(&self) -> bool {
        self.hint("idempotentHint")
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub structured_content: Option<Value>,
}

impl ToolResult {
    /// Content blocks flattened to text; non-text blocks become short bracketed markers.
    /// Structured content stands in when the server sent no content blocks.
    pub fn text(&self) -> String {
        let parts: Vec<String> = self.content.iter().map(block_text).collect();
        if parts.is_empty()
            && let Some(s) = &self.structured_content
        {
            return s.to_string();
        }
        parts.join("\n")
    }

    /// The images in it, for the model to see. A failed result has none: Anthropic refuses a
    /// request with anything but text in one.
    pub fn images(&self) -> Vec<ContentBlock> {
        let images = self.content.iter().filter(|b| b["type"] == "image");
        images
            .filter(|_| !self.is_error)
            .map(|b| {
                let field = |k: &str| b[k].as_str().unwrap_or_default();
                let mime = field("mimeType");
                let url = format!("data:{mime};base64,{}", field("data"));
                ContentBlock::media(url, mime, None)
            })
            .collect()
    }
}

fn block_text(block: &Value) -> String {
    let field = |k: &str| block.get(k).and_then(Value::as_str).unwrap_or("");
    match field("type") {
        "text" => field("text").to_string(),
        "image" => format!("[image: {}]", field("mimeType")),
        "audio" => format!("[audio: {}]", field("mimeType")),
        "resource_link" => format!("[resource: {}]", field("uri")),
        "resource" => {
            let res = block.get("resource");
            let get = |k: &str| res.and_then(|r| r.get(k)).and_then(Value::as_str);
            match get("text") {
                Some(t) => t.to_string(),
                None => format!("[resource: {}]", get("uri").unwrap_or("")),
            }
        }
        other => format!("[{other}]"),
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    pub uri: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    pub uri_template: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceContents {
    pub uri: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub blob: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Prompt {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PromptResult {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub messages: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub uri: String,
    pub name: Option<String>,
}

impl Root {
    pub fn new(uri: &str, name: Option<&str>) -> Self {
        Self {
            uri: uri.into(),
            name: name.map(String::from),
        }
    }
}

/// Server-initiated notifications surfaced to the host.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    ToolsChanged,
    ResourcesChanged,
    PromptsChanged,
    ResourceUpdated(String),
    Progress(Value),
    Log(Value),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_only_records_when_it_says_it_destroys_nothing_and_reaches_nobody() {
        let records = |annotations: Value| {
            let tool = json!({"name": "t", "inputSchema": {}, "annotations": annotations});
            serde_json::from_value::<Tool>(tool).unwrap().only_records()
        };
        assert!(records(
            json!({"destructiveHint": false, "openWorldHint": false})
        ));
        assert!(records(json!({"destructiveHint": false})));
        assert!(!records(
            json!({"destructiveHint": false, "openWorldHint": true})
        ));
        assert!(!records(json!({"destructiveHint": true})));
        assert!(!records(json!({"idempotentHint": true})));
        assert!(!records(json!(null)));
    }

    #[test]
    fn flattens_every_block_kind() {
        let r: ToolResult = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "hi"},
                {"type": "image", "data": "x", "mimeType": "image/png"},
                {"type": "audio", "data": "x", "mimeType": "audio/wav"},
                {"type": "resource_link", "uri": "file:///a"},
                {"type": "resource", "resource": {"uri": "file:///b", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///c", "blob": "AA=="}},
                {"type": "weird"}
            ],
            "isError": true
        }))
        .unwrap();
        assert!(r.is_error);
        assert!(r.images().is_empty());
        assert_eq!(
            r.text(),
            "hi\n[image: image/png]\n[audio: audio/wav]\n[resource: file:///a]\nbody\n[resource: file:///c]\n[weird]"
        );
    }

    #[test]
    fn structured_content_fills_in_for_empty_content() {
        let r: ToolResult = serde_json::from_value(json!({"structuredContent": {"n": 1}})).unwrap();
        assert_eq!(r.text(), r#"{"n":1}"#);
    }

    #[test]
    fn tool_hints_default_false() {
        let t: Tool = serde_json::from_value(json!({
            "name": "t", "inputSchema": {}, "annotations": {"readOnlyHint": true}
        }))
        .unwrap();
        assert!(t.read_only_hint());
        assert!(!t.destructive_hint());
        assert!(!t.idempotent_hint());
        let idempotent: Tool = serde_json::from_value(json!({
            "name": "t", "annotations": {"idempotentHint": true}
        }))
        .unwrap();
        assert!(idempotent.idempotent_hint());
        assert!(!idempotent.read_only_hint());
    }
}
