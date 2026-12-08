//! JSON-RPC 2.0 message shapes shared by the client, server and ACP.

use crate::error::{McpError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const RESOURCE_NOT_FOUND: i64 = -32002;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        outcome: std::result::Result<Value, RpcError>,
    },
}

pub fn classify(value: Value) -> Result<Incoming> {
    let Value::Object(mut map) = value else {
        return Err(McpError::Protocol("message is not a JSON object".into()));
    };
    let id = map.remove("id").filter(|v| !v.is_null());
    if let Some(method) = map.remove("method") {
        let Value::String(method) = method else {
            return Err(McpError::Protocol("method is not a string".into()));
        };
        let params = map.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) => Incoming::Request { id, method, params },
            None => Incoming::Notification { method, params },
        });
    }
    let Some(id) = id else {
        return Err(McpError::Protocol(
            "message has neither method nor id".into(),
        ));
    };
    if let Some(error) = map.remove("error") {
        let error: RpcError = serde_json::from_value(error)
            .map_err(|e| McpError::Protocol(format!("malformed error object: {e}")))?;
        return Ok(Incoming::Response {
            id,
            outcome: Err(error),
        });
    }
    match map.remove("result") {
        Some(result) => Ok(Incoming::Response {
            id,
            outcome: Ok(result),
        }),
        None => Err(McpError::Protocol(
            "response has neither result nor error".into(),
        )),
    }
}

pub fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    let mut m = json!({"jsonrpc": "2.0", "id": id.into(), "method": method});
    if !params.is_null() {
        m["params"] = params;
    }
    m
}

pub fn notification(method: &str, params: Value) -> Value {
    let mut m = json!({"jsonrpc": "2.0", "method": method});
    if !params.is_null() {
        m["params"] = params;
    }
    m
}

pub fn response_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn response_err(id: Value, error: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_shapes() {
        let req = classify(request(1, "ping", Value::Null)).unwrap();
        assert!(matches!(req, Incoming::Request { ref method, .. } if method == "ping"));
        let note = classify(notification("notifications/initialized", Value::Null)).unwrap();
        assert!(matches!(note, Incoming::Notification { .. }));
        let ok = classify(response_ok(json!(3), json!({"a": 1}))).unwrap();
        assert_eq!(
            ok,
            Incoming::Response {
                id: json!(3),
                outcome: Ok(json!({"a": 1}))
            }
        );
        let err = classify(response_err(json!(4), &RpcError::new(-1, "no"))).unwrap();
        assert!(matches!(err, Incoming::Response { outcome: Err(ref e), .. } if e.code == -1));
    }

    #[test]
    fn rejects_malformed_messages() {
        assert!(classify(json!([1])).is_err());
        assert!(classify(json!({"jsonrpc": "2.0"})).is_err());
        assert!(classify(json!({"id": 1})).is_err());
        assert!(classify(json!({"method": 5})).is_err());
        assert!(classify(json!({"id": 1, "error": "x"})).is_err());
    }

    #[test]
    fn null_id_with_method_is_a_notification() {
        let m = classify(json!({"method": "x", "id": null})).unwrap();
        assert!(matches!(m, Incoming::Notification { .. }));
    }
}
