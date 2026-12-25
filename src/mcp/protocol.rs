//! JSON-RPC 2.0 / MCP stdio protocol helpers.
//!
//! Transport is newline-delimited UTF-8 JSON on stdin/stdout (MCP stdio
//! convention). This module only parses and shapes messages; process I/O,
//! protocol-version-gated batch dispatch and request lifecycle live in
//! [`super::server`].
//!
//! Important JSON-RPC rules implemented here:
//! - Any JSON object without an `id` member is treated as a notification-like
//!   message and NEVER produces a response, even when its `method`/`params`/
//!   `jsonrpc` are malformed.
//! - Objects with an `id` member produce structured `-32600`/`-32602` errors
//!   when invalid.
//! - JSON parse failures are `-32700` with `id: null`.
//! - Batch arrays are only accepted by the server after `initialize`
//!   negotiates `2025-03-26` or `2024-11-05` (see [`supports_batch`]).

use std::io::{self, Write as IoWrite};

use serde::Serialize;
use serde_json::{Value, json};

pub const JSONRPC_VERSION: &str = "2.0";
pub const SERVER_NAME: &str = "cutline";

/// Common MCP protocol versions accepted by `initialize`. When a client asks
/// for an unknown version the server replies with [`LATEST_PROTOCOL_VERSION`].
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const LATEST_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];
/// Legacy MCP versions whose JSON-RPC transport still accepts batch arrays.
/// `2025-06-18` removed JSON-RPC batching, so arrays are rejected there.
pub const BATCH_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const REQUEST_CANCELLED: i64 = -32800;

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn parse_error() -> Self {
        Self::new(PARSE_ERROR, "Parse error: 非法 JSON")
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(INVALID_REQUEST, format!("Invalid Request: {}", message.into()))
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, format!("Invalid params: {}", message.into()))
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, format!("Internal error: {}", message.into()))
    }

    pub fn line_too_long(limit: usize) -> Self {
        Self::new(INVALID_REQUEST, format!("Invalid Request: 消息超过最大行长限制（{limit} 字节）"))
    }

    pub fn response_too_large(limit: usize) -> Self {
        Self::new(INTERNAL_ERROR, format!("Internal error: 响应超过最大输出限制（{limit} 字节）"))
    }
}

/// Whether the negotiated protocol version accepts JSON-RPC batch arrays.
pub fn supports_batch(version: Option<&str>) -> bool {
    version.is_some_and(|version| BATCH_SUPPORTED_PROTOCOL_VERSIONS.contains(&version))
}

/// Parsed single JSON-RPC item.
#[derive(Debug, Clone)]
pub enum ParsedItem {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    /// A request-like object with an `id` member that failed validation and
    /// must receive a structured error response.
    RequestError { id: Value, error: RpcError },
    /// An object without an `id` member that was malformed: per JSON-RPC it is
    /// notification-like and MUST NOT receive any response.
    IgnoredNotification,
    /// Non-object item (scalar / nested array) inside a batch: `-32600 id null`.
    InvalidItem,
}

#[derive(Debug, Clone)]
pub struct RpcFailure {
    pub id: Value,
    pub error: RpcError,
}

fn valid_id(id: &Value) -> bool {
    matches!(id, Value::String(_) | Value::Number(_) | Value::Null)
}

/// Stable map key for request ids. Strings and numbers never collide.
pub fn id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(text) => Some(format!("s:{text}")),
        Value::Number(number) => Some(format!("n:{number}")),
        Value::Null => Some("z:null".to_string()),
        _ => None,
    }
}

/// Parse raw bytes as JSON; malformed JSON is `-32700` with `id: null`.
pub fn parse_json(bytes: &[u8]) -> Result<Value, RpcError> {
    serde_json::from_slice(bytes).map_err(|_| RpcError::parse_error())
}

fn parse_params(value: Option<&Value>) -> Option<Value> {
    match value {
        None | Some(Value::Null) => Some(json!({})),
        Some(Value::Object(_)) => value.cloned(),
        Some(_) => None,
    }
}

