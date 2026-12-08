//! Agent Client Protocol server: newline-delimited JSON-RPC between an editor and the agent.
//!
//! The reader loop never blocks on a prompt: each `session/prompt` runs on a worker thread, so
//! `session/cancel` notifications and permission replies keep flowing while the agent works.

use crate::jsonrpc::{
    INVALID_PARAMS, Incoming, METHOD_NOT_FOUND, PARSE_ERROR, RpcError, classify, notification,
    request, response_err, response_ok,
};
use crate::util::lock;
use ouro_core::{CancelToken, OsRng, Rng, random_hex};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

pub const ACP_PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpStopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    Refusal,
}

impl AcpStopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::Cancelled => "cancelled",
            Self::MaxTokens => "max_tokens",
            Self::Refusal => "refusal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl ToolStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DriverEvent {
    Text(String),
    ToolCall {
        id: String,
        title: String,
        /// ACP tool kind: `read`, `edit`, `execute`, `fetch`, `search`, `think`, `other`...
        kind: String,
        raw_input: Option<Value>,
    },
    ToolCallUpdate {
        id: String,
        status: ToolStatus,
        content: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub id: String,
    pub title: String,
    pub detail: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriverOutcome {
    pub stop: AcpStopReason,
    /// Set when the turn is suspended on an approval the client must answer.
    pub approval: Option<ApprovalRequest>,
}

impl DriverOutcome {
    pub fn done(stop: AcpStopReason) -> Self {
        Self {
            stop,
            approval: None,
        }
    }
}

pub trait AgentDriver: Send + Sync {
    /// A session was created; `mcp_servers` are the client's `session/new` MCP server entries.
    fn session_started(&self, _session_id: &str, _cwd: &str, _mcp_servers: &[Value]) {}

    fn prompt(
        &self,
        session_id: &str,
        text: &str,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome;

    /// Resumes a turn suspended on `approval` with the client's decision.
    fn answer_approval(
        &self,
        session_id: &str,
        approval: &ApprovalRequest,
        allowed: bool,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome;
}

struct Session {
    cancel: CancelToken,
}

struct Ctx<'a, W> {
    writer: Mutex<W>,
    sessions: Mutex<HashMap<String, Session>>,
    pending: Mutex<HashMap<u64, Sender<Value>>>,
    next_id: AtomicU64,
    driver: &'a dyn AgentDriver,
    rng: &'a dyn Rng,
}

pub fn serve_acp<R: Read, W: Write + Send>(
    reader: R,
    writer: W,
    driver: &dyn AgentDriver,
) -> std::io::Result<()> {
    serve_acp_with(reader, writer, driver, &OsRng)
}

pub fn serve_acp_with<R: Read, W: Write + Send>(
    reader: R,
    writer: W,
    driver: &dyn AgentDriver,
    rng: &dyn Rng,
) -> std::io::Result<()> {
    let ctx = Ctx {
        writer: Mutex::new(writer),
        sessions: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        driver,
        rng,
    };
    let mut lines = BufReader::new(reader);
    let mut failure = None;
    std::thread::scope(|scope| {
        let mut line = String::new();
        loop {
            line.clear();
            match lines.read_line(&mut line) {
                Ok(0) => break,
                Err(e) => {
                    failure = Some(e);
                    break;
                }
                Ok(_) if line.trim().is_empty() => continue,
                Ok(_) => {}
            }
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                ctx.send(&response_err(
                    Value::Null,
                    &RpcError::new(PARSE_ERROR, "parse error"),
                ));
                continue;
            };
            match classify(value) {
                Ok(Incoming::Response { id, outcome }) => {
                    let waiter = id.as_u64().and_then(|n| lock(&ctx.pending).remove(&n));
                    if let Some(tx) = waiter {
                        let _ = tx.send(match outcome {
                            Ok(r) => r,
                            Err(_) => Value::Null,
                        });
                    }
                }
                Ok(Incoming::Notification { method, params }) => {
                    if method == "session/cancel"
                        && let Some(s) = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .and_then(|id| lock(&ctx.sessions).get(id).map(|s| s.cancel.clone()))
                    {
                        s.cancel();
                    }
                }
                Ok(Incoming::Request { id, method, params }) => {
                    if method == "session/prompt" {
                        let ctx = &ctx;
                        scope.spawn(move || {
                            let reply = match ctx.prompt(&params) {
                                Ok(v) => response_ok(id, v),
                                Err(e) => response_err(id, &e),
                            };
                            ctx.send(&reply);
                        });
                    } else {
                        let reply = match ctx.handle(&method, &params) {
                            Ok(v) => response_ok(id, v),
                            Err(e) => response_err(id, &e),
                        };
                        ctx.send(&reply);
                    }
                }
                Err(_) => ctx.send(&response_err(
                    Value::Null,
                    &RpcError::new(crate::jsonrpc::INVALID_REQUEST, "invalid request"),
                )),
            }
        }
        // The client is gone: unblock any worker waiting on a permission reply or the agent.
        lock(&ctx.sessions).values().for_each(|s| s.cancel.cancel());
        lock(&ctx.pending).clear();
    });
    failure.map_or(Ok(()), Err)
}

fn is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/'))
}

/// Flattens ACP content blocks into the plain text the agent consumes.
pub fn flatten_prompt(blocks: &[Value]) -> String {
    let mut parts = Vec::new();
    for b in blocks {
        let get = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        match b.get("type").and_then(Value::as_str) {
            Some("text") => parts.extend(get(b, "text")),
            Some("resource_link") => {
                let uri = get(b, "uri").unwrap_or_default();
                parts.push(match get(b, "name") {
                    Some(n) => format!("[{n}]({uri})"),
                    None => uri,
                });
            }
            Some("resource") => {
                if let Some(r) = b.get("resource") {
                    let uri = get(r, "uri").unwrap_or_default();
                    parts.push(match get(r, "text") {
                        Some(t) => format!("{uri}:\n{t}"),
                        None => format!("[binary resource: {uri}]"),
                    });
                }
            }
            Some(kind @ ("image" | "audio")) => parts.push(format!("[{kind} omitted]")),
            _ => {}
        }
    }
    parts.join("\n\n")
}

