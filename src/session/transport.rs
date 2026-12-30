//! Local process transport with a JSON-lines RPC protocol.
//!
//! On Unix (macOS/Linux) the endpoint is a Unix domain socket placed at
//! `<directory>/cutline.sock`. The directory must already exist and, on Unix,
//! must be accessible only by the current user (for example mode `0700`); the
//! socket itself is set to mode `0600`. On Windows the endpoint is a named pipe
//! `\\.\pipe\cutline-<sha256>` derived from the canonical directory path and
//! created with an owner-only security descriptor (`D:P(A;;GA;;;OW)`; this
//! SDDL relies on the pipe owner being the current user). The Windows adapter
//! is written for cross-platform completeness but is not compiled or exercised
//! on macOS: reads poll via `PeekNamedPipe` with a timeout so shutdown can wake
//! idle connections, `ConnectNamedPipe` treats `ERROR_NO_DATA` (client closed
//! before connecting) as retryable, and client connect retries transient
//! `ERROR_PIPE_BUSY` / `ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND` until
//! the caller timeout while treating `ERROR_ACCESS_DENIED` as unavailable.
//! Writes remain synchronous/blocking and write half-close is a no-op. All
//! Windows named-pipe behavior and concurrent-client tests remain Unix-gated
//! and unverified on Windows. Other platforms return
//! [`TransportError::Unsupported`].
//!
//! Known limits on Unix: each accepted connection uses one OS thread without a
//! configured thread cap, the stale-socket probe uses a blocking `connect`, and
//! graceful shutdown waits for handler calls to return (a hung handler delays
//! shutdown). Transport directory permissions/ownership are checked; a bind
//! error after startup forces the shutdown flag before joining client threads.
//!
//! ## Wire protocol
//!
//! One JSON object per line (`\n` terminated, optional trailing `\r`):
//!
//! Request: `{"id": 1, "method": "inspect", "params": {...}}`
//! - `id`: non-empty trimmed string (<= 128 bytes, no control characters) or
//!   unsigned integer. Echoed in the response.
//! - `method`: 1..=64 ASCII identifier (`[A-Za-z][A-Za-z0-9_.-]*`).
//! - `params`: optional JSON value, default `null`.
//! - Unknown top-level fields are rejected.
//!
//! Response success: `{"id": 1, "ok": true, "result": ...}`
//! Response failure: `{"id": 1, "ok": false, "error": {"code": "unknown_method", "message": "..."}}`
//!
//! The transport answers `ping` itself with `{"pong": true}`. Every other
//! method is passed to the handler closure. Protocol failures (`empty_request`,
//! `invalid_json`, `invalid_request`, `line_too_large`) are returned as normal
//! error responses. A line larger than `max_request_bytes` closes that
//! connection after the `line_too_large` response because the stream can no
//! longer be framed reliably; invalid JSON and invalid envelopes keep the
//! connection open. Multiple lines in one write and byte-by-byte fragments are
//! both supported.
//!
//! ## Stale endpoints
//!
//! Binding takes an exclusive OS lock on the endpoint directory (Unix) so two
//! binders cannot race over the same path. If the endpoint already exists:
//! - a live socket that accepts a probe connection returns `EndpointBusy`;
//! - a socket whose probe fails with `ConnectionRefused` is treated as stale
//!   and removed only after re-verifying that it is still a socket with the
//!   same device/inode;
//! - a symlink, regular file, directory or other type returns `EndpointUnsafe`
//!   and is never removed or overwritten.
//!
//! The listener removes its own socket on graceful shutdown/drop only when the
//! path is still a socket with its original device/inode; a socket left behind
//! by `SIGKILL` is reclaimed by the next bind.

pub mod owner;

