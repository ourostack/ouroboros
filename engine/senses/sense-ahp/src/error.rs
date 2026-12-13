//! Typed errors: protocol errors (mapped to JSON-RPC codes), server startup errors and peer
//! tool errors.

use ahp_types::errors::{ahp_error_codes as ahp, json_rpc_error_codes as rpc};
use ahp_types::messages::JsonRpcError;
use serde_json::{Value, json};
use std::net::SocketAddr;

/// A protocol-level failure that maps onto one JSON-RPC / AHP error code.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AhpError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("method not found: {0}")]
    MethodNotFound(String),
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("a turn is already in progress on {0}")]
    TurnInProgress(String),
    #[error("none of the offered protocol versions is supported")]
    UnsupportedProtocolVersion { supported: Vec<String> },
    #[error("authentication required")]
    AuthRequired,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
}

impl AhpError {
    pub fn code(&self) -> i32 {
        match self {
            AhpError::Parse(_) => rpc::PARSE_ERROR,
            AhpError::InvalidRequest(_) => rpc::INVALID_REQUEST,
            AhpError::MethodNotFound(_) => rpc::METHOD_NOT_FOUND,
            AhpError::InvalidParams(_) => rpc::INVALID_PARAMS,
            AhpError::Internal(_) => rpc::INTERNAL_ERROR,
            AhpError::SessionNotFound(_) => ahp::SESSION_NOT_FOUND,
            AhpError::TurnInProgress(_) => ahp::TURN_IN_PROGRESS,
            AhpError::UnsupportedProtocolVersion { .. } => ahp::UNSUPPORTED_PROTOCOL_VERSION,
            AhpError::AuthRequired => ahp::AUTH_REQUIRED,
            AhpError::NotFound(_) => ahp::NOT_FOUND,
            AhpError::PermissionDenied(_) => ahp::PERMISSION_DENIED,
        }
    }

    pub fn to_wire(&self) -> JsonRpcError {
        let data = match self {
            AhpError::UnsupportedProtocolVersion { supported } => {
                Some(json!({ "supportedVersions": supported }))
            }
            _ => None,
        };
        JsonRpcError {
            code: self.code(),
            message: self.to_string(),
            data,
        }
    }

    pub(crate) fn invalid_params(e: impl std::fmt::Display) -> Self {
        AhpError::InvalidParams(e.to_string())
    }
}

/// Why the listener could not be started.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("refusing to listen on non-loopback address {0} without TLS; use 127.0.0.1 or ::1")]
    NonLoopbackWithoutTls(SocketAddr),
    #[error(
        "TLS (wss://) is not built into this sense yet; only ws:// on a loopback address is served"
    )]
    TlsUnsupported,
    #[error("could not listen: {0}")]
    Io(#[from] std::io::Error),
    /// The state file could not be read, parsed or written; the message names the file.
    #[error("{0}")]
    State(String),
}

/// Why an outbound call to a peer's client tool did not produce a result.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PeerToolError {
    /// No active client on the session advertises the tool; there is no silent fallback.
    #[error("unsupported_by_peer: no active client on {session} advertises tool `{tool}`")]
    UnsupportedByPeer { session: String, tool: String },
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("the client did not complete tool call `{tool}` within the timeout")]
    Timeout { tool: String },
    #[error("the client that owned tool call `{tool}` disconnected")]
    ClientDisconnected { tool: String },
    #[error("the AHP server is shutting down")]
    ShuttingDown,
    #[error("invalid tool call: {0}")]
    Invalid(String),
}

impl PeerToolError {
    /// Stable machine-readable kind.
    pub fn kind(&self) -> &'static str {
        match self {
            PeerToolError::UnsupportedByPeer { .. } => "unsupported_by_peer",
            PeerToolError::SessionNotFound(_) => "session_not_found",
            PeerToolError::Timeout { .. } => "timeout",
            PeerToolError::ClientDisconnected { .. } => "client_disconnected",
            PeerToolError::ShuttingDown => "shutting_down",
            PeerToolError::Invalid(_) => "invalid",
        }
    }
}

pub(crate) fn error_response(id: &Value, err: &AhpError) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": err.to_wire()}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_follow_the_protocol() {
        let cases = [
            (AhpError::Parse(String::new()), -32700),
            (AhpError::InvalidRequest(String::new()), -32600),
            (AhpError::MethodNotFound(String::new()), -32601),
            (AhpError::InvalidParams(String::new()), -32602),
            (AhpError::Internal(String::new()), -32603),
            (AhpError::SessionNotFound(String::new()), -32001),
            (AhpError::TurnInProgress(String::new()), -32004),
            (AhpError::AuthRequired, -32007),
            (AhpError::NotFound(String::new()), -32008),
            (AhpError::PermissionDenied(String::new()), -32009),
        ];
        for (err, code) in cases {
            assert_eq!(err.code(), code, "{err}");
        }
    }

    #[test]
    fn unsupported_version_carries_supported_versions() {
        let err = AhpError::UnsupportedProtocolVersion {
            supported: vec!["1.0.0".into()],
        };
        let wire = err.to_wire();
        assert_eq!(wire.code, -32005);
        assert_eq!(wire.data, Some(json!({"supportedVersions": ["1.0.0"]})));
    }

    #[test]
    fn peer_tool_errors_have_stable_kinds() {
        let e = PeerToolError::UnsupportedByPeer {
            session: "s".into(),
            tool: "t".into(),
        };
        assert_eq!(e.kind(), "unsupported_by_peer");
        assert!(e.to_string().contains("unsupported_by_peer"));
    }
}
