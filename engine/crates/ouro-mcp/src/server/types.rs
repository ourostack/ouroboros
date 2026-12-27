//! Backend-facing data types for the MCP server.

use crate::APP_VIEW_MIME;
use ouro_core::CancelToken;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
    pub annotations: Option<Value>,
    /// `ui://` resource that renders this tool's result.
    pub view: Option<String>,
}

impl ToolSpec {
    pub fn new(name: &str, description: &str, input_schema: Value) -> Self {
        Self {
            name: name.into(),
            title: None,
            description: description.into(),
            input_schema,
            annotations: None,
            view: None,
        }
    }

    pub fn with_view(mut self, uri: &str) -> Self {
        self.view = Some(uri.into());
        self
    }

    pub fn with_annotations(mut self, annotations: Value) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// The `tools/list` entry, including the MCP Apps and OpenAI Apps-SDK view keys.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), json!(self.name));
        if let Some(t) = &self.title {
            m.insert("title".into(), json!(t));
        }
        m.insert("description".into(), json!(self.description));
        m.insert("inputSchema".into(), self.input_schema.clone());
        if let Some(a) = &self.annotations {
            m.insert("annotations".into(), a.clone());
        }
        if let Some(uri) = &self.view {
            m.insert(
                "_meta".into(),
                json!({
                    "ui": {"resourceUri": uri},
                    "openai/outputTemplate": uri,
                    "openai/ui.entrypoints": [{"type": "mcp-app", "resourceUri": uri}],
                }),
            );
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallResult {
    pub content: Vec<Value>,
    pub is_error: bool,
    pub structured: Option<Value>,
}

impl ToolCallResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![json!({"type": "text", "text": text.into()})],
            is_error: false,
            structured: None,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(text)
        }
    }

    pub fn with_structured(mut self, value: Value) -> Self {
        self.structured = Some(value);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"content": self.content});
        if self.is_error {
            v["isError"] = json!(true);
        }
        if let Some(s) = &self.structured {
            v["structuredContent"] = s.clone();
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResourceInfo {
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

impl ResourceInfo {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"uri": self.uri, "name": self.name});
        if let Some(d) = &self.description {
            v["description"] = json!(d);
        }
        if let Some(m) = &self.mime_type {
            v["mimeType"] = json!(m);
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResourceTemplateInfo {
    pub uri_template: String,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

impl ResourceTemplateInfo {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"uriTemplate": self.uri_template, "name": self.name});
        if let Some(d) = &self.description {
            v["description"] = json!(d);
        }
        if let Some(m) = &self.mime_type {
            v["mimeType"] = json!(m);
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResourceContent {
    pub uri: String,
    pub mime_type: Option<String>,
    pub text: String,
}

impl ResourceContent {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"uri": self.uri, "text": self.text});
        if let Some(m) = &self.mime_type {
            v["mimeType"] = json!(m);
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromptInfo {
    pub name: String,
    pub description: Option<String>,
    /// MCP prompt argument objects: `{name, description?, required?}`.
    pub arguments: Vec<Value>,
}

impl PromptInfo {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"name": self.name, "arguments": self.arguments});
        if let Some(d) = &self.description {
            v["description"] = json!(d);
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromptOutput {
    pub description: Option<String>,
    pub messages: Vec<Value>,
}

/// An HTML view served as a `ui://` resource for hosts that render MCP apps.
#[derive(Debug, Clone, PartialEq)]
pub struct AppView {
    pub uri: String,
    pub name: String,
    pub html: String,
    pub csp: Option<Value>,
    pub permissions: Option<Value>,
}

impl AppView {
    pub fn new(uri: &str, name: &str, html: &str) -> Self {
        Self {
            uri: uri.into(),
            name: name.into(),
            html: html.into(),
            csp: None,
            permissions: None,
        }
    }

    pub fn info(&self) -> ResourceInfo {
        ResourceInfo {
            uri: self.uri.clone(),
            name: self.name.clone(),
            description: None,
            mime_type: Some(APP_VIEW_MIME.into()),
        }
    }

    pub fn content_json(&self) -> Value {
        let mut v = json!({"uri": self.uri, "mimeType": APP_VIEW_MIME, "text": self.html});
        let mut ui = Map::new();
        if let Some(c) = &self.csp {
            ui.insert("csp".into(), c.clone());
        }
        if let Some(p) = &self.permissions {
            ui.insert("permissions".into(), p.clone());
        }
        if !ui.is_empty() {
            v["_meta"] = json!({"ui": ui});
        }
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Tools,
    Resources,
    Prompts,
}

impl ChangeKind {
    pub fn method(self) -> &'static str {
        match self {
            Self::Tools => "notifications/tools/list_changed",
            Self::Resources => "notifications/resources/list_changed",
            Self::Prompts => "notifications/prompts/list_changed",
        }
    }
}

pub struct CallContext<'a> {
    /// Set when the client cancels the request; long-running tools should poll it.
    pub cancel: CancelToken,
    pub(super) session: &'a super::v1::Session,
    pub(super) delivery: &'a super::Delivery,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_with_view_emits_exact_meta() {
        let t = ToolSpec::new("t", "d", json!({"type": "object"})).with_view("ui://x/y");
        assert_eq!(
            t.to_json(),
            json!({
                "name": "t",
                "description": "d",
                "inputSchema": {"type": "object"},
                "_meta": {
                    "ui": {"resourceUri": "ui://x/y"},
                    "openai/outputTemplate": "ui://x/y",
                    "openai/ui.entrypoints": [{"type": "mcp-app", "resourceUri": "ui://x/y"}]
                }
            })
        );
    }

    #[test]
    fn tool_without_view_has_no_meta() {
        let t = ToolSpec::new("t", "d", json!({})).with_annotations(json!({"readOnlyHint": true}));
        let v = t.to_json();
        assert!(v.get("_meta").is_none());
        assert_eq!(v["annotations"]["readOnlyHint"], json!(true));
    }

    #[test]
    fn view_content_carries_mime_and_ui_meta() {
        let mut v = AppView::new("ui://a", "A", "<p>x</p>");
        assert!(v.content_json().get("_meta").is_none());
        v.csp = Some(json!({"connectDomains": []}));
        v.permissions = Some(json!({"camera": {}}));
        assert_eq!(
            v.content_json(),
            json!({
                "uri": "ui://a",
                "mimeType": "text/html;profile=mcp-app",
                "text": "<p>x</p>",
                "_meta": {"ui": {"csp": {"connectDomains": []}, "permissions": {"camera": {}}}}
            })
        );
        assert_eq!(
            v.info().mime_type.as_deref(),
            Some("text/html;profile=mcp-app")
        );
    }

    #[test]
    fn call_result_json_shapes() {
        assert_eq!(
            ToolCallResult::text("hi").to_json(),
            json!({"content": [{"type": "text", "text": "hi"}]})
        );
        let e = ToolCallResult::error("bad").with_structured(json!({"k": 1}));
        assert_eq!(e.to_json()["isError"], json!(true));
        assert_eq!(e.to_json()["structuredContent"], json!({"k": 1}));
    }
}
