//! Stdio MCP server: JSON-RPC 2.0 over newline-delimited stdin/stdout.
//!
//! stdout carries protocol JSON only. Diagnostics are written to stderr and are
//! silent unless `--verbose` is passed. Requests are dispatched concurrently
//! (multiple in-flight ids); `notifications/cancelled` marks and cancels a
//! running request id, suppresses its response, and cleans up the in-flight
//! registry. Panics inside request handlers or jobs are caught and mapped to
//! structured failures. EOF cancels/aborts active jobs first (releasing any
//! held store gate), then finishes already-received requests and exits 0.
//!
//! JSON-RPC behavior:
//! - Objects without `id` never produce responses (including malformed ones).
//! - Objects with `id` get `-32600`/`-32602` errors when invalid.
//! - JSON parse failures get `-32700` with `id: null`.
//! - Batch arrays are accepted only after `initialize` negotiates
//!   `2025-03-26` or `2024-11-05`; empty/invalid batches are `-32600`.
//!
//! Resource boundaries and known limits:
//! - Input line, output line, job result and job table are bounded (see
//!   [`TransportConfig`]). Output limits measure compact JSON value bytes and
//!   exclude the trailing newline.
//! - Batch element count, total in-flight request count and the stdout queue
//!   currently have no aggregate cap; capacity hardening is deferred.
//! - Panic catching keeps stdout pure protocol JSON and returns structured
//!   errors/failed jobs, but Rust's default panic hook can still write panic
//!   text to stderr.
//! - Quiet/verbose process diagnostics are task-local to the request task;
//!   independent `tokio::spawn` jobs do not inherit the scope.

use std::{
    collections::HashMap,
    io::{self, Read as _, Write as _},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    task::{Context, Poll},
};

use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::mcp::{
    catch_unwind_future,
    jobs::JobManager,
    protocol::{self, ParsedItem, RpcError},
    tools::{self, ApplicationHandler, ToolCall, ToolError, ToolHandler},
};

pub use crate::mcp::jobs::{DEFAULT_MAX_JOB_RESULT_BYTES, DEFAULT_MAX_JOBS};

/// Maximum accepted stdin line size (excluding the trailing newline): 2 MiB.
/// Larger lines are discarded without buffering past the limit and receive a
/// single structured `-32600` error with `id: null`.
pub const DEFAULT_MAX_INPUT_LINE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum serialized stdout protocol JSON value size: 32 MiB, measured in
/// compact JSON bytes excluding the trailing newline. Larger responses are
/// replaced with a structured `-32603` error.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

/// Transport/resource limits for one MCP server session. Tests can inject
/// smaller values with [`McpServer::with_handler_and_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportConfig {
    pub max_input_line_bytes: usize,
    pub max_output_bytes: usize,
    pub max_job_result_bytes: usize,
    pub max_jobs: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_input_line_bytes: DEFAULT_MAX_INPUT_LINE_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_job_result_bytes: DEFAULT_MAX_JOB_RESULT_BYTES,
            max_jobs: DEFAULT_MAX_JOBS,
        }
    }
}

const INSTRUCTIONS: &str = "Cutline local stdio MCP server. Tools: project_open, project_locate, inspect_project, export_timeline, job_status, job_cancel. project_open opens/creates a project and syncs its workspace (may import/normalize media and generate poster/cover files) without creating a timeline revision; project_locate, inspect_project and export_timeline are read-only for timeline content (Store open still uses the data-dir lock and existing interrupted-turn recovery). export_timeline returns FCPXML 1.10 or SRT text only (no files written; Final Cut Pro import unverified). No dedicated import_media, transcription, editing or preview tools are exposed. The data directory is fixed at server startup (--data / CUTLINE_DATA / ./data) and tool arguments cannot override it. Batch JSON-RPC arrays are accepted after negotiating protocol version 2025-03-26 or 2024-11-05.";

struct RequestControl {
    cancel: CancellationToken,
    cancelled: AtomicBool,
}

impl RequestControl {
    fn new() -> Self {
        Self { cancel: CancellationToken::new(), cancelled: AtomicBool::new(false) }
    }

    fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Drop guard guaranteeing an in-flight request id is removed regardless of
/// success, error, cancellation, panic unwinding or task abort.
struct InflightGuard {
    server: Arc<McpServer>,
    key: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        lock(&self.server.inflight).remove(&self.key);
    }
}

pub struct McpServer {
    handler: Arc<dyn ToolHandler>,
    jobs: Arc<JobManager>,
    inflight: Mutex<HashMap<String, Arc<RequestControl>>>,
    protocol_version: Mutex<Option<String>>,
    config: TransportConfig,
}

impl McpServer {
    /// Production server backed by the shared application layer and a fixed
    /// data directory.
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_handler(Arc::new(ApplicationHandler::new(data_dir)))
    }

    /// Construct a server with an injected tool handler (used by tests to
    /// control slow tasks and cancellation without adding CLI backdoors).
    pub fn with_handler(handler: Arc<dyn ToolHandler>) -> Self {
        Self::with_handler_and_config(handler, TransportConfig::default())
    }

    /// Construct a server with injected handler and transport resource limits.
    pub fn with_handler_and_config(handler: Arc<dyn ToolHandler>, config: TransportConfig) -> Self {
        Self {
            handler,
            jobs: Arc::new(JobManager::with_limits(config.max_jobs, config.max_job_result_bytes)),
            inflight: Mutex::new(HashMap::new()),
            protocol_version: Mutex::new(None),
            config,
        }
    }

    pub fn config(&self) -> TransportConfig {
        self.config
    }

    /// Number of registered in-flight requests (diagnostics/tests).
    pub fn in_flight_count(&self) -> usize {
        lock(&self.inflight).len()
    }

    /// Query a job's structured view from this server session (diagnostics/tests).
    pub fn job_status(&self, job_id: &str) -> Option<Value> {
        self.jobs.status(job_id)
    }

    /// Cancel all active jobs and abort them. Called on EOF before draining
    /// in-flight requests so jobs holding the store gate release it promptly.
    pub fn shutdown(&self) {
        self.jobs.shutdown();
        let controls: Vec<Arc<RequestControl>> = lock(&self.inflight).values().cloned().collect();
        for control in controls {
            control.mark_cancelled();
        }
    }

    /// Serve real process stdin/stdout. Tokio's `io-std` feature is not enabled
    /// in this crate, so blocking stdin/stdout are bridged through dedicated
    /// threads and async channel adapters; the stdin thread only forwards
    /// bounded 8 KiB chunks and bounded line assembly happens in [`Self::serve`].
    pub async fn serve_stdio(self: Arc<Self>, verbose: bool) -> anyhow::Result<()> {
        // Bounded chunk queue (16 * 8 KiB) applies backpressure to stdin; line
        // assembly and the 2 MiB line cap happen in `serve`.
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(16);
        std::thread::Builder::new()
            .name("cutline-mcp-stdin".into())
            .spawn(move || {
                let stdin = io::stdin();
                let mut stdin = stdin.lock();
                let mut chunk = [0u8; 8 * 1024];
                loop {
                    match stdin.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            if input_tx.blocking_send(chunk[..read].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })?;

        let (output_tx, output_rx) = std_mpsc::channel::<WriterMessage>();
        let stdout_thread = std::thread::Builder::new()
            .name("cutline-mcp-stdout".into())
            .spawn(move || {
                let stdout = io::stdout();
                let mut stdout = stdout.lock();
                while let Ok(message) = output_rx.recv() {
                    match message {
                        WriterMessage::Data(bytes) => {
                            if stdout.write_all(&bytes).is_err() {
                                break;
                            }
                        }
                        WriterMessage::Flush => {
                            if stdout.flush().is_err() {
                                break;
                            }
                        }
                        WriterMessage::Close => {
                            let _ = stdout.flush();
                            break;
                        }
                    }
                }
                let _ = stdout.flush();
            })?;

        let reader = ChannelReader { receiver: input_rx, current: Vec::new(), offset: 0 };
        let writer = ChannelWriter { sender: output_tx };
        let result = self.serve(reader, writer, verbose).await;
        // Ensure queued protocol lines are flushed by the blocking stdout thread
        // before the process returns (EOF arrives after the channel Close message).
        let _ = stdout_thread.join();
        result
    }

    /// Run the stdio protocol loop until EOF.
    pub async fn serve<R, W>(self: Arc<Self>, reader: R, writer: W, verbose: bool) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let writer_task = tokio::spawn(async move {
            let mut writer = writer;
            while let Some(line) = rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(b"\n").await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        if verbose {
            eprintln!("Cutline MCP server ready (stdio JSON-RPC 2.0)");
        }

        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        let mut tasks = JoinSet::new();

        loop {
            while tasks.try_join_next().is_some() {}
            buffer.clear();
            match read_bounded_line(&mut reader, &mut buffer, self.config.max_input_line_bytes).await? {
                LineOutcome::Eof => break,
                LineOutcome::TooLong => {
                    let response = protocol::error_response(
                        &Value::Null,
                        &RpcError::line_too_long(self.config.max_input_line_bytes),
                    );
                    self.queue_response(&tx, &response, Some(&Value::Null));
                    continue;
                }
                LineOutcome::Line => {}
            }
            while matches!(buffer.last(), Some(b'\n' | b'\r')) {
                buffer.pop();
            }
            if buffer.is_empty() || buffer.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let value = match protocol::parse_json(&buffer) {
                Ok(value) => value,
                Err(error) => {
                    let response = protocol::error_response(&Value::Null, &error);
                    self.queue_response(&tx, &response, Some(&Value::Null));
                    continue;
                }
            };
            match value {
                Value::Object(_) => {
                    let item = protocol::parse_item(value);
                    self.process_single_item(item, &tx, &mut tasks, verbose);
                }
                Value::Array(items) => {
                    if !self.batch_supported() {
                        let response = protocol::error_response(
                            &Value::Null,
                            &RpcError::invalid_request(
                                "当前协议版本不支持 JSON-RPC 批量数组（需要先通过 initialize 协商 2025-03-26 或 2024-11-05）",
                            ),
                        );
                        self.queue_response(&tx, &response, Some(&Value::Null));
                        continue;
                    }
                    if items.is_empty() {
                        let response = protocol::error_response(
                            &Value::Null,
                            &RpcError::invalid_request("JSON-RPC 批量数组不能为空"),
                        );
                        self.queue_response(&tx, &response, Some(&Value::Null));
                        continue;
                    }
                    self.process_batch(items, &tx, &mut tasks, verbose);
                }
                _ => {
                    let response = protocol::error_response(
                        &Value::Null,
                        &RpcError::invalid_request("JSON-RPC 消息必须是对象或批量数组"),
                    );
                    self.queue_response(&tx, &response, Some(&Value::Null));
                }
            }
        }

        if verbose {
            eprintln!(
                "Cutline MCP stdin closed; cancelling jobs before draining {} in-flight request(s)",
                tasks.len()
            );
        }
        // Cancel/abort jobs FIRST so a job holding the store gate releases it and
        // any queued in-flight request waiting on that gate can finish.
        self.jobs.shutdown();
        // Requests already received still get answered before exit.
        while tasks.join_next().await.is_some() {}
        drop(tx);
        let _ = writer_task.await;
        if verbose {
            eprintln!("Cutline MCP server stopped");
        }
        Ok(())
    }

    fn batch_supported(&self) -> bool {
        let version = lock(&self.protocol_version).clone();
        protocol::supports_batch(version.as_deref())
    }

    fn queue_response(&self, sender: &mpsc::UnboundedSender<String>, value: &Value, id_for_error: Option<&Value>) {
        if protocol::json_size_within(value, self.config.max_output_bytes) {
            let _ = sender.send(protocol::serialize_line(value));
            return;
        }
        let fallback = protocol::error_response(
            id_for_error.unwrap_or(&Value::Null),
            &RpcError::response_too_large(self.config.max_output_bytes),
        );
        let line = protocol::serialize_line(&fallback);
        if line.len() <= self.config.max_output_bytes {
            let _ = sender.send(line);
        } else {
            let _ = sender.send(
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal error: 响应超过最大输出限制"}}"#
                    .to_string(),
            );
        }
    }

    fn register_request(&self, id: &Value) -> Result<(String, Arc<RequestControl>), RpcError> {
        let Some(key) = protocol::id_key(id) else {
            return Err(RpcError::invalid_request("无效的请求 id"));
        };
        let control = Arc::new(RequestControl::new());
        let mut inflight = lock(&self.inflight);
        if inflight.contains_key(&key) {
            return Err(RpcError::invalid_request(format!("请求 id 仍在处理中: {key}")));
        }
        inflight.insert(key.clone(), Arc::clone(&control));
        Ok((key, control))
    }

    fn process_notification(&self, method: &str, params: &Value, verbose: bool) {
        if verbose {
            eprintln!("Cutline MCP notification: {method}");
        }
        if method == "notifications/cancelled" {
            self.handle_cancel_notification(params);
        }
    }

    fn process_single_item(
        self: &Arc<Self>,
        item: ParsedItem,
        tx: &mpsc::UnboundedSender<String>,
        tasks: &mut JoinSet<()>,
        verbose: bool,
    ) {
        match item {
            ParsedItem::Notification { method, params } => self.process_notification(&method, &params, verbose),
            ParsedItem::IgnoredNotification => {
                if verbose {
                    eprintln!("Cutline MCP ignored malformed notification");
                }
            }
            ParsedItem::InvalidItem => {
                let response = protocol::error_response(
                    &Value::Null,
                    &RpcError::invalid_request("JSON-RPC 消息必须是对象"),
                );
                self.queue_response(tx, &response, Some(&Value::Null));
            }
            ParsedItem::RequestError { id, error } => {
                let response = protocol::error_response(&id, &error);
                self.queue_response(tx, &response, Some(&id));
            }
            ParsedItem::Request { id, method, params } => match self.register_request(&id) {
                Ok((key, control)) => {
                    if verbose {
                        eprintln!("Cutline MCP request: {method}");
                    }
                    let server = Arc::clone(self);
                    let sender = tx.clone();
                    tasks.spawn(async move {
                        let guard = InflightGuard { server: Arc::clone(&server), key };
                        let outcome = server.execute_request(&method, &params, &control, verbose).await;
                        let cancelled = control.is_cancelled();
                        drop(guard);
                        if cancelled {
                            return;
                        }
                        let response = match outcome {
                            Ok(result) => protocol::success_response(&id, result),
                            Err(error) => protocol::error_response(&id, &error),
                        };
                        server.queue_response(&sender, &response, Some(&id));
                    });
                }
                Err(error) => {
                    let response = protocol::error_response(&id, &error);
                    self.queue_response(tx, &response, Some(&id));
                }
            },
        }
    }

    fn process_batch(
        self: &Arc<Self>,
        items: Vec<Value>,
        tx: &mpsc::UnboundedSender<String>,
        tasks: &mut JoinSet<()>,
        verbose: bool,
    ) {
        let (batch_tx, mut batch_rx) = mpsc::unbounded_channel::<Option<Value>>();
        let mut expected = 0usize;
        let mut pending: Vec<(Value, String, Value, String, Arc<RequestControl>)> = Vec::new();

        // First pass: register requests, validate items and apply notifications in
        // order without spawning tasks yet. This makes duplicate ids and in-batch
        // cancellation deterministic and independent of task scheduling.
        for value in items {
            match protocol::parse_item(value) {
                ParsedItem::IgnoredNotification => {
                    if verbose {
                        eprintln!("Cutline MCP ignored malformed batch notification");
                    }
                }
                ParsedItem::Notification { method, params } => self.process_notification(&method, &params, verbose),
                ParsedItem::InvalidItem => {
                    expected += 1;
                    let _ = batch_tx.send(Some(protocol::error_response(
                        &Value::Null,
                        &RpcError::invalid_request("批量数组项必须是 JSON-RPC 请求对象"),
                    )));
                }
                ParsedItem::RequestError { id, error } => {
                    expected += 1;
                    let _ = batch_tx.send(Some(protocol::error_response(&id, &error)));
                }
                ParsedItem::Request { id, method, params } => match self.register_request(&id) {
                    Ok((key, control)) => {
                        expected += 1;
                        pending.push((id, method, params, key, control));
                    }
                    Err(error) => {
                        expected += 1;
                        let _ = batch_tx.send(Some(protocol::error_response(&id, &error)));
                    }
                },
            }
        }

        for (id, method, params, key, control) in pending {
            if verbose {
                eprintln!("Cutline MCP batch request: {method}");
            }
            let server = Arc::clone(self);
            let sender = batch_tx.clone();
            tasks.spawn(async move {
                let guard = InflightGuard { server: Arc::clone(&server), key };
                let outcome = server.execute_request(&method, &params, &control, verbose).await;
                let cancelled = control.is_cancelled();
                drop(guard);
                let message = if cancelled {
                    None
                } else {
                    Some(match outcome {
                        Ok(result) => protocol::success_response(&id, result),
                        Err(error) => protocol::error_response(&id, &error),
                    })
                };
                let _ = sender.send(message);
            });
        }

        if expected == 0 {
            return;
        }
        drop(batch_tx);
        let server = Arc::clone(self);
        let sender = tx.clone();
        tasks.spawn(async move {
            let mut responses = Vec::new();
            for _ in 0..expected {
                match batch_rx.recv().await {
                    Some(Some(response)) => responses.push(response),
                    Some(None) => {}
                    None => break,
                }
            }
            if !responses.is_empty() {
                server.queue_response(&sender, &Value::Array(responses), None);
            }
        });
    }

    async fn execute_request(
        &self,
        method: &str,
        params: &Value,
        control: &RequestControl,
        verbose: bool,
    ) -> Result<Value, RpcError> {
        let scoped = async {
            if verbose {
                crate::process::with_verbose_diagnostics(self.dispatch_request(method, params, control)).await
            } else {
                crate::process::with_quiet_diagnostics(self.dispatch_request(method, params, control)).await
            }
        };
        match catch_unwind_future(scoped).await {
            Ok(result) => result,
            Err(_) => Err(RpcError::internal("请求处理发生内部错误")),
        }
    }

    fn handle_cancel_notification(&self, params: &Value) {
        let Some(request_id) = params.get("requestId") else {
            return;
        };
        let Some(key) = protocol::id_key(request_id) else {
            return;
        };
        let control = lock(&self.inflight).get(&key).cloned();
        if let Some(control) = control {
            control.mark_cancelled();
        }
    }

    async fn dispatch_request(
        &self,
        method: &str,
        params: &Value,
        control: &RequestControl,
    ) -> Result<Value, RpcError> {
        let params = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params 必须是对象"))?;
        match method {
            "initialize" => self.handle_initialize(params),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools::tool_definitions() })),
            "tools/call" => self.handle_tools_call(params, control).await,
            "notifications/initialized" => Ok(json!({})),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    fn handle_initialize(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let negotiated = match params.get("protocolVersion") {
            None | Some(Value::Null) => protocol::LATEST_PROTOCOL_VERSION.to_string(),
            Some(Value::String(requested)) => {
                if protocol::SUPPORTED_PROTOCOL_VERSIONS.contains(&requested.as_str()) {
                    requested.clone()
                } else {
                    protocol::LATEST_PROTOCOL_VERSION.to_string()
                }
            }
            Some(_) => return Err(RpcError::invalid_params("protocolVersion 必须是字符串")),
        };
        *lock(&self.protocol_version) = Some(negotiated.clone());
        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": protocol::SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": INSTRUCTIONS
        }))
    }

    async fn handle_tools_call(
        &self,
        params: &Map<String, Value>,
        control: &RequestControl,
    ) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| RpcError::invalid_params("tools/call 缺少非空 name 字符串"))?;
        let arguments = match params.get("arguments") {
            None => json!({}),
            Some(value @ Value::Object(_)) => value.clone(),
            Some(_) => return Err(RpcError::invalid_params("arguments 必须是对象")),
        };
        let call = tools::parse_tool_call(name, &arguments)?;
        match call {
            ToolCall::JobStatus { job_id } => {
                let job_id = job_id.to_string();
                match self.jobs.status(&job_id) {
                    Some(job) => Ok(tool_success(with_command(job, "job.status"), self.config.max_output_bytes)),
                    None => Ok(tool_error(&ToolError::new(
                        tools::ERR_JOB_NOT_FOUND,
                        "找不到该任务（可能不属于当前会话）",
                    ))),
                }
            }
            ToolCall::JobCancel { job_id } => {
                let job_id = job_id.to_string();
                match self.jobs.cancel(&job_id) {
                    Some(job) => Ok(tool_success(with_command(job, "job.cancel"), self.config.max_output_bytes)),
                    None => Ok(tool_error(&ToolError::new(
                        tools::ERR_JOB_NOT_FOUND,
                        "找不到该任务（可能不属于当前会话）",
                    ))),
                }
            }
            ToolCall::ExportTimeline { folder, format, version, project_id, job: true } => {
                let handler = Arc::clone(&self.handler);
                let job_call = ToolCall::ExportTimeline {
                    folder,
                    format,
                    version,
                    project_id,
                    job: false,
                };
                let initial = match self.jobs.submit(tools::TOOL_EXPORT_TIMELINE, move |cancel_token| async move {
                    handler.call(job_call, cancel_token).await
                }) {
                    Ok(initial) => initial,
                    Err(error) => return Ok(tool_error(&error)),
                };
                Ok(tool_success(with_command(initial, "export.timeline"), self.config.max_output_bytes))
            }
            call => {
                let result = self.handler.call(call, control.cancel.clone()).await;
                match result {
                    Ok(value) => Ok(tool_success(value, self.config.max_output_bytes)),
                    Err(error) => Ok(tool_error(&error)),
                }
            }
        }
    }
}

