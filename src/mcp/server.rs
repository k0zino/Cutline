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
    jobs::{JobCompletion, JobManager},
    protocol::{self, ParsedItem, RpcError},
    tools::{self, ApplicationHandler, ProjectTaskAction, ToolCall, ToolError, ToolHandler},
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

const INSTRUCTIONS: &str = "Cutline local stdio MCP server. Seven tools only: project_open, project_locate, inspect_project, export_timeline, project_task, job_status, job_cancel. project_open opens/creates; first unbound open syncs workspace media/posters; reopening a bound project reuses the binding without rescanning or importing existing files (new media uses project_task action=import); creates no revision. project_locate, inspect_project and export_timeline are read-only for timeline content (Store open keeps data-dir lock and turn recovery); export_timeline returns FCPXML 1.10/SRT text only (Final Cut Pro import unverified). project_task restricted actions: open/import/view_frames/transcribe/apply_edit/preview/export plus speech_index_build/speech_index/speech_analyze/speech_candidates/apply_pause_candidate/speech_review/speech_audition/speech_preview_retry and job_status/job_cancel; optional job=true (import/transcribe/apply_edit/export/speech_index_build/speech_analyze/apply_pause_candidate); workspace-confined import/export paths; no shell/host filesystem access. export format=package writes fixed-version FCPXML file-layer/SRT/media bundle (not Premiere native; MP4 copies preview). apply_edit requires explicit expected_revision (JSON null only for empty timeline; fixed alias/UUID; missing or null/none/empty/current/latest = -32602); request_id requires real project_id; unknown/mixed-protocol fields = -32602; one stable request_id replays the original commit without new turn/version/preview; success/replay/post-commit preview failure return top-level commit (request_id, committed, revision_id, revision_number, replayed, preview_state) with project/result/summary/image blocks. apply_edit schema=cutline.speech.v1 routes strictly to speech (remove_words/restore_pause by index short IDs; no manual frame fields; same request_id replay returns same commit). speech_index_build builds a fixed-revision index from trusted local transcripts; speech_index reads bounded words/gaps/joins/restore candidates; speech_analyze derives candidates/evidence without versions; speech_candidates pages candidates; apply_pause_candidate commits a restricted pause candidate; speech_review is read-only fixed-revision risk (default top3); speech_audition returns A/B manifest and relative audio references; speech_preview_retry retries fixed-revision preview without new version. preview is read-only unless input.retry=true recovers preview for a fixed committed revision; preview services require persisted state Playable (or legacy no-record regular preview) and a trusted regular non-symlink file in the revision directory; failed/saved/pending/generating reject stale files as preview_failed/preview_unavailable; symlink/directory/special/outside report preview_missing/untrusted_preview_path; permission/IO fail as preview_permission_error/preview_io_error; hard links remain local trust boundary. Proof image omission returns images_omitted=true with reason/retrieval recipe (preview retry=true or view_frames fixed UUID/frames). Data dir fixed at startup (--data/CUTLINE_DATA/./data); arguments cannot override. Async jobs: queued cancel invokes no backend/version/export; running cancel settles cancelled only when no durable commit/publish is authoritative, else returns commit credential or published export; terminal jobs immutable, repeated job_cancel/status keep finished_at; unconfirmed cancel stays running with cancel_requested=true and cancel_confirmation=\"pending_verification\". completed carries success or commit-bearing error envelope (result.ok=false/result.error/result.commit, e.g. preview_failed); failed has error and result=null; cancelled has no result/error. job=true export/transcribe selectors (including current) are pinned to a fixed revision/asset UUID at enqueue. JSON-RPC errors use fixed safe messages; batch arrays need negotiated 2025-03-26 or 2024-11-05.";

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
    /// Set once EOF or explicit shutdown begins; no new job may be admitted.
    closed: AtomicBool,
    /// Serializes request cancellation with job admission so a canceled or
    /// closed request can never create a fresh uncancelled job afterward.
    admission: Mutex<()>,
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
            closed: AtomicBool::new(false),
            admission: Mutex::new(()),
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

    /// Close the session, cancel in-flight request controls and cancel/abort
    /// active jobs. Called on EOF before draining in-flight requests so jobs
    /// holding the store gate release it promptly and no request task can
    /// create a fresh uncancelled job after shutdown began.
    pub fn shutdown(&self) {
        let controls: Vec<Arc<RequestControl>> = lock(&self.inflight).values().cloned().collect();
        {
            let _admission = lock(&self.admission);
            self.closed.store(true, Ordering::SeqCst);
            for control in &controls {
                control.mark_cancelled();
            }
        }
        self.jobs.shutdown();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn cancel_request_control(&self, control: &RequestControl) {
        let _admission = lock(&self.admission);
        control.mark_cancelled();
    }

    fn job_admission_blocked(&self, control: &RequestControl) -> bool {
        self.is_closed() || control.is_cancelled() || control.cancel.is_cancelled()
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
        // Close admission and cancel/abort jobs FIRST so a job holding the
        // store gate releases it, queued requests can finish cleanup, and no
        // already-read request task can create a new runnable job afterward.
        self.shutdown();
        // Requests already received still drain/clean up before exit.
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
        if self.is_closed() {
            return Err(RpcError::invalid_request("服务器正在关闭"));
        }
        let Some(key) = protocol::id_key(id) else {
            return Err(RpcError::invalid_request("无效的请求 id"));
        };
        let control = Arc::new(RequestControl::new());
        let mut inflight = lock(&self.inflight);
        if inflight.contains_key(&key) {
            return Err(RpcError::invalid_request("请求 id 仍在处理中"));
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
                crate::process::with_verbose_diagnostics(self.dispatch_request(method, params, control, verbose)).await
            } else {
                crate::process::with_quiet_diagnostics(self.dispatch_request(method, params, control, verbose)).await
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
            self.cancel_request_control(&control);
        }
    }

    async fn dispatch_request(
        &self,
        method: &str,
        params: &Value,
        control: &RequestControl,
        verbose: bool,
    ) -> Result<Value, RpcError> {
        let params = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params 必须是对象"))?;
        match method {
            "initialize" => self.handle_initialize(params),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools::tool_definitions() })),
            "tools/call" => self.handle_tools_call(params, control, verbose).await,
            "notifications/initialized" => Ok(json!({})),
            _other => Err(RpcError::new(protocol::METHOD_NOT_FOUND, "Method not found")),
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

    async fn prepare_job_for_request(
        &self,
        job_call: ToolCall,
        control: &RequestControl,
    ) -> JobPreparation {
        if self.job_admission_blocked(control) {
            return JobPreparation::Cancelled;
        }
        let prepared = tokio::select! {
            biased;
            _ = control.cancel.cancelled() => return JobPreparation::Cancelled,
            result = self.handler.prepare_job(job_call, control.cancel.clone()) => result,
        };
        if self.job_admission_blocked(control) {
            return JobPreparation::Cancelled;
        }
        match prepared {
            Ok(call) => JobPreparation::Prepared(call),
            Err(error) => JobPreparation::Failed(error),
        }
    }

    fn submit_job_admitted<F, Fut>(
        &self,
        tool: &'static str,
        control: &RequestControl,
        make_task: F,
    ) -> JobSubmitOutcome
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = JobCompletion> + Send + 'static,
    {
        let _admission = lock(&self.admission);
        if self.job_admission_blocked(control) {
            return JobSubmitOutcome::Cancelled;
        }
        match self.jobs.submit_controlled_with_parent(
            tool,
            Some(control.cancel.clone()),
            make_task,
        ) {
            Ok(initial) => JobSubmitOutcome::Submitted(initial),
            Err(error) => JobSubmitOutcome::Rejected(error),
        }
    }

    async fn handle_tools_call(
        &self,
        params: &Map<String, Value>,
        control: &RequestControl,
        verbose: bool,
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
                match self.jobs.cancel_and_wait(&job_id).await {
                    Some(job) => Ok(tool_success(with_command(job, "job.cancel"), self.config.max_output_bytes)),
                    None => Ok(tool_error(&ToolError::new(
                        tools::ERR_JOB_NOT_FOUND,
                        "找不到该任务（可能不属于当前会话）",
                    ))),
                }
            }
            ToolCall::ExportTimeline { folder, format, version, project_id, job: true } => {
                let job_call = ToolCall::ExportTimeline {
                    folder,
                    format,
                    version,
                    project_id,
                    job: false,
                };
                let outcome = match self.prepare_job_for_request(job_call, control).await {
                    JobPreparation::Prepared(prepared_call) => {
                        let info = prepared_call.clone();
                        let handler = Arc::clone(&self.handler);
                        self.submit_job_admitted(
                            tools::TOOL_EXPORT_TIMELINE,
                            control,
                            move |cancel_token| async move {
                                let result = if verbose {
                                    crate::process::with_verbose_diagnostics(
                                        handler.call(prepared_call, cancel_token),
                                    )
                                    .await
                                } else {
                                    crate::process::with_quiet_diagnostics(
                                        handler.call(prepared_call, cancel_token),
                                    )
                                    .await
                                };
                                job_completion_for_call(&info, result)
                            },
                        )
                    }
                    JobPreparation::Failed(error) => self.submit_job_admitted(
                        tools::TOOL_EXPORT_TIMELINE,
                        control,
                        move |_cancel_token| async move { JobCompletion::normal(Err(error)) },
                    ),
                    JobPreparation::Cancelled => return Err(request_cancelled_error()),
                };
                match outcome {
                    JobSubmitOutcome::Submitted(initial) => Ok(tool_success(
                        with_command(initial, "export.timeline"),
                        self.config.max_output_bytes,
                    )),
                    JobSubmitOutcome::Rejected(error) => Ok(tool_error(&error)),
                    JobSubmitOutcome::Cancelled => Err(request_cancelled_error()),
                }
            }
            ToolCall::ProjectTask { folder, action, job: true } => {
                let job_call = ToolCall::ProjectTask { folder, action, job: false };
                let outcome = match self.prepare_job_for_request(job_call, control).await {
                    JobPreparation::Prepared(prepared_call) => {
                        let info = prepared_call.clone();
                        let handler = Arc::clone(&self.handler);
                        self.submit_job_admitted(
                            tools::TOOL_PROJECT_TASK,
                            control,
                            move |cancel_token| async move {
                                let result = if verbose {
                                    crate::process::with_verbose_diagnostics(
                                        handler.call(prepared_call, cancel_token),
                                    )
                                    .await
                                } else {
                                    crate::process::with_quiet_diagnostics(
                                        handler.call(prepared_call, cancel_token),
                                    )
                                    .await
                                };
                                job_completion_for_call(&info, result)
                            },
                        )
                    }
                    JobPreparation::Failed(error) => self.submit_job_admitted(
                        tools::TOOL_PROJECT_TASK,
                        control,
                        move |_cancel_token| async move { JobCompletion::normal(Err(error)) },
                    ),
                    JobPreparation::Cancelled => return Err(request_cancelled_error()),
                };
                match outcome {
                    JobSubmitOutcome::Submitted(initial) => Ok(tool_success(
                        with_command(initial, "project.task"),
                        self.config.max_output_bytes,
                    )),
                    JobSubmitOutcome::Rejected(error) => Ok(tool_error(&error)),
                    JobSubmitOutcome::Cancelled => Err(request_cancelled_error()),
                }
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

enum JobPreparation {
    Prepared(ToolCall),
    Failed(ToolError),
    Cancelled,
}

enum JobSubmitOutcome {
    Submitted(Value),
    Rejected(ToolError),
    Cancelled,
}

fn request_cancelled_error() -> RpcError {
    RpcError::new(protocol::REQUEST_CANCELLED, "Request cancelled")
}

fn uuid_string(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
        .is_some()
}

/// Convert a handler result into a job completion while declaring whether it
/// is backed by a durable commit/publish. A commit-bearing error becomes the
/// completed error envelope (`result.ok=false`, `result.error`, `result.commit`)
/// preserved by B03/B06; a non-authoritative result may still be superseded by
/// a concurrent cancellation request.
fn job_completion_for_call(call: &ToolCall, result: Result<Value, ToolError>) -> JobCompletion {
    match result {
        Ok(value) => {
            let stored = job_storable_result(value);
            let authoritative = job_result_is_authoritative(call, &stored);
            if authoritative {
                JobCompletion::authoritative(Ok(stored))
            } else {
                JobCompletion::normal(Ok(stored))
            }
        }
        Err(error) if error.has_commit_extra() => {
            JobCompletion::authoritative(Ok(error.envelope()))
        }
        Err(error) if error.authoritative => {
            // Authoritative recovery/local errors must survive concurrent
            // cancellation and keep their full envelope (code/details/
            // retryable), mirroring commit-bearing post-commit errors.
            JobCompletion::authoritative(Ok(error.envelope()))
        }
        Err(error) => JobCompletion::normal(Err(error)),
    }
}

fn task_result_success_shape(result: &Value) -> bool {
    match result {
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(object) => {
            object.get("ok") == Some(&json!(true)) && object.get("error").is_none()
        }
        _ => false,
    }
}

fn task_success_envelope(stored: &Value, action: &str) -> bool {
    stored.get("ok") == Some(&json!(true))
        && stored.get("error").is_none()
        && stored.get("command").and_then(Value::as_str) == Some("project.task")
        && stored.get("action").and_then(Value::as_str) == Some(action)
}

fn job_result_is_authoritative(call: &ToolCall, stored: &Value) -> bool {
    match call {
        ToolCall::ExportTimeline { .. } => {
            stored.get("ok") == Some(&json!(true))
                && stored.get("error").is_none()
                && stored["command"].as_str() == Some("export.timeline")
                && uuid_string(&stored["version"]["id"])
                && stored["content"].is_string()
        }
        ToolCall::ProjectTask { action, .. } => match action {
            ProjectTaskAction::Edit { .. } => {
                // Success and commit-bearing post-commit failure envelopes
                // (result.ok=false + error + commit) both carry this credential.
                stored["command"].as_str() == Some("project.task")
                    && stored["action"].as_str() == Some("apply_edit")
                    && stored["commit"]["committed"] == json!(true)
                    && uuid_string(&stored["commit"]["revision_id"])
            }
            ProjectTaskAction::Export { .. } => {
                task_success_envelope(stored, "export")
                    && uuid_string(&stored["result"]["version"]["id"])
                    && (stored["result"]["path"].is_string()
                        || stored["result"]["relative_path"].is_string())
            }
            ProjectTaskAction::Import { .. } => {
                task_success_envelope(stored, "import")
                    && task_result_success_shape(&stored["result"])
            }
            ProjectTaskAction::Transcribe { .. } => {
                task_success_envelope(stored, "transcribe")
                    && task_result_success_shape(&stored["result"])
            }
            ProjectTaskAction::ApplyPauseCandidate { .. } => {
                stored["command"].as_str() == Some("project.task")
                    && stored["action"].as_str() == Some("apply_pause_candidate")
                    && stored["commit"]["committed"] == json!(true)
                    && uuid_string(&stored["commit"]["revision_id"])
            }
            ProjectTaskAction::SpeechIndexBuild { .. } => {
                task_success_envelope(stored, "speech_index_build")
            }
            ProjectTaskAction::SpeechAnalyze { .. } => {
                task_success_envelope(stored, "speech_analyze")
            }
            _ => false,
        },
        _ => false,
    }
}

fn with_command(mut job: Value, command: &'static str) -> Value {
    if let Some(object) = job.as_object_mut() {
        object.insert("ok".into(), Value::Bool(true));
        object.insert("command".into(), Value::String(command.to_string()));
    }
    job
}

/// Remove internal orchestration markers before a successful tool envelope
/// becomes public. `retrieval_request` is consumed only when images are
/// omitted into `retrieval`; it must never leak on normal responses.
pub(crate) fn sanitize_public_tool_value(mut value: Value) -> Value {
    if let Some(blocks) = value
        .get_mut("__cutline_mcp_content")
        .and_then(Value::as_array_mut)
    {
        for block in blocks {
            if block["type"].as_str() != Some("text") {
                continue;
            }
            let Some(text) = block["text"].as_str() else {
                continue;
            };
            let Ok(mut envelope) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let Some(object) = envelope.as_object_mut() else {
                continue;
            };
            if object.remove("retrieval_request").is_some() {
                block["text"] = Value::String(envelope.to_string());
            }
        }
    } else if let Some(object) = value.as_object_mut() {
        object.remove("retrieval_request");
    }
    value
}

fn tool_success(value: Value, max_output_bytes: usize) -> Value {
    if let Some(content) = value.get("__cutline_mcp_content").and_then(Value::as_array) {
        let public = sanitize_public_tool_value(value.clone());
        let public_content = public
            .get("__cutline_mcp_content")
            .and_then(Value::as_array)
            .unwrap_or(content);
        let result = json!({
            "content": public_content,
            "isError": false
        });
        if protocol::json_size_within(&result, max_output_bytes) {
            return result;
        }
        // Image blocks must never turn a durable edit into an unreadable
        // result: drop only the images, keep the small commit/result envelope
        // and a retrieval recipe, then re-apply the protocol limit.
        return match strip_image_blocks(&value, "output_too_large") {
            Some(stripped) => tool_success(
                sanitize_public_tool_value(stripped),
                max_output_bytes,
            ),
            None => tool_error(&ToolError::new(
                tools::ERR_RESULT_TOO_LARGE,
                format!("工具结果超过最大输出限制（{max_output_bytes} 字节）"),
            )),
        };
    }
    let public = sanitize_public_tool_value(value);
    let text = match serde_json::to_string(&public) {
        Ok(text) => text,
        Err(_) => return tool_error(&ToolError::new(tools::ERR_INTERNAL, "无法序列化工具结果")),
    };
    let result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    });
    if !protocol::json_size_within(&result, max_output_bytes) {
        return tool_error(&ToolError::new(
            tools::ERR_RESULT_TOO_LARGE,
            format!("工具结果超过最大输出限制（{max_output_bytes} 字节）"),
        ));
    }
    result
}