/// Validate one parsed JSON value as a request/notification item.
pub fn parse_item(value: Value) -> ParsedItem {
    let Some(object) = value.as_object() else {
        return ParsedItem::InvalidItem;
    };
    let has_id = object.contains_key("id");
    let raw_id = object.get("id").cloned().unwrap_or(Value::Null);
    if has_id && !valid_id(&raw_id) {
        return ParsedItem::RequestError {
            id: Value::Null,
            error: RpcError::invalid_request("id 必须是字符串、数字或 null"),
        };
    }
    let jsonrpc_ok = object.get("jsonrpc").and_then(Value::as_str) == Some(JSONRPC_VERSION);
    let method = object.get("method").and_then(Value::as_str).filter(|method| !method.is_empty());

    if !has_id {
        // Notifications (no `id`) never receive a response, valid or malformed.
        return match (jsonrpc_ok, method, parse_params(object.get("params"))) {
            (true, Some(method), Some(params)) => ParsedItem::Notification {
                method: method.to_string(),
                params,
            },
            _ => ParsedItem::IgnoredNotification,
        };
    }

    if !jsonrpc_ok {
        return ParsedItem::RequestError {
            id: raw_id,
            error: RpcError::invalid_request("jsonrpc 必须为 \"2.0\""),
        };
    }
    let Some(method) = method else {
        return ParsedItem::RequestError {
            id: raw_id,
            error: RpcError::invalid_request("缺少非空 method 字符串"),
        };
    };
    let Some(params) = parse_params(object.get("params")) else {
        return ParsedItem::RequestError {
            id: raw_id,
            error: RpcError::invalid_params("params 必须是对象"),
        };
    };
    ParsedItem::Request { id: raw_id, method: method.to_string(), params }
}

pub fn success_response(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    })
}

pub fn error_response(id: &Value, error: &RpcError) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("code".into(), json!(error.code));
    body.insert("message".into(), json!(error.message));
    if let Some(data) = &error.data {
        body.insert("data".into(), data.clone());
    }
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": Value::Object(body),
    })
}

pub fn serialize_line(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal error: 无法序列化响应"}}"#
            .to_string()
    })
}

struct LimitedCounter {
    len: usize,
    limit: usize,
}

impl IoWrite for LimitedCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(next) = self.len.checked_add(buf.len()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "JSON size overflow"));
        };
        if next > self.limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "JSON exceeds limit"));
        }
        self.len = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Check compact JSON serialized size without building an unbounded output
/// buffer. Serialization aborts as soon as `limit` is exceeded.
pub fn json_size_within<T: Serialize + ?Sized>(value: &T, limit: usize) -> bool {
    let mut counter = LimitedCounter { len: 0, limit };
    serde_json::to_writer(&mut counter, value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_never_produce_errors_even_when_malformed() {
        for raw in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":[]}"#,
            r#"{"jsonrpc":"2.0","method":"unknown/notify","params":[]}"#,
            r#"{"jsonrpc":"1.0","method":"x"}"#,
            r#"{}"#,
            r#"{"jsonrpc":"2.0","method":7}"#,
        ] {
            let value: Value = serde_json::from_str(raw).expect("json");
            match parse_item(value) {
                ParsedItem::IgnoredNotification | ParsedItem::Notification { .. } => {}
                other => panic!("expected notification handling for {raw}, got {other:?}"),
            }
        }
    }

    #[test]
    fn requests_with_ids_keep_structured_errors() {
        let request = parse_item(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        assert!(matches!(request, ParsedItem::Request { .. }));
        let notification = parse_item(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        assert!(matches!(notification, ParsedItem::Notification { .. }));

        match parse_item(json!({"jsonrpc":"1.0","id":"a","method":"ping"})) {
            ParsedItem::RequestError { id, error } => {
                assert_eq!(id, json!("a"));
                assert_eq!(error.code, INVALID_REQUEST);
            }
            other => panic!("expected request error, got {other:?}"),
        }
        match parse_item(json!({"jsonrpc":"2.0","id":2,"method":"ping","params":[]})) {
            ParsedItem::RequestError { id, error } => {
                assert_eq!(id, json!(2));
                assert_eq!(error.code, INVALID_PARAMS);
            }
            other => panic!("expected invalid params, got {other:?}"),
        }
        match parse_item(json!({"jsonrpc":"2.0","id":true,"method":"ping"})) {
            ParsedItem::RequestError { id, error } => {
                assert_eq!(id, Value::Null);
                assert_eq!(error.code, INVALID_REQUEST);
            }
            other => panic!("expected invalid id error, got {other:?}"),
        }
        assert!(matches!(parse_item(json!([])), ParsedItem::InvalidItem));
        assert!(parse_json(b"{bad").unwrap_err().code == PARSE_ERROR);
    }

    #[test]
    fn request_id_keys_and_batch_version_gating() {
        assert_ne!(id_key(&json!("1")), id_key(&json!(1)));
        assert_eq!(id_key(&json!(1.0)), Some("n:1.0".into()));
        assert!(id_key(&json!(true)).is_none());
        assert!(supports_batch(Some("2025-03-26")));
        assert!(supports_batch(Some("2024-11-05")));
        assert!(!supports_batch(Some("2025-06-18")));
        assert!(!supports_batch(Some("unknown")));
        assert!(!supports_batch(None));
    }

    #[test]
    fn json_size_probe_is_bounded_and_accurate() {
        let value = json!({"a":"12345"});
        let expected = serde_json::to_string(&value).unwrap().len();
        assert!(json_size_within(&value, expected));
        assert!(!json_size_within(&value, expected - 1));
        let huge = json!({"blob": "x".repeat(10_000)});
        assert!(!json_size_within(&huge, 1024));
    }
}
