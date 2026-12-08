//! `mcp-serve` and `acp-serve`: wires `ouro-daemon`'s unified [`DaemonMcpDriver`] (or a live
//! [`LiveMcpDriver`] proxying to a running daemon over loopback `ControlClient`) behind MCP
//! (stdio and bearer-authenticated loopback Streamable HTTP with `ui://ouro/*` App Views) and
//! ACP stdio servers.

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{
    ControlClient, Daemon, DaemonMcpDriver, read_descriptor,
    serve_acp_stdio as daemon_serve_acp_stdio,
};
use ouro_mcp::{
    DEFAULT_MAX_BODY, HttpServer, McpError, McpServer, OuroBackend, TurnDriver, TurnResult,
    serve_stdio,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

fn trust_str(trust: Trust) -> &'static str {
    match trust {
        Trust::Stranger => "stranger",
        Trust::Acquaintance => "acquaintance",
        Trust::Friend => "friend",
        Trust::Family => "family",
    }
}

/// Proxies MCP `TurnDriver` requests to a live running `ouro-daemon` via loopback `ControlClient`,
/// so MCP clients talk directly to the live daemon and its connected senses.
pub struct LiveMcpDriver {
    bundle_root: PathBuf,
    daemon: Arc<Daemon>,
    client: Mutex<ControlClient>,
    lane: LaneName,
    trust: Trust,
}

impl LiveMcpDriver {
    pub fn new(daemon: Arc<Daemon>, client: ControlClient, lane: LaneName, trust: Trust) -> Self {
        let bundle_root = daemon.bundle().root().to_path_buf();
        Self {
            bundle_root,
            daemon,
            client: Mutex::new(client),
            lane,
            trust,
        }
    }

    fn call<T>(&self, f: impl Fn(&ControlClient) -> Result<T, String>) -> Result<T, String> {
        let current = self
            .client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match f(&current) {
            Ok(v) => Ok(v),
            Err(first_err) => {
                // If the daemon restarted on a new port/token, refresh daemon.json once and retry.
                let Some(desc) = read_descriptor(&self.bundle_root) else {
                    return Err(first_err);
                };
                let refreshed = ControlClient::from_descriptor(&desc);
                let retry = f(&refreshed);
                if retry.is_ok() {
                    *self.client.lock().unwrap_or_else(PoisonError::into_inner) = refreshed;
                }
                retry
            }
        }
    }
}

impl TurnDriver for LiveMcpDriver {
    fn run_turn(&self, session: &str, message: &str) -> Result<TurnResult, McpError> {
        let body = json!({
            "message": message,
            "lane": self.lane.as_str(),
            "trust": trust_str(self.trust),
        });
        let v = self
            .call(|c| c.post_message(session, &body))
            .map_err(McpError::Protocol)?;
        Ok(TurnResult {
            status: v["status"].as_str().unwrap_or("completed").to_string(),
            text: v["text"].as_str().unwrap_or_default().to_string(),
            approval: v.get("approval").filter(|a| !a.is_null()).cloned(),
        })
    }

    fn status(&self) -> Value {
        self.call(ControlClient::status)
            .unwrap_or_else(|e| json!({"ready": false, "error": e}))
    }

    fn search(&self, query: &str) -> Value {
        match self.call(|c| c.action("search", &json!({"query": query}))) {
            Ok(v) => v.get("data").cloned().unwrap_or(v),
            Err(_) => self.daemon.search(query),
        }
    }

    fn delegate(&self, task: &str) -> Value {
        let body = json!({
            "task": task,
            "session": "mcp",
            "lane": self.lane.as_str(),
            "trust": trust_str(self.trust),
        });
        match self.call(|c| c.action("delegate", &body)) {
            Ok(v) => v.get("data").cloned().unwrap_or(v),
            Err(e) => json!({"status": "failed", "error": e}),
        }
    }

    fn approvals(&self) -> Value {
        self.call(ControlClient::approvals)
            .unwrap_or_else(|e| json!({"approvals": [], "error": e}))
    }

    fn obligations(&self) -> Value {
        self.call(ControlClient::obligations)
            .unwrap_or_else(|e| json!({"outward": [], "inner": [], "total": 0, "error": e}))
    }

    fn senses(&self) -> Value {
        self.call(ControlClient::senses)
            .unwrap_or_else(|e| json!({"paused": false, "senses": [], "error": e}))
    }

    fn composed_ui(&self, view: &str) -> Option<Value> {
        self.call(|c| c.composed_ui(view))
            .ok()
            .and_then(|v| v.pointer("/structuredContent/ouro").cloned())
    }
}

pub enum McpDriver {
    Standalone(DaemonMcpDriver),
    Live(LiveMcpDriver),
}

impl TurnDriver for McpDriver {
    fn run_turn(&self, session: &str, message: &str) -> Result<TurnResult, McpError> {
        match self {
            Self::Standalone(d) => d.run_turn(session, message),
            Self::Live(d) => d.run_turn(session, message),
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

pub fn make_driver(
    daemon: Daemon,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
) -> DaemonMcpDriver {
    DaemonMcpDriver::new(Arc::new(daemon), model, lane, trust)
}

pub fn make_standalone_mcp_driver(
    daemon: Daemon,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
) -> McpDriver {
    McpDriver::Standalone(make_driver(daemon, model, lane, trust))
}

pub fn make_live_mcp_driver(
    daemon: Daemon,
    client: ControlClient,
    lane: LaneName,
    trust: Trust,
) -> McpDriver {
    McpDriver::Live(LiveMcpDriver::new(Arc::new(daemon), client, lane, trust))
}

pub fn serve_mcp(
    driver: McpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    let server = McpServer::new(Arc::new(OuroBackend::new(driver)));
    serve_stdio(&server, reader, writer)
}

pub fn serve_mcp_http(
    addr: &str,
    driver: McpDriver,
    token: Option<String>,
) -> Result<HttpServer, McpError> {
    let server = McpServer::new(Arc::new(OuroBackend::new(driver)));
    HttpServer::bind_with_auth(addr, server, token, DEFAULT_MAX_BODY)
}

pub fn serve_acp_stdio(
    driver: &DaemonMcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    daemon_serve_acp_stdio(driver, reader, writer)
}
