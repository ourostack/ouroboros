//! `mcp-serve`: wires `ouro-daemon`'s unified [`DaemonMcpDriver`] (or a live [`LiveMcpDriver`]
//! proxying to a running daemon over loopback `ControlClient`) behind MCP (stdio and
//! bearer-authenticated loopback Streamable HTTP with `ui://ouro/*` App Views), beside v1's
//! tool names ([`V1Link`], in `serve_v1.rs`). `acp-serve`'s agent is in `acp.rs`.

use crate::serve_v1::V1Link;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{ModelExecutor, OsRng, Trust, random_hex};
use ouro_daemon::{ControlClient, Daemon, DaemonDescriptor, DaemonMcpDriver};
use ouro_mcp::{
    AppView, CallContext, ChangeKind, DEFAULT_MAX_BODY, HttpServer, McpError, McpServer,
    OuroBackend, PromptInfo, PromptOutput, ResourceContent, ResourceInfo, ResourceTemplateInfo,
    ServerBackend, ToolCallResult, ToolSpec, TurnDriver, V1Backend, serve_stdio,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// The trust a request to the daemon names: none for the agent's own work, which is what a
/// request that names none is, and which a daemon from before it had a name takes too.
pub(crate) fn named(trust: Trust) -> Option<Trust> {
    Some(trust).filter(|t| *t != Trust::Own)
}

/// When the proxy may send a request again after the first attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resend {
    /// Reads: sending again is safe even when the first attempt reached the daemon.
    Safe,
    /// A mutation the daemon does not deduplicate: sent again only to a daemon that replaced
    /// the one that failed (`daemon.json` names a different process), never to the same one.
    OnlyToReplacement,
}

/// The daemon the proxy talks to, with the descriptor its client came from, so a retry can
/// tell a restarted daemon (new port or token) from the same one.
#[derive(Clone)]
struct Endpoint {
    descriptor: Option<DaemonDescriptor>,
    client: ControlClient,
}

/// Proxies MCP `TurnDriver` requests to a live running `ouro-daemon` via loopback `ControlClient`,
/// so MCP clients talk directly to the live daemon and its connected senses.
///
/// Every mutation gets one idempotency key, minted before its first attempt and sent unchanged
/// on every retry, so a retry after a lost reply never runs the same message twice.
pub struct LiveMcpDriver {
    bundle_root: PathBuf,
    daemon: Arc<Daemon>,
    endpoint: Mutex<Endpoint>,
    lane: LaneName,
    trust: Trust,
    /// Random per proxy process, so keys never repeat across proxy restarts.
    key_nonce: String,
    /// Counts this process's mutations; with the nonce it makes each request's key unique.
    key_seq: AtomicU64,
}

impl LiveMcpDriver {
    pub fn new(
        daemon: Arc<Daemon>,
        descriptor: Option<DaemonDescriptor>,
        client: ControlClient,
        lane: LaneName,
        trust: Trust,
    ) -> Self {
        let bundle_root = daemon.bundle().root().to_path_buf();
        Self {
            bundle_root,
            daemon,
            endpoint: Mutex::new(Endpoint { descriptor, client }),
            lane,
            trust,
            key_nonce: random_hex(&OsRng, 8),
            key_seq: AtomicU64::new(0),
        }
    }

    /// Mints the idempotency key for one MCP request. Called once per request, before the
    /// first attempt; every retry of that request reuses the returned key.
    fn mint_key(&self, kind: &str, session: &str) -> String {
        let seq = self.key_seq.fetch_add(1, Ordering::Relaxed);
        format!("mcp-{kind}:{session}:{}-{seq}", self.key_nonce)
    }

    fn call<T>(
        &self,
        resend: Resend,
        f: impl Fn(&ControlClient) -> Result<T, String>,
    ) -> Result<T, String> {
        let current = self
            .endpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let may_send = current.descriptor.as_ref().is_none_or(|desc| {
            #[cfg(windows)]
            {
                desc.may_contact(&self.bundle_root)
            }
            #[cfg(not(windows))]
            {
                let _ = desc;
                true
            }
        });
        let first_err = if may_send {
            match f(&current.client) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            }
        } else {
            "no daemon is running for this bundle; start it with `ouro-v2 up`".into()
        };
        // The daemon may have restarted on a new port or token: reread daemon.json once.
        let Some(desc) = crate::contact_descriptor(&self.bundle_root) else {
            if current.descriptor.is_none() {
                return Err(format!(
                    "no daemon is running for this bundle ({} has no state/daemon.json for this bundle); start \
                     it with `ouro-v2 up`",
                    self.bundle_root.display()
                ));
            }
            return Err(first_err);
        };
        let replaced = current.descriptor.as_ref() != Some(&desc);
        if !replaced {
            if resend == Resend::OnlyToReplacement {
                return Err(first_err);
            }
            return f(&current.client);
        }
        let refreshed = Endpoint {
            client: ControlClient::from_descriptor(&desc)
                .with_read_timeout(current.client.read_timeout())
                .with_turn_timeout(current.client.turn_timeout()),
            descriptor: Some(desc),
        };
        let retry = f(&refreshed.client);
        if retry.is_ok() {
            *self.endpoint.lock().unwrap_or_else(PoisonError::into_inner) = refreshed;
        }
        retry
    }
}

