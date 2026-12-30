//! MCP client: handshake, a single dispatcher thread, typed primitives, cached lists.

mod config;
mod connect;
mod executor;
mod handler;
mod http;
mod sse;
mod stdio;
mod transport;
mod types;

pub use config::*;
pub use connect::*;
pub use executor::McpToolExecutor;
pub use handler::{ClientHandler, DefaultHandler};
pub use http::{HttpTransport, HttpTransportOptions};
pub use sse::{SseEvent, SseParser, read_events};
pub use stdio::{RestartBudget, StdioTransport};
pub use transport::{ChannelPeer, ChannelTransport, Transport};
pub use types::*;

use crate::error::{McpError, Result};
use crate::jsonrpc::{
    Incoming, METHOD_NOT_FOUND, RpcError, classify, notification, request, response_err,
    response_ok,
};
use crate::util::lock;
use crate::{PROTOCOL_VERSION, SUPPORTED_VERSIONS};
use ouro_core::{Alive, CancelToken, exec::MAX_SHELL_TIMEOUT_MS};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_PAGES: usize = 1000;

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub client_name: String,
    pub client_version: String,
    /// How long a request other than a tool call may take.
    pub request_timeout: Duration,
    /// How long a tool call may go without a sign of progress: a progress notification, or a
    /// question to the agent's model or its person, which stops the clock until it is answered.
    /// As long as a silent shell command may run, unless set.
    pub call_timeout: Duration,
    /// How long a server may be silent and still count as working on a tool call nobody waits for
    /// any more. One that stops when asked never answers, so there is no other sign.
    pub given_up_counts: Duration,
    pub roots: Vec<Root>,
    /// Whether to start a new session when the server ends one, and send the request again. The new
    /// session may list other tools. Off, the client is [`Client::gone`] once its session ends, so
    /// no request reaches a server whose tools its caller hasn't seen.
    pub renew_sessions: bool,
}

/// What [`Client::gone`] says when the server ended the session.
pub const SESSION_ENDED: &str = "the server ended the session";

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            client_name: "ouroboros".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            request_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_millis(MAX_SHELL_TIMEOUT_MS),
            // 10 min: Copilot for #6366 2027-01-01, the longest Friends waits for one answer from
            // a model (`samplingTimeoutMs` in its server); derived, and a guess for other servers.
            given_up_counts: Duration::from_secs(600),
            roots: Vec::new(),
            renew_sessions: true,
        }
    }
}

struct Cache<T> {
    items: Vec<T>,
    loaded: bool,
    stale: bool,
    generation: u64,
    /// The [`Transport::unheard`] that `generation` counts in.
    unheard: u64,
    /// How many reads of the list are under way.
    reading: usize,
    /// Read again after an announcement, and not used since.
    unused: bool,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            loaded: false,
            stale: false,
            generation: 0,
            unheard: 0,
            reading: 0,
            unused: false,
        }
    }
}

#[derive(Default)]
struct ServerState {
    capabilities: Value,
    info: Value,
    instructions: Option<String>,
    protocol_version: String,
}

struct Pending {
    answer: Sender<Result<Value>>,
    /// The turn that waits for it, which gets on when the request does.
    turn: Option<CancelToken>,
    /// When it was sent, or last got on.
    heard: Instant,
}

impl Pending {
    fn gets_on(&mut self) {
        self.heard = Instant::now();
        self.turn.iter().for_each(CancelToken::beat);
    }
}

/// The server's questions we are working out answers to, and since when there has been one.
/// Meanwhile the clocks of the calls to it stand still. MCP doesn't say which call a question is
/// for, so they are paused, not reset: another call's questions can't keep a hung one going.
#[derive(Default)]
struct Asked {
    open: usize,
    since: Option<Instant>,
}

struct Answering(Arc<Inner>);

impl Answering {
    fn new(inner: &Arc<Inner>) -> Self {
        let mut asked = lock(&inner.asked);
        asked.open += 1;
        asked.since.get_or_insert_with(Instant::now);
        Self(Arc::clone(inner))
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        let mut asked = lock(&self.0.asked);
        asked.open -= 1;
        let paused = if asked.open == 0 {
            asked.since.take()
        } else {
            None
        };
        // A question is a sign that the server still works on what we gave up on.
        for silent_since in lock(&self.0.given_up).values_mut() {
            *silent_since = Instant::now();
        }
        for call in lock(&self.0.pending).values_mut() {
            if let Some(since) = paused {
                call.heard += since.max(call.heard).elapsed();
            }
            call.turn.iter().for_each(CancelToken::beat);
        }
    }
}

