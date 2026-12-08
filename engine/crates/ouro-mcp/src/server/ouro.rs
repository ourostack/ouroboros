//! `OuroBackend`: exposes an Ouroboros agent through MCP via a [`TurnDriver`].

use super::{AppView, ServerBackend, ToolCallResult, ToolSpec};
use crate::error::Result;
use serde_json::{Value, json};

pub const STATUS_VIEW_URI: &str = "ui://ouro/status";

#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub status: String,
    pub text: String,
    /// A pending approval the caller must resolve in the agent's own approval surface.
    pub approval: Option<Value>,
}

/// What the agent runtime provides to the MCP surface.
pub trait TurnDriver: Send + Sync {
    fn run_turn(&self, session: &str, message: &str) -> Result<TurnResult>;
    fn status(&self) -> Value;
    fn search(&self, query: &str) -> Value;
    fn delegate(&self, task: &str) -> Value;
}

pub struct OuroBackend<D: TurnDriver> {
    driver: D,
    version: String,
}

impl<D: TurnDriver> OuroBackend<D> {
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> std::result::Result<&'a str, ToolCallResult> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolCallResult::error(format!("`{key}` is required and must be text")))
}

/// MCP `structuredContent` must be an object.
fn structured(v: Value) -> Value {
    if v.is_object() {
        v
    } else {
        json!({"value": v})
    }
}

fn json_result(v: Value) -> ToolCallResult {
    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
    ToolCallResult::text(text).with_structured(structured(v))
}

impl<D: TurnDriver> ServerBackend for OuroBackend<D> {
    fn server_info(&self) -> (String, String) {
        ("ouroboros".into(), self.version.clone())
    }

    fn instructions(&self) -> Option<String> {
        Some(
            "Ouroboros agent. ouro_send_message talks to the agent, ouro_status reports its \
             state, ouro_search searches its memory, ouro_delegate hands it a task."
                .into(),
        )
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let read_only = json!({"readOnlyHint": true});
        vec![
            ToolSpec::new(
                "ouro_send_message",
                "Send a message to the agent and get its reply for this turn.",
                json!({
                    "type": "object",
                    "properties": {
                        "message": {"type": "string", "description": "What to say to the agent."},
                        "session": {"type": "string", "description": "Conversation to continue; defaults to a shared MCP session."}
                    },
                    "required": ["message"]
                }),
            )
            .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true})),
            ToolSpec::new(
                "ouro_status",
                "Show what the agent is doing and its health.",
                json!({"type": "object", "properties": {}}),
            )
            .with_annotations(read_only.clone())
            .with_view(STATUS_VIEW_URI),
            ToolSpec::new(
                "ouro_search",
                "Search the agent's memory and diary.",
                json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"]
                }),
            )
            .with_annotations(read_only),
            ToolSpec::new(
                "ouro_delegate",
                "Hand the agent a task to work on in the background.",
                json!({
                    "type": "object",
                    "properties": {"task": {"type": "string"}},
                    "required": ["task"]
                }),
            )
            .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true})),
        ]
    }

    fn call_tool(&self, name: &str, args: Value, _ctx: &super::CallContext) -> ToolCallResult {
        match name {
            "ouro_send_message" => {
                let message = match required_str(&args, "message") {
                    Ok(m) => m,
                    Err(e) => return e,
                };
                let session = args
                    .get("session")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("mcp");
                match self.driver.run_turn(session, message) {
                    Ok(turn) => {
                        let mut text = turn.text.clone();
                        if turn.approval.is_some() {
                            text.push_str("\n\n[approval required: resolve it in the agent's approval surface]");
                        }
                        ToolCallResult::text(text).with_structured(json!({
                            "status": turn.status,
                            "text": turn.text,
                            "approval": turn.approval,
                        }))
                    }
                    Err(e) => ToolCallResult::error(format!("turn failed: {e}")),
                }
            }
            "ouro_status" => json_result(self.driver.status()),
            "ouro_search" => match required_str(&args, "query") {
                Ok(q) => json_result(self.driver.search(q)),
                Err(e) => e,
            },
            "ouro_delegate" => match required_str(&args, "task") {
                Ok(t) => json_result(self.driver.delegate(t)),
                Err(e) => e,
            },
            other => ToolCallResult::error(format!("unknown tool `{other}`")),
        }
    }

    fn views(&self) -> Vec<AppView> {
        let mut view = AppView::new(STATUS_VIEW_URI, "Ouroboros status", STATUS_HTML);
        view.csp = Some(json!({"connectDomains": [], "resourceDomains": []}));
        vec![view]
    }
}

const STATUS_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Ouroboros status</title>
<style>
body{margin:0;font:14px system-ui,sans-serif;color:#1d1d1f;background:transparent}
.card{border:1px solid #d2d2d7;border-radius:12px;padding:16px;max-width:420px}
h1{font-size:15px;margin:0 0 8px}
dl{margin:0;display:grid;grid-template-columns:auto 1fr;gap:4px 12px}
dt{color:#6e6e73}dd{margin:0;word-break:break-word}
@media(prefers-color-scheme:dark){body{color:#f5f5f7}.card{border-color:#424245}dt{color:#a1a1a6}}
</style></head>
<body><div class="card"><h1>Ouroboros</h1><dl id="rows"><dt>state</dt><dd>waiting for status</dd></dl></div>
<script>
(function () {
  var rows = document.getElementById("rows");
  function show(o) {
    if (!o || typeof o !== "object") { return; }
    rows.textContent = "";
    Object.keys(o).forEach(function (k) {
      var dt = document.createElement("dt");
      var dd = document.createElement("dd");
      dt.textContent = k;
      dd.textContent = typeof o[k] === "object" ? JSON.stringify(o[k]) : String(o[k]);
      rows.appendChild(dt);
      rows.appendChild(dd);
    });
  }
  window.addEventListener("message", function (e) {
    var m = e.data;
    if (m && m.method === "ui/notifications/tool-result" && m.params) { show(m.params.structuredContent); }
  });
  if (window.openai && window.openai.toolOutput) { show(window.openai.toolOutput); }
})();
</script></body></html>
"#;