impl<W: Write + Send> Ctx<'_, W> {
    fn send(&self, v: &Value) {
        if let Ok(mut line) = serde_json::to_string(v) {
            line.push('\n');
            let mut w = lock(&self.writer);
            let _ = w.write_all(line.as_bytes()).and_then(|()| w.flush());
        }
    }

    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                if !params.get("protocolVersion").is_some_and(Value::is_u64) {
                    return Err(RpcError::new(INVALID_PARAMS, "protocolVersion is required"));
                }
                Ok(json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "agentCapabilities": {
                        "loadSession": false,
                        "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
                        "mcpCapabilities": {"http": true, "sse": false},
                    },
                    "agentInfo": {"name": "ouroboros", "version": env!("CARGO_PKG_VERSION")},
                    "authMethods": [],
                }))
            }
            "session/new" => self.new_session(params),
            other => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("method `{other}` not found"),
            )),
        }
    }

    fn new_session(&self, params: &Value) -> Result<Value, RpcError> {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|c| is_absolute(c))
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "cwd must be an absolute path"))?;
        let mcp_servers = match params.get("mcpServers") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(RpcError::new(INVALID_PARAMS, "mcpServers must be an array")),
        };
        let id = format!("sess_{}", random_hex(self.rng, 8));
        lock(&self.sessions).insert(
            id.clone(),
            Session {
                cancel: CancelToken::new(),
            },
        );
        self.driver.session_started(&id, cwd, &mcp_servers);
        Ok(json!({"sessionId": id}))
    }

    fn update(&self, session: &str, update: Value) {
        self.send(&notification(
            "session/update",
            json!({"sessionId": session, "update": update}),
        ));
    }

    fn emit(&self, session: &str, event: DriverEvent) {
        let update = match event {
            DriverEvent::Text(text) => json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            }),
            DriverEvent::ToolCall {
                id,
                title,
                kind,
                raw_input,
            } => {
                let mut u = json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": title,
                    "kind": kind,
                    "status": ToolStatus::Pending.as_str(),
                });
                if let Some(r) = raw_input {
                    u["rawInput"] = r;
                }
                u
            }
            DriverEvent::ToolCallUpdate {
                id,
                status,
                content,
            } => {
                let mut u = json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": status.as_str(),
                });
                if let Some(c) = content {
                    u["content"] =
                        json!([{"type": "content", "content": {"type": "text", "text": c}}]);
                }
                u
            }
        };
        self.update(session, update);
    }

    fn prompt(&self, params: &Value) -> Result<Value, RpcError> {
        let session = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "sessionId is required"))?;
        let blocks = params
            .get("prompt")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RpcError::new(INVALID_PARAMS, "prompt must be an array of content blocks")
            })?;
        let cancel = {
            let mut sessions = lock(&self.sessions);
            let s = sessions.get_mut(session).ok_or_else(|| {
                RpcError::new(INVALID_PARAMS, format!("unknown session `{session}`"))
            })?;
            s.cancel = CancelToken::new();
            s.cancel.clone()
        };
        let text = flatten_prompt(blocks);
        let mut emit = |e: DriverEvent| self.emit(session, e);
        let mut outcome = self.driver.prompt(session, &text, &mut emit, &cancel);
        while let Some(approval) = outcome.approval.take() {
            let allowed = match self.ask_permission(session, &approval, &cancel) {
                Permission::Allow => true,
                Permission::Reject => false,
                Permission::Cancelled => {
                    outcome = DriverOutcome::done(AcpStopReason::Cancelled);
                    break;
                }
            };
            let mut emit = |e: DriverEvent| self.emit(session, e);
            outcome = self
                .driver
                .answer_approval(session, &approval, allowed, &mut emit, &cancel);
        }
        let stop = if cancel.is_cancelled() {
            AcpStopReason::Cancelled
        } else {
            outcome.stop
        };
        Ok(json!({"stopReason": stop.as_str()}))
    }

    fn ask_permission(
        &self,
        session: &str,
        approval: &ApprovalRequest,
        cancel: &CancelToken,
    ) -> Permission {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        lock(&self.pending).insert(id, tx);
        self.send(&request(
            id,
            "session/request_permission",
            json!({
                "sessionId": session,
                "toolCall": {
                    "toolCallId": approval.id,
                    "title": approval.title,
                    "rawInput": approval.detail,
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            }),
        ));
        let verdict = wait_reply(&rx, cancel);
        lock(&self.pending).remove(&id);
        verdict
    }
}

enum Permission {
    Allow,
    Reject,
    Cancelled,
}

fn wait_reply(rx: &Receiver<Value>, cancel: &CancelToken) -> Permission {
    loop {
        if cancel.is_cancelled() {
            return Permission::Cancelled;
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(result) => {
                let outcome = result.get("outcome");
                return match outcome
                    .and_then(|o| o.get("outcome"))
                    .and_then(Value::as_str)
                {
                    Some("selected") => {
                        match outcome
                            .and_then(|o| o.get("optionId"))
                            .and_then(Value::as_str)
                        {
                            Some("allow_once") => Permission::Allow,
                            _ => Permission::Reject,
                        }
                    }
                    _ => Permission::Cancelled,
                };
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Permission::Cancelled,
        }
    }
}
