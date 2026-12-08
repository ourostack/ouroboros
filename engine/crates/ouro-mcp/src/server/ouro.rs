//! `OuroBackend`: exposes an Ouroboros agent through MCP via a [`TurnDriver`], including
//! Ouro Composed UI JSON trees (`structuredContent.ouro`) and MCP App Views (`ui://ouro/*`).

use super::{AppView, ServerBackend, ToolCallResult, ToolSpec};
use crate::error::Result;
use serde_json::{Value, json};

pub const STATUS_VIEW_URI: &str = "ui://ouro/status";
pub const APPROVALS_VIEW_URI: &str = "ui://ouro/approvals";
pub const OBLIGATIONS_VIEW_URI: &str = "ui://ouro/obligations";
pub const SENSES_VIEW_URI: &str = "ui://ouro/senses";
const COMPOSED_VERSION: &str = "1";
const CATALOG_ID: &str = "ouroboros.companion/1";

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

    /// Optional pending approvals payload for `ouro_approvals` and `ui://ouro/approvals`.
    fn approvals(&self) -> Value {
        json!({"approvals": []})
    }

    /// Optional obligations payload for `ouro_obligations` and `ui://ouro/obligations`.
    fn obligations(&self) -> Value {
        json!({"outward": [], "inner": [], "total": 0})
    }

    /// Optional senses payload for `ouro_senses` and `ui://ouro/senses`.
    fn senses(&self) -> Value {
        json!({"paused": false, "senses": []})
    }

    /// Optional pre-built Ouro Composed UI payload (`{version, catalogId, tree, data?}`) for a view.
    fn composed_ui(&self, _view: &str) -> Option<Value> {
        None
    }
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

fn fallback_composed(title: &str, data: &Value) -> Value {
    let mut items = Vec::new();
    if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            let detail = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            items.push(json!({"term": k, "detail": detail}));
        }
    }
    json!({
        "version": COMPOSED_VERSION,
        "catalogId": CATALOG_ID,
        "tree": {
            "id": "root",
            "component": "Card",
            "props": {},
            "children": [
                {
                    "id": "heading",
                    "component": "Heading",
                    "props": {"text": title, "level": 1},
                    "children": []
                },
                {
                    "id": "facts",
                    "component": "DescriptionList",
                    "props": {"items": items},
                    "children": []
                }
            ]
        },
        "data": data,
    })
}

fn json_result_with_view(v: Value, ouro_tree: Option<Value>, title: &str) -> ToolCallResult {
    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
    let mut sc = structured(v.clone());
    if let Some(obj) = sc.as_object_mut() {
        obj.insert(
            "ouro".into(),
            ouro_tree.unwrap_or_else(|| fallback_composed(title, &v)),
        );
    }
    ToolCallResult::text(text).with_structured(sc)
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
             state, ouro_search searches its memory, ouro_delegate hands it a task, and \
             ouro_approvals / ouro_obligations / ouro_senses inspect live state with Composed UI."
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
            .with_annotations(read_only.clone()),
            ToolSpec::new(
                "ouro_delegate",
                "Hand the agent a task to work on via an isolated sub-agent.",
                json!({
                    "type": "object",
                    "properties": {"task": {"type": "string"}},
                    "required": ["task"]
                }),
            )
            .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true})),
            ToolSpec::new(
                "ouro_approvals",
                "List pending digest-bound approvals waiting for human confirmation.",
                json!({"type": "object", "properties": {}}),
            )
            .with_annotations(read_only.clone())
            .with_view(APPROVALS_VIEW_URI),
            ToolSpec::new(
                "ouro_obligations",
                "List open outward and inner obligations from the agent's arc store.",
                json!({"type": "object", "properties": {}}),
            )
            .with_annotations(read_only.clone())
            .with_view(OBLIGATIONS_VIEW_URI),
            ToolSpec::new(
                "ouro_senses",
                "Show configured senses, their live connection/health status, and pause state.",
                json!({"type": "object", "properties": {}}),
            )
            .with_annotations(read_only)
            .with_view(SENSES_VIEW_URI),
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
            "ouro_status" => json_result_with_view(
                self.driver.status(),
                self.driver.composed_ui("status"),
                "Ouroboros status",
            ),
            "ouro_search" => match required_str(&args, "query") {
                Ok(q) => json_result(self.driver.search(q)),
                Err(e) => e,
            },
            "ouro_delegate" => match required_str(&args, "task") {
                Ok(t) => json_result(self.driver.delegate(t)),
                Err(e) => e,
            },
            "ouro_approvals" => json_result_with_view(
                self.driver.approvals(),
                self.driver.composed_ui("approvals"),
                "Pending approvals",
            ),
            "ouro_obligations" => json_result_with_view(
                self.driver.obligations(),
                self.driver.composed_ui("obligations"),
                "Obligations",
            ),
            "ouro_senses" => json_result_with_view(
                self.driver.senses(),
                self.driver.composed_ui("senses"),
                "Senses",
            ),
            other => ToolCallResult::error(format!("unknown tool `{other}`")),
        }
    }

    fn views(&self) -> Vec<AppView> {
        let csp = Some(json!({"connectDomains": [], "resourceDomains": []}));
        let make = |uri: &str, name: &str| {
            let mut v = AppView::new(uri, name, COMPOSED_VIEW_HTML);
            v.csp = csp.clone();
            v
        };
        vec![
            make(STATUS_VIEW_URI, "Ouroboros status"),
            make(APPROVALS_VIEW_URI, "Ouroboros approvals"),
            make(OBLIGATIONS_VIEW_URI, "Ouroboros obligations"),
            make(SENSES_VIEW_URI, "Ouroboros senses"),
        ]
    }
}