impl TurnDriver for LiveMcpDriver {
    fn status_with_view(&self) -> (Value, Option<Value>) {
        ouro_mcp::status_from_composed(self.call(Resend::OnlyToReplacement, |client| {
            client.composed_ui("status")
        }))
    }

    fn status(&self) -> Value {
        self.call(Resend::Safe, ControlClient::status)
            .unwrap_or_else(|e| json!({"ready": false, "error": e}))
    }

    fn search(&self, query: &str) -> Value {
        match self.call(Resend::Safe, |c| {
            c.action("search", &json!({"query": query}))
        }) {
            Ok(v) => v.get("data").cloned().unwrap_or(v),
            Err(_) => self.daemon.search(query),
        }
    }

    fn delegate(&self, task: &str) -> Value {
        let body = json!({
            "task": task,
            "session": "mcp",
            "lane": self.lane.as_str(),
            "trust": named(self.trust),
            "idempotency_key": self.mint_key("delegate", "mcp"),
        });
        match self.call(Resend::OnlyToReplacement, |c| c.action("delegate", &body)) {
            Ok(v) => v.get("data").cloned().unwrap_or(v),
            Err(e) => json!({"status": "failed", "error": e}),
        }
    }

    fn approvals(&self) -> Value {
        self.call(Resend::Safe, ControlClient::approvals)
            .unwrap_or_else(|e| json!({"approvals": [], "error": e}))
    }

    fn obligations(&self) -> Value {
        let mut open = self
            .call(Resend::Safe, ControlClient::obligations)
            .unwrap_or_else(|e| json!({"outward": [], "inner": [], "total": 0, "error": e}));
        // The agent's own page is for its companions, not for every tool that asks what it owes.
        if let Some(fields) = open.as_object_mut() {
            fields.remove("cares_page");
        }
        // That route gives companions whole links; a tool's reply can reach any session.
        ouro_daemon::recent_exchange::records_elsewhere(&open)
    }

    fn senses(&self) -> Value {
        self.call(Resend::Safe, ControlClient::senses)
            .unwrap_or_else(|e| json!({"paused": false, "senses": [], "error": e}))
    }

    fn composed_ui(&self, view: &str) -> Option<Value> {
        self.call(Resend::Safe, |c| c.composed_ui(view))
            .ok()
            .and_then(|v| v.pointer("/structuredContent/ouro").cloned())
    }
}

pub enum McpDriver {
    Standalone(DaemonMcpDriver),
    Live(Box<LiveMcpDriver>),
}

impl TurnDriver for McpDriver {
    fn status_with_view(&self) -> (Value, Option<Value>) {
        match self {
            Self::Standalone(driver) => driver.status_with_view(),
            Self::Live(driver) => driver.status_with_view(),
        }
    }

    fn status(&self) -> Value {
        match self {
            Self::Standalone(d) => d.status(),
            Self::Live(d) => d.status(),
        }
    }

    fn search(&self, query: &str) -> Value {
        match self {
            Self::Standalone(d) => d.search(query),
            Self::Live(d) => d.search(query),
        }
    }

    fn delegate(&self, task: &str) -> Value {
        match self {
            Self::Standalone(d) => d.delegate(task),
            Self::Live(d) => d.delegate(task),
        }
    }

    fn approvals(&self) -> Value {
        match self {
            Self::Standalone(d) => d.approvals(),
            Self::Live(d) => d.approvals(),
        }
    }

    fn obligations(&self) -> Value {
        match self {
            Self::Standalone(d) => d.obligations(),
            Self::Live(d) => d.obligations(),
        }
    }

    fn senses(&self) -> Value {
        match self {
            Self::Standalone(d) => d.senses(),
            Self::Live(d) => d.senses(),
        }
    }

    fn composed_ui(&self, view: &str) -> Option<Value> {
        match self {
            Self::Standalone(d) => d.composed_ui(view),
            Self::Live(d) => d.composed_ui(view),
        }
    }
}

