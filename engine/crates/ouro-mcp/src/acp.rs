//! Agent Client Protocol server: newline-delimited JSON-RPC between an editor and the agent.
//!
//! The reader loop never blocks on a prompt: each `session/prompt` runs on a worker thread, so
//! `session/cancel` notifications and permission replies keep flowing while the agent works.
//!
//! `session/new` checks what the client sent (an absolute `cwd`, well-formed `mcpServers` with
//! distinct names) and hands it to [`AgentDriver::open_session`], which binds the session to that
//! folder and those servers or refuses it. A refused session is never kept.
//!
//! `session/load` takes the same `cwd` and `mcpServers` with the id of a saved chat, and hands them
//! to [`AgentDriver::load_session`]. What was said in the chat goes to the client as
//! `session/update`s before the reply.

use crate::jsonrpc::{
    INVALID_PARAMS, Incoming, METHOD_NOT_FOUND, PARSE_ERROR, RESOURCE_NOT_FOUND, RpcError,
    classify, notification, request, response_err, response_ok,
};
use crate::util::lock;
use ouro_core::cut::cut;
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
    /// What the person said, when a saved chat is replayed.
    UserText(String),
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

/// An MCP server the client declared in `session/new`, checked against the ACP schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpMcpServer {
    /// A program the agent starts, speaking MCP on its stdin and stdout.
    Stdio {
        name: String,
        command: String,
        args: Vec<String>,
        /// `(name, value)` pairs added to the program's environment.
        env: Vec<(String, String)>,
    },
    /// A server the agent reaches over streamable HTTP.
    Http {
        name: String,
        url: String,
        /// `(name, value)` pairs sent as HTTP headers.
        headers: Vec<(String, String)>,
    },
}

impl AcpMcpServer {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } => name,
        }
    }

    /// The entry as ACP spells it on the wire.
    pub fn to_json(&self) -> Value {
        let pairs = |pairs: &[(String, String)]| -> Vec<Value> {
            pairs
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect()
        };
        match self {
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => json!({"name": name, "command": command, "args": args, "env": pairs(env)}),
            Self::Http { name, url, headers } => {
                json!({"type": "http", "name": name, "url": url, "headers": pairs(headers)})
            }
        }
    }

    /// Reads one `mcpServers` entry; `at` names it in errors, as `mcpServers[0]`.
    fn parse(entry: &Value, at: &str) -> Result<Self, RpcError> {
        if !entry.is_object() {
            return Err(invalid(
                at,
                format!("{at} must be an object describing one MCP server"),
            ));
        }
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .ok_or_else(|| {
                    invalid(
                        &format!("{at}.{key}"),
                        format!("{at}.{key} must be a non-empty string"),
                    )
                })
        };
        let name = text("name")?;
        let kind = match entry.get("type") {
            None | Some(Value::Null) => "stdio",
            Some(Value::String(kind)) => kind.as_str(),
            Some(_) => {
                return Err(invalid(
                    &format!("{at}.type"),
                    format!("{at}.type must be a string"),
                ));
            }
        };
        match kind {
            "stdio" => Ok(Self::Stdio {
                name,
                command: text("command")?,
                args: strings(entry.get("args"), &format!("{at}.args"))?,
                env: pairs(entry.get("env"), &format!("{at}.env"))?,
            }),
            "http" => {
                let url = text("url")?;
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(invalid(
                        &format!("{at}.url"),
                        format!("{at}.url must start with http:// or https://"),
                    ));
                }
                Ok(Self::Http {
                    name,
                    url,
                    headers: pairs(entry.get("headers"), &format!("{at}.headers"))?,
                })
            }
            "sse" => Err(invalid(
                &format!("{at}.type"),
                format!(
                    "{at} uses the sse transport, which this agent does not connect: declare it as stdio or http"
                ),
            )),
            other => Err(invalid(
                &format!("{at}.type"),
                format!("{at}.type `{other}` is not an MCP transport: use stdio or http"),
            )),
        }
    }
}

/// A `session/new` or `session/load` request, checked: the folder the session works in, absolute and as the
/// client sent it, and the MCP servers it declared, each with its own name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    pub cwd: String,
    pub mcp_servers: Vec<AcpMcpServer>,
}

