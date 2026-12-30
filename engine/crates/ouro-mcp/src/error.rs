//! Typed errors for the whole crate.

use crate::jsonrpc::RpcError;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum McpError {
    #[error("io: {0}")]
    Io(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("rpc error {}: {}", .0.code, .0.message)]
    Rpc(RpcError),
    #[error("request `{method}` timed out")]
    Timeout { method: String },
    #[error("request cancelled")]
    Cancelled,
    /// The server forgot our session (HTTP 404), so the request did not run. The client starts a new
    /// session and retries once, unless [`ClientOptions::renew_sessions`](crate::ClientOptions::renew_sessions) is off.
    #[error("server session expired")]
    SessionExpired,
    #[error("unauthorized")]
    Unauthorized { www_authenticate: Option<String> },
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("config: {0}")]
    Config(String),
    #[error("oauth: {0}")]
    Oauth(String),
    #[error("connection closed")]
    Closed,
}

impl From<std::io::Error> for McpError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, McpError>;