pub fn make_standalone_mcp_driver(
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
) -> McpDriver {
    McpDriver::Standalone(DaemonMcpDriver::new(daemon, model, lane, trust))
}

pub fn make_live_mcp_driver(
    daemon: Arc<Daemon>,
    descriptor: DaemonDescriptor,
    client: ControlClient,
    lane: LaneName,
    trust: Trust,
) -> McpDriver {
    McpDriver::Live(Box::new(LiveMcpDriver::new(
        daemon,
        Some(descriptor),
        client,
        lane,
        trust,
    )))
}

/// A proxy to the bundle's daemon that is not running yet: each request reads `daemon.json`
/// and goes to the daemon it names, so the server never starts a second runtime on a bundle
/// whose daemon is restarting or down.
pub fn make_detached_mcp_driver(daemon: Arc<Daemon>, lane: LaneName, trust: Trust) -> McpDriver {
    // Nothing listens on the discard port, so the first request rereads daemon.json.
    let placeholder = ControlClient::new("http://127.0.0.1:9", "");
    McpDriver::Live(Box::new(LiveMcpDriver::new(
        daemon,
        None,
        placeholder,
        lane,
        trust,
    )))
}

/// The server's tools: v1's names (through `link`) beside the `ouro_*` tools (through
/// `driver`), each call counted in the agent's usage ledger.
fn backend(driver: McpDriver, link: V1Link, agent: &str) -> Arc<dyn ServerBackend> {
    let count = driver.usage_counter();
    Arc::new(Counted {
        inner: V1Backend::new(OuroBackend::new(driver), link, agent),
        count,
        session: format!("mcp:{}", std::process::id()),
    })
}

/// The names of the tools `mcp-serve` offers, so `ax usage` lists the ones nobody called.
pub fn mcp_tool_names(daemon: Arc<Daemon>) -> Vec<String> {
    let lane = LaneName::Outward;
    let agent = daemon.bundle().agent.name.clone();
    let link = V1Link::new(Arc::clone(&daemon), None, "ax-usage", lane, None);
    let driver = make_detached_mcp_driver(daemon, lane, Trust::Own);
    backend(driver, link, &agent)
        .tools()
        .into_iter()
        .map(|t| t.name)
        .collect()
}

type UseCounter = Box<dyn Fn(&str, bool, &str) + Send + Sync>;

impl McpDriver {
    /// Where this server's tool calls are counted: the running daemon, the ledger's one
    /// writer, found afresh each call so a restarted daemon still counts; a standalone server
    /// is its own daemon and counts in process.
    fn usage_counter(&self) -> UseCounter {
        match self {
            Self::Standalone(d) => {
                let daemon = Arc::clone(d.daemon());
                Box::new(move |tool, ok, session| {
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new(
                            "mcp",
                            "surface_use",
                            Level::Debug,
                            daemon.clock().now_ms(),
                        )
                        .attr("kind", "mcp")
                        .attr("surface", tool)
                        .attr("ok", ok)
                        .attr("session_id", session),
                    );
                })
            }
            Self::Live(d) => {
                let root = d.bundle_root.clone();
                Box::new(move |tool, ok, session| {
                    if let Some(desc) = crate::contact_descriptor(&root) {
                        let _ = ControlClient::from_descriptor(&desc)
                            .record_use("mcp", tool, ok, session);
                    }
                })
            }
        }
    }
}

/// A backend whose every `tools/call` is counted as an `mcp` surface use.
struct Counted<B> {
    inner: B,
    count: UseCounter,
    session: String,
}

impl<B: ServerBackend> ServerBackend for Counted<B> {
    fn server_info(&self) -> (String, String) {
        self.inner.server_info()
    }
    fn instructions(&self) -> Option<String> {
        self.inner.instructions()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        self.inner.tools()
    }
    fn call_tool(&self, name: &str, arguments: Value, ctx: &CallContext) -> ToolCallResult {
        let result = self.inner.call_tool(name, arguments, ctx);
        (self.count)(name, !result.is_error, &self.session);
        result
    }
    fn resources(&self) -> Vec<ResourceInfo> {
        self.inner.resources()
    }
    fn read_resource(&self, uri: &str) -> Option<Vec<ResourceContent>> {
        self.inner.read_resource(uri)
    }
    fn resource_templates(&self) -> Vec<ResourceTemplateInfo> {
        self.inner.resource_templates()
    }
    fn prompts(&self) -> Vec<PromptInfo> {
        self.inner.prompts()
    }
    fn get_prompt(&self, name: &str, arguments: &Value) -> Option<PromptOutput> {
        self.inner.get_prompt(name, arguments)
    }
    fn views(&self) -> Vec<AppView> {
        self.inner.views()
    }
    fn take_changes(&self) -> Option<std::sync::mpsc::Receiver<ChangeKind>> {
        self.inner.take_changes()
    }
}