const COMPOSED_VIEW_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Ouroboros</title>
<style>
body{margin:0;font:14px system-ui,sans-serif;color:#1d1d1f;background:transparent}
.card{border:1px solid #d2d2d7;border-radius:12px;padding:16px;max-width:520px}
h1,h2,h3{margin:0 0 8px}h1{font-size:16px}h2{font-size:14px}
.badge{display:inline-block;padding:2px 8px;border-radius:999px;font-size:12px;border:1px solid #d2d2d7;margin-right:6px}
dl{margin:8px 0 0;display:grid;grid-template-columns:auto 1fr;gap:4px 12px}
dt{color:#6e6e73}dd{margin:0;word-break:break-word}
@media(prefers-color-scheme:dark){body{color:#f5f5f7}.card,.badge{border-color:#424245}dt{color:#a1a1a6}}
</style></head>
<body><div id="root" class="card"><h1>Ouroboros</h1><p>Waiting for structuredContent.ouro...</p></div>
<script>
(function () {
  var root = document.getElementById("root");
  function renderNode(n) {
    if (!n || typeof n !== "object") { return document.createTextNode(""); }
    var p = n.props || {};
    var el;
    if (n.component === "Card") { el = document.createElement("div"); el.className = "card"; }
    else if (n.component === "Heading") { el = document.createElement("h" + (p.level || 2)); el.textContent = p.text || ""; }
    else if (n.component === "Text") { el = document.createElement("p"); el.textContent = p.text || ""; }
    else if (n.component === "Badge") { el = document.createElement("span"); el.className = "badge"; el.textContent = p.text || ""; }
    else if (n.component === "DescriptionList") {
      el = document.createElement("dl");
      (p.items || []).forEach(function (it) {
        var dt = document.createElement("dt"); dt.textContent = it.term || "";
        var dd = document.createElement("dd"); dd.textContent = it.detail || "";
        el.appendChild(dt); el.appendChild(dd);
      });
    } else if (n.component === "List") {
      el = document.createElement(p.ordered ? "ol" : "ul");
      (p.items || []).forEach(function (it) { var li = document.createElement("li"); li.textContent = String(it); el.appendChild(li); });
    } else if (n.component === "Alert") {
      el = document.createElement("div"); el.textContent = (p.title || "") + (p.text ? ": " + p.text : "");
    } else {
      el = document.createElement("div");
    }
    (n.children || []).forEach(function (c) { el.appendChild(renderNode(c)); });
    return el;
  }
  function show(o) {
    if (!o || typeof o !== "object") { return; }
    root.textContent = "";
    if (o.ouro && o.ouro.tree) { root.appendChild(renderNode(o.ouro.tree)); return; }
    var dl = document.createElement("dl");
    Object.keys(o).forEach(function (k) {
      var dt = document.createElement("dt"); dt.textContent = k;
      var dd = document.createElement("dd"); dd.textContent = typeof o[k] === "object" ? JSON.stringify(o[k]) : String(o[k]);
      dl.appendChild(dt); dl.appendChild(dd);
    });
    root.appendChild(dl);
  }
  window.addEventListener("message", function (e) {
    var m = e.data;
    if (m && m.method === "ui/notifications/tool-result" && m.params) { show(m.params.structuredContent); }
  });
  if (window.openai && window.openai.toolOutput) { show(window.openai.toolOutput); }
})();
</script></body></html>
"#;