fn with_command(mut job: Value, command: &'static str) -> Value {
    if let Some(object) = job.as_object_mut() {
        object.insert("ok".into(), Value::Bool(true));
        object.insert("command".into(), Value::String(command.to_string()));
    }
    job
}

fn tool_success(value: Value, max_output_bytes: usize) -> Value {
    if !protocol::json_size_within(&value, max_output_bytes) {
        return tool_error(&ToolError::new(
            tools::ERR_RESULT_TOO_LARGE,
            format!("工具结果超过最大输出限制（{max_output_bytes} 字节）"),
        ));
    }
    match serde_json::to_string(&value) {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
        Err(_) => tool_error(&ToolError::new(tools::ERR_INTERNAL, "无法序列化工具结果")),
    }
}

fn tool_error(error: &ToolError) -> Value {
    let payload = error.envelope();
    let text = serde_json::to_string(&payload)
        .unwrap_or_else(|_| r#"{"ok":false,"error":{"code":"internal","message":"无法序列化错误"}}"#.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

enum LineOutcome {
    Eof,
    Line,
    TooLong,
}

/// Read one newline-delimited line with a hard cap on buffered content bytes
/// (the terminating `\n` is not counted; a trailing `\r` is). Overlong lines
/// are drained to the next newline without buffering and yield `TooLong`.
async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buffer: &mut Vec<u8>,
    limit: usize,
) -> io::Result<LineOutcome> {
    let mut too_long = false;
    loop {
        let (chunk_len, found_newline) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if too_long {
                    return Ok(LineOutcome::TooLong);
                }
                return Ok(if buffer.is_empty() { LineOutcome::Eof } else { LineOutcome::Line });
            }
            let newline = available.iter().position(|&byte| byte == b'\n');
            let content_end = newline.unwrap_or(available.len());
            if !too_long {
                if buffer.len().saturating_add(content_end) > limit {
                    too_long = true;
                    buffer.clear();
                } else {
                    buffer.extend_from_slice(&available[..content_end]);
                }
            }
            (content_end + usize::from(newline.is_some()), newline.is_some())
        };
        reader.consume(chunk_len);
        if found_newline {
            return Ok(if too_long { LineOutcome::TooLong } else { LineOutcome::Line });
        }
    }
}

enum WriterMessage {
    Data(Vec<u8>),
    Flush,
    Close,
}

struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.offset < self.current.len() {
                let available = self.current.len() - self.offset;
                let take = available.min(buf.remaining());
                let start = self.offset;
                let end = start + take;
                buf.put_slice(&self.current[start..end]);
                self.offset = end;
                return Poll::Ready(Ok(()));
            }
            match self.receiver.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

struct ChannelWriter {
    sender: std_mpsc::Sender<WriterMessage>,
}

impl AsyncWrite for ChannelWriter {
    fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.sender.send(WriterMessage::Data(buf.to_vec())) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(_) => Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdout writer stopped"))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.sender.send(WriterMessage::Flush) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(_) => Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdout writer stopped"))),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _ = self.sender.send(WriterMessage::Close);
        Poll::Ready(Ok(()))
    }
}