/// Convert an image-bearing tool marker into the plain text envelope stored
/// inside a job result. Job result envelopes have no MCP content blocks, so
/// always keep the small commit/result payload and expose a retrieval recipe.
fn job_storable_result(value: Value) -> Value {
    match strip_image_blocks(&value, "job_result_images_omitted") {
        Some(stripped) => sanitize_public_tool_value(stripped),
        None => sanitize_public_tool_value(value),
    }
}

fn strip_image_blocks(value: &Value, reason: &str) -> Option<Value> {
    let content = value.get("__cutline_mcp_content")?.as_array()?;
    let image_count = content
        .iter()
        .filter(|block| block["type"].as_str() == Some("image"))
        .count();
    if image_count == 0 {
        return None;
    }
    let text = content
        .iter()
        .find(|block| block["type"].as_str() == Some("text"))
        .and_then(|block| block["text"].as_str())?;
    let mut envelope: Value = serde_json::from_str(text).ok()?;
    let object = envelope.as_object_mut()?;
    let retrieval = build_image_retrieval(object);
    object.remove("retrieval_request");
    object.insert("images_omitted".into(), json!(true));
    object.insert("images_omitted_reason".into(), json!(reason));
    object.insert("images_omitted_count".into(), json!(image_count));
    object.insert("retrieval".into(), retrieval);
    Some(envelope)
}

