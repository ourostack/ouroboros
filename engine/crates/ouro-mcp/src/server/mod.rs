//! MCP server: a transport-agnostic [`McpServer`] over a [`ServerBackend`].

mod conn;
mod http;
mod ouro;
mod types;

pub use conn::{serve_in_memory, serve_stdio};
pub use http::HttpServer;
pub use ouro::{OuroBackend, TurnDriver, TurnResult};
pub use types::*;

use crate::jsonrpc::{
    INVALID_PARAMS, INVALID_REQUEST, Incoming, METHOD_NOT_FOUND, RESOURCE_NOT_FOUND, RpcError,
    classify, notification, response_err, response_ok,
};
use crate::util::lock;
use crate::{PROTOCOL_VERSION, SUPPORTED_VERSIONS};
use ouro_core::CancelToken;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

pub trait ServerBackend: Send + Sync {
    /// `(name, version)` reported in `serverInfo`.
    fn server_info(&self) -> (String, String);
    fn instructions(&self) -> Option<String> {
        None
    }
    fn tools(&self) -> Vec<ToolSpec>;
    fn call_tool(&self, name: &str, arguments: Value, ctx: &CallContext) -> ToolCallResult;
    fn resources(&self) -> Vec<ResourceInfo> {
        Vec::new()
    }
    fn read_resource(&self, _uri: &str) -> Option<Vec<ResourceContent>> {
        None
    }
    fn resource_templates(&self) -> Vec<ResourceTemplateInfo> {
        Vec::new()
    }
    fn prompts(&self) -> Vec<PromptInfo> {
        Vec::new()
    }
    fn get_prompt(&self, _name: &str, _arguments: &Value) -> Option<PromptOutput> {
        None
    }
    /// App views, served as `ui://` resources alongside `resources()`.
    fn views(&self) -> Vec<AppView> {
        Vec::new()
    }
    /// Called once when the server is built; each item announces a changed list.
    fn take_changes(&self) -> Option<Receiver<ChangeKind>> {
        None
    }
}

/// Per-client state: negotiated version, readiness and in-flight requests.
#[derive(Default)]
pub struct Connection {
    initialized: AtomicBool,
    ready: AtomicBool,
    version: Mutex<String>,
    inflight: Mutex<HashMap<String, CancelToken>>,
}

impl Connection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    pub fn protocol_version(&self) -> String {
        lock(&self.version).clone()
    }

    pub(crate) fn begin(&self, id: &Value) -> CancelToken {
        lock(&self.inflight)
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    fn end(&self, id: &Value) {
        lock(&self.inflight).remove(&id.to_string());
    }

    fn cancel(&self, id: &Value) {
        if let Some(t) = lock(&self.inflight).get(&id.to_string()) {
            t.cancel();
        }
    }

    pub fn cancel_all(&self) {
        lock(&self.inflight).values().for_each(CancelToken::cancel);
    }
}

pub struct McpServer {
    backend: Arc<dyn ServerBackend>,
    sinks: Mutex<Vec<(u64, Sender<Value>)>>,
    next_sink: AtomicU64,
}

impl McpServer {
    pub fn new(backend: Arc<dyn ServerBackend>) -> Arc<Self> {
        let changes = backend.take_changes();
        let server = Arc::new(Self {
            backend,
            sinks: Mutex::new(Vec::new()),
            next_sink: AtomicU64::new(1),
        });
        if let Some(rx) = changes {
            let weak = Arc::downgrade(&server);
            std::thread::spawn(move || {
                while let Ok(kind) = rx.recv() {
                    match weak.upgrade() {
                        Some(s) => s.notify_changed(kind),
                        None => return,
                    }
                }
            });
        }
        server
    }

    /// Announces `notifications/<kind>/list_changed` to every attached connection.
    pub fn notify_changed(&self, kind: ChangeKind) {
        let msg = notification(kind.method(), Value::Null);
        lock(&self.sinks).retain(|(_, tx)| tx.send(msg.clone()).is_ok());
    }

    pub(crate) fn add_sink(&self, tx: Sender<Value>) -> u64 {
        let id = self.next_sink.fetch_add(1, Ordering::SeqCst);
        lock(&self.sinks).push((id, tx));
        id
    }

    pub(crate) fn remove_sink(&self, id: u64) {
        lock(&self.sinks).retain(|(i, _)| *i != id);
    }

    /// Handles one inbound message; `Some` is the response to send back.
    pub fn handle(&self, conn: &Connection, message: Value) -> Option<Value> {
        match classify(message) {
            Err(_) => Some(response_err(
                Value::Null,
                &RpcError::new(INVALID_REQUEST, "invalid JSON-RPC message"),
            )),
            Ok(Incoming::Notification { method, params }) => {
                self.on_notification(conn, &method, &params);
                None
            }
            Ok(Incoming::Response { .. }) => None,
            Ok(Incoming::Request { id, method, params }) => {
                let token = conn.begin(&id);
                let outcome = self.dispatch(conn, &method, &params, &token);
                conn.end(&id);
                if token.is_cancelled() {
                    return None;
                }
                Some(match outcome {
                    Ok(v) => response_ok(id, v),
                    Err(e) => response_err(id, &e),
                })
            }
        }
    }

