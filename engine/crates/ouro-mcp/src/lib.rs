//! Ouroboros v2 MCP (`2025-11-25`) client and server, ACP server, and the Desk MCP launcher.
//!
//! - **Client** ([`client`]): [`Client`] over a [`Transport`] ([`StdioTransport`],
//!   [`HttpTransport`] with SSE, session ids and resumable listener, or in-memory
//!   [`ChannelTransport`]). Tools, resources, prompts, completion and ping; server-initiated
//!   sampling, roots and elicitation go through a [`ClientHandler`] (sampling refused and
//!   elicitation declined by default). [`McpToolExecutor`] exposes servers as
//!   `mcp__<server>__<tool>` through `ouro_core::ToolExecutor`. Servers are described by
//!   [`McpServerConfig`] (`parse_mcp_servers` reads the `{"mcpServers": ...}` shape; env and
//!   header values may be `vault:<domain>/<field>` references resolved by a [`SecretResolver`]).
//! - **OAuth** ([`oauth`]): PKCE S256, RFC 9728/8414 discovery, RFC 7591 registration,
//!   authorization-code and refresh flows, and a [`TokenProvider`] (a [`BearerSource`]) over a
//!   [`TokenStore`]. Only [`MemoryTokenStore`] ships; tokens are never written to disk.
//! - **Server** ([`server`]): [`McpServer`] over a [`ServerBackend`], served by [`serve_stdio`],
//!   [`serve_in_memory`] or the loopback-only [`HttpServer`]. [`AppView`]s are `ui://` resources
//!   bound to tools through `_meta`. [`OuroBackend`] exposes an agent through a [`TurnDriver`].
//! - **ACP** ([`acp`]): [`serve_acp`] speaks the Agent Client Protocol for an [`AgentDriver`].
//! - **Desk** ([`desk`]): [`DeskLaunch`] verifies the pinned entry hash and builds the `node`
//!   server config; [`probe_node`] reports a [`DeskFinding`] when Node is missing or below 22.5.0.
//!
//! The crate never writes to stdout or stderr; every failure is a typed [`McpError`].

pub mod acp;
pub mod client;
pub mod desk;
pub mod error;
pub mod jsonrpc;
pub mod oauth;
pub mod server;
pub mod util;

pub use acp::*;
pub use client::*;
pub use desk::*;
pub use error::{McpError, Result};
pub use jsonrpc::RpcError;
pub use oauth::*;
pub use server::*;

/// The MCP revision this crate speaks.
pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// Revisions accepted from peers, newest first.
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Media type of an MCP app view resource.
pub const APP_VIEW_MIME: &str = "text/html;profile=mcp-app";