impl NewSession {
    fn parse(params: &Value) -> Result<Self, RpcError> {
        let cwd = match params.get("cwd") {
            Some(Value::String(cwd)) if is_absolute(cwd) => cwd.clone(),
            Some(Value::String(cwd)) => {
                return Err(invalid(
                    "cwd",
                    format!(
                        "cwd `{cwd}` is not an absolute path: send the full path of the folder the session works in"
                    ),
                ));
            }
            _ => {
                return Err(invalid(
                    "cwd",
                    "cwd is required: the absolute path of the folder the session works in",
                ));
            }
        };
        let entries = match params.get("mcpServers") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(entries)) => entries.as_slice(),
            Some(_) => return Err(invalid("mcpServers", "mcpServers must be an array")),
        };
        let mut mcp_servers: Vec<AcpMcpServer> = Vec::with_capacity(entries.len());
        for (i, entry) in entries.iter().enumerate() {
            let at = format!("mcpServers[{i}]");
            let server = AcpMcpServer::parse(entry, &at)?;
            if mcp_servers.iter().any(|s| s.name() == server.name()) {
                return Err(invalid(
                    &format!("{at}.name"),
                    format!(
                        "{at}.name `{}` names another server in mcpServers too: give each its own name",
                        server.name()
                    ),
                ));
            }
            mcp_servers.push(server);
        }
        Ok(Self { cwd, mcp_servers })
    }
}

/// A `session/new` or `session/load` parameter the client got wrong; `field` names it, as `mcpServers[0].url`.
fn invalid(field: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, message).with_data(json!({"field": field}))
}

/// A list of strings, such as a stdio server's `args`; missing means none.
fn strings(value: Option<&Value>, at: &str) -> Result<Vec<String>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(j, item)| {
                item.as_str().map(String::from).ok_or_else(|| {
                    invalid(&format!("{at}[{j}]"), format!("{at}[{j}] must be a string"))
                })
            })
            .collect(),
        Some(_) => Err(invalid(at, format!("{at} must be an array of strings"))),
    }
}

/// `{"name", "value"}` entries, such as `env` or `headers`; missing means none.
fn pairs(value: Option<&Value>, at: &str) -> Result<Vec<(String, String)>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(j, item)| {
                let field = |key: &str| item.get(key).and_then(Value::as_str);
                match (field("name"), field("value")) {
                    (Some(name), Some(value)) if !name.trim().is_empty() => {
                        Ok((name.to_string(), value.to_string()))
                    }
                    _ => Err(invalid(
                        &format!("{at}[{j}]"),
                        format!(
                            "{at}[{j}] must be {{\"name\": ..., \"value\": ...}} with a non-empty string name and a string value"
                        ),
                    )),
                }
            })
            .collect(),
        Some(_) => Err(invalid(
            at,
            format!("{at} must be an array of {{\"name\", \"value\"}} objects"),
        )),
    }
}

pub trait AgentDriver: Send + Sync {
    /// Told of each session the default [`Self::open_session`] accepts; `mcp_servers` are the
    /// client's MCP server entries, checked and spelled as ACP spells them.
    fn session_started(&self, _session_id: &str, _cwd: &str, _mcp_servers: &[Value]) {}

    /// Binds a new session to the folder and MCP servers the client asked for, before
    /// `session/new` answers. `Ok` may carry `_meta` for the reply. `Err` refuses the session:
    /// the client gets that error and nothing of the session is kept. By default every checked
    /// session is accepted and passed to [`Self::session_started`].
    fn open_session(
        &self,
        session_id: &str,
        session: &NewSession,
    ) -> Result<Option<Value>, RpcError> {
        let servers: Vec<Value> = session
            .mcp_servers
            .iter()
            .map(AcpMcpServer::to_json)
            .collect();
        self.session_started(session_id, &session.cwd, &servers);
        Ok(None)
    }

