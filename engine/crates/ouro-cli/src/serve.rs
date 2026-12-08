//! `mcp-serve` and `acp-serve`: wires `ouro-daemon`'s unified [`DaemonMcpDriver`] behind MCP
//! (stdio and bearer-authenticated loopback Streamable HTTP with `ui://ouro/*` App Views) and
//! ACP stdio servers.

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{
    Daemon, DaemonMcpDriver, bind_mcp_http, serve_acp_stdio as daemon_serve_acp_stdio,
    serve_mcp_stdio as daemon_serve_mcp_stdio,
};
use ouro_mind::LaneName;
use std::io::{Read, Write};
use std::sync::Arc;

pub fn make_driver(
    daemon: Daemon,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
) -> DaemonMcpDriver {
    DaemonMcpDriver::new(Arc::new(daemon), model, lane, trust)
}

pub fn serve_mcp(
    driver: DaemonMcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    daemon_serve_mcp_stdio(driver, reader, writer)
}

pub fn serve_mcp_http(
    addr: &str,
    driver: DaemonMcpDriver,
    token: Option<String>,
) -> Result<ouro_mcp::HttpServer, ouro_mcp::McpError> {
    bind_mcp_http(addr, driver, token)
}

pub fn serve_acp_stdio(
    driver: &DaemonMcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    daemon_serve_acp_stdio(driver, reader, writer)
}