use std::{
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const SOCKET_FILE: &str = "cutline.sock";
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const CONNECTION_READ_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_millis(350);
const CONNECTION_WRITE_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_CONNECTIONS: usize = 64;
const MAX_METHOD_LEN: usize = 64;
const MAX_REQUEST_ID_LEN: usize = 128;
const MAX_ERROR_CODE_LEN: usize = 64;
const MAX_ERROR_MESSAGE_LEN: usize = 512;
const MAX_IO_CHUNK: usize = 4096;

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

#[cfg(unix)]
fn current_effective_uid() -> u32 {
    unsafe { geteuid() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportConfig {
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

fn validate_config(config: &TransportConfig) -> Result<(), TransportError> {
    if config.max_request_bytes < 16 {
        return Err(TransportError::InvalidConfig(
            "max_request_bytes 至少需要 16 字节".into(),
        ));
    }
    if config.max_response_bytes < 16 {
        return Err(TransportError::InvalidConfig(
            "max_response_bytes 至少需要 16 字节".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    Number(u64),
}

impl fmt::Display for RequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(text) => formatter.write_str(text),
            Self::Number(number) => write!(formatter, "{number}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    pub id: RequestId,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let code = if valid_error_code(&code) {
            code
        } else {
            "error".to_string()
        };
        let message = sanitize_error_message(&message.into());
        Self { code, message }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RpcReply {
    Ok(Value),
    Error(RpcError),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RpcResponse {
    pub id: Option<RequestId>,
    pub reply: RpcReply,
}

impl RpcResponse {
    pub fn is_ok(&self) -> bool {
        matches!(self.reply, RpcReply::Ok(_))
    }

    pub fn result(&self) -> Option<&Value> {
        match &self.reply {
            RpcReply::Ok(value) => Some(value),
            RpcReply::Error(_) => None,
        }
    }

    pub fn error(&self) -> Option<&RpcError> {
        match &self.reply {
            RpcReply::Ok(_) => None,
            RpcReply::Error(error) => Some(error),
        }
    }
}

/// Signal used to stop a serving [`LocalTransport`].
#[derive(Clone, Debug)]
pub struct TransportShutdown {
    flag: Arc<AtomicBool>,
}

impl TransportShutdown {
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_shutdown(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

impl Default for TransportShutdown {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub enum TransportError {
    Unsupported {
        platform: &'static str,
    },
    InvalidConfig(String),
    InvalidRequest(String),
    EndpointUnsafe {
        path: PathBuf,
        reason: String,
    },
    EndpointBusy {
        path: PathBuf,
    },
    EndpointPathTooLong {
        path: PathBuf,
        max_bytes: usize,
    },
    ServerUnavailable {
        endpoint: PathBuf,
        reason: String,
    },
    Timeout {
        operation: &'static str,
        timeout_ms: u64,
    },
    Disconnected {
        endpoint: PathBuf,
    },
    Protocol {
        message: String,
    },
    Rpc {
        error: RpcError,
    },
    Io {
        operation: &'static str,
        path: Option<PathBuf>,
        source: io::Error,
    },
}

impl TransportError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported { .. } => "unsupported_platform",
            Self::InvalidConfig(_) => "invalid_config",
            Self::InvalidRequest(_) => "invalid_request",
            Self::EndpointUnsafe { .. } => "endpoint_unsafe",
            Self::EndpointBusy { .. } => "endpoint_busy",
            Self::EndpointPathTooLong { .. } => "endpoint_path_too_long",
            Self::ServerUnavailable { .. } => "server_unavailable",
            Self::Timeout { .. } => "timeout",
            Self::Disconnected { .. } => "disconnected",
            Self::Protocol { .. } => "protocol_error",
            Self::Rpc { .. } => "rpc_error",
            Self::Io { .. } => "io_error",
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Self::EndpointBusy { .. })
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::EndpointBusy { .. } | Self::ServerUnavailable { .. } | Self::Timeout { .. } => {
                true
            }
            Self::Io { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::ConnectionRefused
            ),
            _ => false,
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { platform } => write!(formatter, "当前平台 {platform} 不支持本机进程传输"),
            Self::InvalidConfig(message) => write!(formatter, "传输配置无效：{message}"),
            Self::InvalidRequest(message) => write!(formatter, "RPC 请求无效：{message}"),
            Self::EndpointUnsafe { path, reason } => {
                write!(formatter, "传输端点不安全 {}：{reason}", path.display())
            }
            Self::EndpointBusy { path } => {
                write!(formatter, "传输端点已被占用 {}", path.display())
            }
            Self::EndpointPathTooLong { path, max_bytes } => write!(
                formatter,
                "传输端点路径超过 {max_bytes} 字节上限 {}",
                path.display()
            ),
            Self::ServerUnavailable { endpoint, reason } => {
                write!(formatter, "本机服务不可用 {}：{reason}", endpoint.display())
            }
            Self::Timeout {
                operation,
                timeout_ms,
            } => write!(formatter, "本地传输{operation}超时（{timeout_ms} 毫秒）"),
            Self::Disconnected { endpoint } => {
                write!(formatter, "与本地服务的连接已断开 {}", endpoint.display())
            }
            Self::Protocol { message } => write!(formatter, "本地传输协议错误：{message}"),
            Self::Rpc { error } => write!(formatter, "RPC 错误 {}：{}", error.code, error.message),
            Self::Io {
                operation,
                path,
                source,
            } => match path {
                Some(path) => write!(formatter, "{operation}失败 {}：{source}", path.display()),
                None => write!(formatter, "{operation}失败：{source}"),
            },
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Protocol validation and encoding (platform independent)
// ---------------------------------------------------------------------------

fn valid_request_id_string(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_REQUEST_ID_LEN
        && text.trim() == text
        && !text.chars().any(char::is_control)
}

fn parse_request_id_value(value: &Value) -> Result<RequestId, String> {
    match value {
        Value::String(text) if valid_request_id_string(text) => Ok(RequestId::String(text.clone())),
        Value::String(_) => Err(format!(
            "id 字符串必须非空、无控制字符、无首尾空白且不超过 {MAX_REQUEST_ID_LEN} 字节"
        )),
        Value::Number(number) => number
            .as_u64()
            .map(RequestId::Number)
            .ok_or_else(|| "id 数字必须是非负整数".to_string()),
        _ => Err("id 必须是字符串或非负整数".into()),
    }
}

fn valid_method(method: &str) -> bool {
    let bytes = method.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_METHOD_LEN {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn valid_error_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ERROR_CODE_LEN {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn valid_error_message(message: &str) -> bool {
    !message.is_empty()
        && message.len() <= MAX_ERROR_MESSAGE_LEN
        && !message.chars().any(char::is_control)
}

fn sanitize_error_message(message: &str) -> String {
    // Truncate by UTF-8 byte length on a character boundary so the sanitized
    // message always passes `valid_error_message` (<= MAX_ERROR_MESSAGE_LEN
    // bytes) instead of downgrading long CJK errors to `handler_error`.
    let mut filtered = String::new();
    for character in message.chars().filter(|character| !character.is_control()) {
        if filtered.len() + character.len_utf8() > MAX_ERROR_MESSAGE_LEN {
            break;
        }
        filtered.push(character);
    }
    if filtered.is_empty() {
        "操作失败".to_string()
    } else {
        filtered
    }
}

/// One-pass top-level key scanner used only to detect duplicate JSON object
/// keys. Values are skipped with `IgnoredAny`, so nested objects/arrays keep
/// normal last-value-wins JSON semantics. JSON escape sequences in keys are
/// decoded by `next_key::<String>` (e.g. `"i\u0064"` duplicates `"id"`).
struct TopLevelKeyScan {
    duplicate: Option<String>,
}

impl<'de> serde::Deserialize<'de> for TopLevelKeyScan {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyScanner;

        impl<'de> serde::de::Visitor<'de> for KeyScanner {
            type Value = TopLevelKeyScan;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("一个 JSON 对象")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen: Vec<String> = Vec::new();
                let mut duplicate = None;
                while let Some(key) = map.next_key::<String>()? {
                    if seen.iter().any(|existing| existing == &key) {
                        if duplicate.is_none() {
                            duplicate = Some(key);
                        }
                    } else {
                        seen.push(key);
                    }
                    let _ = map.next_value::<serde::de::IgnoredAny>()?;
                }
                Ok(TopLevelKeyScan { duplicate })
            }
        }

        deserializer.deserialize_map(KeyScanner)
    }
}

fn parse_request_line(line: &[u8]) -> Result<RpcRequest, (Option<RequestId>, RpcError)> {
    let text = match std::str::from_utf8(line) {
        Ok(text) => text,
        Err(_) => {
            return Err((
                None,
                RpcError::new("invalid_json", "请求行不是有效的 UTF-8"),
            ));
        }
    };
    if text.trim().is_empty() {
        return Err((None, RpcError::new("empty_request", "请求行为空")));
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            return Err((
                None,
                RpcError::new("invalid_json", format!("请求不是有效 JSON：{error}")),
            ));
        }
    };
    let Some(object) = value.as_object() else {
        return Err((
            None,
            RpcError::new("invalid_request", "请求顶层必须是 JSON 对象"),
        ));
    };
    if let Ok(scan) = serde_json::from_str::<TopLevelKeyScan>(text)
        && let Some(duplicate) = scan.duplicate
    {
        return Err((
            None,
            RpcError::new(
                "invalid_request",
                format!("请求包含重复的顶层字段 {duplicate}"),
            ),
        ));
    }
    let Some(id_value) = object.get("id") else {
        return Err((None, RpcError::new("invalid_request", "请求缺少 id")));
    };
    let id = match parse_request_id_value(id_value) {
        Ok(id) => id,
        Err(message) => {
            return Err((None, RpcError::new("invalid_request", message)));
        }
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "id" | "method" | "params") {
            return Err((
                Some(id),
                RpcError::new("invalid_request", format!("请求包含未知字段 {key}")),
            ));
        }
    }
    let method = match object.get("method") {
        Some(Value::String(method)) if valid_method(method) => method.clone(),
        Some(_) => {
            return Err((
                Some(id),
                RpcError::new(
                    "invalid_request",
                    format!("method 必须是 1..={MAX_METHOD_LEN} 字节的 ASCII 标识符"),
                ),
            ));
        }
        None => {
            return Err((
                Some(id),
                RpcError::new("invalid_request", "请求缺少 method"),
            ));
        }
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    Ok(RpcRequest { id, method, params })
}

fn parse_response_line(line: &[u8]) -> Result<RpcResponse, String> {
    let text = std::str::from_utf8(line).map_err(|_| "响应不是有效 UTF-8".to_string())?;
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("响应不是有效 JSON：{error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "响应顶层必须是 JSON 对象".to_string())?;
    let id = match object.get("id") {
        None => return Err("响应缺少 id".into()),
        Some(Value::Null) => None,
        Some(value) => Some(parse_request_id_value(value).map_err(|message| format!("响应 id 无效：{message}"))?),
    };
    let ok = object
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| "响应缺少布尔 ok".to_string())?;
    if ok {
        if object.len() != 3 || !object.contains_key("result") || object.contains_key("error") {
            return Err("成功响应必须恰好包含 id、ok、result".into());
        }
        Ok(RpcResponse {
            id,
            reply: RpcReply::Ok(object["result"].clone()),
        })
    } else {
        if object.len() != 3 || !object.contains_key("error") || object.contains_key("result") {
            return Err("失败响应必须恰好包含 id、ok、error".into());
        }
        let error_object = object["error"]
            .as_object()
            .ok_or_else(|| "响应 error 必须是对象".to_string())?;
        if error_object.len() != 2
            || !error_object.contains_key("code")
            || !error_object.contains_key("message")
        {
            return Err("响应 error 必须恰好包含 code、message".into());
        }
        let code = error_object["code"]
            .as_str()
            .filter(|code| valid_error_code(code))
            .ok_or_else(|| "响应 error.code 无效".to_string())?;
        let message = error_object["message"]
            .as_str()
            .filter(|message| valid_error_message(message))
            .ok_or_else(|| "响应 error.message 无效".to_string())?;
        Ok(RpcResponse {
            id,
            reply: RpcReply::Error(RpcError {
                code: code.to_string(),
                message: message.to_string(),
            }),
        })
    }
}

fn response_to_value(response: &RpcResponse) -> Value {
    match &response.reply {
        RpcReply::Ok(result) => json!({
            "id": response.id,
            "ok": true,
            "result": result,
        }),
        RpcReply::Error(error) => json!({
            "id": response.id,
            "ok": false,
            "error": {
                "code": error.code,
                "message": error.message,
            },
        }),
    }
}

fn encode_response_line(response: &RpcResponse, max_response_bytes: usize) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&response_to_value(response)).unwrap_or_else(|_| {
        br#"{"id":null,"ok":false,"error":{"code":"serialization_error","message":"response serialization failed"}}"#
            .to_vec()
    });
    if bytes.len() + 1 > max_response_bytes {
        let fallback = RpcResponse {
            id: response.id.clone(),
            reply: RpcReply::Error(RpcError::new(
                "response_too_large",
                format!("响应超过 {max_response_bytes} 字节上限"),
            )),
        };
        bytes = serde_json::to_vec(&response_to_value(&fallback)).unwrap_or_default();
        if bytes.len() + 1 > max_response_bytes {
            bytes = serde_json::to_vec(&json!({
                "id": null,
                "ok": false,
                "error": {
                    "code": "response_too_large",
                    "message": "响应超过上限",
                },
            }))
            .unwrap_or_default();
        }
    }
    bytes.push(b'\n');
    bytes
}

fn handle_request<F>(request: RpcRequest, handler: &F) -> RpcResponse
where
    F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync,
{
    let id = Some(request.id.clone());
    if request.method == "ping" {
        return RpcResponse {
            id,
            reply: RpcReply::Ok(json!({"pong": true})),
        };
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&request)));
    match outcome {
        Ok(Ok(result)) => RpcResponse {
            id,
            reply: RpcReply::Ok(result),
        },
        Ok(Err(error)) => {
            let error = if valid_error_code(&error.code) && valid_error_message(&error.message) {
                error
            } else {
                RpcError::new("handler_error", "处理器返回了无效的结构化错误")
            };
            RpcResponse {
                id,
                reply: RpcReply::Error(error),
            }
        }
        Err(_) => RpcResponse {
            id,
            reply: RpcReply::Error(RpcError::new("handler_error", "请求处理器异常中止")),
        },
    }
}

// ---------------------------------------------------------------------------
// Connection reader/writer (platform independent; streams are configured by
// the platform backend)
// ---------------------------------------------------------------------------

enum LineStatus {
    Line(Vec<u8>),
    NeedMore,
    TooLong,
}

fn next_line(pending: &mut Vec<u8>, max: usize) -> LineStatus {
    if let Some(position) = pending.iter().position(|&byte| byte == b'\n') {
        if position > max {
            return LineStatus::TooLong;
        }
        let mut line: Vec<u8> = pending.drain(..=position).collect();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > max {
            return LineStatus::TooLong;
        }
        LineStatus::Line(line)
    } else if pending.len() > max {
        LineStatus::TooLong
    } else {
        LineStatus::NeedMore
    }
}

fn is_timeout_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn protocol_error_response(id: Option<RequestId>, code: &str, message: impl Into<String>) -> RpcResponse {
    RpcResponse {
        id,
        reply: RpcReply::Error(RpcError::new(code, message)),
    }
}

fn write_response_line<S: Write>(
    stream: &mut S,
    response: &RpcResponse,
    max_response_bytes: usize,
) -> io::Result<()> {
    let bytes = encode_response_line(response, max_response_bytes);
    stream.write_all(&bytes)?;
    stream.flush()
}

fn respond_to_line<S: Write, F>(
    stream: &mut S,
    line: &[u8],
    handler: &F,
    config: &TransportConfig,
    in_handler: &AtomicBool,
) -> io::Result<()>
where
    F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync,
{
    let response = match parse_request_line(line) {
        Ok(request) => {
            in_handler.store(true, Ordering::SeqCst);
            let response = handle_request(request, handler);
            in_handler.store(false, Ordering::SeqCst);
            response
        }
        Err((id, error)) => RpcResponse {
            id,
            reply: RpcReply::Error(error),
        },
    };
    write_response_line(stream, &response, config.max_response_bytes)
}

#[cfg(test)]
fn serve_connection<S, F>(
    stream: S,
    handler: Arc<F>,
    config: Arc<TransportConfig>,
    shutdown: TransportShutdown,
) -> io::Result<()>
where
    S: Read + Write,
    F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
{
    serve_connection_with_state(
        stream,
        handler,
        config,
        shutdown,
        Arc::new(AtomicBool::new(false)),
    )
}

fn serve_connection_with_state<S, F>(
    mut stream: S,
    handler: Arc<F>,
    config: Arc<TransportConfig>,
    shutdown: TransportShutdown,
    in_handler: Arc<AtomicBool>,
) -> io::Result<()>
where
    S: Read + Write,
    F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
{
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; MAX_IO_CHUNK];
    let mut request_deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    'outer: loop {
        if shutdown.is_shutdown() && pending.is_empty() {
            break;
        }
        if Instant::now() >= request_deadline {
            // Idle or slow-request connection: reclaim the slot/thread.
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                if !pending.is_empty() {
                    if pending.len() > config.max_request_bytes {
                        let response = protocol_error_response(
                            None,
                            "line_too_large",
                            format!("请求行超过 {} 字节上限", config.max_request_bytes),
                        );
                        let _ = write_response_line(&mut stream, &response, config.max_response_bytes);
                    } else {
                        let mut line = std::mem::take(&mut pending);
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        let _ = respond_to_line(
                            &mut stream,
                            &line,
                            handler.as_ref(),
                            &config,
                            &in_handler,
                        );
                    }
                }
                break;
            }
            Ok(read) => {
                pending.extend_from_slice(&chunk[..read]);
                loop {
                    match next_line(&mut pending, config.max_request_bytes) {
                        LineStatus::Line(line) => {
                            if respond_to_line(
                                &mut stream,
                                &line,
                                handler.as_ref(),
                                &config,
                                &in_handler,
                            )
                            .is_err()
                            {
                                break 'outer;
                            }
                            request_deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                        }
                        LineStatus::NeedMore => break,
                        LineStatus::TooLong => {
                            let response = protocol_error_response(
                                None,
                                "line_too_large",
                                format!("请求行超过 {} 字节上限", config.max_request_bytes),
                            );
                            let _ = write_response_line(&mut stream, &response, config.max_response_bytes);
                            break 'outer;
                        }
                    }
                }
                if shutdown.is_shutdown() && pending.is_empty() {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if is_timeout_error(&error) => {
                if shutdown.is_shutdown() && pending.is_empty() {
                    break;
                }
                if Instant::now() >= request_deadline {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unix backend (macOS / Linux)
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod unix_backend {
    use super::*;
    use std::{
        ffi::c_void,
        mem::size_of,
        net::Shutdown,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{
                fs::{FileTypeExt, MetadataExt, PermissionsExt},
                net::{UnixListener, UnixStream},
            },
        },
    };

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const SUN_PATH_LEN: usize = 104;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    const SUN_PATH_LEN: usize = 108;
    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const EINPROGRESS: i32 = 36;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    const EINPROGRESS: i32 = 115;
    const POLLOUT: i16 = 0x0004;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const SOL_SOCKET: i32 = 0xffff;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    const SOL_SOCKET: i32 = 1;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const SO_ERROR: i32 = 0x1007;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    const SO_ERROR: i32 = 4;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    type Nfds = u32;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    type Nfds = u64;

    /// BSD/macOS `struct sockaddr_un`: `sun_len: u8`, `sun_family: u8`,
    /// `sun_path[104]`. Linux/other Unix: `sun_family: u16`, `sun_path[108]`.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    #[repr(C)]
    struct SockAddrUn {
        sun_len: u8,
        sun_family: u8,
        sun_path: [u8; SUN_PATH_LEN],
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    #[repr(C)]
    struct SockAddrUn {
        sun_family: u16,
        sun_path: [u8; SUN_PATH_LEN],
    }

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn connect(fd: i32, addr: *const c_void, len: u32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
        fn getsockopt(
            fd: i32,
            level: i32,
            optname: i32,
            optval: *mut c_void,
            optlen: *mut u32,
        ) -> i32;
    }

    pub type Stream = UnixStream;
    pub type Listener = UnixListener;
    pub type EndpointIdentity = (u64, u64);

    pub fn endpoint_in(directory: &Path) -> PathBuf {
        directory.join(SOCKET_FILE)
    }

    pub fn prepare_directory(directory: &Path) -> Result<(), TransportError> {
        let metadata = fs::symlink_metadata(directory).map_err(|source| TransportError::Io {
            operation: "检查传输目录",
            path: Some(directory.to_path_buf()),
            source,
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            return Err(TransportError::EndpointUnsafe {
                path: directory.to_path_buf(),
                reason: "传输目录必须是普通目录，不能是符号链接或其他类型".into(),
            });
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(TransportError::EndpointUnsafe {
                path: directory.to_path_buf(),
                reason: format!(
                    "传输目录权限 {mode:04o} 对其他用户开放，要求仅当前用户可访问（例如 0700）"
                ),
            });
        }
        if metadata.uid() != current_effective_uid() {
            return Err(TransportError::EndpointUnsafe {
                path: directory.to_path_buf(),
                reason: format!(
                    "传输目录属主 uid={} 不是当前用户 uid={}",
                    metadata.uid(),
                    current_effective_uid()
                ),
            });
        }
        Ok(())
    }

    fn path_limit() -> usize {
        if cfg!(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        )) {
            103
        } else {
            107
        }
    }

    enum Probe {
        Active,
        Stale,
        Error(String),
    }

    fn probe_socket(endpoint: &Path) -> Probe {
        match UnixStream::connect(endpoint) {
            Ok(stream) => {
                drop(stream);
                Probe::Active
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Probe::Stale,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Probe::Stale,
            Err(error) => Probe::Error(format!("无法探测已有 socket：{error}")),
        }
    }

    pub fn cleanup_endpoint(endpoint: &Path, identity: &mut Option<EndpointIdentity>) {
        let Some((device, inode)) = identity.take() else {
            return;
        };
        if let Ok(metadata) = fs::symlink_metadata(endpoint)
            && metadata.file_type().is_socket()
            && metadata.dev() == device
            && metadata.ino() == inode
        {
            let _ = fs::remove_file(endpoint);
        }
    }

    /// Bind the Unix socket. Returns `(listener, identity)`.
    pub fn bind(
        directory: &Path,
        config: &TransportConfig,
    ) -> Result<(UnixListener, PathBuf, EndpointIdentity), TransportError> {
        validate_config(config)?;
        prepare_directory(directory)?;
        let endpoint = endpoint_in(directory);
        let limit = path_limit();
        if endpoint.as_os_str().as_encoded_bytes().len() > limit {
            return Err(TransportError::EndpointPathTooLong {
                path: endpoint,
                max_bytes: limit,
            });
        }

        // Serialize binders on the directory itself so stale-socket cleanup
        // cannot remove a socket another binder just created.
        let dir_handle = fs::File::open(directory).map_err(|source| TransportError::Io {
            operation: "打开传输目录以协调绑定",
            path: Some(directory.to_path_buf()),
            source,
        })?;
        let lock_result = dir_handle.try_lock();
        match lock_result {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(TransportError::EndpointBusy { path: endpoint });
            }
            Err(fs::TryLockError::Error(source)) => {
                return Err(TransportError::Io {
                    operation: "协调传输端点绑定",
                    path: Some(endpoint),
                    source,
                });
            }
        }

        match fs::symlink_metadata(&endpoint) {
            Ok(metadata) => {
                if metadata.file_type().is_socket() {
                    match probe_socket(&endpoint) {
                        Probe::Active => {
                            return Err(TransportError::EndpointBusy { path: endpoint });
                        }
                        Probe::Stale => match fs::symlink_metadata(&endpoint) {
                            Ok(current)
                                if current.file_type().is_socket()
                                    && current.dev() == metadata.dev()
                                    && current.ino() == metadata.ino() =>
                            {
                                fs::remove_file(&endpoint).map_err(|source| TransportError::Io {
                                    operation: "清理失效的 Unix 域套接字",
                                    path: Some(endpoint.clone()),
                                    source,
                                })?;
                            }
                            Ok(_) => {
                                return Err(TransportError::EndpointUnsafe {
                                    path: endpoint,
                                    reason: "旧 socket 在检查期间发生了变化".into(),
                                });
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(source) => {
                                return Err(TransportError::Io {
                                    operation: "复查失效 socket",
                                    path: Some(endpoint),
                                    source,
                                });
                            }
                        },
                        Probe::Error(reason) => {
                            return Err(TransportError::EndpointUnsafe {
                                path: endpoint,
                                reason,
                            });
                        }
                    }
                } else {
                    let reason = if metadata.file_type().is_symlink() {
                        "端点路径是符号链接"
                    } else if metadata.file_type().is_dir() {
                        "端点路径被目录占用"
                    } else {
                        "端点路径被非 socket 文件占用"
                    };
                    return Err(TransportError::EndpointUnsafe {
                        path: endpoint,
                        reason: reason.into(),
                    });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(TransportError::Io {
                    operation: "检查传输端点",
                    path: Some(endpoint),
                    source,
                });
            }
        }

        let listener = UnixListener::bind(&endpoint).map_err(|source| TransportError::Io {
            operation: "绑定 Unix 域套接字",
            path: Some(endpoint.clone()),
            source,
        })?;
        if let Err(source) = fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&endpoint);
            return Err(TransportError::Io {
                operation: "设置 Unix 域套接字权限",
                path: Some(endpoint),
                source,
            });
        }
        let metadata = match fs::symlink_metadata(&endpoint) {
            Ok(metadata) if metadata.file_type().is_socket() => metadata,
            Ok(_) => {
                let _ = fs::remove_file(&endpoint);
                return Err(TransportError::EndpointUnsafe {
                    path: endpoint,
                    reason: "绑定后端点不再是 socket".into(),
                });
            }
            Err(source) => {
                let _ = fs::remove_file(&endpoint);
                return Err(TransportError::Io {
                    operation: "检查已绑定的 Unix 域套接字",
                    path: Some(endpoint),
                    source,
                });
            }
        };
        if let Err(source) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&endpoint);
            return Err(TransportError::Io {
                operation: "设置 Unix 域套接字非阻塞模式",
                path: Some(endpoint),
                source,
            });
        }
        let identity = (metadata.dev(), metadata.ino());
        drop(dir_handle);
        Ok((listener, endpoint, identity))
    }

    fn map_connect_error(endpoint: &Path, source: io::Error) -> TransportError {
        match source.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                TransportError::ServerUnavailable {
                    endpoint: endpoint.to_path_buf(),
                    reason: source.to_string(),
                }
            }
            _ => TransportError::Io {
                operation: "连接本地传输端点",
                path: Some(endpoint.to_path_buf()),
                source,
            },
        }
    }

    /// Bounded non-blocking Unix-domain connect. A blocking `UnixStream::connect`
    /// ignores the configured timeout when a peer's backlog is full or the
    /// listener is suspended, so create the socket ourselves, set O_NONBLOCK,
    /// poll for writability until the absolute connect deadline, then check
    /// SO_ERROR before switching back to blocking mode.
    pub fn connect_stream(
        endpoint: &Path,
        timeout: Duration,
    ) -> Result<UnixStream, TransportError> {
        if timeout.is_zero() {
            return Err(TransportError::InvalidConfig(
                "连接超时必须大于 0".into(),
            ));
        }
        let path_bytes = endpoint.as_os_str().as_encoded_bytes();
        if path_bytes.len() >= SUN_PATH_LEN {
            return Err(TransportError::EndpointPathTooLong {
                path: endpoint.to_path_buf(),
                max_bytes: SUN_PATH_LEN - 1,
            });
        }
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(TransportError::Io {
                operation: "创建本地传输套接字",
                path: Some(endpoint.to_path_buf()),
                source: io::Error::last_os_error(),
            });
        }
        // Own the descriptor immediately so every error path closes it.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let raw = stream.as_raw_fd();
        let flags = unsafe { fcntl(raw, F_GETFD) };
        if flags < 0 {
            return Err(TransportError::Io {
                operation: "读取本地传输套接字标志",
                path: Some(endpoint.to_path_buf()),
                source: io::Error::last_os_error(),
            });
        }
        if unsafe { fcntl(raw, F_SETFD, flags | FD_CLOEXEC) } < 0 {
            return Err(TransportError::Io {
                operation: "设置本地传输套接字 CLOEXEC",
                path: Some(endpoint.to_path_buf()),
                source: io::Error::last_os_error(),
            });
        }
        stream
            .set_nonblocking(true)
            .map_err(|source| TransportError::Io {
                operation: "设置本地传输套接字非阻塞",
                path: Some(endpoint.to_path_buf()),
                source,
            })?;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        let address = {
            let mut address = SockAddrUn {
                sun_len: size_of::<SockAddrUn>() as u8,
                sun_family: AF_UNIX as u8,
                sun_path: [0u8; SUN_PATH_LEN],
            };
            address.sun_path[..path_bytes.len()].copy_from_slice(path_bytes);
            address
        };
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        )))]
        let address = {
            let mut address = SockAddrUn {
                sun_family: AF_UNIX as u16,
                sun_path: [0u8; SUN_PATH_LEN],
            };
            address.sun_path[..path_bytes.len()].copy_from_slice(path_bytes);
            address
        };

        let started = Instant::now();
        loop {
            if started.elapsed() >= timeout {
                return Err(TransportError::Timeout {
                    operation: "connect",
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let connect_result = unsafe {
                connect(
                    raw,
                    (&address as *const SockAddrUn).cast::<c_void>(),
                    size_of::<SockAddrUn>() as u32,
                )
            };
            if connect_result == 0 {
                break;
            }
            let source = io::Error::last_os_error();
            let kind = source.kind();
            if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::Interrupted {
                // Linux returns EAGAIN (WouldBlock) when a Unix-domain listener
                // backlog is full; POLLOUT on an unconnected socket is
                // misleading, so retry bounded by the absolute connect
                // deadline. Using ErrorKind avoids hard-coded Linux/macOS
                // EAGAIN/EINTR values.
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(TransportError::Timeout {
                        operation: "connect",
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
                thread::sleep(remaining.min(Duration::from_millis(5)));
                continue;
            }
            let code = source.raw_os_error().unwrap_or(0);
            if code != EINPROGRESS {
                return Err(map_connect_error(endpoint, source));
            }
            loop {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    return Err(TransportError::Timeout {
                        operation: "connect",
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
                let remaining = timeout - elapsed;
                let millis = remaining.as_millis().min(i32::MAX as u128);
                let wait_ms = if millis == 0 { 1 } else { millis as i32 };
                let mut poll_fd = PollFd {
                    fd: raw,
                    events: POLLOUT,
                    revents: 0,
                };
                let ready = unsafe { poll(&mut poll_fd, 1, wait_ms) };
                if ready == 0 {
                    return Err(TransportError::Timeout {
                        operation: "connect",
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(TransportError::Io {
                        operation: "等待本地传输连接",
                        path: Some(endpoint.to_path_buf()),
                        source: error,
                    });
                }
                let mut socket_error: i32 = 0;
                let mut socket_error_len = size_of::<i32>() as u32;
                let ok = unsafe {
                    getsockopt(
                        raw,
                        SOL_SOCKET,
                        SO_ERROR,
                        (&mut socket_error as *mut i32).cast::<c_void>(),
                        &mut socket_error_len,
                    )
                };
                if ok != 0 {
                    return Err(TransportError::Io {
                        operation: "检查本地传输连接结果",
                        path: Some(endpoint.to_path_buf()),
                        source: io::Error::last_os_error(),
                    });
                }
                if socket_error != 0 {
                    return Err(map_connect_error(
                        endpoint,
                        io::Error::from_raw_os_error(socket_error),
                    ));
                }
                break;
            }
            break;
        }
        stream
            .set_nonblocking(false)
            .map_err(|source| TransportError::Io {
                operation: "恢复本地传输套接字阻塞模式",
                path: Some(endpoint.to_path_buf()),
                source,
            })?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|source| TransportError::Io {
                operation: "设置读取超时",
                path: Some(endpoint.to_path_buf()),
                source,
            })?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|source| TransportError::Io {
                operation: "设置写入超时",
                path: Some(endpoint.to_path_buf()),
                source,
            })?;
        Ok(stream)
    }

    pub fn set_read_timeout(
        stream: &mut UnixStream,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        stream.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(
        stream: &mut UnixStream,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        stream.set_write_timeout(timeout)
    }

    pub fn shutdown_write(stream: &UnixStream) -> Result<(), TransportError> {
        stream
            .shutdown(Shutdown::Write)
            .map_err(|source| TransportError::Io {
                operation: "半关闭本地传输连接",
                path: None,
                source,
            })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sockaddr_un_layout_matches_platform() {
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly",
            ))]
            {
                assert_eq!(size_of::<SockAddrUn>(), 106);
                assert_eq!(std::mem::offset_of!(SockAddrUn, sun_len), 0);
                assert_eq!(std::mem::offset_of!(SockAddrUn, sun_family), 1);
                assert_eq!(std::mem::offset_of!(SockAddrUn, sun_path), 2);
            }
            #[cfg(not(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly",
            )))]
            {
                assert_eq!(size_of::<SockAddrUn>(), 110);
                assert_eq!(std::mem::offset_of!(SockAddrUn, sun_family), 0);
                assert_eq!(std::mem::offset_of!(SockAddrUn, sun_path), 2);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Windows backend (named pipes; written but not compiled/verified on macOS)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::{
        ffi::c_void,
        os::windows::io::IntoRawHandle,
        time::Instant,
    };

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const PIPE_ACCESS_DUPLEX: Dword = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: Dword = 0x0008_0000;
    const PIPE_TYPE_BYTE: Dword = 0x0000_0000;
    const PIPE_READMODE_BYTE: Dword = 0x0000_0000;
    const PIPE_WAIT: Dword = 0x0000_0000;
    const PIPE_UNLIMITED_INSTANCES: Dword = 255;
    const ERROR_PIPE_CONNECTED: Dword = 535;
    const ERROR_PIPE_BUSY: Dword = 231;
    const ERROR_ACCESS_DENIED: Dword = 5;
    const ERROR_FILE_NOT_FOUND: Dword = 2;
    const ERROR_PATH_NOT_FOUND: Dword = 3;
    const ERROR_BROKEN_PIPE: Dword = 109;
    const ERROR_NO_DATA: Dword = 232;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    // Protected DACL granting all access only to the owner
    // (SID S-1-3-4 "Owner Rights"); other users get no access.
    const SDDL_CURRENT_OWNER_ONLY: &str = "D:P(A;;GA;;;OW)";

    #[repr(C)]
    struct SecurityAttributes {
        length: Dword,
        descriptor: *mut c_void,
        inherit_handle: Bool,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: Dword,
            pipe_mode: Dword,
            max_instances: Dword,
            out_buffer_size: Dword,
            in_buffer_size: Dword,
            default_timeout: Dword,
            security_attributes: *mut SecurityAttributes,
        ) -> Handle;
        fn ConnectNamedPipe(handle: Handle, overlapped: *mut c_void) -> Bool;
        fn DisconnectNamedPipe(handle: Handle) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
        fn GetLastError() -> Dword;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn ReadFile(
            handle: Handle,
            buffer: *mut c_void,
            to_read: Dword,
            read: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn WriteFile(
            handle: Handle,
            buffer: *const c_void,
            to_write: Dword,
            written: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn FlushFileBuffers(handle: Handle) -> Bool;
        fn PeekNamedPipe(
            handle: Handle,
            buffer: *mut c_void,
            buffer_size: Dword,
            bytes_read: *mut Dword,
            total_available: *mut Dword,
            bytes_left: *mut Dword,
        ) -> Bool;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: Dword,
            descriptor: *mut *mut c_void,
            size: *mut Dword,
        ) -> Bool;
    }

    fn to_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn endpoint_in(directory: &Path) -> PathBuf {
        // Use SHA-256 (64 hex chars) instead of a non-cryptographic hash so
        // directory-path collisions in the shared pipe namespace are
        // computationally infeasible.
        let canonical = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        let mut key = canonical.to_string_lossy().replace('\\', "/").into_bytes();
        key.make_ascii_lowercase();
        PathBuf::from(format!(
            r"\\.\pipe\cutline-{}",
            crate::session::publish::sha256_hex(&key)
        ))
    }

    pub struct Stream {
        handle: isize,
        read_timeout: Option<Duration>,
    }

    impl Stream {
        fn from_handle(handle: Handle) -> Self {
            Self {
                handle: handle as isize,
                read_timeout: None,
            }
        }

        fn raw(&self) -> Handle {
            self.handle as Handle
        }

        /// Polling read timeout used by `serve_connection` to notice shutdown
        /// and by clients to enforce `TransportClient` timeouts. Windows pipe
        /// writes remain synchronous/blocking (documented, unverified here).
        pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.read_timeout = timeout;
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.raw());
            }
        }
    }

    impl Read for Stream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            let mut available: Dword = 0;
            let deadline = self.read_timeout.map(|timeout| Instant::now() + timeout);
            loop {
                let peeked = unsafe {
                    PeekNamedPipe(
                        self.raw(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut available,
                        std::ptr::null_mut(),
                    )
                };
                if peeked == 0 {
                    let code = unsafe { GetLastError() };
                    if code == ERROR_BROKEN_PIPE || code == ERROR_NO_DATA {
                        return Ok(0);
                    }
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                if available > 0 || deadline.is_none() {
                    break;
                }
                let Some(deadline) = deadline else {
                    break;
                };
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Windows 命名管道读取超时",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            let mut read: Dword = 0;
            let ok = unsafe {
                ReadFile(
                    self.raw(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len().min(Dword::MAX as usize) as Dword,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code == ERROR_BROKEN_PIPE || code == ERROR_NO_DATA {
                    return Ok(0);
                }
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            Ok(read as usize)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            let mut written: Dword = 0;
            let ok = unsafe {
                WriteFile(
                    self.raw(),
                    buffer.as_ptr().cast(),
                    buffer.len().min(Dword::MAX as usize) as Dword,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            let ok = unsafe { FlushFileBuffers(self.raw()) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            Ok(())
        }
    }

    fn create_pipe_instance(name: &[u16], first: bool) -> io::Result<Stream> {
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let sddl = to_wide(SDDL_CURRENT_OWNER_ONLY);
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as Dword,
            descriptor,
            inherit_handle: 0,
        };
        let open_mode = PIPE_ACCESS_DUPLEX
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &mut attributes,
            )
        };
        let error = if handle == INVALID_HANDLE_VALUE {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        unsafe {
            LocalFree(descriptor);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(Stream::from_handle(handle)),
        }
    }

    pub struct Listener {
        name: Vec<u16>,
        pending: Option<Stream>,
    }

    impl Listener {
        pub fn accept(&mut self) -> io::Result<Stream> {
            loop {
                let stream = match self.pending.take() {
                    Some(stream) => stream,
                    None => create_pipe_instance(&self.name, false)?,
                };
                let ok = unsafe { ConnectNamedPipe(stream.raw(), std::ptr::null_mut()) };
                if ok != 0 {
                    return Ok(stream);
                }
                let code = unsafe { GetLastError() };
                if code == ERROR_PIPE_CONNECTED {
                    return Ok(stream);
                }
                if code == ERROR_NO_DATA {
                    // Client connected and then disconnected before the
                    // handshake completed. Drop this instance and keep
                    // accepting instead of treating it as a fatal error.
                    drop(stream);
                    continue;
                }
                return Err(io::Error::from_raw_os_error(code as i32));
            }
        }
    }

    pub fn bind(
        directory: &Path,
        config: &TransportConfig,
    ) -> Result<(Listener, PathBuf), TransportError> {
        validate_config(config)?;
        let metadata = fs::symlink_metadata(directory).map_err(|source| TransportError::Io {
            operation: "检查传输目录",
            path: Some(directory.to_path_buf()),
            source,
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            return Err(TransportError::EndpointUnsafe {
                path: directory.to_path_buf(),
                reason: "传输目录必须是普通目录".into(),
            });
        }
        let endpoint = endpoint_in(directory);
        let name = to_wide(&endpoint.to_string_lossy());
        let first = create_pipe_instance(&name, true).map_err(|error| match error.raw_os_error() {
            Some(code) if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_PIPE_BUSY as i32 => {
                TransportError::EndpointBusy {
                    path: endpoint.clone(),
                }
            }
            _ => TransportError::Io {
                operation: "创建 Windows 命名管道",
                path: Some(endpoint.clone()),
                source: error,
            },
        })?;
        Ok((
            Listener {
                name,
                pending: Some(first),
            },
            endpoint,
        ))
    }

    pub fn connect_stream(
        endpoint: &Path,
        timeout: Duration,
    ) -> Result<Stream, TransportError> {
        if timeout.is_zero() {
            return Err(TransportError::InvalidConfig(
                "连接超时必须大于 0".into(),
            ));
        }
        let started = Instant::now();
        loop {
            match fs::OpenOptions::new().read(true).write(true).open(endpoint) {
                Ok(file) => {
                    // `into_raw_handle` transfers ownership of the pipe handle.
                    let raw = file.into_raw_handle();
                    let mut stream = Stream::from_handle(raw as Handle);
                    stream.set_read_timeout(Some(timeout));
                    return Ok(stream);
                }
                Err(error) => {
                    let raw = error.raw_os_error().unwrap_or(0) as Dword;
                    if matches!(
                        raw,
                        ERROR_PIPE_BUSY | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND
                    ) {
                        let elapsed = started.elapsed();
                        if elapsed >= timeout {
                            if raw == ERROR_PIPE_BUSY {
                                return Err(TransportError::Timeout {
                                    operation: "connect",
                                    timeout_ms: timeout.as_millis() as u64,
                                });
                            }
                            return Err(TransportError::ServerUnavailable {
                                endpoint: endpoint.to_path_buf(),
                                reason: error.to_string(),
                            });
                        }
                        let remaining = timeout - elapsed;
                        thread::sleep(Duration::from_millis(10).min(remaining));
                        continue;
                    }
                    if raw == ERROR_ACCESS_DENIED {
                        return Err(TransportError::ServerUnavailable {
                            endpoint: endpoint.to_path_buf(),
                            reason: error.to_string(),
                        });
                    }
                    return Err(TransportError::Io {
                        operation: "连接 Windows 命名管道",
                        path: Some(endpoint.to_path_buf()),
                        source: error,
                    });
                }
            }
        }
    }

    pub fn shutdown_write(_stream: &Stream) -> Result<(), TransportError> {
        // Windows named pipes do not expose a portable write half-close.
        Ok(())
    }

    pub fn set_read_timeout(stream: &mut Stream, timeout: Option<Duration>) -> io::Result<()> {
        stream.set_read_timeout(timeout);
        Ok(())
    }

    pub fn set_write_timeout(_stream: &mut Stream, _timeout: Option<Duration>) -> io::Result<()> {
        // Static/unverified Windows branch: named-pipe writes remain blocking.
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Platform-independent client (over the platform stream)
// ---------------------------------------------------------------------------

#[cfg(any(unix, windows))]
mod client_impl {
    use super::*;
    #[cfg(unix)]
    use super::unix_backend as backend;
    #[cfg(windows)]
    use super::windows_backend as backend;

    pub struct TransportClient {
        stream: backend::Stream,
        endpoint: PathBuf,
        timeout: Duration,
        max_response_bytes: usize,
        next_id: u64,
        buffer: Vec<u8>,
    }

    impl fmt::Debug for TransportClient {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("TransportClient")
                .field("endpoint", &self.endpoint)
                .field("timeout", &self.timeout)
                .finish()
        }
    }

    impl TransportClient {
        pub fn connect(directory: &Path) -> Result<Self, TransportError> {
            Self::connect_with_timeout(directory, DEFAULT_CLIENT_TIMEOUT)
        }

        pub fn connect_with_timeout(
            directory: &Path,
            timeout: Duration,
        ) -> Result<Self, TransportError> {
            let endpoint = backend::endpoint_in(directory);
            let stream = backend::connect_stream(&endpoint, timeout)?;
            Ok(Self {
                stream,
                endpoint,
                timeout,
                max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
                next_id: 1,
                buffer: Vec::new(),
            })
        }

        pub fn endpoint(&self) -> &Path {
            &self.endpoint
        }

        /// Change the per-request wall-clock budget used by subsequent
        /// requests on this client. Used by owner discovery to pass the
        /// remaining absolute discovery deadline into ping/locate/inspect.
        pub fn set_timeout(&mut self, timeout: Duration) -> Result<(), TransportError> {
            if timeout.is_zero() {
                return Err(TransportError::InvalidConfig(
                    "请求超时必须大于 0".into(),
                ));
            }
            self.timeout = timeout;
            Ok(())
        }

        pub fn request(&mut self, method: &str, params: Value) -> Result<RpcResponse, TransportError> {
            let id = RequestId::Number(self.next_id);
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            self.request_with_id(id, method, params)
        }

        pub fn request_with_id(
            &mut self,
            id: RequestId,
            method: &str,
            params: Value,
        ) -> Result<RpcResponse, TransportError> {
            if !valid_method(method) {
                return Err(TransportError::InvalidRequest(format!(
                    "method 必须是 1..={MAX_METHOD_LEN} 字节的 ASCII 标识符"
                )));
            }
            if let RequestId::String(text) = &id
                && !valid_request_id_string(text)
            {
                return Err(TransportError::InvalidRequest(format!(
                    "id 字符串必须非空、无控制字符、无首尾空白且不超过 {MAX_REQUEST_ID_LEN} 字节"
                )));
            }
            let request = RpcRequest {
                id: id.clone(),
                method: method.to_string(),
                params,
            };
            let mut line = serde_json::to_vec(&json!({
                "id": request.id,
                "method": request.method,
                "params": request.params,
            }))
            .map_err(|error| TransportError::InvalidRequest(format!("无法序列化请求：{error}")))?;
            line.push(b'\n');
            let deadline = Instant::now() + self.timeout;
            self.write_all_until(&line, deadline)?;
            let response_line = self.read_line_until(deadline)?;
            let response = parse_response_line(&response_line).map_err(|message| {
                TransportError::Protocol { message }
            })?;
            if response.id.as_ref() != Some(&id) {
                return Err(TransportError::Protocol {
                    message: format!(
                        "响应 id {:?} 与请求 id {} 不一致",
                        response.id, id
                    ),
                });
            }
            Ok(response)
        }

        pub fn call(&mut self, method: &str, params: Value) -> Result<Value, TransportError> {
            let response = self.request(method, params)?;
            match response.reply {
                RpcReply::Ok(value) => Ok(value),
                RpcReply::Error(error) => Err(TransportError::Rpc { error }),
            }
        }

        pub fn ping(&mut self) -> Result<Value, TransportError> {
            self.call("ping", Value::Null)
        }

        pub fn shutdown_write(&self) -> Result<(), TransportError> {
            backend::shutdown_write(&self.stream)
        }

        fn timeout_error(&self, operation: &'static str) -> TransportError {
            TransportError::Timeout {
                operation,
                timeout_ms: self.timeout.as_millis() as u64,
            }
        }

        fn set_stream_timeout(
            &mut self,
            operation: &'static str,
            timeout: Option<Duration>,
        ) -> Result<(), TransportError> {
            let result = if operation == "write" {
                backend::set_write_timeout(&mut self.stream, timeout)
            } else {
                backend::set_read_timeout(&mut self.stream, timeout)
            };
            result.map_err(|source| TransportError::Io {
                operation: "设置本地传输超时",
                path: Some(self.endpoint.clone()),
                source,
            })
        }

        fn write_all_until(
            &mut self,
            bytes: &[u8],
            deadline: Instant,
        ) -> Result<(), TransportError> {
            let mut offset = 0usize;
            while offset < bytes.len() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(self.timeout_error("write"));
                }
                let wait = remaining.max(Duration::from_millis(1));
                self.set_stream_timeout("write", Some(wait))?;
                match self.stream.write(&bytes[offset..]) {
                    Ok(0) => {
                        return Err(TransportError::Disconnected {
                            endpoint: self.endpoint.clone(),
                        });
                    }
                    Ok(written) => offset += written,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if is_timeout_error(&error) => {
                        if Instant::now() >= deadline {
                            return Err(self.timeout_error("write"));
                        }
                        continue;
                    }
                    Err(error) => return Err(self.map_io_error(error, "write")),
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.timeout_error("write"));
            }
            self.set_stream_timeout("write", Some(remaining.max(Duration::from_millis(1))))?;
            match self.stream.flush() {
                Ok(()) => Ok(()),
                Err(error) if is_timeout_error(&error) => Err(self.timeout_error("write")),
                Err(error) => Err(self.map_io_error(error, "write")),
            }
        }

        fn read_line_until(&mut self, deadline: Instant) -> Result<Vec<u8>, TransportError> {
            loop {
                if let Some(position) = self.buffer.iter().position(|&byte| byte == b'\n') {
                    if position > self.max_response_bytes {
                        return Err(TransportError::Protocol {
                            message: format!(
                                "响应行超过 {} 字节上限",
                                self.max_response_bytes
                            ),
                        });
                    }
                    let mut line: Vec<u8> = self.buffer.drain(..=position).collect();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(line);
                }
                if self.buffer.len() > self.max_response_bytes {
                    return Err(TransportError::Protocol {
                        message: format!("响应行超过 {} 字节上限", self.max_response_bytes),
                    });
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(self.timeout_error("read"));
                }
                let wait = remaining.max(Duration::from_millis(1));
                self.set_stream_timeout("read", Some(wait))?;
                let mut chunk = [0u8; MAX_IO_CHUNK];
                match self.stream.read(&mut chunk) {
                    Ok(0) => {
                        if self.buffer.is_empty() {
                            return Err(TransportError::Disconnected {
                                endpoint: self.endpoint.clone(),
                            });
                        }
                        return Err(TransportError::Protocol {
                            message: "连接在完整响应行之前关闭".into(),
                        });
                    }
                    Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if is_timeout_error(&error) => {
                        if Instant::now() >= deadline {
                            return Err(self.timeout_error("read"));
                        }
                        continue;
                    }
                    Err(error) => return Err(self.map_io_error(error, "read")),
                }
            }
        }

        fn map_io_error(&self, error: io::Error, operation: &'static str) -> TransportError {
            if is_timeout_error(&error) {
                return self.timeout_error(operation);
            }
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::WriteZero
            ) {
                return TransportError::Disconnected {
                    endpoint: self.endpoint.clone(),
                };
            }
            TransportError::Io {
                operation,
                path: Some(self.endpoint.clone()),
                source: error,
            }
        }
    }
}

#[cfg(any(unix, windows))]
pub use client_impl::TransportClient;

#[cfg(not(any(unix, windows)))]
#[derive(Debug)]
pub struct TransportClient {
    _private: (),
}

#[cfg(not(any(unix, windows)))]
impl TransportClient {
    pub fn connect(_directory: &Path) -> Result<Self, TransportError> {
        Err(TransportError::Unsupported {
            platform: std::env::consts::OS,
        })
    }

    pub fn connect_with_timeout(
        _directory: &Path,
        _timeout: Duration,
    ) -> Result<Self, TransportError> {
        Err(TransportError::Unsupported {
            platform: std::env::consts::OS,
        })
    }
}

// ---------------------------------------------------------------------------
// LocalTransport (server)
// ---------------------------------------------------------------------------

pub struct LocalTransport {
    #[cfg(unix)]
    listener: Option<unix_backend::Listener>,
    #[cfg(windows)]
    listener: Option<windows_backend::Listener>,
    endpoint: PathBuf,
    #[cfg(unix)]
    identity: Option<unix_backend::EndpointIdentity>,
    config: TransportConfig,
    shutdown: TransportShutdown,
}

impl fmt::Debug for LocalTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalTransport")
            .field("endpoint", &self.endpoint)
            .field("config", &self.config)
            .finish()
    }
}

impl LocalTransport {
    pub fn bind(directory: &Path) -> Result<Self, TransportError> {
        Self::bind_with_config(directory, TransportConfig::default())
    }

    pub fn bind_with_config(
        directory: &Path,
        config: TransportConfig,
    ) -> Result<Self, TransportError> {
        #[cfg(unix)]
        {
            let (listener, endpoint, identity) = unix_backend::bind(directory, &config)?;
            Ok(Self {
                listener: Some(listener),
                endpoint,
                identity: Some(identity),
                config,
                shutdown: TransportShutdown::new(),
            })
        }
        #[cfg(windows)]
        {
            let (listener, endpoint) = windows_backend::bind(directory, &config)?;
            Ok(Self {
                listener: Some(listener),
                endpoint,
                config,
                shutdown: TransportShutdown::new(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (directory, config);
            Err(TransportError::Unsupported {
                platform: std::env::consts::OS,
            })
        }
    }

    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    pub fn shutdown_handle(&self) -> TransportShutdown {
        self.shutdown.clone()
    }

    pub fn serve<F>(self, handler: F) -> Result<(), TransportError>
    where
        F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let shutdown = self.shutdown_handle();
        self.serve_until(handler, shutdown)
    }

    #[cfg(unix)]
    pub fn serve_until<F>(
        mut self,
        handler: F,
        shutdown: TransportShutdown,
    ) -> Result<(), TransportError>
    where
        F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let config = Arc::new(self.config.clone());
        let mut connections: Vec<(
            thread::JoinHandle<()>,
            Option<unix_backend::Stream>,
            Arc<AtomicBool>,
        )> = Vec::new();
        let mut retired: Vec<thread::JoinHandle<()>> = Vec::new();
        let mut accept_error: Option<TransportError> = None;
        let Some(listener) = self.listener.take() else {
            return Err(TransportError::Io {
                operation: "接受本地传输连接",
                path: Some(self.endpoint.clone()),
                source: io::Error::new(io::ErrorKind::NotConnected, "传输服务已经启动或已关闭"),
            });
        };

        loop {
            if shutdown.is_shutdown() {
                break;
            }
            connections.retain(|(handle, _, _)| !handle.is_finished());
            retired.retain(|handle| !handle.is_finished());
            match listener.accept() {
                Ok((stream, _address)) => {
                    if connections.len() >= MAX_CONNECTIONS {
                        // Keep accepting so a new legitimate client is not
                        // starved behind idle/slow-read occupants: evict the
                        // oldest connection that is not inside a handler call
                        // (idle, partial-request or response-write phase).
                        let victim = connections
                            .iter()
                            .position(|(_, control, busy)| {
                                control.is_some() && !busy.load(Ordering::SeqCst)
                            });
                        if let Some(index) = victim {
                            let (handle, control, _) = connections.remove(index);
                            if let Some(control) = control {
                                let _ = control.shutdown(std::net::Shutdown::Both);
                            }
                            retired.push(handle);
                        } else {
                            // No control handle available to reclaim a slot.
                            drop(stream);
                            continue;
                        }
                    }
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let _ = stream.set_read_timeout(Some(CONNECTION_READ_POLL_INTERVAL));
                    let _ = stream.set_write_timeout(Some(CONNECTION_WRITE_TIMEOUT));
                    let control = stream.try_clone().ok();
                    let in_handler = Arc::new(AtomicBool::new(false));
                    let handler_state = in_handler.clone();
                    let handler = handler.clone();
                    let config = config.clone();
                    let shutdown = shutdown.clone();
                    connections.push((
                        thread::spawn(move || {
                            let _ = serve_connection_with_state(
                                stream,
                                handler,
                                config,
                                shutdown,
                                handler_state,
                            );
                        }),
                        control,
                        in_handler,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    accept_error = Some(TransportError::Io {
                        operation: "接受本地传输连接",
                        path: Some(self.endpoint.clone()),
                        source,
                    });
                    // Wake active/idle connection threads before joining them so
                    // a fatal accept error can never hang on an idle client.
                    shutdown.shutdown();
                    break;
                }
            }
        }

        // Keep the socket inode alive through the identity check. Closing first
        // could let a concurrent rebind reuse its number before cleanup.
        self.cleanup_endpoint();
        drop(listener);
        // Force-close active sockets (including a slow reader blocked in a
        // synchronous response write) so graceful shutdown does not wait for
        // the per-connection write timeout.
        for (_, control, _) in &connections {
            if let Some(stream) = control {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        for (handle, _, _) in connections {
            let _ = handle.join();
        }
        for handle in retired {
            let _ = handle.join();
        }
        match accept_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[cfg(windows)]
    pub fn serve_until<F>(
        mut self,
        handler: F,
        shutdown: TransportShutdown,
    ) -> Result<(), TransportError>
    where
        F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let config = Arc::new(self.config.clone());
        let mut connections: Vec<(thread::JoinHandle<()>, Arc<AtomicBool>)> = Vec::new();
        let Some(mut listener) = self.listener.take() else {
            return Err(TransportError::Io {
                operation: "接受本地传输连接",
                path: Some(self.endpoint.clone()),
                source: io::Error::new(io::ErrorKind::NotConnected, "传输服务已经启动或已关闭"),
            });
        };
        let endpoint = self.endpoint.clone();
        let wake_flag = shutdown.clone();
        let wake_endpoint = endpoint.clone();
        let done = Arc::new(AtomicBool::new(false));
        let wake_done = done.clone();
        let wake = thread::spawn(move || {
            while !wake_done.load(Ordering::SeqCst) {
                if wake_flag.is_shutdown() {
                    // Retry until the accept loop has a pipe instance waiting
                    // or has recorded that it exited (`done`).
                    while !wake_done.load(Ordering::SeqCst) {
                        if fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&wake_endpoint)
                            .is_ok()
                        {
                            return;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let mut accept_error = None;
        loop {
            if shutdown.is_shutdown() {
                break;
            }
            connections.retain(|(handle, _)| !handle.is_finished());
            if connections.len() >= MAX_CONNECTIONS {
                thread::sleep(ACCEPT_POLL_INTERVAL);
                continue;
            }
            match listener.accept() {
                Ok(mut stream) => {
                    if shutdown.is_shutdown() {
                        break;
                    }
                    // Poll read timeout mirrors the Unix connection loop so
                    // `serve_connection_with_state` notices the shutdown flag
                    // and the connection idle deadline exits idle clients.
                    stream.set_read_timeout(Some(CONNECTION_READ_POLL_INTERVAL));
                    let in_handler = Arc::new(AtomicBool::new(false));
                    let handler_state = in_handler.clone();
                    let handler = handler.clone();
                    let config = config.clone();
                    let shutdown = shutdown.clone();
                    connections.push((
                        thread::spawn(move || {
                            let _ = serve_connection_with_state(
                                stream,
                                handler,
                                config,
                                shutdown,
                                handler_state,
                            );
                        }),
                        in_handler,
                    ));
                }
                Err(source) => {
                    accept_error = Some(TransportError::Io {
                        operation: "接受 Windows 命名管道连接",
                        path: Some(endpoint.clone()),
                        source,
                    });
                    // Fatal accept failure: mark shutdown so registered
                    // connection threads observe it and can be joined instead
                    // of being silently detached.
                    shutdown.shutdown();
                    break;
                }
            }
        }
        done.store(true, Ordering::SeqCst);
        let _ = wake.join();
        drop(listener);
        // Join every registered connection thread. Idle readers wake within
        // CONNECTION_READ_POLL_INTERVAL via PeekNamedPipe polling; a handler
        // blocked in a synchronous pipe write can still delay shutdown (known
        // Windows limitation, not exercised on macOS).
        for (handle, _) in connections {
            let _ = handle.join();
        }
        match accept_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub fn serve_until<F>(
        self,
        handler: F,
        shutdown: TransportShutdown,
    ) -> Result<(), TransportError>
    where
        F: Fn(&RpcRequest) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let _ = (handler, shutdown);
        Err(TransportError::Unsupported {
            platform: std::env::consts::OS,
        })
    }

    #[cfg(unix)]
    fn cleanup_endpoint(&mut self) {
        unix_backend::cleanup_endpoint(&self.endpoint, &mut self.identity);
    }

    #[cfg(not(unix))]
    fn cleanup_endpoint(&mut self) {}
}

impl Drop for LocalTransport {
    fn drop(&mut self) {
        self.cleanup_endpoint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_parsing_validates_envelope_and_keeps_id_for_errors() {
        let request = parse_request_line(br#"{"id":"r-1","method":"inspect","params":{"a":1}}"#)
            .expect("valid request");
        assert_eq!(request.id, RequestId::String("r-1".into()));
        assert_eq!(request.method, "inspect");
        assert_eq!(request.params, json!({"a": 1}));

        let default_params = parse_request_line(br#"{"id":7,"method":"ping"}"#).expect("ping");
        assert_eq!(default_params.id, RequestId::Number(7));
        assert_eq!(default_params.params, Value::Null);

        let (id, error) = parse_request_line(b"   ").expect_err("empty line");
        assert_eq!(id, None);
        assert_eq!(error.code, "empty_request");

        let (id, error) = parse_request_line(b"{broken").expect_err("bad json");
        assert_eq!(id, None);
        assert_eq!(error.code, "invalid_json");

        let (id, error) = parse_request_line(br#"{"id":3,"method":"inspect","extra":true}"#)
            .expect_err("unknown field");
        assert_eq!(id, Some(RequestId::Number(3)));
        assert_eq!(error.code, "invalid_request");

        let (id, error) = parse_request_line(br#"{"method":"ping"}"#).expect_err("missing id");
        assert_eq!(id, None);
        assert_eq!(error.code, "invalid_request");

        for bad_method in ["", "1ping", "has space", "new\nline"] {
            let line = json!({"id": 1, "method": bad_method}).to_string();
            let (id, error) = parse_request_line(line.as_bytes()).expect_err("bad method");
            assert_eq!(id, Some(RequestId::Number(1)));
            assert_eq!(error.code, "invalid_request");
        }
    }

    #[test]
    fn response_roundtrip_and_invalid_shapes_are_rejected() {
        let ok = RpcResponse {
            id: Some(RequestId::Number(9)),
            reply: RpcReply::Ok(json!({"pong": true})),
        };
        let line = encode_response_line(&ok, 1024);
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(&line[..line.len() - 1], br#"{"id":9,"ok":true,"result":{"pong":true}}"#);
        assert_eq!(parse_response_line(&line[..line.len() - 1]).expect("parse ok"), ok);

        let error = RpcResponse {
            id: None,
            reply: RpcReply::Error(RpcError::new("invalid_json", "bad")),
        };
        let line = encode_response_line(&error, 1024);
        assert_eq!(
            parse_response_line(&line[..line.len() - 1]).expect("parse error"),
            error
        );

        let oversized = encode_response_line(&ok, 20);
        let parsed = parse_response_line(&oversized[..oversized.len() - 1]).expect("fallback");
        assert_eq!(parsed.error().map(|error| error.code.as_str()), Some("response_too_large"));

        assert_eq!(
            parse_response_line(br#"{"id":1,"ok":true,"result":1,"extra":2}"#).expect_err("extra"),
            "成功响应必须恰好包含 id、ok、result"
        );
        assert!(parse_response_line(br#"{"id":1,"ok":false,"error":{"code":"BAD","message":"x"}}"#).is_err());
        assert!(parse_response_line(br#"{"id":1,"ok":false,"error":{"code":"bad","message":"x","extra":1}}"#).is_err());
    }

    #[test]
    fn line_framing_handles_fragments_multiple_lines_and_limit() {
        let mut pending = Vec::new();
        assert!(matches!(next_line(&mut pending, 8), LineStatus::NeedMore));
        pending.extend_from_slice(b"ping\npi");
        match next_line(&mut pending, 8) {
            LineStatus::Line(line) => assert_eq!(line, b"ping"),
            _ => panic!("expected first line"),
        }
        assert_eq!(pending, b"pi");
        pending.extend_from_slice(b"ng\r\n");
        match next_line(&mut pending, 8) {
            LineStatus::Line(line) => assert_eq!(line, b"ping"),
            _ => panic!("expected second line"),
        }
        assert!(pending.is_empty());
        pending.extend_from_slice(b"123456789");
        assert!(matches!(next_line(&mut pending, 8), LineStatus::TooLong));
        let mut exact = b"12345678\n".to_vec();
        assert!(matches!(next_line(&mut exact, 8), LineStatus::Line(_)));
    }

    #[test]
    fn ping_and_handler_dispatch_are_structured() {
        let handler = |request: &RpcRequest| -> Result<Value, RpcError> {
            match request.method.as_str() {
                "echo" => Ok(request.params.clone()),
                _ => Err(RpcError::new("unknown_method", "未知方法")),
            }
        };
        let ping = handle_request(
            RpcRequest {
                id: RequestId::Number(1),
                method: "ping".into(),
                params: Value::Null,
            },
            &handler,
        );
        assert_eq!(ping.result(), Some(&json!({"pong": true})));
        let unknown = handle_request(
            RpcRequest {
                id: RequestId::String("x".into()),
                method: "missing".into(),
                params: Value::Null,
            },
            &handler,
        );
        assert_eq!(unknown.error().map(|error| error.code.as_str()), Some("unknown_method"));
        let bad_handler = |_request: &RpcRequest| -> Result<Value, RpcError> {
            Err(RpcError {
                code: "NOT VALID".into(),
                message: "x".into(),
            })
        };
        let sanitized = handle_request(
            RpcRequest {
                id: RequestId::Number(2),
                method: "x".into(),
                params: Value::Null,
            },
            &bad_handler,
        );
        assert_eq!(sanitized.error().map(|error| error.code.as_str()), Some("handler_error"));
    }

    #[test]
    fn duplicate_top_level_keys_are_rejected_but_nested_duplicates_stay_json() {
        for line in [
            br#"{"id":1,"id":2,"method":"ping"}"#.as_slice(),
            br#"{"id":3,"method":"ping","method":"echo"}"#.as_slice(),
            br#"{"id":4,"method":"ping","params":{},"params":null}"#.as_slice(),
            br#"{"id":5,"method":"ping","i\u0064":6}"#.as_slice(),
            br#"{"id":7,"method":"ping","extra":1,"extra":2}"#.as_slice(),
        ] {
            let (id, error) =
                parse_request_line(line).expect_err("duplicate top-level key must be rejected");
            assert_eq!(id, None, "duplicate keys make id ambiguous");
            assert_eq!(error.code, "invalid_request");
            assert!(
                error.message.contains("重复"),
                "unexpected message: {}",
                error.message
            );
        }
        let nested_object = parse_request_line(
            br#"{"id":8,"method":"echo","params":{"a":1,"a":2}}"#,
        )
        .expect("nested duplicate keys keep normal JSON semantics");
        assert_eq!(nested_object.params, json!({"a": 2}));
        let nested_array = parse_request_line(
            br#"{"id":9,"method":"echo","params":[{"x":1,"x":2}]}"#,
        )
        .expect("duplicates inside arrays keep normal JSON semantics");
        assert_eq!(nested_array.params, json!([{"x": 2}]));
    }

    #[test]
    fn rpc_error_new_truncates_long_cjk_messages_by_bytes_on_char_boundaries() {
        let error = RpcError::new("long_message", "中".repeat(200));
        assert_eq!(error.message.len(), 510, "170 CJK chars fit in 512 bytes");
        assert!(error.message.chars().all(|character| character == '中'));
        assert!(valid_error_message(&error.message));

        let handler = |_request: &RpcRequest| -> Result<Value, RpcError> {
            Err(RpcError::new("long_message", "中".repeat(200)))
        };
        let response = handle_request(
            RpcRequest {
                id: RequestId::Number(1),
                method: "x".into(),
                params: Value::Null,
            },
            &handler,
        );
        let returned = response.error().expect("structured error");
        assert_eq!(returned.code, "long_message", "must not downgrade to handler_error");
        assert_eq!(returned.message.len(), 510);
        assert!(valid_error_message(&returned.message));

        let boundary = RpcError::new("mixed", format!("{}中", "a".repeat(511)));
        assert_eq!(boundary.message.len(), 511);
        assert_eq!(boundary.message, "a".repeat(511));
        let mixed = RpcError::new("mixed", format!("{}中尾", "a".repeat(510)));
        assert_eq!(mixed.message.len(), 510);
        assert!(valid_error_message(&mixed.message));

        let all_control = RpcError::new("empty", "\u{0007}\n\t".repeat(200));
        assert!(valid_error_message(&all_control.message));
        assert!(all_control.message.len() <= MAX_ERROR_MESSAGE_LEN);
    }

    #[test]
    fn handler_panic_becomes_structured_handler_error() {
        let panicking = |_request: &RpcRequest| -> Result<Value, RpcError> {
            panic!("模拟 handler 崩溃");
        };
        let response = handle_request(
            RpcRequest {
                id: RequestId::String("panic-id".into()),
                method: "boom".into(),
                params: Value::Null,
            },
            &panicking,
        );
        assert_eq!(response.id, Some(RequestId::String("panic-id".into())));
        assert_eq!(
            response.error().map(|error| error.code.as_str()),
            Some("handler_error")
        );
        assert!(response.error().is_some_and(|error| !error.message.is_empty()));
    }

    #[cfg(unix)]
    #[test]
    fn connection_thread_exits_when_shutdown_set_while_idle() {
        use std::os::unix::net::UnixStream;
        let (server_stream, _client_stream) = UnixStream::pair().expect("socket pair");
        server_stream
            .set_read_timeout(Some(CONNECTION_READ_POLL_INTERVAL))
            .expect("set read timeout");
        let shutdown = TransportShutdown::new();
        let thread_shutdown = shutdown.clone();
        let config = Arc::new(TransportConfig::default());
        let handler = Arc::new(|_request: &RpcRequest| -> Result<Value, RpcError> {
            Ok(Value::Null)
        });
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = serve_connection(server_stream, handler, config, thread_shutdown);
            let _ = done_sender.send(());
        });
        thread::sleep(Duration::from_millis(20));
        shutdown.shutdown();
        done_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("idle connection thread must exit after shutdown flag is set");
        handle.join().expect("join connection thread");
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_is_prompt_with_slow_reader_blocked_in_large_write() {
        use std::{
            io::Write as _,
            os::unix::{
                fs::PermissionsExt,
                net::UnixStream,
            },
            sync::mpsc,
            time::Instant,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let channel = temp.path().join("owner");
        fs::create_dir_all(&channel).expect("channel dir");
        fs::set_permissions(&channel, fs::Permissions::from_mode(0o700)).expect("chmod");
        let config = TransportConfig {
            max_request_bytes: 64 * 1024,
            max_response_bytes: 8 * 1024 * 1024,
        };
        let transport = LocalTransport::bind_with_config(&channel, config).expect("bind transport");
        let endpoint = transport.endpoint().to_path_buf();
        let shutdown = transport.shutdown_handle();
        let serve_shutdown = shutdown.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let large = "x".repeat(4 * 1024 * 1024);
        let serve = thread::spawn(move || {
            let handler = move |_request: &RpcRequest| -> Result<Value, RpcError> {
                Ok(Value::String(large.clone()))
            };
            let result = transport.serve_until(handler, serve_shutdown);
            let _ = done_tx.send(result);
        });
        let mut client = UnixStream::connect(&endpoint).expect("raw client connect");
        client
            .write_all(b"{\"id\":1,\"method\":\"big\"}\n")
            .expect("write request");
        client.set_nonblocking(true).expect("nonblocking read");
        let started = Instant::now();
        let mut first_byte = false;
        while started.elapsed() < Duration::from_secs(3) {
            let mut byte = [0u8; 1];
            match client.read(&mut byte) {
                Ok(read) if read > 0 => {
                    first_byte = true;
                    break;
                }
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        assert!(first_byte, "server should have started writing the large response");
        // Client stops reading here; the server write is blocked behind the
        // socket buffers. Shutdown must close the active socket promptly rather
        // than waiting for the connection write timeout.
        let shutdown_started = Instant::now();
        shutdown.shutdown();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("serve_until must finish promptly with slow reader")
            .expect("serve result");
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(1),
            "shutdown blocked by slow reader for {:?}",
            shutdown_started.elapsed()
        );
        serve.join().expect("join serve thread");
        assert!(!endpoint.exists());
    }
}