pub fn serve_mcp(
    driver: McpDriver,
    link: V1Link,
    agent: &str,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    let server = McpServer::new(backend(driver, link, agent));
    serve_stdio(&server, reader, writer)
}

pub fn serve_mcp_http(
    addr: &str,
    driver: McpDriver,
    link: V1Link,
    agent: &str,
    token: Option<String>,
) -> Result<HttpServer, McpError> {
    let server = McpServer::new(backend(driver, link, agent));
    HttpServer::bind_with_auth(addr, server, token, DEFAULT_MAX_BODY)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_daemon::write_descriptor;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::Duration;

    /// What the mock daemon does with one request.
    enum Reply {
        /// Reads the whole request, then hangs up without answering: the reply is lost.
        HangUp,
        /// Answers with this HTTP status and JSON body.
        Json(u16, Value),
    }

    #[derive(Debug)]
    struct Recorded {
        method: String,
        path: String,
        auth: String,
        body: Value,
    }

    /// A loopback HTTP server that plays back scripted replies, one per connection, and
    /// records every request it reads.
    struct MockDaemon {
        addr: String,
        token: String,
        seen: mpsc::Receiver<Recorded>,
    }

    impl MockDaemon {
        fn start(token: &str, replies: Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let (tx, seen) = mpsc::channel();
            std::thread::spawn(move || {
                for reply in replies {
                    let Ok((stream, _)) = listener.accept() else {
                        return;
                    };
                    let _ = tx.send(read_request(&stream));
                    match reply {
                        Reply::HangUp => drop(stream),
                        Reply::Json(status, body) => write_response(stream, status, &body),
                    }
                }
            });
            Self {
                addr,
                token: token.into(),
                seen,
            }
        }

        fn descriptor(&self) -> DaemonDescriptor {
            DaemonDescriptor {
                pid: 4242,
                addr: self.addr.clone(),
                token: self.token.clone(),
                agent: "proxy-agent".into(),
                started_at_ms: 1,
                #[cfg(unix)]
                process_start_token: None,
                #[cfg(windows)]
                windows_process: None,
                sense_socket: None,
                sense_socket_id: None,
            }
        }

        /// Every request read so far (the mock records a request before it replies).
        fn requests(&self) -> Vec<Recorded> {
            let mut out = Vec::new();
            while let Ok(r) = self.seen.recv_timeout(Duration::from_millis(200)) {
                out.push(r);
            }
            out
        }
    }

    fn read_request(stream: &TcpStream) -> Recorded {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let (mut len, mut auth) = (0usize, String::new());
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((k, v)) = header.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => len = v.trim().parse().unwrap(),
                    "authorization" => auth = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        Recorded {
            method,
            path,
            auth,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        }
    }

    fn write_response(mut stream: TcpStream, status: u16, body: &Value) {
        let text = body.to_string();
        let head = format!(
            "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            text.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        stream.flush().unwrap();
    }

    fn bundle(dir: &std::path::Path) -> PathBuf {
        let root = dir.join("proxy-agent.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "proxy-agent",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Proxy faithfully.").unwrap();
        root
    }

    /// A proxy aimed at `first`, with `daemon.json` naming `current` (the daemon a retry finds).
    fn driver(root: &std::path::Path, first: &MockDaemon, current: &MockDaemon) -> LiveMcpDriver {
        write_descriptor(root, &current.descriptor()).unwrap();
        let daemon = Arc::new(Daemon::open(root).unwrap());
        let desc = first.descriptor();
        let client = ControlClient::from_descriptor(&desc);
        LiveMcpDriver::new(daemon, Some(desc), client, LaneName::Outward, Trust::Own)
    }

    fn key_of(r: &Recorded, field: &str) -> String {
        r.body[field].as_str().unwrap().to_string()
    }

    #[test]
    fn a_read_is_resent_to_the_same_daemon_after_a_lost_reply() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mock = MockDaemon::start(
            "tok-a",
            vec![Reply::HangUp, Reply::Json(200, json!({"ready": true}))],
        );
        let d = driver(&root, &mock, &mock);
        assert_eq!(d.status()["ready"], true);
        let seen = mock.requests();
        assert_eq!(seen.len(), 2, "one attempt and one retry: {seen:?}");
        for r in &seen {
            assert_eq!((r.method.as_str(), r.path.as_str()), ("GET", "/v1/status"));
        }
    }

    #[test]
    fn what_an_agent_owes_does_not_bring_its_own_page_along() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let owed = json!({"outward": [], "inner": [], "total": 0});
        let mut sent = owed.clone();
        sent["cares_page"] = json!({"text": "the bees"});
        let mock = MockDaemon::start("tok", vec![Reply::Json(200, sent)]);
        assert_eq!(driver(&root, &mock, &mock).obligations(), owed);
    }

    #[test]
    fn a_promise_read_over_mcp_shows_no_links_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        // Made up: it opens nothing.
        let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
        let sent = json!({"outward": [{"id": "o1", "body": {"content": format!("Update {link}")}}],
                          "inner": [], "total": 1});
        let mock = MockDaemon::start("tok", vec![Reply::Json(200, sent)]);
        let read = driver(&root, &mock, &mock).obligations();
        assert_eq!(
            read["outward"][0]["body"]["content"],
            "Update https://plans.example/s/[REDACTED:link-key]"
        );
        let how = read["hidden"].as_str().unwrap();
        assert!(how.contains("ouro-v2 obligations --show"), "{how}");
    }

    #[test]
    fn a_delegate_is_never_resent_to_the_daemon_that_may_have_run_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mock = MockDaemon::start(
            "tok",
            vec![
                Reply::HangUp,
                Reply::Json(200, json!({"ok": true, "data": {"status": "completed"}})),
            ],
        );
        let d = driver(&root, &mock, &mock);
        let out = d.delegate("summarize the inbox");
        assert_eq!(out["status"], "failed", "the lost reply is reported: {out}");
        let seen = mock.requests();
        assert_eq!(seen.len(), 1, "no resend to the same daemon: {seen:?}");
        assert!(key_of(&seen[0], "idempotency_key").starts_with("mcp-delegate:mcp:"));
    }

    #[test]
    fn a_delegate_is_resent_with_the_same_key_to_a_replacement_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let old = MockDaemon::start("tok-old", vec![Reply::HangUp]);
        let new = MockDaemon::start(
            "tok-new",
            vec![Reply::Json(
                200,
                json!({"ok": true, "data": {"status": "completed", "result": "done"}}),
            )],
        );
        let d = driver(&root, &old, &new);
        let out = d.delegate("file the receipts");
        assert_eq!(out["status"], "completed");
        let (first, second) = (old.requests(), new.requests());
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_eq!(second[0].auth, "Bearer tok-new");
        assert_eq!(
            key_of(&first[0], "idempotency_key"),
            key_of(&second[0], "idempotency_key")
        );
        assert_eq!(second[0].path, "/v1/actions/delegate");
    }

    #[cfg(windows)]
    #[test]
    fn a_foreign_cached_daemon_does_not_block_a_valid_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(&dir.path().join("current"));
        let other = bundle(&dir.path().join("other"));
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let other_daemon = Arc::new(Daemon::open(&other).unwrap());
        let start = |daemon| {
            ouro_daemon::ControlServer::start(
                daemon,
                Arc::new(ouro_daemon::SyntheticModel),
                None,
                ouro_daemon::ControlConfig::default(),
            )
            .unwrap()
        };
        let current_server = start(Arc::clone(&daemon));
        let other_server = start(other_daemon);
        let old = ouro_daemon::read_descriptor(&other).unwrap();
        let mock = MockDaemon::start(
            "replacement",
            vec![Reply::Json(
                200,
                json!({"ready": true, "source": "replacement"}),
            )],
        );
        let mut replacement = ouro_daemon::read_descriptor(&root).unwrap();
        replacement.addr.clone_from(&mock.addr);
        replacement.token.clone_from(&mock.token);
        write_descriptor(&root, &replacement).unwrap();
        let driver = LiveMcpDriver::new(
            daemon,
            Some(old.clone()),
            ControlClient::from_descriptor(&old),
            LaneName::Outward,
            Trust::Own,
        );
        assert_eq!(driver.status()["source"], "replacement");
        assert_eq!(mock.requests().len(), 1);
        drop((current_server, other_server));
    }

    #[test]
    fn without_a_descriptor_the_first_failure_is_returned_unretried() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mock = MockDaemon::start(
            "tok",
            vec![Reply::HangUp, Reply::Json(200, json!({"ready": true}))],
        );
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let desc = mock.descriptor();
        let d = LiveMcpDriver::new(
            daemon,
            Some(desc.clone()),
            ControlClient::from_descriptor(&desc),
            LaneName::Outward,
            Trust::Own,
        );
        assert_eq!(d.status()["ready"], false);
        assert_eq!(mock.requests().len(), 1, "no daemon.json, no retry");
    }
}
