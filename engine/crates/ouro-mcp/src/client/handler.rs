//! Client-side handlers for server-initiated requests.

use crate::jsonrpc::RpcError;
use serde_json::{Value, json};

/// Host policy for what a connected server may ask of us. Defaults are the safe ones:
/// sampling is refused and elicitation is declined. Roots are configured on the client itself.
pub trait ClientHandler: Send + Sync {
    /// Advertise the `sampling` capability. Hosts that enable it own the policy and spend guard.
    fn supports_sampling(&self) -> bool {
        false
    }

    fn supports_elicitation(&self) -> bool {
        false
    }

    /// `sampling/createMessage`; return the result payload or a JSON-RPC error.
    fn create_message(&self, _params: &Value) -> Result<Value, RpcError> {
        Err(RpcError::new(
            -1,
            "sampling request refused by client policy",
        ))
    }

    /// `elicitation/create`; return `{"action": "accept"|"decline"|"cancel", "content"?: ...}`.
    fn elicit(&self, _params: &Value) -> Value {
        json!({"action": "decline"})
    }

    fn on_notification(&self, _method: &str, _params: &Value) {}
}

pub struct DefaultHandler;

impl ClientHandler for DefaultHandler {}