pub(crate) fn proof_frames_from_envelope(envelope: &Map<String, Value>) -> Option<Vec<Value>> {
    if let Some(frames) = envelope
        .get("retrieval_request")
        .and_then(|request| request.get("frames"))
        .and_then(Value::as_array)
        && !frames.is_empty()
    {
        return Some(frames.clone());
    }
    if let Some(result) = envelope.get("result") {
        for key in ["proof_frames", "frames_in_image_order", "frames"] {
            if let Some(frames) = result.get(key).and_then(Value::as_array)
                && !frames.is_empty()
            {
                return Some(frames.clone());
            }
        }
        if let Some(text) = result.as_str() {
            for line in text.lines() {
                if let Some(rest) = line.trim().strip_prefix("Proof frames:") {
                    if let Ok(Value::Array(frames)) = serde_json::from_str::<Value>(rest.trim())
                        && !frames.is_empty()
                    {
                        return Some(frames);
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn build_image_retrieval(envelope: &Map<String, Value>) -> Value {
    let mut input = Map::new();
    if let Some(request) = envelope.get("retrieval_request").and_then(Value::as_object) {
        for key in [
            "target",
            "id",
            "frames",
            "start_frame",
            "end_frame",
            "count",
            "cols",
        ] {
            if let Some(value) = request.get(key) {
                input.insert(key.into(), value.clone());
            }
        }
        input.insert("compact".into(), json!(true));
    } else {
        input.insert("target".into(), json!("timeline"));
        input.insert("compact".into(), json!(true));
        if let Some(revision_id) = envelope
            .get("commit")
            .and_then(|commit| commit.get("revision_id"))
            .and_then(Value::as_str)
        {
            input.insert("id".into(), json!(revision_id));
        }
        if let Some(frames) = proof_frames_from_envelope(envelope) {
            input.insert("frames".into(), Value::Array(frames));
        }
    }
    json!({
        "tool": "project_task",
        "action": "view_frames",
        "input": Value::Object(input),
        "note": "图片块已省略以保留提交凭据与结果；用该调用取回画面，或用相同 request_id 重放 apply_edit 取回原提交凭据。"
    })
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
