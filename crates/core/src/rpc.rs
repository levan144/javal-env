//! JSON-RPC 2.0 messages exchanged between clients and the daemon.
//!
//! Framing: one JSON object per line (newline-delimited JSON) over the
//! local IPC endpoint. Every client (GUI, CLI, MCP) uses the same methods.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Method names. Grouped as `<area>.<action>`.
pub mod method {
    /// Liveness check. Result: [`super::PingResult`].
    pub const PING: &str = "daemon.ping";
    /// Daemon details. Result: [`super::StatusResult`].
    pub const STATUS: &str = "daemon.status";
    /// Ask the daemon to exit gracefully. Result: `null`.
    pub const SHUTDOWN: &str = "daemon.shutdown";
}

/// Standard and application error codes.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

/// Request id. Notifications (no id) are not used by Javal Env.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Num(u64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Id,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Id::Num(id),
            method: method.into(),
            params,
        }
    }
}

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
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    /// `None` only when the request could not be parsed at all.
    pub id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<Id>, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(error),
        }
    }

    /// Turn the response into the result value or the error it carries.
    pub fn into_result(self) -> Result<Value, RpcError> {
        match (self.result, self.error) {
            (_, Some(e)) => Err(e),
            (Some(v), None) => Ok(v),
            (None, None) => Ok(Value::Null),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingResult {
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub endpoint: String,
    pub data_dir: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_round_trip() {
        let req = Request::new(7, method::PING, Value::Null);
        let text = serde_json::to_string(&req).expect("serialize");
        assert_eq!(text, r#"{"jsonrpc":"2.0","id":7,"method":"daemon.ping"}"#);
        let back: Request = serde_json::from_str(&text).expect("parse");
        assert_eq!(back, req);
    }

    #[test]
    fn response_into_result() {
        let ok = Response::ok(Id::Num(1), json!({"version": "0.0.1"}));
        assert_eq!(ok.into_result().expect("ok")["version"], "0.0.1");
        let err = Response::err(
            Some(Id::Num(2)),
            RpcError::new(code::METHOD_NOT_FOUND, "nope"),
        );
        assert_eq!(
            err.into_result().expect_err("err").code,
            code::METHOD_NOT_FOUND
        );
    }

    #[test]
    fn string_ids_are_accepted() {
        let req: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"a1","method":"daemon.status"}"#)
                .expect("parse");
        assert_eq!(req.id, Id::Str("a1".into()));
        assert_eq!(req.params, Value::Null);
    }
}