    fn on_notification(&self, conn: &Connection, method: &str, params: &Value) {
        match method {
            "notifications/initialized" => conn.ready.store(true, Ordering::SeqCst),
            "notifications/cancelled" => {
                if let Some(id) = params.get("requestId") {
                    conn.cancel(id);
                }
            }
            _ => {}
        }
    }

    fn dispatch(
        &self,
        conn: &Connection,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, RpcError> {
        if method == "initialize" {
            // DEMO ONLY (never merge): hold initialize until another request has been dispatched.
            let start = std::time::Instant::now();
            while DEMO_OTHER.load(Ordering::SeqCst) == 0
                && start.elapsed() < std::time::Duration::from_secs(2)
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            return Ok(self.initialize(conn, params));
        }
        if method != "ping" {
            DEMO_OTHER.fetch_add(1, Ordering::SeqCst);
        }
        if method == "ping" {
            return Ok(json!({}));
        }
        if !conn.initialized.load(Ordering::SeqCst) {
            return Err(RpcError::new(INVALID_REQUEST, "server not initialized"));
        }
        match method {
            "tools/list" => Ok(json!({
                "tools": self.backend.tools().iter().map(ToolSpec::to_json).collect::<Vec<_>>()
            })),
            "tools/call" => self.call_tool(params, cancel),
            "resources/list" => {
                let mut items: Vec<Value> = self
                    .backend
                    .resources()
                    .iter()
                    .map(ResourceInfo::to_json)
                    .collect();
                items.extend(self.backend.views().iter().map(|v| v.info().to_json()));
                Ok(json!({"resources": items}))
            }
            "resources/templates/list" => Ok(json!({
                "resourceTemplates": self.backend.resource_templates().iter()
                    .map(ResourceTemplateInfo::to_json).collect::<Vec<_>>()
            })),
            "resources/read" => self.read_resource(params),
            "prompts/list" => Ok(json!({
                "prompts": self.backend.prompts().iter().map(PromptInfo::to_json).collect::<Vec<_>>()
            })),
            "prompts/get" => self.get_prompt(params),
            other => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("method `{other}` is not supported"),
            )),
        }
    }

    fn initialize(&self, conn: &Connection, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        // An older revision we know is honoured; anything else gets our newest.
        let version = requested
            .filter(|v| SUPPORTED_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSION);
        *lock(&conn.version) = version.to_string();
        conn.initialized.store(true, Ordering::SeqCst);
        let mut capabilities = json!({"tools": {"listChanged": true}});
        if !self.backend.resources().is_empty()
            || !self.backend.views().is_empty()
            || !self.backend.resource_templates().is_empty()
        {
            capabilities["resources"] = json!({"listChanged": true});
        }
        if !self.backend.prompts().is_empty() {
            capabilities["prompts"] = json!({"listChanged": true});
        }
        let (name, server_version) = self.backend.server_info();
        let mut result = json!({
            "protocolVersion": version,
            "capabilities": capabilities,
            "serverInfo": {"name": name, "version": server_version},
        });
        if let Some(i) = self.backend.instructions() {
            result["instructions"] = json!(i);
        }
        result
    }

    fn call_tool(&self, params: &Value, cancel: &CancelToken) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "tools/call needs a `name`"))?;
        if !self.backend.tools().iter().any(|t| t.name == name) {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("unknown tool `{name}`"),
            ));
        }
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(a @ Value::Object(_)) => a.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "`arguments` must be an object",
                ));
            }
        };
        let ctx = CallContext {
            cancel: cancel.clone(),
        };
        Ok(self.backend.call_tool(name, args, &ctx).to_json())
    }

    fn read_resource(&self, params: &Value) -> Result<Value, RpcError> {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "resources/read needs a `uri`"))?;
        if let Some(view) = self.backend.views().iter().find(|v| v.uri == uri) {
            return Ok(json!({"contents": [view.content_json()]}));
        }
        match self.backend.read_resource(uri) {
            Some(contents) => Ok(json!({
                "contents": contents.iter().map(ResourceContent::to_json).collect::<Vec<_>>()
            })),
            None => Err(RpcError::new(RESOURCE_NOT_FOUND, "resource not found")
                .with_data(json!({"uri": uri}))),
        }
    }

    fn get_prompt(&self, params: &Value) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "prompts/get needs a `name`"))?;
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let prompt = self
            .backend
            .get_prompt(name, &args)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("unknown prompt `{name}`")))?;
        let mut v = json!({"messages": prompt.messages});
        if let Some(d) = prompt.description {
            v["description"] = json!(d);
        }
        Ok(v)
    }
}

static DEMO_OTHER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