    /// Opens the saved chat `session_id` again, bound like a new session to the folder and MCP
    /// servers the client names now, and emits what was said in it. `Ok` and `Err` are as in
    /// [`Self::open_session`]; an id with no saved chat is [`no_saved_chat`], which is also the
    /// default.
    fn load_session(
        &self,
        session_id: &str,
        _session: &NewSession,
        _emit: &mut dyn FnMut(DriverEvent),
    ) -> Result<Option<Value>, RpcError> {
        Err(no_saved_chat(session_id))
    }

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

/// The answer for an id with no saved chat. Clients start a new chat on this code.
pub fn no_saved_chat(session_id: &str) -> RpcError {
    RpcError::new(
        RESOURCE_NOT_FOUND,
        format!("no saved chat has the id `{session_id}`: start one with session/new"),
    )
}

/// Whether `id` is one `session/new` makes, so no other name can reach a conversation.
fn is_session_id(id: &str) -> bool {
    id.strip_prefix("sess_").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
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

/// Flattens ACP content blocks into the plain text the agent consumes. A block that isn't text is
/// named in its place.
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
            kind => parts.push(format!(
                "[{} left out: only text reaches you through this editor]",
                cut(kind.unwrap_or("something of no known kind"), 40)
            )),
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
                        "loadSession": true,
                        "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
                        "mcpCapabilities": {"http": true, "sse": false},
                    },
                    "agentInfo": {"name": "ouroboros", "version": ouro_core::build::VERSION},
                    "authMethods": [],
                }))
            }
            "session/new" => self.new_session(params),
            "session/load" => self.load_session(params),
            other => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("method `{other}` not found"),
            )),
        }
    }

    fn new_session(&self, params: &Value) -> Result<Value, RpcError> {
        let session = NewSession::parse(params)?;
        let id = format!("sess_{}", random_hex(self.rng, 8));
        let meta = self.driver.open_session(&id, &session)?;
        lock(&self.sessions).insert(
            id.clone(),
            Session {
                cancel: CancelToken::new(),
            },
        );
        let mut reply = json!({"sessionId": id});
        if let Some(meta) = meta {
            reply["_meta"] = meta;
        }
        Ok(reply)
    }

    fn load_session(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("sessionId", "sessionId is required"))?;
        let session = NewSession::parse(params)?;
        if !is_session_id(id) {
            return Err(no_saved_chat(id));
        }
        let mut emit = |e: DriverEvent| self.emit(id, e);
        let meta = self.driver.load_session(id, &session, &mut emit)?;
        // A chat this server already has open keeps its token, which may be stopping a turn.
        lock(&self.sessions)
            .entry(id.to_string())
            .or_insert_with(|| Session {
                cancel: CancelToken::new(),
            });
        Ok(meta.map_or_else(|| json!({}), |meta| json!({"_meta": meta})))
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
            DriverEvent::UserText(text) => json!({
                "sessionUpdate": "user_message_chunk",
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_core::SeqRng;

    /// Opens sessions under `/ok` with `_meta` naming the folder, and refuses every other.
    struct Picky;

    impl AgentDriver for Picky {
        fn open_session(&self, _: &str, session: &NewSession) -> Result<Option<Value>, RpcError> {
            if session.cwd.starts_with("/ok") {
                Ok(Some(json!({"bound": session.cwd})))
            } else {
                Err(RpcError::new(INVALID_PARAMS, "not that folder"))
            }
        }

        fn prompt(
            &self,
            _: &str,
            _: &str,
            _: &mut dyn FnMut(DriverEvent),
            _: &CancelToken,
        ) -> DriverOutcome {
            DriverOutcome::done(AcpStopReason::EndTurn)
        }

        fn answer_approval(
            &self,
            _: &str,
            _: &ApprovalRequest,
            _: bool,
            _: &mut dyn FnMut(DriverEvent),
            _: &CancelToken,
        ) -> DriverOutcome {
            DriverOutcome::done(AcpStopReason::EndTurn)
        }
    }

    /// Serves `requests` to `driver` until they run out; returns the reply to each id.
    fn exchange(driver: &dyn AgentDriver, requests: &[Value]) -> HashMap<u64, Value> {
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut out = Vec::new();
        serve_acp_with(input.as_bytes(), &mut out, driver, &SeqRng::default()).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|reply| (reply["id"].as_u64().unwrap(), reply))
            .collect()
    }

    fn call(id: u64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[test]
    fn a_refused_session_is_never_kept_and_an_opened_one_carries_the_drivers_meta() {
        // `SeqRng` makes the first session id `sess_0001020304050607`, the second the next one.
        let replies = exchange(
            &Picky,
            &[
                call(1, "session/new", json!({"cwd": "/elsewhere"})),
                call(
                    2,
                    "session/prompt",
                    json!({"sessionId": "sess_0001020304050607", "prompt": []}),
                ),
                call(
                    3,
                    "session/new",
                    json!({"cwd": "/ok/repo", "mcpServers": []}),
                ),
            ],
        );
        assert_eq!(replies[&1]["error"]["code"], INVALID_PARAMS);
        assert_eq!(replies[&1]["error"]["message"], "not that folder");
        assert_eq!(
            replies[&2]["error"]["message"], "unknown session `sess_0001020304050607`",
            "the refused session was not kept"
        );
        assert_eq!(
            replies[&3]["result"],
            json!({"sessionId": "sess_08090a0b0c0d0e0f", "_meta": {"bound": "/ok/repo"}})
        );
    }

    #[test]
    fn mcp_servers_are_read_as_acp_declares_them() {
        let session = NewSession::parse(&json!({
            "cwd": "C:\\Users\\me\\repo",
            "mcpServers": [
                {"name": " files ", "command": "/bin/mcp", "args": ["--root", "."],
                 "env": [{"name": "LEVEL", "value": "debug"}]},
                {"type": "stdio", "name": "bare", "command": "mcp", "args": null},
                {"type": "http", "name": "web", "url": "https://h/mcp", "_meta": {"x": 1},
                 "headers": [{"name": "Authorization", "value": "Bearer t"}]},
            ],
        }))
        .unwrap();
        assert_eq!(session.cwd, "C:\\Users\\me\\repo");
        let pair = |n: &str, v: &str| vec![(n.to_string(), v.to_string())];
        assert_eq!(
            session.mcp_servers,
            [
                AcpMcpServer::Stdio {
                    name: "files".into(),
                    command: "/bin/mcp".into(),
                    args: vec!["--root".into(), ".".into()],
                    env: pair("LEVEL", "debug"),
                },
                AcpMcpServer::Stdio {
                    name: "bare".into(),
                    command: "mcp".into(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                AcpMcpServer::Http {
                    name: "web".into(),
                    url: "https://h/mcp".into(),
                    headers: pair("Authorization", "Bearer t"),
                },
            ]
        );
        let names: Vec<&str> = session.mcp_servers.iter().map(AcpMcpServer::name).collect();
        assert_eq!(names, ["files", "bare", "web"]);
        assert_eq!(
            session.mcp_servers[0].to_json(),
            json!({"name": "files", "command": "/bin/mcp", "args": ["--root", "."],
                   "env": [{"name": "LEVEL", "value": "debug"}]})
        );
        assert_eq!(
            session.mcp_servers[2].to_json(),
            json!({"type": "http", "name": "web", "url": "https://h/mcp",
                   "headers": [{"name": "Authorization", "value": "Bearer t"}]})
        );
        let none = NewSession::parse(&json!({"cwd": "/w", "mcpServers": null})).unwrap();
        assert!(none.mcp_servers.is_empty());
    }

    #[test]
    fn session_new_names_the_field_the_client_got_wrong() {
        let server = |entry: Value| json!({"cwd": "/w", "mcpServers": [entry]});
        let cases = [
            (json!({}), "cwd", "cwd is required"),
            (json!({"cwd": 7}), "cwd", "cwd is required"),
            (
                json!({"cwd": "repo"}),
                "cwd",
                "`repo` is not an absolute path",
            ),
            (
                json!({"cwd": "/w", "mcpServers": {}}),
                "mcpServers",
                "must be an array",
            ),
            (server(json!(3)), "mcpServers[0]", "must be an object"),
            (
                server(json!({"command": "x"})),
                "mcpServers[0].name",
                "non-empty string",
            ),
            (
                server(json!({"name": " ", "command": "x"})),
                "mcpServers[0].name",
                "non-empty string",
            ),
            (
                server(json!({"name": "a"})),
                "mcpServers[0].command",
                "non-empty string",
            ),
            (
                server(json!({"name": "a", "type": 1})),
                "mcpServers[0].type",
                "must be a string",
            ),
            (
                server(json!({"name": "a", "type": "sse", "url": "http://h"})),
                "mcpServers[0].type",
                "sse transport",
            ),
            (
                server(json!({"name": "a", "type": "ws", "url": "ws://h"})),
                "mcpServers[0].type",
                "`ws` is not an MCP transport",
            ),
            (
                server(json!({"name": "a", "type": "http", "url": "ftp://h"})),
                "mcpServers[0].url",
                "http:// or https://",
            ),
            (
                server(json!({"name": "a", "command": "x", "args": "-v"})),
                "mcpServers[0].args",
                "array of strings",
            ),
            (
                server(json!({"name": "a", "command": "x", "args": ["-v", 2]})),
                "mcpServers[0].args[1]",
                "must be a string",
            ),
            (
                server(json!({"name": "a", "command": "x", "env": {"K": "v"}})),
                "mcpServers[0].env",
                "array of",
            ),
            (
                server(json!({"name": "a", "command": "x", "env": [{"name": "", "value": "v"}]})),
                "mcpServers[0].env[0]",
                "non-empty string name",
            ),
            (
                server(
                    json!({"name": "a", "type": "http", "url": "http://h", "headers": [{"name": "K"}]}),
                ),
                "mcpServers[0].headers[0]",
                "string value",
            ),
            (
                json!({"cwd": "/w", "mcpServers": [
                    {"name": "a", "command": "x"},
                    {"name": "a", "type": "http", "url": "http://h"},
                ]}),
                "mcpServers[1].name",
                "give each its own name",
            ),
        ];
        for (params, field, says) in cases {
            let err = NewSession::parse(&params).unwrap_err();
            assert_eq!(err.code, INVALID_PARAMS, "{params}");
            assert_eq!(err.data, Some(json!({"field": field})), "{params}");
            assert!(err.message.contains(says), "{params}: {}", err.message);
        }
    }
}