struct Inner {
    transport: Box<dyn Transport>,
    handler: Arc<dyn ClientHandler>,
    options: ClientOptions,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Pending>>,
    /// The tool calls we stopped waiting for that the server hasn't answered, and since when
    /// it has been silent.
    given_up: Mutex<HashMap<u64, Instant>>,
    asked: Mutex<Asked>,
    server: Mutex<ServerState>,
    roots: Mutex<Vec<Root>>,
    subscribers: Mutex<Vec<Sender<ClientEvent>>>,
    tools: Mutex<Cache<Tool>>,
    resources: Mutex<Cache<Resource>>,
    prompts: Mutex<Cache<Prompt>>,
    stop: AtomicBool,
    closed: AtomicBool,
    reinit: Mutex<()>,
}

pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    /// Starts the dispatcher and performs the `initialize` handshake.
    pub fn connect(
        transport: Box<dyn Transport>,
        handler: Arc<dyn ClientHandler>,
        options: ClientOptions,
    ) -> Result<Client> {
        let inbound = transport
            .take_inbound()
            .ok_or_else(|| McpError::Transport("transport inbound stream already taken".into()))?;
        let inner = Arc::new(Inner {
            transport,
            handler,
            roots: Mutex::new(options.roots.clone()),
            options,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            given_up: Mutex::default(),
            asked: Mutex::default(),
            server: Mutex::new(ServerState::default()),
            subscribers: Mutex::new(Vec::new()),
            tools: Mutex::new(Cache::default()),
            resources: Mutex::new(Cache::default()),
            prompts: Mutex::new(Cache::default()),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            reinit: Mutex::new(()),
        });
        let dispatcher = Arc::clone(&inner);
        std::thread::spawn(move || dispatcher.run(inbound));
        let client = Client { inner };
        client.inner.handshake()?;
        Ok(client)
    }

    pub fn server_capabilities(&self) -> Value {
        lock(&self.inner.server).capabilities.clone()
    }

    pub fn server_info(&self) -> Value {
        lock(&self.inner.server).info.clone()
    }

    pub fn instructions(&self) -> Option<String> {
        lock(&self.inner.server).instructions.clone()
    }

    pub fn protocol_version(&self) -> String {
        lock(&self.inner.server).protocol_version.clone()
    }

    /// Why the server can no longer be reached, or `None` while it may still be: a stdio
    /// server's process exited (asking reaps it), the connection closed, or the server ended a
    /// session that isn't to be renewed.
    pub fn gone(&self) -> Option<String> {
        let ended = !self.inner.options.renew_sessions && self.inner.transport.session_ended();
        if ended {
            return Some(SESSION_ENDED.into());
        }
        self.inner.transport.gone().or_else(|| {
            self.inner
                .closed
                .load(Ordering::SeqCst)
                .then(|| "the connection closed".to_string())
        })
    }

    pub fn events(&self) -> Receiver<ClientEvent> {
        let (tx, rx) = channel();
        lock(&self.inner.subscribers).push(tx);
        rx
    }

    /// A raw request with automatic session recovery.
    pub fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.inner.request(method, params, None, None)
    }

    pub fn request_cancellable(
        &self,
        method: &str,
        params: Value,
        cancel: &CancelToken,
    ) -> Result<Value> {
        self.inner.request(method, params, Some(cancel), None)
    }

    /// Whether the server may still be working on a tool call that was cancelled or timed out: many
    /// carry on, and answer all the same.
    pub fn works_on_given_up(&self) -> bool {
        let asks = lock(&self.inner.asked).open > 0;
        let counts = self.inner.options.given_up_counts;
        let mut given_up = lock(&self.inner.given_up);
        given_up.retain(|_, silent_since| asks || silent_since.elapsed() < counts);
        !given_up.is_empty()
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.inner.transport.send(&notification(method, params))
    }

    pub fn ping(&self) -> Result<()> {
        self.request("ping", Value::Null).map(|_| ())
    }

    pub fn list_tools(&self) -> Result<Vec<Tool>> {
        self.inner.list("tools/list", "tools", None, None)
    }

    /// Asks the server for its tool list, whatever is cached, for at most `limit`, or until `cancel`.
    pub fn read_tools(&self, cancel: &CancelToken, limit: Duration) -> Result<Vec<Tool>> {
        self.inner.heard_tools();
        lock(&self.inner.tools).unused = false;
        self.inner.fetch_list(
            &self.inner.tools,
            "tools/list",
            "tools",
            Some(cancel),
            Some(limit),
        )
    }

    /// The cached tool list with its [`Self::tools_generation`], without asking the server; `None`
    /// when the list may have changed since it was read.
    pub fn known_tools(&self) -> Option<(Vec<Tool>, u64)> {
        self.inner.heard_tools();
        let c = lock(&self.inner.tools);
        (c.loaded && !c.stale).then(|| (c.items.clone(), c.generation))
    }

    /// Whether the server may be announcing a change that isn't heard, because its message stream
    /// is down: only a list read now is current then.
    pub fn deaf(&self) -> bool {
        self.inner.transport.deaf()
    }

    /// Cached tool list; refetched first when a `list_changed` notification marked it stale.
    pub fn tools(&self) -> Result<Vec<Tool>> {
        self.inner.heard_tools();
        self.inner
            .cached_list(&self.inner.tools, "tools/list", "tools")
    }

    pub fn tools_stale(&self) -> bool {
        self.inner.heard_tools();
        let c = lock(&self.inner.tools);
        c.stale || !c.loaded
    }

    /// Counts the server's tool list: it goes up when the server announces a change, may have done so
    /// unheard, or starts a new session. A list fetched after reading this is current for as long as
    /// this stays the same and the client isn't [`Self::deaf`].
    pub fn tools_generation(&self) -> u64 {
        self.inner.heard_tools()
    }

    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolResult> {
        self.call_tool_keyed(name, arguments, None, None, None)
    }

    pub fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancelToken,
    ) -> Result<ToolResult> {
        self.call_tool_keyed(name, arguments, None, Some(cancel), None)
    }

    /// [`Self::call_tool`] with a key that is the same when the same action is asked for again,
    /// so a server that keeps track can do it once. `cancel` is the turn's: the call stops with
    /// it, and what the server says of its progress counts as the turn's. `limit` ends it that
    /// long after it starts, progress or not, in place of [`ClientOptions::call_timeout`].
    pub fn call_tool_keyed(
        &self,
        name: &str,
        arguments: Value,
        key: Option<&str>,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<ToolResult> {
        let meta = key.map(|key| ("bot.ouroboros/idempotency-key".into(), json!(key)));
        self.call_tool_with(name, arguments, meta.into_iter().collect(), cancel, limit)
    }

    /// [`Self::call_tool_keyed`] with all that goes in the call's `_meta`.
    pub fn call_tool_with(
        &self,
        name: &str,
        arguments: Value,
        meta: Map<String, Value>,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<ToolResult> {
        let mut params = json!({"name": name, "arguments": arguments});
        if !meta.is_empty() {
            params["_meta"] = Value::Object(meta);
        }
        decode(self.inner.request("tools/call", params, cancel, limit)?)
    }

    pub fn list_resources(&self) -> Result<Vec<Resource>> {
        self.inner.list("resources/list", "resources", None, None)
    }

    pub fn resources(&self) -> Result<Vec<Resource>> {
        self.inner
            .cached_list(&self.inner.resources, "resources/list", "resources")
    }

    pub fn list_resource_templates(&self) -> Result<Vec<ResourceTemplate>> {
        self.inner
            .list("resources/templates/list", "resourceTemplates", None, None)
    }

    pub fn read_resource(&self, uri: &str) -> Result<Vec<ResourceContents>> {
        let v = self.request("resources/read", json!({"uri": uri}))?;
        decode_field(&v, "contents")
    }

    pub fn subscribe_resource(&self, uri: &str) -> Result<()> {
        self.request("resources/subscribe", json!({"uri": uri}))
            .map(|_| ())
    }

    pub fn unsubscribe_resource(&self, uri: &str) -> Result<()> {
        self.request("resources/unsubscribe", json!({"uri": uri}))
            .map(|_| ())
    }

    pub fn list_prompts(&self) -> Result<Vec<Prompt>> {
        self.inner.list("prompts/list", "prompts", None, None)
    }

    pub fn prompts(&self) -> Result<Vec<Prompt>> {
        self.inner
            .cached_list(&self.inner.prompts, "prompts/list", "prompts")
    }

    pub fn get_prompt(&self, name: &str, arguments: Value) -> Result<PromptResult> {
        decode(self.request("prompts/get", json!({"name": name, "arguments": arguments}))?)
    }

    /// `completion/complete`, for servers that advertise the `completions` capability.
    pub fn complete(&self, params: Value) -> Result<Value> {
        self.request("completion/complete", params)
    }

    /// Replaces the roots served to the server and announces the change.
    pub fn set_roots(&self, roots: Vec<Root>) -> Result<()> {
        *lock(&self.inner.roots) = roots;
        self.notify("notifications/roots/list_changed", Value::Null)
    }

    pub fn close(&self) {
        self.inner.shutdown();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

fn decode<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| McpError::Protocol(format!("malformed result: {e}")))
}

fn decode_field<T: DeserializeOwned>(v: &Value, key: &str) -> Result<Vec<T>> {
    match v.get(key) {
        Some(items) => decode(items.clone()),
        None => Err(McpError::Protocol(format!("result is missing `{key}`"))),
    }
}

#[derive(Clone, Copy)]
enum ListKind {
    Tools,
    Resources,
    Prompts,
}

impl Inner {
    fn run(self: Arc<Self>, inbound: Receiver<Value>) {
        // A server's output can stay open after it exits: its own children hold it, and on macOS
        // so can any process started at the same moment. So its exit ends the waiting calls too,
        // once what it had already written has had time to arrive.
        let mut quiet_since_exit = 0;
        while !self.stop.load(Ordering::SeqCst) && quiet_since_exit < 5 {
            match inbound.recv_timeout(Duration::from_millis(50)) {
                Ok(v) => {
                    quiet_since_exit = 0;
                    self.route(v);
                }
                Err(RecvTimeoutError::Timeout) if self.transport.gone().is_some() => {
                    quiet_since_exit += 1;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.pending).clear();
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.closed.store(true, Ordering::SeqCst);
        self.transport.close();
        lock(&self.pending).clear();
    }

    fn route(self: &Arc<Self>, value: Value) {
        match classify(value) {
            Ok(Incoming::Response { id, outcome }) => {
                let waiter = id.as_u64().and_then(|n| {
                    let waiter = lock(&self.pending).remove(&n);
                    lock(&self.given_up).remove(&n);
                    waiter
                });
                if let Some(waiter) = waiter {
                    let _ = waiter.answer.send(outcome.map_err(McpError::Rpc));
                }
            }
            Ok(Incoming::Request { id, method, params }) => {
                let me = Arc::clone(self);
                let asks = ["sampling/createMessage", "elicitation/create"];
                let answering = asks.contains(&&*method).then(|| Answering::new(self));
                std::thread::spawn(move || {
                    let answer = me.answer(&method, &params);
                    // Before the reply goes out: a server that hangs may never read it.
                    drop(answering);
                    let reply = match answer {
                        Ok(r) => response_ok(id, r),
                        Err(e) => response_err(id, &e),
                    };
                    let _ = me.transport.send(&reply);
                });
            }
            Ok(Incoming::Notification { method, params }) => self.on_notification(&method, &params),
            Err(_) => {}
        }
    }

    fn answer(&self, method: &str, params: &Value) -> std::result::Result<Value, RpcError> {
        match method {
            "ping" => Ok(json!({})),
            "roots/list" => {
                let roots: Vec<Value> = lock(&self.roots)
                    .iter()
                    .map(|r| match &r.name {
                        Some(n) => json!({"uri": r.uri, "name": n}),
                        None => json!({"uri": r.uri}),
                    })
                    .collect();
                Ok(json!({"roots": roots}))
            }
            "sampling/createMessage" => self.handler.create_message(params),
            "elicitation/create" => Ok(self.handler.elicit(params)),
            other => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("client does not implement `{other}`"),
            )),
        }
    }

    fn emit(&self, event: ClientEvent) {
        lock(&self.subscribers).retain(|s| s.send(event.clone()).is_ok());
    }

    fn on_notification(self: &Arc<Self>, method: &str, params: &Value) {
        let kind = match method {
            "notifications/tools/list_changed" => {
                Some((ListKind::Tools, ClientEvent::ToolsChanged))
            }
            "notifications/resources/list_changed" => {
                Some((ListKind::Resources, ClientEvent::ResourcesChanged))
            }
            "notifications/prompts/list_changed" => {
                Some((ListKind::Prompts, ClientEvent::PromptsChanged))
            }
            _ => None,
        };
        if let Some((kind, event)) = kind {
            let reading = self.mark_stale(kind);
            self.emit(event);
            // A server may announce a change whenever its list is read: reading it again each time
            // would never end. While it is being read, and once it was read again without anyone
            // using it, the next use reads it.
            if !reading {
                let me = Arc::clone(self);
                std::thread::spawn(move || me.refresh(kind));
            }
        } else if method == "notifications/resources/updated" {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            self.emit(ClientEvent::ResourceUpdated(uri.to_string()));
        } else if method == "notifications/progress" {
            let id = params.get("progressToken").and_then(Value::as_u64);
            if let Some(id) = id {
                lock(&self.pending).get_mut(&id).map(Pending::gets_on);
            }
            self.emit(ClientEvent::Progress(params.clone()));
        } else if method == "notifications/message" {
            self.emit(ClientEvent::Log(params.clone()));
        }
        self.handler.on_notification(method, params);
    }

    /// Marks the tool list stale if a change may have gone unheard, and returns its generation.
    fn heard_tools(&self) -> u64 {
        let unheard = self.transport.unheard();
        let mut c = lock(&self.tools);
        if c.unheard < unheard {
            c.unheard = unheard;
            c.stale = true;
            c.generation += 1;
        }
        c.generation
    }

    /// Marks a list stale and says whether it is being read now.
    fn mark_stale(&self, kind: ListKind) -> bool {
        fn mark<T>(c: &Mutex<Cache<T>>) -> bool {
            let mut c = lock(c);
            c.stale = true;
            c.generation += 1;
            c.reading > 0
        }
        match kind {
            ListKind::Tools => mark(&self.tools),
            ListKind::Resources => mark(&self.resources),
            ListKind::Prompts => mark(&self.prompts),
        }
    }

    fn refresh(self: &Arc<Self>, kind: ListKind) {
        match kind {
            ListKind::Tools => self.refresh_list(&self.tools, "tools/list", "tools"),
            ListKind::Resources => {
                self.refresh_list(&self.resources, "resources/list", "resources");
            }
            ListKind::Prompts => self.refresh_list(&self.prompts, "prompts/list", "prompts"),
        }
    }

    /// Reads a stale list ahead of its next use, once per use.
    fn refresh_list<T: DeserializeOwned + Clone>(
        self: &Arc<Self>,
        cache: &Mutex<Cache<T>>,
        method: &str,
        key: &str,
    ) {
        {
            let mut c = lock(cache);
            if (c.loaded && !c.stale) || std::mem::replace(&mut c.unused, true) {
                return;
            }
        }
        let _ = self.fetch_list(cache, method, key, None, None);
    }

    fn cached_list<T: DeserializeOwned + Clone>(
        self: &Arc<Self>,
        cache: &Mutex<Cache<T>>,
        method: &str,
        key: &str,
    ) -> Result<Vec<T>> {
        {
            let mut c = lock(cache);
            c.unused = false;
            if c.loaded && !c.stale {
                return Ok(c.items.clone());
            }
        }
        self.fetch_list(cache, method, key, None, None)
    }

    fn fetch_list<T: DeserializeOwned + Clone>(
        self: &Arc<Self>,
        cache: &Mutex<Cache<T>>,
        method: &str,
        key: &str,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<Vec<T>> {
        let generation = {
            let mut c = lock(cache);
            c.reading += 1;
            c.generation
        };
        let read = self.list(method, key, cancel, limit);
        let mut c = lock(cache);
        c.reading -= 1;
        let items: Vec<T> = read?;
        c.items = items.clone();
        c.loaded = true;
        // A notification that arrived while fetching leaves the cache stale for the next reader.
        c.stale = c.generation != generation;
        Ok(items)
    }

    /// Follows `nextCursor` pagination to the end. `limit` is for all the pages together.
    fn list<T: DeserializeOwned>(
        self: &Arc<Self>,
        method: &str,
        key: &str,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<Vec<T>> {
        let started = Instant::now();
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => Value::Null,
            };
            let left = limit.map(|limit| limit.saturating_sub(started.elapsed()));
            let page = self.request(method, params, cancel, left)?;
            out.extend(decode_field::<T>(&page, key)?);
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
                _ => return Ok(out),
            }
        }
        Err(McpError::Protocol(format!(
            "`{method}` paginated without end"
        )))
    }

    /// Sends a request; on an expired HTTP session re-initializes and retries once.
    fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<Value> {
        match self.request_once(method, &params, cancel, limit) {
            Err(McpError::SessionExpired) if self.options.renew_sessions => {
                self.renew_session()?;
                self.request_once(method, &params, cancel, limit)
            }
            other => other,
        }
    }

    /// Opens a new session in place of one the server forgot. The new one may list other tools.
    fn renew_session(self: &Arc<Self>) -> Result<()> {
        {
            let _guard = lock(&self.reinit);
            self.transport.reset_session();
            self.handshake()?;
        }
        for kind in [ListKind::Tools, ListKind::Resources, ListKind::Prompts] {
            self.mark_stale(kind);
        }
        Ok(())
    }

    fn request_once(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
        cancel: Option<&CancelToken>,
        limit: Option<Duration>,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        // Only a tool call may go on for as long as it gets on.
        let fixed = limit.or((method != "tools/call").then_some(self.options.request_timeout));
        let limit = fixed.unwrap_or(self.options.call_timeout);
        let (answer, rx) = channel();
        let waiting = Pending {
            answer,
            turn: cancel.cloned(),
            heard: started,
        };
        lock(&self.pending).insert(id, waiting);
        // Asked once it is listed, so a connection that closes meanwhile still ends the wait.
        if self.closed.load(Ordering::SeqCst) {
            lock(&self.pending).remove(&id);
            return Err(McpError::Closed);
        }
        let mut params = params.clone();
        // From here on the turn may be silent for as long as the request may, and no longer.
        let _within = cancel.map(|turn| {
            params["_meta"]["progressToken"] = json!(id);
            turn.within(limit, Alive::WaitingFor("an MCP server"))
        });
        // Over HTTP a send can last as long as the call, so it must not hold up a cancel.
        let (me, message) = (Arc::clone(self), request(id, method, params));
        std::thread::spawn(move || {
            if let Err(e) = me.transport.send(&message)
                && let Some(waiter) = lock(&me.pending).remove(&id)
            {
                let _ = waiter.answer.send(Err(e));
            }
        });
        loop {
            let left = if fixed.is_some() {
                limit.saturating_sub(started.elapsed())
            } else if lock(&self.asked).open > 0 {
                limit
            } else {
                let pending = lock(&self.pending);
                let silent = pending.get(&id).map(|p| p.heard.elapsed());
                limit.saturating_sub(silent.unwrap_or_default())
            };
            let slice = cancel.map_or(left, |_| left.min(Duration::from_millis(25)));
            match rx.recv_timeout(slice) {
                Ok(answer) => return answer,
                Err(RecvTimeoutError::Disconnected) => return Err(McpError::Closed),
                Err(RecvTimeoutError::Timeout) => {}
            }
            let (reason, error) = if cancel.is_some_and(CancelToken::is_cancelled) {
                ("cancelled by caller", McpError::Cancelled)
            } else if left.is_zero() {
                let method = method.to_string();
                ("timed out", McpError::Timeout { method })
            } else {
                continue;
            };
            {
                // Under one lock, so an answer that comes now is either waited for or given up on.
                let mut pending = lock(&self.pending);
                if pending.remove(&id).is_some() && method == "tools/call" {
                    lock(&self.given_up).insert(id, Instant::now());
                }
            }
            // `initialize` must never be cancelled (spec).
            if method != "initialize" {
                let params = json!({"requestId": id, "reason": reason});
                let (me, told) = (
                    Arc::clone(self),
                    notification("notifications/cancelled", params),
                );
                std::thread::spawn(move || me.transport.send(&told));
            }
            return Err(error);
        }
    }

    fn capabilities(&self) -> Value {
        let mut caps = json!({"roots": {"listChanged": true}});
        if self.handler.supports_sampling() {
            caps["sampling"] = json!({});
        }
        if self.handler.supports_elicitation() {
            caps["elicitation"] = json!({"form": {}});
        }
        caps
    }

    fn handshake(self: &Arc<Self>) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": self.capabilities(),
            "clientInfo": {
                "name": self.options.client_name,
                "version": self.options.client_version,
            },
        });
        let result = self.request_once("initialize", &params, None, None)?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("initialize result has no protocolVersion".into()))?
            .to_string();
        if !SUPPORTED_VERSIONS.contains(&version.as_str()) {
            return Err(McpError::Protocol(format!(
                "server speaks unsupported protocol version `{version}`"
            )));
        }
        {
            let mut s = lock(&self.server);
            s.capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
            s.info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
            s.instructions = result
                .get("instructions")
                .and_then(Value::as_str)
                .map(String::from);
            s.protocol_version = version.clone();
        }
        self.transport.set_protocol_version(&version);
        self.transport
            .send(&notification("notifications/initialized", Value::Null))?;
        self.transport.start_listener();
        Ok(())
    }
}
